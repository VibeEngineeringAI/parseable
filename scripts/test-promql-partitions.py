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
import urllib.error
import urllib.parse

fixture = runpy.run_path(str(Path(__file__).with_name("test-promql-replay.py")))


def replica(args, stack, password, end):
    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="pql-node-")))
    base, send, server, workers, _ = fixture["start_node"](args, root, stack, password)
    assert fixture["ingest"](send, end) == 207396
    return base, send, server, workers


def exercise(args, left, right, password, end):
    first, send, server, workers = left
    nodes = ["--node", first, "--node", right]
    env = dict(os.environ, P_USERNAME="replay", P_PASSWORD=password)
    expr = fixture["EXPR"]

    def run(start, step, parts, expected, success=True, strategy="time", retries=0, shards=None):
        cmd = [args.client, *nodes, "--query", expr, "--stream", "histogram_replay",
               "--start-ms", str(start * 1000), "--end-ms", str(end * 1000),
               "--step-ms", str(step * 1000), "--partitions", str(parts),
               "--expect-scanned", str(expected), "--strategy", strategy, "--retries", str(retries)]
        if shards is not None:
            cmd.extend(["--series-shards", str(shards)])
        result = subprocess.run(cmd, env=env, capture_output=True, timeout=90)
        if not success:
            assert result.returncode != 0 and not result.stdout, result.stdout[:256]
            return result.stderr.decode()
        assert result.returncode == 0, result.stderr.decode()
        receipts = [json.loads(line) for line in result.stderr.splitlines()]
        times = 1 if strategy == "series" else parts
        width = parts if strategy == "series" else (shards or 1)
        assert len(receipts) == times * width
        steps = (end - start) // step + 1
        slice_rows = 0
        cursor = start
        per_node = [0, 0]
        for index, item in enumerate(receipts):
            assert item["node"] == (1 if retries else index % 2)
            assert item["attempts"] == (2 if retries and index % 2 == 0 else 1)
            stats = item["receipt"]
            part = stats["partition"]
            time_index, shard_index = divmod(index, width)
            if strategy != "time":
                assert stats["shard"] == dict(index=shard_index, count=width)
            assert part["index"] == time_index and part["count"] == times
            assert part["start_ms"] == cursor * 1000 and part["step_ms"] == step * 1000
            assert part["sample_from_ms"] == (cursor - 15) * 1000 + 1
            last = start + ((time_index + 1) * steps // times - 1) * step
            assert part["end_ms"] == last * 1000
            through = last if last == end else last + max(0, step - 15)
            assert part["sample_through_ms"] == through * 1000
            assert stats["matched"] == stats["scanned"]
            slice_rows += stats["scanned"]
            per_node[item["node"]] += stats["scanned"]
            if shard_index + 1 == width:
                assert slice_rows == ((through - cursor) // 5 + 3) * len(fixture["BUCKETS"])
                slice_rows = 0
                cursor = last + step
        assert cursor == end + step and sum(per_node) == expected
        payload = json.loads(result.stdout)
        fixture["check_matrix"](payload, start, end, step)
        path = "/prometheus/api/v1/query_range?" + urllib.parse.urlencode(
            dict(query=expr, start=start, end=end, step=step))
        if not retries:
            assert payload == json.loads(send(path))
        print(json.dumps(dict(hours=(end-start)/3600, step=step, partitions=parts,
                              strategy=strategy, shards=width, scanned=per_node, verified=True)), flush=True)

    for hours, step, parts in [(1, 5, 7), (1, 30, 3), (2, 30, 5), (6, 30, 11), (24, 30, 64)]:
        # The full predicate must be covered. Shorter steps additionally
        # reread the overlapping history required at each partition boundary.
        overlap = (parts - 1) * max(0, 15 - step) // 5
        expected = (hours * 720 + 3 + overlap) * len(fixture["BUCKETS"])
        run(end - hours * 3600, step, parts, expected)

    run(end-3600, 5, 7, 723*len(fixture["BUCKETS"]), strategy="series")
    run(end-3600, 30, 4, 723*len(fixture["BUCKETS"]), strategy="series")
    for times, shards in [(1, 3), (3, 1)]:
        run(end-3600, 30, times, 723*len(fixture["BUCKETS"]), strategy="hybrid", shards=shards)
    run(end-3600, 5, 5, (723+4*2)*len(fixture["BUCKETS"]), strategy="hybrid", shards=3)
    run(end-86400, 30, 2, 207396, strategy="hybrid", shards=3)
    assert "expected 1 scanned rows" in run(end-3600, 30, 2, 1, False, strategy="hybrid", shards=3)
    assert "requires --series-shards" in run(end-3600, 30, 2, 1, False, strategy="hybrid")
    for mode in ("time", "series"):
        assert "requires --strategy hybrid" in run(end-3600, 30, 2, 1, False, strategy=mode, shards=3)
    for times, shards in [(2, 0), (65, 2)]:
        assert "between 1 and 128" in run(end-3600, 30, times, 1, False, strategy="hybrid", shards=shards)
    profile_and_cache(send, expr, end)
    assert "expected 1 scanned rows" in run(end-3600, 30, 3, 1, False)
    fixture["stop"](workers[0])
    assert "503" in run(end-3600, 30, 3, 1, False)
    run(end-3600, 30, 3, 723*len(fixture["BUCKETS"]), retries=1)
    fixture["stop"](server)
    run(end-3600, 5, 4, 723*len(fixture["BUCKETS"]), strategy="series", retries=1)
    run(end-3600, 30, 3, 723*len(fixture["BUCKETS"]), strategy="hybrid", shards=3, retries=1)
    print("PASS: scan count mismatch and failed worker both suppressed the complete result")


def profile_and_cache(send, expr, end):
    def request(start, stop, **options):
        params = dict(query=expr, start=start, end=stop, step=5, **options)
        return json.loads(send("/prometheus/api/v1/query_range?" + urllib.parse.urlencode(params)))["data"]

    for options in (dict(series_shard="0/65", scan_partition="1/2"), dict(cache_ttl="31s"),
                    dict(series_shard="0/2", scan_partition="2/2"),
                    dict(series_shard="1/2", scan_partition="0/2", stats="all"),
                    dict(series_shard="1/2", scan_partition="0/2", explain="true"),
                    dict(series_shard="1/2", scan_partition="0/2", cache_ttl="1s"),
                    dict(series_shard="2/2"), dict(series_shard="0/129"),
                    dict(scan_partition="1/2", cache_ttl="1s"), dict(stats="unknown")):
        try:
            request(end-120, end, **options)
        except urllib.error.HTTPError as error:
            assert error.code == 400, (options, error.code)
        else:
            raise AssertionError(f"invalid request accepted: {options}")

    plan = request(end-120, end, explain="true")
    assert plan["strategy"] == "rolling" and plan["partitionable"] and plan["steps"] == 25
    assert plan["selectors"][0]["sampleFromMs"] == (end-135)*1000+1
    for start, stop, reused, rows in [(end-120, end-30, 0, 21),
                                      (end-120, end-30, 19, 0),
                                      (end-90, end, 13, 8)]:
        data = request(start, stop, cache_ttl="30s", stats="all")
        stats = data.pop("stats")
        assert stats["reusedSteps"] == reused and stats["samples"]["scannedRows"] == rows*len(fixture["BUCKETS"]), stats
        if rows:
            assert stats["strategy"] == "rolling_workers" and len(stats["workers"]) == 2
        else:
            assert stats["strategy"] == "cache"
        assert data == request(start, stop)
    print("PASS: explain, worker profiles, exact cache hits and overlapping range extension")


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
