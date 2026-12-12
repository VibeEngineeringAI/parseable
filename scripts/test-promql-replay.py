#!/usr/bin/env python3
"""Run an isolated Linux OTLP histogram replay with two ranking workers.

Build both parseable and parseable-promql-worker. Supply their paths as
arguments. All fixtures use isolated loopback local-store instances.
"""

import argparse
import base64
import contextlib
import itertools
import json
import math
import os
import platform
from pathlib import Path
import re
import secrets
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request


METRIC = "tigris_request_duration_0000"
EXPR = f"topk(5, sum by (bucket) (rate({METRIC}_count[15s])))"
BUCKETS = "abcdefghijzz"
STEP = 30


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_ready(proc, ready, attempts=150):
    for _ in range(attempts):
        if proc.poll() is not None:
            raise RuntimeError(f"process exited with {proc.returncode}")
        try:
            if ready():
                return
        except OSError:
            pass
        time.sleep(.1)
    raise RuntimeError("process did not become ready")


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def peak_kib(proc):
    status = Path(f"/proc/{proc.pid}/status").read_text()
    return int(re.search(r"VmHWM:\s+(\d+)", status)[1])


def points(end):
    # Ten singleton buckets outrank each half of z on its own worker.
    # Each 15s left-open range contains three points per series.
    begin = end - 86400 - 10
    for timestamp in range(begin, end + 1, 5):
        for i, bucket in enumerate(BUCKETS):
            count = 1000 + (timestamp - begin) * (6 if bucket == "z" else 10)
            yield {
                "timeUnixNano": str(timestamp * 10**9),
                "startTimeUnixNano": str((begin - 60) * 10**9),
                "count": str(count),
                "sum": count * 1.2,
                "explicitBounds": [1., 2.],
                "bucketCounts": [str(count // 5), str(count * 4 // 5), "0"],
                "attributes": [
                    {"key": "bucket", "value": {"stringValue": bucket}},
                    {"key": "replica", "value": {"stringValue": str(i)}},
                ],
            }


def ingest(send, end):
    source = points(end)
    total = 0
    while batch := list(itertools.islice(source, 2400)):
        metric = {"name": METRIC, "histogram": {"aggregationTemporality": 2, "dataPoints": batch}}
        payload = {"resourceMetrics": [{"scopeMetrics": [{"metrics": [metric]}]}]}
        send("/v1/metrics", json.dumps(payload).encode())
        total += len(batch)
    return total


def check_matrix(payload, start, end, step=STEP):
    data = payload["data"]
    assert data["resultType"] == "matrix" and len(data["result"]) == 5
    expected = dict.fromkeys("abcd", 10.)
    expected["z"] = 12.
    stamps = range(start, end + 1, step)
    for series in data["result"]:
        bucket = series["metric"]["bucket"]
        assert series["metric"] == {"bucket": bucket}
        rate = expected.pop(bucket)
        for stamp, (timestamp, value) in zip(stamps, series["values"], strict=True):
            assert timestamp == stamp and math.isclose(float(value), rate, abs_tol=1e-9)
    assert not expected


def stages(log, hours):
    records = [dict(re.findall(r"(\w+)=(?:Some\()?(\d+)", line))
               for line in log.splitlines() if "PromQL partial sums merged" in line
               or "PromQL rolling evaluation complete" in line]
    coordinator, *workers = [{k: int(v) for k, v in rec.items()} for rec in records]
    samples = (hours * 720 + 3) * len(BUCKETS)
    assert coordinator["scanned"] == coordinator["matched"] == samples
    assert [w["worker"] for w in workers] == [0, 1]
    for w in workers:
        assert w["samples"] == w["live_samples"] == samples // 2
        assert w["series"] == 6
        assert w["rates"] == w["partial_sums"] == 6 * (hours * 3600 // STEP + 1)
    return coordinator, workers


def start_node(args, root, stack, password, *, startup_attempts=150):
    paths = [root / "w0", root / "w1"]
    for directory in ["data", "staging"]:
        (root / directory).mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("P_", "PARSEABLE_"))}
    workers = []
    for path in paths:
        proc = subprocess.Popen([args.worker, path], cwd=root, env=env)
        stack.callback(stop, proc)
        wait_ready(proc, path.exists)
        workers.append(proc)

    env.update(P_ADDR=f"127.0.0.1:{port()}", P_USERNAME="replay", P_PASSWORD=password,
               P_FS_DIR=str(root / "data"), P_STAGING_DIR=str(root / "staging"),
               P_ACTIX_NUM_WORKERS="4", P_SEND_ANONYMOUS_USAGE_DATA="false", P_CHECK_UPDATE="false",
               P_PROMQL_MAX_INGEST_DELAY="0", P_PROMQL_WORKER_SOCKETS=",".join(map(str, paths)),
               RUST_LOG="warn,parseable::handlers::http::promql=debug")
    for key in ["P_GRPC_PORT", "P_FLIGHT_PORT", "P_QUERY_GRPC_PORT"]:
        env[key] = str(port())
    log = root / "server.log"
    with log.open("w") as output:
        server = subprocess.Popen([args.server, "local-store"], stdout=output,
                                  stderr=subprocess.STDOUT, cwd=root, env=env)
    stack.callback(stop, server)
    base = "http://" + env["P_ADDR"]
    token = base64.b64encode(("replay:" + env["P_PASSWORD"]).encode()).decode()
    headers = {"X-P-Stream": "histogram_replay", "Authorization": "Basic " + token,
               "Content-Type": "application/json"}

    def send(path, body=None):
        req = urllib.request.Request(base + path, headers=headers, data=body)
        with urllib.request.urlopen(req, timeout=35) as response:
            return response.read()

    wait_ready(server, lambda: send("/api/v1/liveness") is not None, startup_attempts)
    return base, send, server, workers, log


def replay(args, root, stack):
    _, send, server, workers, log = start_node(args, root, stack, secrets.token_hex(16))
    end = int(time.time()) - 60
    total = ingest(send, end)
    cpu = next((s for s in Path("/proc/cpuinfo").read_text().splitlines() if s.startswith("model name")), platform.machine())
    print(json.dumps(dict(cpu=cpu.split(":")[-1].strip(), cpus=len(os.sched_getaffinity(0)),
                          memory=Path("/proc/meminfo").read_text().splitlines()[0],
                          rows=total, series=len(BUCKETS), step_seconds=STEP, hosts=1, workers=2,
                          query=EXPR, sample_seconds=5, server=str(args.server), worker=str(args.worker))), flush=True)
    for hours in [1, 2, 6, 24]:
        start = end - hours * 3600
        path = "/prometheus/api/v1/query_range?" + urllib.parse.urlencode(
            dict(query=EXPR, start=start, end=end, step=STEP, timeout="30s"))
        times = []
        allocated = []
        for _ in range(args.repeats):
            offset = log.stat().st_size
            t = time.monotonic_ns()
            body = send(path)
            times.append((time.monotonic_ns() - t) / 1e6)
            check_matrix(json.loads(body), start, end)
            with log.open("rb") as f:
                f.seek(offset)
                coordinator, counters = stages(f.read().decode(), hours)
            allocated.append(coordinator["coordinator_alloc_bytes"])
        times.sort()
        print(json.dumps(dict(hours=hours, repeats=len(times), steps=(end - start) // STEP + 1,
                              p50_ms=times[math.ceil(len(times)*.5)-1], p99_ms=times[math.ceil(len(times)*.99)-1],
                              vmhwm_kib=[peak_kib(p) for p in [server, *workers]],
                              max_coordinator_alloc_bytes=max(allocated), scanned=coordinator["scanned"],
                              sample_skew=max(w["samples"] for w in counters) - min(w["samples"] for w in counters),
                              per_worker=counters, verified=True)), flush=True)
    stop(workers[0])
    try:
        send(path)
    except urllib.error.HTTPError as error:
        assert error.code == 503 and json.load(error)["errorType"] == "unavailable"
    else:
        raise AssertionError("query succeeded despite failed worker")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("replay requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    args.server = args.server.resolve(strict=True)
    args.worker = args.worker.resolve(strict=True)
    if args.repeats < 1:
        parser.error("repeats must be positive")
    with tempfile.TemporaryDirectory(prefix="pql-") as directory, contextlib.ExitStack() as stack:
        replay(args, Path(directory), stack)
