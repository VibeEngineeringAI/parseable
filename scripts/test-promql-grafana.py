#!/usr/bin/env python3
"""Check Grafana datasource requests against a fresh loopback Parseable instance.

Supply Parseable and worker binaries. Add --grafana-image grafana/grafana:12.3.1
to also exercise a locally available Grafana Docker image (Linux host networking),
or pass --grafana-home pointing at an unpacked Grafana distribution.
"""

import argparse
import base64
import contextlib
import json
import os
from pathlib import Path
import runpy
import secrets
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request


fixture = runpy.run_path(str(Path(__file__).with_name("test-promql-replay.py")))
METRIC = "grafana_probe_temperature"
STREAM = "histogram_replay"
UID = "parseable-smoke"


def basic(user, password):
    return "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()


def api(url, headers, body=None):
    req = urllib.request.Request(url, headers=headers, data=body)
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            return json.load(response)
    except urllib.error.HTTPError as err:
        raise RuntimeError(f"{req.get_method()} {url}: "
                           f"HTTP {err.code}: {err.read().decode()}") from err


def query_params(params):
    return urllib.parse.urlencode(params).encode()


def exercise_wire(base, password, end):
    headers = {"Authorization": basic("replay", password), "X-P-Stream": STREAM,
               "Content-Type": "application/x-www-form-urlencoded"}
    prefix = base + "/prometheus/api/v1/"
    bounds = {"start": end - 60, "end": end}

    def get(path, params):
        return api(prefix + path + "?" + urllib.parse.urlencode(params), headers)["data"]

    labels = get("labels", {**bounds, "match[]": METRIC})
    assert "host" in labels and "__name__" in labels
    assert get("label/host/values", {**bounds, "match[]": METRIC}) == ["web"]
    assert METRIC in get("label/__name__/values", bounds)
    params = {**bounds, "step": "15", "query": METRIC}
    expected = [[t, "7"] for t in range(end - 60, end + 1, 15)]
    for result in [get("query_range", params),
                   api(prefix + "query_range", headers, query_params(params))["data"]]:
        assert result["resultType"] == "matrix"
        series, = result["result"]
        assert series["metric"]["host"] == "web" and series["values"] == expected
    instant = api(prefix + "query", headers, query_params({"time": end, "query": METRIC}))["data"]
    assert instant["resultType"] == "vector" and instant["result"][0]["value"] == expected[-1]
    print("PASS HTTP datasource requests: label discovery, GET/POST range, POST instant", flush=True)


def exercise_grafana(args, root, stack, base, password, end):
    port = fixture["port"]()
    admin_password = secrets.token_hex(16)
    env = {"GF_SERVER_HTTP_ADDR": "127.0.0.1", "GF_SERVER_HTTP_PORT": str(port),
           "GF_ANALYTICS_REPORTING_ENABLED": "false", "GF_ANALYTICS_CHECK_FOR_UPDATES": "false",
           "GF_PLUGINS_PREINSTALL_DISABLED": "true", "GF_SECURITY_ADMIN_PASSWORD": admin_password}
    if args.grafana_image:
        cmd = ["docker", "run", "--detach", "--rm", "--pull=never", "--network=host"]
        for key in env:
            cmd.extend(["-e", key])
        container = subprocess.check_output(cmd + [args.grafana_image], text=True,
                                            env={**os.environ, **env}).strip()
        stack.callback(subprocess.run, ["docker", "rm", "-f", container],
                       stdout=subprocess.DEVNULL, check=False)
    else:
        home = args.grafana_home.resolve(strict=True)
        for key in ["DATA", "LOGS", "PLUGINS", "PROVISIONING"]:
            directory = root / ("grafana-" + key.lower())
            directory.mkdir()
            env["GF_PATHS_" + key] = str(directory)
        output = stack.enter_context((root / "grafana.log").open("w"))
        proc = subprocess.Popen([home / "bin/grafana", "server", "--homepath", home],
                                cwd=root, env={**os.environ, **env}, stdout=output,
                                stderr=subprocess.STDOUT)
        stack.callback(fixture["stop"], proc)
    grafana = f"http://127.0.0.1:{port}"
    headers = {"Authorization": basic("admin", admin_password), "Content-Type": "application/json"}
    for _ in range(120):
        try:
            if api(grafana + "/api/health", headers)["database"] == "ok":
                break
        except (OSError, RuntimeError):
            time.sleep(.5)
    else:
        raise RuntimeError("Grafana failed to start")

    def post(path, data):
        return api(grafana + path, headers, json.dumps(data).encode())

    ds = {"uid": UID, "type": "prometheus"}
    post("/api/datasources", {**ds, "name": "Parseable", "url": base + "/prometheus", "access": "proxy",
                             "basicAuth": True, "basicAuthUser": "replay",
                             "jsonData": {"httpMethod": "POST", "httpHeaderName1": "X-P-Stream",
                                          "prometheusType": "Prometheus", "timeInterval": "15s"},
                             "secureJsonData": {"basicAuthPassword": password, "httpHeaderValue1": STREAM}})
    proxy = grafana + f"/api/datasources/proxy/uid/{UID}/api/v1/"
    selector = urllib.parse.urlencode({"start": end - 60, "end": end, "match[]": METRIC})
    assert api(proxy + "label/host/values?" + selector, headers)["data"] == ["web"]
    assert METRIC in api(proxy + "label/__name__/values?" + selector, headers)["data"]
    print("PASS Grafana datasource proxy metric and label discovery", flush=True)
    models = [{"refId": ref, "datasource": ds, "expr": METRIC, "format": "time_series",
               "instant": instant, "range": not instant, "intervalMs": 15000, "maxDataPoints": 10}
              for ref, instant in [("A", True), ("B", False)]]
    results = post("/api/ds/query", {"from": str((end-60)*1000), "to": str(end*1000),
                                     "queries": models})["results"]
    for ref in ["A", "B"]:
        response = results[ref]
        assert not response.get("error"), response
        frame, = response["frames"]
        assert frame["schema"]["fields"][1]["labels"]["host"] == "web"
        stamps, values = frame["data"]["values"]
        assert values == [7] * len(stamps)
        assert stamps == ([end*1000] if ref == "A" else list(range((end-60)*1000, end*1000+1, 15000)))
    print("PASS Grafana datasource instant and range data frames", flush=True)
    health = api(grafana + f"/api/datasources/uid/{UID}/health", headers)
    assert health["status"] == "OK", health
    print("PASS Grafana datasource health check", flush=True)


def main():
    if not __debug__:
        raise RuntimeError("compatibility test requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("worker", type=Path)
    grafana = parser.add_mutually_exclusive_group()
    grafana.add_argument("--grafana-home", type=Path, help="unpacked Grafana distribution")
    grafana.add_argument("--grafana-image", help="locally available Grafana Docker image")
    args = parser.parse_args()
    args.server = args.server.resolve(strict=True)
    args.worker = args.worker.resolve(strict=True)
    end = (int(time.time()) // 15 - 2) * 15
    points = [{"timeUnixNano": str(t * 10**9), "asDouble": 7,
               "attributes": [{"key": "host", "value": {"stringValue": "web"}}]}
              for t in range(end-75, end+1, 15)]
    with tempfile.TemporaryDirectory(prefix="pql-gf-") as root, contextlib.ExitStack() as stack:
        password = secrets.token_hex(16)
        base, send, *_ = fixture["start_node"](args, Path(root), stack, password, startup_attempts=1200)
        send("/v1/metrics", json.dumps({"resourceMetrics": [{"scopeMetrics": [{"metrics": [
            {"name": METRIC, "gauge": {"dataPoints": points}}]}]}]}).encode())
        exercise_wire(base, password, end)
        if args.grafana_image or args.grafana_home:
            exercise_grafana(args, Path(root), stack, base, password, end)


if __name__ == "__main__":
    main()
