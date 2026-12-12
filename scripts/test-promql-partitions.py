#!/usr/bin/env python3
"""Compare partitioned HTTP scans to the reference query and an independent oracle.

Both test servers hold the same frozen OTLP fixture. Each has two rate workers.
No existing database or running service is used.
"""

import argparse
import contextlib
import json
import os
from pathlib import Path
import runpy
import secrets
import subprocess
import tempfile
import time
import urllib.parse

fixture = runpy.run_path(str(Path(__file__).with_name("test-promql-replay.py")))


def replica(args, stack, password, end):
    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="pql-node-")))
    base, send, server, workers, _ = fixture["start_node"](args, root, stack, password)
    assert fixture["ingest"](send, end) == 207396
    return base, send, server, workers


def exercise(args, left, right, password, end):
    first, send, _, workers = left
    nodes = ["--node", first, "--node", right]
    env = dict(os.environ, P_USERNAME="replay", P_PASSWORD=password)
    expr = fixture["EXPR"]

    def run(start, step, parts, expected, success=True):
        cmd = [args.client, *nodes, "--query", expr, "--stream", "histogram_replay",
               "--start-ms", str(start * 1000), "--end-ms", str(end * 1000),
               "--step-ms", str(step * 1000), "--partitions", str(parts),
               "--expect-scanned", str(expected)]
        result = subprocess.run(cmd, env=env, capture_output=True, timeout=90)
        if not success:
            assert result.returncode != 0 and not result.stdout, result.stdout[:256]
            return result.stderr.decode()
        assert result.returncode == 0, result.stderr.decode()
        receipts = [json.loads(line) for line in result.stderr.splitlines()]
        assert len(receipts) == parts
        cursor = start
        per_node = [0, 0]
        for index, item in enumerate(receipts):
            assert item["node"] == index % 2
            stats = item["receipt"]
            part = stats["partition"]
            assert part["index"] == index and part["count"] == parts
            assert part["start_ms"] == cursor * 1000
            assert part["sample_from_ms"] == (cursor - 15) * 1000 + 1
            last = part["end_ms"] // 1000
            through = last if last == end else last + max(0, step - 15)
            assert part["sample_through_ms"] == through * 1000
            rows = ((through - cursor) // 5 + 3) * len(fixture["BUCKETS"])
            assert stats["matched"] == stats["scanned"] == rows
            per_node[index % 2] += rows
            cursor = last + step
        assert cursor == end + step and sum(per_node) == expected
        payload = json.loads(result.stdout)
        fixture["check_matrix"](payload, start, end, step)
        path = "/prometheus/api/v1/query_range?" + urllib.parse.urlencode(
            dict(query=expr, start=start, end=end, step=step))
        assert payload == json.loads(send(path))
        print(json.dumps(dict(hours=(end-start)/3600, step=step, partitions=parts,
                              scanned=per_node, verified=True)), flush=True)

    for hours, step, parts in [(1, 5, 7), (1, 30, 3), (2, 30, 5), (6, 30, 11), (24, 30, 64)]:
        # The full predicate must be covered. Shorter steps additionally
        # reread the overlapping history required at each partition boundary.
        overlap = (parts - 1) * max(0, 15 - step) // 5
        expected = (hours * 720 + 3 + overlap) * len(fixture["BUCKETS"])
        run(end - hours * 3600, step, parts, expected)

    assert "expected 1 scanned rows" in run(end-3600, 30, 3, 1, False)
    fixture["stop"](workers[0])
    assert "503" in run(end-3600, 30, 3, 1, False)
    print("PASS: scan count mismatch and failed worker both suppressed the complete result")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("replay requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "worker", "client"):
        parser.add_argument(name, type=lambda path: Path(path).resolve(strict=True))
    args = parser.parse_args()
    with contextlib.ExitStack() as stack:
        password = secrets.token_hex(16)
        end = int(time.time()) - 60
        left = replica(args, stack, password, end)
        right = replica(args, stack, password, end)
        exercise(args, left, right[0], password, end)
