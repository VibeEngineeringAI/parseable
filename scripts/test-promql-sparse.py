#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Compare sparse counter queries on an isolated Parseable node and promtool."""
import argparse
from contextlib import ExitStack
import json
import math
from pathlib import Path
import runpy
import secrets
import shutil
import subprocess
import tempfile
import time
from urllib.parse import urlencode


METRIC = "requests_total"
VALUES = ["100", *(["_"] * 29), "1900", "stale", "5", "65"]
LABELS = {"bucket": "sparse"}
TOP = "topk(5, sum by (bucket) (rate(requests_total[{}])))"
# Each row specifies the query, evaluation minute and expected single value or absence.
CASES = [
    (TOP.format("15s"), 30, None),
    (TOP.format("31m"), 30, 1),
    ("count_over_time(requests_total[15s])", 30, 1),
    (METRIC, 31, None),
    (METRIC, 32, 5),
    ("count_over_time(requests_total[4m])", 33, 3),
    ("resets(requests_total[4m])", 33, 1),
    ("irate(requests_total[4m])", 33, 1),
]


def compare_promtool(binary, root):
    series = METRIC + '{bucket="sparse"}'
    checks = []
    for query, minute, expected in CASES:
        labels = series if query == METRIC else '{bucket="sparse"}'
        samples = [] if expected is None else [{"labels": labels, "value": expected}]
        checks.append({"expr": query, "eval_time": f"{minute}m", "exp_samples": samples})
    fixture = {"interval": "1m", "input_series": [{"series": series, "values": " ".join(VALUES)}],
               "promql_expr_test": checks}
    path = root / "oracle.yml"
    path.write_text(json.dumps({"tests": [fixture], "fuzzy_compare": True}))
    subprocess.run([binary, "test", "rules", path], check=True, timeout=30)


def compare_parseable(send):
    origin = int(time.time()) - len(VALUES) * 60
    points = []
    for minute, value in enumerate(VALUES):
        if value == "_":
            continue
        point = {"timeUnixNano": str((origin + minute * 60) * 10**9),
                 "attributes": [{"key": "bucket", "value": {"stringValue": "sparse"}}],
                 "asDouble": 0 if value == "stale" else float(value)}
        if value == "stale":
            point["flags"] = 1
        points.append(point)
    metric = {"name": METRIC, "gauge": {"dataPoints": points}}
    send("/v1/metrics", json.dumps({"resourceMetrics": [{"scopeMetrics": [{"metrics": [metric]}]}]}).encode())
    for query, minute, expected in CASES:
        stamp = origin + minute * 60
        params = urlencode({"query": query, "time": stamp})
        result = json.loads(send("/prometheus/api/v1/query?" + params))
        data = result["data"]
        rows = data["result"]
        labels = dict(LABELS, __name__=METRIC) if query == METRIC else LABELS
        valid = not rows if expected is None else (
            len(rows) == 1 and rows[0]["metric"] == labels and rows[0]["value"][0] == stamp
            and math.isclose(float(rows[0]["value"][1]), expected, rel_tol=1e-12))
        if result["status"] != "success" or data["resultType"] != "vector" or not valid:
            raise AssertionError(f"{query} at {minute}m expected {expected}, got {result}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--promtool", default=shutil.which("promtool"))
    args = parser.parse_args()
    args.server = args.server.resolve(strict=True)
    args.worker = args.worker.resolve(strict=True)
    start_node = runpy.run_path(str(Path(__file__).with_name("test-promql-replay.py")))["start_node"]
    with tempfile.TemporaryDirectory(prefix="pql-") as directory, ExitStack() as stack:
        root = Path(directory)
        if args.promtool:
            compare_promtool(args.promtool, root)
        else:
            print("promtool unavailable, running Parseable expectations only", flush=True)
        _, send, *_ = start_node(args, root, stack, secrets.token_hex(16))
        compare_parseable(send)
        print(f"Parseable passed {len(CASES)} sparse counter cases")
