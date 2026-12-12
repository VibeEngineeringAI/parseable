#!/usr/bin/env python3
"""Rule-file tests. Set PARSEABLE_RULE_TEST_BINARY for an isolated HTTP smoke."""
import contextlib
import io
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request
from pathlib import Path
from unittest.mock import Mock, patch

import prometheus_rules as rules


FIXTURE = """groups:
- name: services
  interval: 1m
  labels: {team: data}
  rules:
  - record: service:load
    expr: raw_load
    labels: {team: sre}
- name: alerts
  interval: 1m
  labels: {team: data}
  rules:
  - alert: LoadPresent
    expr: service:load{host="one"} <= 0
    for: 1s
    annotations: {summary: 'Low load'}
"""


class RuleFileTests(unittest.TestCase):
    def parse(self, contents):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "rules.yml"
            path.write_text(contents)
            return rules.read_rules(path)

    def test_parse(self):
        groups = self.parse(FIXTURE)
        interval, (record,) = groups["services"]
        alert, = groups["alerts"][1]
        self.assertEqual(record["labels"], {"team": "sre"})
        body = rules.alert_body("metrics", "services", interval, alert)
        self.assertEqual(body["promqlConfig"], {"holdDuration": "1s", "prometheusRule": {
            "labels": {"team": "data"}, "annotations": {"summary": "Low load"}}})
        self.assertEqual(body["targets"], [])
        self.assertEqual(body["evalConfig"]["rollingWindow"]["evalFrequency"], 1)

    def test_rejects_unsupported_or_ambiguous_rules(self):
        for old, new in [
            ("interval: 1m", "interval: 10s"), ("1s", "31d"),
            ("summary: 'Low load'", "summary: '{{ $value }}'"),
            ("interval: 1m", "interval: 1m\n  interval: 2m"),
            ("for: 1s", "keep_firing_for: 1s"), ("team: sre", "metric_name: x"),
            ("team: sre", "team: &x sre, another: *x"), ("record: service:load", "record: invalid metric"),
        ]:
            with self.subTest(new=new), self.assertRaises(rules.RuleError):
                self.parse(FIXTURE.replace(old, new))

    def test_mixed_group_rejected_before_side_effects(self):
        mixed = FIXTURE.replace("- name: alerts\n  interval: 1m\n  labels: {team: data}\n  rules:\n", "")
        with self.assertRaisesRegex(rules.RuleError, "mixes native alerts"):
            self.parse(mixed)

    def test_scheduled_failure_skips_dependents_and_continues_next_group(self):
        groups = {"first": (60, [{"record": "a"}, {"record": "dependent"}]),
                  "second": (60, [{"record": "other"}])}
        calls = []

        def emit(client, group, rule, tick, ownership):
            calls.append(rule["record"])
            if len(calls) == 1:
                raise rules.RuleError("temporary query failure")
            if len(calls) == 3:
                raise KeyboardInterrupt

        errors = io.StringIO()
        with patch.object(rules.time, "time", return_value=100), patch.object(rules.time, "sleep"), \
             patch.object(rules, "record", side_effect=emit), contextlib.redirect_stderr(errors), \
             self.assertRaises(KeyboardInterrupt):
            rules.run(None, groups, False, None, None)
        self.assertEqual(calls, ["a", "other", "a"])
        self.assertIn("temporary query failure", errors.getvalue())

    def test_numeric_outputs(self):
        self.assertEqual(rules.samples({"resultType": "scalar", "result": [10, "0"]}, {}), {(): 0.0})
        for row in [{"metric": {}, "value": [10, "NaN"]}, {"metric": {}, "histogram": [10, {}]}]:
            with self.assertRaises(rules.RuleError):
                rules.samples({"resultType": "vector", "result": [row]}, {})
        rows = [{"metric": {"host": host}, "value": [10, "5"]} for host in ["a", "b"]]
        with self.assertRaisesRegex(rules.RuleError, "collapse"):
            rules.samples({"resultType": "vector", "result": rows}, {"host": "one"})


    def test_daemon_aligns_groups_and_skips_missed_ticks(self):
        groups = {"fast": (10, [{"record": "a"}, {"record": "b"}]),
                  "slow": (20, [{"record": "c"}])}
        events = []
        clock = [34]

        def sleep(seconds):
            clock[0] += seconds

        def emit(client, group, rule, tick, ownership):
            events.append((tick, rule["record"]))
            if len(events) == 1:
                clock[0] += 25
            if len(events) == 5:
                raise KeyboardInterrupt

        with patch.object(rules.time, "time", side_effect=lambda: clock[0]), \
             patch.object(rules.time, "sleep", side_effect=sleep), \
             patch.object(rules, "record", side_effect=emit), self.assertRaises(KeyboardInterrupt):
            rules.run(None, groups, False, None, None)
        self.assertEqual(events, [(40, "a"), (40, "b"), (40, "c"), (70, "a"), (70, "b")])

    def test_drift_detected_before_creating_any_alert(self):
        interval, (alert,) = self.parse(FIXTURE)["alerts"]
        existing = rules.alert_body("metrics", "services", interval, alert)
        new = rules.alert_body("metrics", "services", interval, dict(alert, alert="Another"))
        client = Mock()
        client.request.side_effect = [[{"id": "existing", "tags": existing["tags"]}], dict(existing, query="changed")]
        with self.assertRaisesRegex(rules.RuleError, "differs in query"):
            rules.import_alerts(client, [new, existing])
        self.assertEqual(client.request.call_count, 2)


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@unittest.skipUnless(os.getenv("PARSEABLE_RULE_TEST_BINARY"), "requires a compiled Parseable binary")
class LiveRuleTests(unittest.TestCase):
    def test_check_record_import_evaluate_and_remove_vanished_series(self):
        binary = Path(os.environ["PARSEABLE_RULE_TEST_BINARY"]).resolve()
        command = [sys.executable, str(Path(rules.__file__).resolve())]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "rules.yml"
            path.write_text(FIXTURE)
            env = {k: v for k, v in os.environ.items() if not k.startswith(("P_", "PARSEABLE_"))}
            env.update(P_ADDR=f"127.0.0.1:{port()}", P_USERNAME="rules", P_PASSWORD=secrets.token_hex(16),
                       P_FS_DIR=str(root / "data"), P_STAGING_DIR=str(root / "staging"),
                       P_ACTIX_NUM_WORKERS="2", P_SEND_ANONYMOUS_USAGE_DATA="false", P_CHECK_UPDATE="false")
            for key in ["P_GRPC_PORT", "P_FLIGHT_PORT", "P_QUERY_GRPC_PORT"]:
                env[key] = str(port())
            for name in ["data", "staging"]:
                (root / name).mkdir()
            url = "http://" + env["P_ADDR"]
            with (root / "log").open("w") as output:
                proc = subprocess.Popen([binary, "local-store"], cwd=root, env=env, stdout=output, stderr=output)
            try:
                with patch.dict(os.environ, env):
                    client = rules.Client(url, "rules_smoke")
                for _ in range(1200):
                    if proc.poll() is not None:
                        self.fail((root / "log").read_text()[-3000:])
                    try:
                        with urllib.request.urlopen(url + "/api/v1/liveness", timeout=1):
                            break
                    except OSError:
                        time.sleep(.1)
                else:
                    self.fail("server startup timed out: " + (root / "log").read_text()[-3000:])

                def invoke(action, *args, success=True):
                    run = subprocess.run(command + [action, path, "--url", url, "--stream", client.stream, "--state-dir", root / "state", *args],
                                         env=env, capture_output=True, text=True, timeout=60)
                    self.assertEqual(run.returncode == 0, success, run.stderr + run.stdout)
                    return run.stdout

                tick = int(time.time()) - 10
                point = {"timeUnixNano": str(tick * 10**9), "asDouble": -3,
                         "attributes": [{"key": "host", "value": {"stringValue": "one"}}]}
                metric = {"name": "raw_load", "gauge": {"dataPoints": [point]}}
                client.request("/v1/metrics", "POST", {"resourceMetrics": [{"scopeMetrics": [{"metrics": [metric]}]}]})
                other_point = dict(point, attributes=[{"key": "host", "value": {"stringValue": "other"}}])
                other_metric = {"name": "service:load", "gauge": {"dataPoints": [other_point]}}
                client.request("/v1/metrics", "POST", {"resourceMetrics": [{"scopeMetrics": [{"metrics": [other_metric]}]}]})
                invoke("record-once", "--time", str(tick))
                rows = client.query('{__name__="service:load",host="one"}', tick)["result"]
                self.assertEqual(rows, [{"metric": {"__name__": "service:load", "host": "one", "team": "sre"},
                                         "value": [tick, "-3"]}])
                invoke("record-once", "--time", str(tick))
                invoke("record-once", "--time", str(tick), "--state-dir", root / "unowned", success=False)
                invoke("check")
                self.assertEqual(client.request("/api/v1/alerts"), [])
                invoke("import-alerts")
                self.assertIn("existing LoadPresent", invoke("import-alerts"))
                alerts = client.request("/api/v1/alerts")
                self.assertEqual(len(alerts), 1)
                alert = "/api/v1/alerts/" + alerts[0]["id"]
                def evaluate():
                    previous = client.request(alert).get("promqlRuntime", {}).get("lastEvaluatedAt")
                    client.request(alert + "/evaluate_alert", "PUT")
                    for _ in range(100):
                        runtime = client.request(alert).get("promqlRuntime", {})
                        if runtime.get("lastEvaluatedAt") != previous:
                            return runtime
                        time.sleep(.1)
                    self.fail(f"manual evaluation did not finish: {runtime}")
                evaluate()
                time.sleep(1.1)
                runtime = evaluate()
                instances = list(runtime["instances"].values())
                self.assertEqual(len(instances), 1)
                self.assertEqual(instances[0]["state"], "firing")
                self.assertEqual(instances[0]["value"], -3)
                self.assertEqual(instances[0]["labels"], {"host": "one", "team": "data", "alertname": "LoadPresent"})
                path.write_text(FIXTURE.replace("expr: raw_load", "expr: raw_load > 100"))
                invoke("record-once", "--time", str(tick + 1))
                self.assertEqual(client.query('{__name__="service:load",host="one"}', tick + 1)["result"], [])
                self.assertEqual(evaluate()["instances"], {})
                unrelated = client.query('service:load{host="other"}', tick + 1)["result"]
                self.assertEqual(unrelated[0]["value"], [tick + 1, "-3"])
                path.write_text(FIXTURE)
                invoke("record-once", "--time", str(tick + 1), success=False)
                self.assertEqual(client.query('{__name__="service:load",host="one"}', tick + 1)["result"], [])
                path.write_text(FIXTURE.replace('expr: service:load{host="one"} <= 0', "expr: 'bad('"))
                invoke("check", success=False)
                self.assertEqual(len(client.request("/api/v1/alerts")), 1)
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


if __name__ == "__main__":
    unittest.main()
