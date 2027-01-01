#!/usr/bin/env python3
"""Build the parseable server binary with Forge native whole-program PGO.

Run through `./dev release [z|mixed]`, which selects the pinned VibeSWE/forge
toolchain (`v0.3.0-rk1` or `PARSEABLE_FORGE_HOME`), its backend for Rust 1.100.1,
and matching Cargo.

  z      Compact release: opt-level="z" cold default with Cargo.toml's hot
         opt-level=3 overrides (parseable, parseable-{json,otel,event-format,
         staging,query-core,promql}, Arrow/Parquet/DataFusion physical exec,
         compression/hashing/JSON/TLS/HTTP).
  mixed  Also elevates cold-warm query planning & catalog crates
         (parseable-catalog, parseable-hottier, datafusion-optimizer,
         datafusion-sql, datafusion-datasource-parquet, object_store) to
         opt-level=3 for peak planning/query throughput.

Pass 1 instruments only the `parseable` binary under whole-program LTO, trains
on a self-contained local corpus (JSON flat + nested + wide + high-cardinality
ingest, OTLP JSON + protobuf logs/metrics/traces, staging->Parquet conversion,
and validated SQL + PromQL range queries over staging and Parquet), then pass 2
rebuilds ONLY the final `parseable` binary
with the `.fprof` profiles while reusing every compiled library. Enforces
`--no-llvm-fallback`, strips symbols post-link, and publishes
`target/forge-pgo/release/parseable` + `parseable.build.json`.
"""
from __future__ import annotations

import argparse
import base64
import concurrent.futures
import csv
from datetime import datetime, timezone
import fcntl
import gzip
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import re
import resource
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.parse

REPO = Path(__file__).resolve().parents[2]
PUBLISH_DIR = Path("target") / "forge-pgo" / "release"

Z_PACKAGES: tuple[str, ...] = ()
MIXED_PACKAGES: tuple[str, ...] = (
    "parseable-catalog",
    "parseable-hottier",
    "datafusion-optimizer",
    "datafusion-sql",
    "datafusion-datasource-parquet",
    "object_store",
)
PROFILE_PACKAGES = {
    "z": Z_PACKAGES,
    "mixed": MIXED_PACKAGES,
}

CLEARED_ENV = (
    "FORGE_PGO_GEN",
    "FORGE_PGO_GEN_OUT",
    "FORGE_PGO_ATOMIC",
    "FORGE_PGO_USE",
    "FORGE_OPT",
    "FORGE_LTO",
    "FORGE_LAZY_LIBS",
    "FORGE_LLVM",
    "CARGO_TARGET_DIR",
    "CARGO_PROFILE_RELEASE_OPT_LEVEL",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "RUSTC_WRAPPER",
)

LAUNCHER = """#!/usr/bin/env bash
set -eu
app=no
binary=no
previous=''
for option in "$@"; do
    case "$previous:$option" in
        --crate-name:parseable) app=yes ;;
        --crate-type:bin) binary=yes ;;
    esac
    previous="$option"
done
if [[ $app == yes && $binary == yes ]]; then
    case "$P_PGO_PASS" in
        gen) export FORGE_PGO_GEN="$P_PROFILES" FORGE_PGO_ATOMIC=1 ;;
        use) export FORGE_PGO_USE="$P_PROFILES" ;;
        *) exit 2 ;;
    esac
fi
exec "$P_RUSTC" "$@"
"""

MATCHED = re.compile(r"pgo: matched (\d+)/(\d+) fns \((\d+) hot, (\d+) cold, (\d+) mismatched\)")
AUTH = "Basic " + base64.b64encode(b"bench:bench-local-only").decode()

# Every OTLP metric and trace batch is sent once per wire format. The `wire`
# attribute keeps the two apart, so queries prove that both decoders ran.
WIRES = {"json": "application/json", "protobuf": "application/x-protobuf"}
SCRAPES = 24
SCRAPE_SECONDS = 15
COUNTER_SERIES = 16
COUNTER_RESET = 10
REGIONS = ("us-central", "us-west", "eu-west", "ap-south")
HISTOGRAM_SERIES = 4
HISTOGRAM_BOUNDS = (10.0, 50.0)
HISTOGRAM_STEP = (2, 6, 2)
TRACE_BATCHES = 8
TRACE_SPANS = 48
# One 64-character value per row overflows the 256 KiB Parquet dictionary limit
# (5120 rows * 68 bytes), which takes the writer's plain-encoding fallback.
CARD_BATCHES = 8
CARD_ROWS = 640


def build_flags(
    forge: Path,
    policy: str,
    jobs: int,
    target_dir: Path,
    frozen: bool,
    extra_cargo_args: list[str],
) -> list[str]:
    flags = [
        str(forge),
        "build",
        "--profile",
        "release-pgo",
        "--frozen" if frozen else "--locked",
        "--bin",
        "parseable",
        f"-j{jobs}",
        "--timings",
        "--target-dir",
        str(target_dir),
        "--no-store",
        "--no-llvm-fallback",
    ]
    if policy not in PROFILE_PACKAGES:
        raise ValueError(policy)
    for package in PROFILE_PACKAGES[policy]:
        flags += ["--config", f"profile.release.package.{package}.opt-level=3"]
    flags.extend(extra_cargo_args)
    return flags


def profile_match(log: str):
    rows = [tuple(map(int, row)) for row in MATCHED.findall(log)]
    if not rows:
        return None, "Forge reported no profile match"
    matched, total, hot, cold, bad = max(rows)
    if matched != total or bad or not hot:
        return None, f"Incomplete profile: {matched}/{total} functions, {bad} mismatched, {hot} hot"
    return dict(functions=matched, hot=hot, cold=cold), None


def forge_units(rows: list[list[str]]):
    units = [r for r in rows if r and r[0] == "unit"]
    app = [r for r in units if r[1].startswith("parseable")]
    ok = any(r[1] == "parseable" and r[3] == "bin" for r in app) and all(
        r[7] == "forge" for r in app
    )
    return units, app, ok


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def publish(binary: Path, dest_dir: Path, info: dict) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    meta = dest_dir / "parseable.build.json"
    with tempfile.TemporaryDirectory(prefix=".publish-", dir=dest_dir) as stage:
        tmp = Path(stage) / "parseable"
        tmp_meta = Path(stage) / meta.name
        shutil.copy2(binary, tmp)
        tmp_meta.write_text(json.dumps(info, indent=2) + "\n")
        fd = os.open(dest_dir, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            meta.unlink(missing_ok=True)
            os.replace(tmp, dest_dir / "parseable")
            os.replace(tmp_meta, meta)
        finally:
            os.close(fd)
    return dest_dir / "parseable"


def move_executable(binary: Path, destination: Path) -> None:
    links = [
        p
        for p in binary.parent.rglob("parseable*")
        if p != binary and not p.is_symlink() and p.is_file() and p.samefile(binary)
    ]
    if len(links) != 1 or binary.is_symlink():
        raise SystemExit(f"Expected one Cargo hard link to {binary}, found {len(links)}")
    destination.mkdir()
    links[0].rename(destination / "cargo-output")
    binary.rename(destination / binary.name)


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def http_req(
    port: int,
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    conn: http.client.HTTPConnection | None = None,
) -> bytes:
    own = conn is None
    if own:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=90)
    hdrs = {"Authorization": AUTH, "Content-Type": "application/json"}
    if headers:
        hdrs.update(headers)
    try:
        conn.request(method, path, body=body, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read()
        if not 200 <= resp.status < 300:
            raise RuntimeError(f"{method} {path} failed: {resp.status} {data[:400]!r}")
        return data
    finally:
        if own:
            conn.close()


def wait_ready(proc: subprocess.Popen, port: int, log_path: Path) -> None:
    for _ in range(240):
        if proc.poll() is not None:
            raise RuntimeError(f"Training server exited early (rc={proc.returncode}); see {log_path}")
        try:
            http_req(port, "GET", "/api/v1/liveness")
            return
        except Exception:
            time.sleep(0.25)
    raise RuntimeError(f"Training server readiness timeout; see {log_path}")


def _varint(value: int) -> bytes:
    out = bytearray()
    v = value & 0xFFFFFFFFFFFFFFFF
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def _ld(field_num: int, payload: bytes) -> bytes:
    return _varint((field_num << 3) | 2) + _varint(len(payload)) + payload


def _vi(field_num: int, value: int) -> bytes:
    return _varint((field_num << 3) | 0) + _varint(value)


def _f64(field_num: int, value: int) -> bytes:
    return _varint((field_num << 3) | 1) + struct.pack("<Q", value)


def _dbl(field_num: int, value: float) -> bytes:
    return _varint((field_num << 3) | 1) + struct.pack("<d", value)


def _kv_pb(key: str, value) -> bytes:
    if isinstance(value, bool):
        av = _vi(2, 1 if value else 0)
    elif isinstance(value, int):
        av = _vi(3, value)
    elif isinstance(value, float):
        av = _dbl(4, value)
    else:
        av = _ld(1, str(value).encode())
    return _ld(1, key.encode()) + _ld(2, av)


def _kv_json(key: str, value) -> dict:
    if isinstance(value, bool):
        av = {"boolValue": value}
    elif isinstance(value, int):
        av = {"intValue": str(value)}
    elif isinstance(value, float):
        av = {"doubleValue": value}
    else:
        av = {"stringValue": str(value)}
    return {"key": key, "value": av}


def make_otlp_logs(rows: int, ts_ns: int) -> tuple[bytes, bytes]:
    res_pb = _ld(1, _kv_pb("service.name", "forge-pgo"))
    scope_pb = _ld(1, b"forge.pgo")
    res_js = {"attributes": [_kv_json("service.name", "forge-pgo")]}
    scope_js = {"name": "forge.pgo"}
    pb_items = []
    js_items = []
    for i in range(rows):
        ts = ts_ns + i * 1_000_000
        attrs = [("region", "us-central"), ("status", 200 if i % 5 else 503), ("ok", i % 5 != 0)]
        rec_pb = (
            _f64(1, ts)
            + _vi(2, 9)
            + _ld(3, b"INFO")
            + _ld(5, _ld(1, f"pgo log record {i}".encode()))
            + b"".join(_ld(6, _kv_pb(k, v)) for k, v in attrs)
        )
        pb_items.append(_ld(2, rec_pb))
        js_items.append(
            {
                "timeUnixNano": str(ts),
                "severityNumber": 9,
                "severityText": "INFO",
                "body": {"stringValue": f"pgo log record {i}"},
                "attributes": [_kv_json(k, v) for k, v in attrs],
            }
        )
    pb = _ld(1, _ld(1, res_pb) + _ld(2, _ld(1, scope_pb) + b"".join(pb_items)))
    js = json.dumps(
        {"resourceLogs": [{"resource": res_js, "scopeLogs": [{"scope": scope_js, "logRecords": js_items}]}]},
        separators=(",", ":"),
    ).encode()
    return pb, js


def _otlp_envelope(signal: str, items_pb: list[bytes], items_js: list[dict]) -> dict[str, bytes]:
    """Wrap encoded metrics or spans in one resource and scope, per wire format."""
    group, item = {"metrics": ("Metrics", "metrics"), "traces": ("Spans", "spans")}[signal]
    resource = [("service.name", "forge-pgo"), ("service.instance.id", "pgo-1")]
    res_pb = b"".join(_ld(1, _kv_pb(k, v)) for k, v in resource)
    scope_pb = _ld(1, _ld(1, b"forge.pgo")) + b"".join(_ld(2, i) for i in items_pb)
    js = {
        f"resource{group}": [
            {
                "resource": {"attributes": [_kv_json(k, v) for k, v in resource]},
                f"scope{group}": [{"scope": {"name": "forge.pgo"}, item: items_js}],
            }
        ]
    }
    return {
        "json": json.dumps(js, separators=(",", ":")).encode(),
        "protobuf": _ld(1, _ld(1, res_pb) + _ld(2, scope_pb)),
    }


def make_otlp_metrics(scrape: int, base_ns: int, wire: str) -> bytes:
    """One scrape of a counter (integer), a gauge (double) and a classic histogram.

    Counters grow by a constant step and half of them reset once, so every full
    rate window has an exact value (see `promql_expectations`).
    """
    start = base_ns - SCRAPE_SECONDS * 1_000_000_000
    ts = base_ns + scrape * SCRAPE_SECONDS * 1_000_000_000
    times_pb = _f64(2, start) + _f64(3, ts)
    times_js = {"startTimeUnixNano": str(start), "timeUnixNano": str(ts)}
    counter_pb, counter_js, gauge_pb, gauge_js, hist_pb, hist_js = [], [], [], [], [], []

    for i in range(COUNTER_SERIES):
        region = i % len(REGIONS)
        attrs = [("wire", wire), ("region", REGIONS[region]), ("series", f"s{i:02d}")]
        attrs_pb = b"".join(_ld(7, _kv_pb(k, v)) for k, v in attrs)
        attrs_js = [_kv_json(k, v) for k, v in attrs]
        reset = i >= COUNTER_SERIES // 2 and scrape >= COUNTER_RESET
        steps = scrape + 1 - (COUNTER_RESET if reset else 0)
        total = steps * (region + 1) * SCRAPE_SECONDS
        depth = scrape + i + 0.5
        counter_pb.append(_ld(1, times_pb + _f64(6, total) + attrs_pb))
        # Parseable's decoder takes `asInt` as a JSON number, not a decimal string.
        counter_js.append({**times_js, "asInt": total, "attributes": attrs_js})
        gauge_pb.append(_ld(1, times_pb + _dbl(4, depth) + attrs_pb))
        gauge_js.append({**times_js, "asDouble": depth, "attributes": attrs_js})

    for i in range(HISTOGRAM_SERIES):
        attrs = [("wire", wire), ("replica", f"r{i}")]
        buckets = [n * (scrape + 1) for n in HISTOGRAM_STEP]
        count, total_ms = sum(buckets), 350.0 * (scrape + 1)
        hist_pb.append(
            _ld(
                1,
                times_pb
                + _f64(4, count)
                + _dbl(5, total_ms)
                + _ld(6, struct.pack(f"<{len(buckets)}Q", *buckets))
                + _ld(7, struct.pack(f"<{len(HISTOGRAM_BOUNDS)}d", *HISTOGRAM_BOUNDS))
                + b"".join(_ld(9, _kv_pb(k, v)) for k, v in attrs),
            )
        )
        hist_js.append(
            {
                **times_js,
                "count": str(count),
                "sum": total_ms,
                "bucketCounts": [str(n) for n in buckets],
                "explicitBounds": list(HISTOGRAM_BOUNDS),
                "attributes": [_kv_json(k, v) for k, v in attrs],
            }
        )

    # Aggregation temporality 2 is cumulative, the only one PromQL accepts.
    metrics_pb = [
        _ld(1, b"pgo_requests_total") + _ld(3, b"1") + _ld(7, b"".join(counter_pb) + _vi(2, 2) + _vi(3, 1)),
        _ld(1, b"pgo_queue_depth") + _ld(3, b"1") + _ld(5, b"".join(gauge_pb)),
        _ld(1, b"pgo_latency_ms") + _ld(3, b"ms") + _ld(9, b"".join(hist_pb) + _vi(2, 2)),
    ]
    metrics_js = [
        {
            "name": "pgo_requests_total",
            "unit": "1",
            "sum": {"dataPoints": counter_js, "aggregationTemporality": 2, "isMonotonic": True},
        },
        {"name": "pgo_queue_depth", "unit": "1", "gauge": {"dataPoints": gauge_js}},
        {
            "name": "pgo_latency_ms",
            "unit": "ms",
            "histogram": {"dataPoints": hist_js, "aggregationTemporality": 2},
        },
    ]
    return _otlp_envelope("metrics", metrics_pb, metrics_js)[wire]


def make_otlp_traces(batch: int, base_ns: int, wire: str) -> bytes:
    """Four-span traces: a root plus three children, the last one failed.

    A span is stored as one row, or as one row per event and link when it has any.
    The failed span has one of each, so it takes two rows.
    """
    spans_pb, spans_js = [], []
    for i in range(TRACE_SPANS):
        role = i % 4
        first = batch * TRACE_SPANS + i - role + 1
        trace_id = hashlib.sha256(f"{wire}-trace-{first}".encode()).digest()[:16]
        span_id = (first + role).to_bytes(8, "big")
        parent = first.to_bytes(8, "big") if role else b""
        start = base_ns + (first + role) * 1_000_000
        end = start + (12 - role) * 1_000_000
        name = ("POST /checkout", "SELECT orders", "cache.get", "payment.charge")[role]
        kind, status = (3 if role else 2), (2 if role == 3 else 1)
        attrs = [
            ("wire", wire),
            ("http.response.status_code", 503 if role == 3 else 200),
            ("cache.hit", role == 2),
            ("sample.ratio", 0.25),
            ("order.id", f"order-{first:06d}"),
        ]
        span_pb = _ld(1, trace_id) + _ld(2, span_id)
        span_js = {"traceId": trace_id.hex(), "spanId": span_id.hex()}
        if role:
            span_pb += _ld(4, parent)
            span_js["parentSpanId"] = parent.hex()
        span_pb += _ld(5, name.encode()) + _vi(6, kind) + _f64(7, start) + _f64(8, end)
        span_pb += b"".join(_ld(9, _kv_pb(k, v)) for k, v in attrs)
        span_js.update(
            name=name,
            kind=kind,
            startTimeUnixNano=str(start),
            endTimeUnixNano=str(end),
            attributes=[_kv_json(k, v) for k, v in attrs],
        )
        if role == 3:
            event = ("exception.message", "card declined")
            link = ("link.reason", "retry")
            span_pb += _ld(11, _f64(1, start + 1_000_000) + _ld(2, b"exception") + _ld(3, _kv_pb(*event)))
            span_pb += _ld(13, _ld(1, trace_id) + _ld(2, parent) + _ld(4, _kv_pb(*link)))
            span_js["events"] = [
                {
                    "timeUnixNano": str(start + 1_000_000),
                    "name": "exception",
                    "attributes": [_kv_json(*event)],
                }
            ]
            span_js["links"] = [
                {"traceId": trace_id.hex(), "spanId": parent.hex(), "attributes": [_kv_json(*link)]}
            ]
        span_pb += _ld(15, _vi(3, status))
        span_js["status"] = {"code": status}
        spans_pb.append(span_pb)
        spans_js.append(span_js)
    return _otlp_envelope("traces", spans_pb, spans_js)[wire]


def card_id(kind: str, row: int) -> str:
    return hashlib.sha256(f"{kind}-{row}".encode()).hexdigest()


def make_card_logs(batch: int) -> bytes:
    """Logs whose identifiers never repeat, across batches as well as within one."""
    return json.dumps(
        [
            {
                "row_id": row,
                "service": ("checkout", "payments", "search")[row % 3],
                "request_id": card_id("request", row),
                "trace_id": card_id("trace", row)[:32],
                "user": f"user-{row * 7919 % 100_003:06d}",
                "path": f"/api/v1/orders/{row}/items/{row * 31 % 997}",
                "duration_ms": row / 8,
                "message": f"request {card_id('request', row)[:12]} handled in {row / 8} ms",
            }
            for row in range(batch * CARD_ROWS, (batch + 1) * CARD_ROWS)
        ],
        separators=(",", ":"),
    ).encode()


def sql_expectations() -> list[tuple[str, list[dict]]]:
    card_rows = CARD_BATCHES * CARD_ROWS
    probe = card_rows // 2 + 7
    spans = TRACE_BATCHES * TRACE_SPANS
    points = SCRAPES * (2 * COUNTER_SERIES + HISTOGRAM_SERIES)
    return [
        (
            "SELECT COUNT(*) AS n, COUNT(DISTINCT request_id) AS ids FROM pgocard",
            [{"n": card_rows, "ids": card_rows}],
        ),
        (f"SELECT row_id FROM pgocard WHERE request_id = '{card_id('request', probe)}'", [{"row_id": probe}]),
        (
            # The failed span of each trace adds a row for its link.
            "SELECT wire, COUNT(*) AS n, COUNT(DISTINCT span_trace_id) AS ids FROM pgotraces "
            "GROUP BY wire ORDER BY wire",
            [{"wire": w, "n": spans + spans // 4, "ids": spans // 4} for w in WIRES],
        ),
        (
            "SELECT wire, COUNT(*) AS n FROM pgotraces WHERE span_status_code = 2 AND event_name = 'exception' "
            "GROUP BY wire ORDER BY wire",
            [{"wire": w, "n": spans // 4} for w in WIRES],
        ),
        (
            "SELECT wire, COUNT(*) AS n FROM pgometrics WHERE metric_name <> 'target_info' "
            "GROUP BY wire ORDER BY wire",
            [{"wire": w, "n": points} for w in WIRES],
        ),
    ]


def promql_expectations() -> list[tuple[str, dict[tuple, list[float]]]]:
    """PromQL queries with the value of every series at each step from scrape 4 on."""
    steps = range(4, SCRAPES)
    series_per_region = COUNTER_SERIES // len(REGIONS)
    # The median is the third of the six observations in the 10..50 bucket.
    low, high = HISTOGRAM_BOUNDS
    rank = sum(HISTOGRAM_STEP) / 2 - HISTOGRAM_STEP[0]
    median = low + (high - low) * rank / HISTOGRAM_STEP[1]
    return [
        (
            # Resets are corrected and each window is covered by four scrapes, so
            # the rate of one series is its step over the scrape interval.
            'sum by (region, wire) (rate(pgo_requests_total{job="forge-pgo"}[1m]))',
            {
                (("region", region), ("wire", wire)): [float(series_per_region * (i + 1))] * len(steps)
                for i, region in enumerate(REGIONS)
                for wire in WIRES
            },
        ),
        (
            "max by (wire) (pgo_queue_depth)",
            {(("wire", wire),): [step + COUNTER_SERIES - 0.5 for step in steps] for wire in WIRES},
        ),
        (
            "histogram_quantile(0.5, sum by (le, wire) (rate(pgo_latency_ms_bucket[1m])))",
            {(("wire", wire),): [median] * len(steps) for wire in WIRES},
        ),
    ]


def await_result(label: str, fetch, matches):
    """Return the first matching result. Freshly ingested rows may take a moment to show."""
    deadline = time.monotonic() + 30
    while True:
        result = fetch()
        if matches(result):
            return result
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Unexpected training result for {label}: {json.dumps(result)[:800]}")
        time.sleep(0.25)


def run_promql(port: int, base_ns: int) -> int:
    """Run the range queries over the metrics corpus and check every sample."""
    base = base_ns // 1_000_000_000
    times = [base + step * SCRAPE_SECONDS for step in range(4, SCRAPES)]
    headers = {"X-P-Stream": "pgometrics", "Content-Type": "application/x-www-form-urlencoded"}
    total = 0
    for query, expected in promql_expectations():
        body = urllib.parse.urlencode(
            {"query": query, "start": times[0], "end": times[-1], "step": f"{SCRAPE_SECONDS}s"}
        ).encode()

        def matches(reply) -> bool:
            data = reply.get("data", {})
            if reply.get("status") != "success" or data.get("resultType") != "matrix":
                return False
            rows = {tuple(sorted(row["metric"].items())): row.get("values", []) for row in data["result"]}
            return (
                len(data["result"]) == len(expected)
                and rows.keys() == expected.keys()
                and all(
                    [ts for ts, _ in rows[key]] == times
                    and all(math.isclose(float(v), want, rel_tol=1e-9) for (_, v), want in zip(rows[key], values))
                    for key, values in expected.items()
                )
            )

        await_result(
            query,
            lambda: json.loads(http_req(port, "POST", "/prometheus/api/v1/query_range", body, headers)),
            matches,
        )
        total += len(expected) * len(times)
    return total


def run_training_corpus(binary: Path, train_dir: Path, profiles_dir: Path | None) -> dict:
    data_dir = train_dir / "data"
    staging_dir = train_dir / "staging"
    data_dir.mkdir(parents=True, exist_ok=True)
    staging_dir.mkdir(parents=True, exist_ok=True)

    def start(phase: str):
        port = free_port()
        env = {k: v for k, v in os.environ.items() if not k.startswith("P_")}
        env.update(
            P_ADDR=f"127.0.0.1:{port}",
            P_USERNAME="bench",
            P_PASSWORD="bench-local-only",
            P_FS_DIR=str(data_dir),
            P_STAGING_DIR=str(staging_dir),
            P_SEND_ANONYMOUS_USAGE_DATA="false",
            P_CHECK_UPDATE="false",
            P_ACTIX_NUM_WORKERS="4",
            RAYON_NUM_THREADS="4",
            RUST_LOG="warn",
            P_GRPC_PORT=str(free_port()),
            P_FLIGHT_PORT=str(free_port()),
            P_QUERY_GRPC_PORT=str(free_port()),
        )
        if profiles_dir is not None:
            env["FORGE_PGO_GEN_OUT"] = str(profiles_dir)
        log_path = train_dir / f"server-{phase}.log"
        logf = log_path.open("w")
        proc = subprocess.Popen(
            [str(binary), "local-store"], env=env, cwd=train_dir, stdout=logf, stderr=subprocess.STDOUT
        )
        try:
            wait_ready(proc, port, log_path)
        except Exception:
            proc.kill()
            proc.wait()
            logf.close()
            raise
        return proc, port, logf

    def stop(proc: subprocess.Popen, logf, phase: str) -> None:
        try:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                rc = proc.wait(timeout=90)
                if rc != 0:
                    raise RuntimeError(f"Training server ({phase}) exited with rc={rc}")
        finally:
            logf.close()

    flat_rows = json.dumps(
        [
            {
                "row_id": i,
                "service": "checkout" if i % 2 == 0 else "payments",
                "status": 200 if i % 5 else 503,
                "latency_ms": round(1.5 + (i % 64) * 0.5, 2),
                "message": f"event {i}: request handled",
            }
            for i in range(250)
        ],
        separators=(",", ":"),
    ).encode()
    nested_rows = json.dumps(
        [
            {
                "event_id": f"evt-{i:04d}",
                "service": "payments",
                "http": {"method": "POST", "status": 200 if i % 5 else 503},
                "client": {"region": "us-west2", "tls": {"version": "1.3"}},
                "message": f"nested event {i}",
            }
            for i in range(50)
        ],
        separators=(",", ":"),
    ).encode()
    wide_rows = json.dumps(
        [
            {
                "row_id": i,
                "service": "wide",
                "message": f"wide row {i} handled",
                **{f"field_{j:03}": [i + j, i / 7, f"val-{i % 29}-{j}", bool(i % 2)][j % 4] for j in range(55)},
            }
            for i in range(500)
        ],
        separators=(",", ":"),
    ).encode()
    otlp_pb, otlp_js = make_otlp_logs(50, time.time_ns() - 60_000_000_000)
    otlp_js_gz = gzip.compress(otlp_js)
    # Whole seconds, with the last scrape about four minutes old: inside the SQL
    # window and PromQL's default ingest delay for both phases.
    metrics_ns = (int(time.time()) // SCRAPE_SECONDS * SCRAPE_SECONDS - 600) * 1_000_000_000

    def run_queries(port: int) -> int:
        queries = [
            "SELECT COUNT(*) AS n FROM pgoflat",
            "SELECT service, COUNT(*) AS n, AVG(latency_ms) AS avg_l FROM pgoflat GROUP BY service",
            "SELECT COUNT(*) AS n FROM pgoflat WHERE message ILIKE '%handled%'",
            "SELECT COUNT(*) AS n FROM pgonested",
            "SELECT COUNT(*) AS n FROM pgowide WHERE field_000 > 50",
            "SELECT COUNT(*) AS n FROM pgootlp",
        ]
        total = 0
        for sql in queries:
            body = json.dumps({"query": sql, "startTime": "2h", "endTime": "now+2m"}).encode()
            rows = json.loads(http_req(port, "POST", "/api/v1/query", body))
            if not rows:
                raise RuntimeError(f"Empty training query result for: {sql}")
            total += len(rows)
        for sql, expected in sql_expectations():
            body = json.dumps({"query": sql, "startTime": "2h", "endTime": "now+2m"}).encode()
            await_result(
                sql,
                lambda: json.loads(http_req(port, "POST", "/api/v1/query", body)),
                lambda rows: rows == expected,
            )
            total += len(expected)
        return total

    # Phase 1: ingest + staging queries + SIGTERM flush to Parquet
    proc, port, logf = start("phase1")
    try:
        def post_batch(args):
            path, payload, hdrs, count = args
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=90)
            try:
                for _ in range(count):
                    http_req(port, "POST", path, payload, hdrs, conn=conn)
            finally:
                conn.close()

        jobs = [
            ("/api/v1/ingest", flat_rows, {"X-P-Stream": "pgoflat"}, 30),
            ("/api/v1/ingest", nested_rows, {"X-P-Stream": "pgonested"}, 30),
            ("/api/v1/ingest", wide_rows, {"X-P-Stream": "pgowide"}, 16),
            ("/v1/logs", otlp_pb, {"X-P-Stream": "pgootlp", "Content-Type": "application/x-protobuf"}, 16),
            ("/v1/logs", otlp_js, {"X-P-Stream": "pgootlp", "Content-Type": "application/json"}, 16),
            (
                "/v1/logs",
                otlp_js_gz,
                {"X-P-Stream": "pgootlp", "Content-Type": "application/json", "Content-Encoding": "gzip"},
                8,
            ),
        ]
        jobs += [("/api/v1/ingest", make_card_logs(b), {"X-P-Stream": "pgocard"}, 1) for b in range(CARD_BATCHES)]
        for signal_name, make, batches in (
            ("metrics", make_otlp_metrics, SCRAPES),
            ("traces", make_otlp_traces, TRACE_BATCHES),
        ):
            for wire, content_type in WIRES.items():
                for batch in range(batches):
                    payload = make(batch, metrics_ns, wire)
                    headers = {"X-P-Stream": f"pgo{signal_name}", "Content-Type": content_type}
                    if batch % 4 == 0:
                        payload = gzip.compress(payload, mtime=0)
                        headers["Content-Encoding"] = "gzip"
                    jobs.append((f"/v1/{signal_name}", payload, headers, 1))
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            for fut in [pool.submit(post_batch, j) for j in jobs]:
                fut.result()
        staging_q = run_queries(port)
        staging_promql = run_promql(port, metrics_ns)
    finally:
        stop(proc, logf, "phase1")

    parquet_files = list(data_dir.rglob("*.parquet"))
    if not parquet_files:
        raise RuntimeError(f"Expected Parquet files after SIGTERM flush under {data_dir}")
    converted = {part for p in parquet_files for part in p.relative_to(data_dir).parts}
    missing = {"pgocard", "pgometrics", "pgotraces"} - converted
    if missing:
        raise RuntimeError(f"No Parquet files for {sorted(missing)} under {data_dir}")

    # Phase 2: restart & query Parquet
    proc, port, logf = start("phase2")
    try:
        parquet_q = run_queries(port)
        parquet_promql = run_promql(port, metrics_ns)
    finally:
        stop(proc, logf, "phase2")

    return {
        "parquet_files": len(parquet_files),
        "staging_query_rows": staging_q,
        "parquet_query_rows": parquet_q,
        "staging_promql_samples": staging_promql,
        "parquet_promql_samples": parquet_promql,
    }


def git_revision() -> str:
    try:
        rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO, text=True, stderr=subprocess.DEVNULL).strip()
        dirty = subprocess.run(["git", "diff", "--quiet", "HEAD"], cwd=REPO).returncode != 0
        return rev + ("-dirty" if dirty else "")
    except (OSError, subprocess.CalledProcessError):
        return "unknown"


def parse_args(argv: list[str]):
    parser = argparse.ArgumentParser(
        prog="./dev release",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("policy", choices=tuple(PROFILE_PACKAGES), nargs="?", default="z")
    parser.add_argument("--forge", type=Path, required=True, help=argparse.SUPPRESS)
    parser.add_argument("--jobs", type=int, default=max(2, min(8, os.cpu_count() or 4)), help="Build jobs")
    parser.add_argument(
        "--target-cpu",
        choices=("portable", "x86-64-v3", "neoverse-n1", "native"),
        default="portable",
        help="Target CPU codegen level",
    )
    parser.add_argument("--offline", "--frozen", action="store_true", help="Require cached dependencies")
    parser.add_argument("--out", type=Path, help="Keep intermediate builds, profiles, and logs in this directory")
    parser.add_argument("--no-publish", action="store_true", help="Leave target/forge-pgo/release unchanged")
    parser.add_argument("--features", default=None, help="Optional comma-separated Cargo features (e.g. kafka)")
    opts = parser.parse_args(argv)
    if opts.jobs < 1:
        parser.error("--jobs must be positive")
    return opts


def main(argv: list[str] | None = None) -> None:
    opts = parse_args(sys.argv[1:] if argv is None else argv)
    os.chdir(REPO)
    for key in ("FORGE_RUSTC", "FORGE_CARGO", "FORGE_BACKEND"):
        if not os.environ.get(key):
            raise SystemExit(f"{key} is unset. Run this through ./dev release.")
    if os.environ.get("FORGE_NO_LLVM_FALLBACK") != "1":
        raise SystemExit("FORGE_NO_LLVM_FALLBACK=1 is required")
    if not opts.forge.is_file():
        raise SystemExit(f"No Forge executable at {opts.forge}")
    if not os.environ.get("NEXT_ASSETS_PATH"):
        raise SystemExit("NEXT_ASSETS_PATH is required for release builds (build frontend/ first)")

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    out = (opts.out or Path("target") / "forge-pgo" / "runs" / f"{opts.policy}-{stamp}").resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    profiles = out / "profiles"
    profiles.mkdir()
    launcher = out / "rustc"
    launcher.write_text(LAUNCHER)
    launcher.chmod(0o700)
    trace = out / "timings.tsv"

    env = {k: v for k, v in os.environ.items() if k not in CLEARED_ENV}
    env.update(
        P_RUSTC=os.environ["FORGE_RUSTC"],
        FORGE_RUSTC=str(launcher),
        P_PROFILES=str(profiles),
        FORGE_TIME="1",
        FORGE_TIMINGS_LOG=str(trace),
    )

    rustflags = []
    if opts.target_cpu == "x86-64-v3":
        rustflags.append("-Ctarget-cpu=x86-64-v3")
    elif opts.target_cpu == "neoverse-n1":
        rustflags.append("-Ctarget-cpu=neoverse-n1")
    elif opts.target_cpu == "native":
        rustflags.append("-Ctarget-cpu=native")
    if sys.platform.startswith("linux"):
        rustflags.append("-Clink-arg=-Wl,--gc-sections")
        if shutil.which("ld.lld"):
            rustflags.extend(
                [
                    "-Clink-arg=-fuse-ld=lld",
                    "-Clink-arg=-Wl,--icf=safe",
                    "-Clink-arg=-Wl,-z,keep-text-section-prefix",
                ]
            )
    if rustflags:
        existing = env.get("RUSTFLAGS", "").strip()
        env["RUSTFLAGS"] = (existing + " " + " ".join(rustflags)).strip()

    extra_args = ["--features", opts.features] if opts.features else []
    frozen = opts.offline or env.get("CARGO_NET_OFFLINE") in ("true", "1")
    binary = out / "build" / "release-pgo" / "parseable"
    flags = build_flags(opts.forge, opts.policy, opts.jobs, out / "build", frozen, extra_args)

    summary = dict(
        policy=opts.policy,
        target_cpu=opts.target_cpu,
        tool=f"forge {env.get('PARSEABLE_FORGE_VERSION', 'local')} native PGO",
        revision=git_revision(),
        backend=env["FORGE_BACKEND"],
        rustc=subprocess.check_output([env["P_RUSTC"], "-Vv"], text=True),
    )
    start = time.monotonic()

    def cpu() -> float:
        r = resource.getrusage(resource.RUSAGE_CHILDREN)
        return r.ru_utime + r.ru_stime

    def run_cmd(step: str, command: list[str]) -> str:
        print(f"[forge-pgo] Running {step} in {out}", flush=True)
        log = out / f"{step}.log"
        then, cpu_start = time.monotonic(), cpu()
        with log.open("x") as f:
            proc = subprocess.run(command, env=env, stdout=f, stderr=subprocess.STDOUT)
        summary[step] = dict(seconds=round(time.monotonic() - then, 2), cpu_s=round(cpu() - cpu_start, 2))
        if proc.returncode:
            print(log.read_text(errors="replace")[-2000:], file=sys.stderr)
            raise SystemExit(f"{step} failed. See {log}")
        return log.read_text()

    def compile_pass(step: str) -> str:
        offset = trace.stat().st_size if trace.exists() else 0
        env["P_PGO_PASS"] = step
        log = run_cmd(step, flags)
        with trace.open() as f:
            f.seek(offset)
            units, app, ok = forge_units(list(csv.reader(f, delimiter="\t")))
        if not ok:
            raise SystemExit(f"Forge did not compile expected parseable units. See {trace}")
        if step == "use" and len(units) != 1:
            raise SystemExit(f"Expected only the final parseable binary to rebuild, got {len(units)}. See {trace}")
        summary[step].update(units=len(units), project_units=len(app), sha256=digest(binary))
        print(f"[forge-pgo] {step}: {summary[step]['seconds']:.1f}s ({len(units)} Rust unit(s))", flush=True)
        return log

    gen_log = compile_pass("gen")
    whole = re.findall(r"whole program of (\d+) crates", gen_log)
    counts = re.findall(r"pgo-gen: instrumented (\d+) fns", gen_log)
    if not whole or max(map(int, whole)) < 2 or not counts:
        raise SystemExit("Expected whole-program instrumented build. See gen.log")
    summary["whole_program_crates"] = max(map(int, whole))
    instrumented = max(map(int, counts))

    print("[forge-pgo] Training instrumented parseable binary on local corpus...", flush=True)
    t_train = time.monotonic()
    summary["training"] = run_training_corpus(binary, out / "train", profiles)
    summary["training"]["seconds"] = round(time.monotonic() - t_train, 2)
    fprofs = list(profiles.glob("*.fprof"))
    if not fprofs:
        raise SystemExit("No native .fprof files produced by training")
    summary["fprof_files"] = len(fprofs)

    move_executable(binary, out / "instrumented")
    use_log = compile_pass("use")
    match, problem = profile_match(use_log)
    if problem or summary["gen"]["sha256"] == summary["use"]["sha256"]:
        raise SystemExit(f"{problem or 'Profiled binary identical to instrumented binary'}. See {out}/use.log")
    if match["functions"] != instrumented:
        raise SystemExit(f"Profile covers {match['functions']} of {instrumented} instrumented functions")

    unstripped_bytes = binary.stat().st_size
    if shutil.which("strip"):
        subprocess.run(["strip", "--strip-unneeded", str(binary)], check=False)
    stripped_bytes = binary.stat().st_size
    summary.update(
        match,
        unstripped_bytes=unstripped_bytes,
        bytes=stripped_bytes,
        elapsed=round(time.monotonic() - start, 2),
        run_dir=str(out),
        sha256=digest(binary),
    )

    # Verify optimized binary runs cleanly and emits no new .fprof counters.
    before_mtimes = {p: p.stat().st_mtime_ns for p in profiles.glob("*.fprof")}
    run_training_corpus(binary, out / "verify", None)
    after_mtimes = {p: p.stat().st_mtime_ns for p in profiles.glob("*.fprof")}
    if before_mtimes != after_mtimes:
        raise SystemExit("Optimized executable unexpectedly modified .fprof profiles")

    (out / "result.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(
        f"[forge-pgo] Matched {match['functions']:,} fns ({match['hot']:,} hot, {match['cold']:,} cold). "
        f"Elapsed {summary['elapsed']:.1f}s. Stripped: {stripped_bytes / 1048576:.2f} MiB."
    )
    if opts.no_publish:
        print(f"{binary}")
    else:
        published = publish(binary, REPO / PUBLISH_DIR, summary)
        print(f"{published} ({stripped_bytes / 1048576:.2f} MiB, policy={opts.policy}, cpu={opts.target_cpu})")
        if opts.out is None:
            shutil.rmtree(out / "build")
            shutil.rmtree(out / "instrumented")


if __name__ == "__main__":
    main()
