#!/usr/bin/env python3
"""End-to-end smoke check for OTLP ingestion and the community PromQL API."""

import base64
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


BASE_URL = os.environ.get("PARSEABLE_URL")
if not BASE_URL:
    addr = os.environ.get("P_ADDR", "127.0.0.1:8000")
    BASE_URL = addr if "://" in addr else f"http://{addr}"
BASE_URL = BASE_URL.rstrip("/")
USERNAME = os.environ.get("P_USERNAME", "admin")
PASSWORD = os.environ.get("P_PASSWORD", "admin")
WAIT_SECONDS = float(os.environ.get("PROMQL_SMOKE_WAIT_SECONDS", "30"))


def request(path, params=None, *, method="GET", body=None, stream=None, auth=True):
    url = f"{BASE_URL}{path}"
    headers = {"Accept": "application/json"}
    if stream:
        headers["X-P-Stream"] = stream
    if auth:
        token = base64.b64encode(f"{USERNAME}:{PASSWORD}".encode()).decode()
        headers["Authorization"] = f"Basic {token}"
    if body is not None:
        headers["Content-Type"] = "application/x-www-form-urlencoded"
        data = urllib.parse.urlencode(body).encode()
    elif params is not None:
        url = f"{url}?{urllib.parse.urlencode(params)}"
        data = None
    else:
        data = None
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read()


def decode_json(status, body, description):
    try:
        return json.loads(body)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        fail(f"{description}: expected JSON (HTTP {status}): {exc}")


def fail(message):
    print(f"FAIL: {message}", file=sys.stderr)
    raise SystemExit(1)


def assert_success(status, payload, description):
    if status != 200 or payload.get("status") != "success":
        fail(f"{description}: HTTP {status}: {payload}")
    return payload.get("data", {})


def bucket_counter(now_ns):
    # Match the two promtool.yml windows. Two replicas contribute to bucket a,
    # which drops out of the top five after the first replica resets.
    buckets = [
        ("a", "1", [100, 115, 130, 200, 5, 10]),
        ("a", "2", [100, 120, 140, 200, 200, 200]),
        ("b", "1", [100, 130, 160, 200, 230, 260]),
        ("c", "1", [100, 125, 150, 200, 225, 250]),
        ("d", "1", [100, 120, 140, 200, 220, 240]),
        ("e", "1", [100, 115, 130, 200, 215, 230]),
        ("f", "1", [100, 105, 110, 200, 235, 270]),
    ]
    return {
        "name": "tigris_request_duration_0000_count",
        "sum": {
            "aggregationTemporality": 2,
            "isMonotonic": True,
            "dataPoints": [
                {
                    "startTimeUnixNano": str(now_ns - 60_000_000_000),
                    "timeUnixNano": str(now_ns + step * 5_000_000_000),
                    "asDouble": float(value),
                    "attributes": [
                        {"key": "bucket", "value": {"stringValue": bucket}},
                        {"key": "replica", "value": {"stringValue": replica}},
                    ],
                }
                for bucket, replica, values in buckets
                for step, value in enumerate(values)
            ],
        },
    }


def native_histogram(now_ns):
    points = []
    for host, scale, bins in [("a", 0, [2, 2]), ("b", 1, [1, 1, 1, 1])]:
        for i in range(1, 4):
            points.append({
                "attributes": [{"key": "host", "value": {"stringValue": host}}],
                "timeUnixNano": str(now_ns - (3 - i) * 5_000_000_000),
                "scale": scale, "zeroCount": "0", "count": str(4 * i), "sum": 10. * i,
                "positive": {"offset": 0, "bucketCounts": [str(n * i) for n in bins]},
            })
    points.append({
        "attributes": [{"key": "host", "value": {"stringValue": "signed"}}],
        "timeUnixNano": str(now_ns), "scale": 0, "zeroCount": "4", "zeroThreshold": 0.5,
        "count": "8", "sum": 0.,
        "positive": {"offset": 0, "bucketCounts": ["2"]},
        "negative": {"offset": 0, "bucketCounts": ["2"]},
    })
    for point in points:
        point.update(startTimeUnixNano=str(now_ns - 60_000_000_000), flags=0, exemplars=[])
        point.setdefault("zeroThreshold", 0.)
    return {"name": "native_latency",
            "exponentialHistogram": {"aggregationTemporality": 2, "dataPoints": points}}


def check_native_histogram(stream, now_ns):
    now = now_ns / 1_000_000_000

    def read(expr):
        status, raw = request("/prometheus/api/v1/query", {"query": expr, "time": now}, stream=stream)
        return assert_success(status, decode_json(status, raw, expr), expr)["result"]

    for expr, expected in [
        ('histogram_count(native_latency{host="a"})', 12),
        ('histogram_sum(native_latency{host="b"})', 30),
        ('histogram_avg(native_latency{host="a"})', 2.5),
        ('histogram_fraction(-0.25, 0.25, native_latency{host="signed"})', 0.25),
        ('histogram_quantile(0.125, native_latency{host="signed"})', -(2 ** 0.5)),
        ('histogram_quantile(0.25, sum(rate(native_latency{host!="signed"}[15s])))', 2 ** 0.5),
        ('histogram_count(sum(rate(native_latency{host!="signed"}[15s])))', 1.6),
    ]:
        rows = read(expr)
        if (len(rows) != 1 or "__name__" in rows[0]["metric"]
                or not abs(float(rows[0]["value"][1]) - expected) < 1e-9):
            fail(f"unexpected native histogram result for {expr}: {rows}")

    if read('rate(native_latency{host="a"}[20s])'):
        fail("mixed histogram/float rate window must be omitted")
    result = read('native_latency{host="signed"}')[0]
    if ("value" in result or result["histogram"][1]["buckets"] != [
            [1, "-2", "-1", "2"], [3, "-0.5", "0.5", "4"], [0, "1", "2", "2"]]):
        fail(f"unexpected native buckets: {result}")
    rate = read('rate(native_latency{host="a"}[15s])')[0]["histogram"][1]
    if not abs(float(rate["count"]) - 0.8) < 1e-9:
        fail(f"unexpected native histogram rate: {rate}")
    status, raw = request("/prometheus/api/v1/query_range", {
        "query": 'native_latency{host="a"}', "start": now - 10, "end": now, "step": "5s",
    }, stream=stream)
    row = assert_success(status, decode_json(status, raw, "native range"), "native range")["result"][0]
    if "values" in row or [h["count"] for _, h in row["histograms"]] != ["4", "8", "12"]:
        fail(f"unexpected native range series: {row}")
    status, raw = request("/prometheus/api/v1/label/host/values", {
        "match[]": "native_latency", "start": now - 60, "end": now + 1,
    }, stream=stream)
    if assert_success(status, decode_json(status, raw, "native hosts"), "native hosts") != ["a", "b", "signed"]:
        fail("unexpected native histogram discovery")


def histogram(now_ns):
    return {
        "name": "latency",
        "histogram": {
            "aggregationTemporality": 2,
            "dataPoints": [
                {
                    "timeUnixNano": str(now_ns - i * 5_000_000_000),
                    "count": str(count),
                    "sum": count * 1.2,
                    "explicitBounds": [1., 2.],
                    "bucketCounts": [str(count // 5), str(4 * count // 5), "0"],
                }
                # Reset between the first and second samples.
                for i, count in [(2, 150), (1, 95), (0, 100)]
            ],
        },
    }


def check_histogram(stream, now_ns):
    now = now_ns / 1_000_000_000
    for expr, expected in [
        ("latency_count", 100),
        ("rate(latency_count[15s])", 10),
        ("latency_sum", 120),
        ('latency_bucket{le="+Inf"}', 100),
        ("histogram_quantile(0.99, latency_bucket)", 1.9875),
        ("histogram_quantile(0.5, sum by(le)(rate(latency_bucket[15s])))", 1.375),
    ]:
        status, raw = request("/prometheus/api/v1/query", {"query": expr, "time": now}, stream=stream)
        rows = assert_success(status, decode_json(status, raw, expr), expr)["result"]
        if len(rows) != 1 or not abs(float(rows[0]["value"][1]) - expected) < 1e-9:
            fail(f"unexpected histogram result for {expr}: {rows}")
    status, raw = request("/prometheus/api/v1/label/le/values", {
        "match[]": "latency_bucket", "start": now - 60, "end": now + 1,
    }, stream=stream)
    if assert_success(status, decode_json(status, raw, "le"), "le") != ["+Inf", "1.0", "2.0"]:
        fail("unexpected histogram bounds in label discovery")


def check_bucket_ranking(stream, now_ns):
    query = "topk(5, sum by (bucket) (rate(tigris_request_duration_0000_count[15s])))"
    start = now_ns // 1_000_000 / 1000 + 10
    expected_range = {}
    for timestamp, winners in [(start, "abcde"), (start + 15, "fbcde")]:
        status, raw = request(
            "/prometheus/api/v1/query", {"query": query, "time": f"{timestamp:.3f}"}, stream=stream
        )
        data = assert_success(status, decode_json(status, raw, "topk"), "topk")
        result = data.get("result", [])
        if data.get("resultType") != "vector" or len(result) != 5:
            fail(f"expected five ranked bucket rates: {data}")
        for i, (point, bucket) in enumerate(zip(result, winners)):
            expected = [timestamp, 7 - i]
            if point["metric"] != {"bucket": bucket} or list(map(float, point["value"])) != expected:
                fail(f"expected bucket {bucket} at {expected}, got {point}")
            expected_range.setdefault(bucket, []).append(expected)

    params = {"query": query, "start": f"{start:.3f}", "end": f"{start + 15:.3f}", "step": "15s"}
    status, raw = request("/prometheus/api/v1/query_range", method="POST", body=params, stream=stream)
    data = assert_success(status, decode_json(status, raw, "topk range"), "topk range")
    result = data.get("result", [])
    if data.get("resultType") != "matrix" or len(result) != len(expected_range):
        fail(f"expected six distinct winners across both steps: {data}")
    for row in result:
        bucket = row["metric"]["bucket"]
        values = [list(map(float, sample)) for sample in row["values"]]
        if row["metric"] != {"bucket": bucket} or values != expected_range.pop(bucket, None):
            fail(f"unexpected range for bucket {bucket}: {row}")


def main():
    suffix = uuid.uuid4().hex[:12]
    stream = f"promql_smoke_{suffix}"
    metric = f"parseable_promql_smoke_{suffix}"
    counter = f"parseable_promql_counter_{suffix}"
    job = f"promql-smoke-{suffix}"
    # Backfill a deterministic, millisecond-aligned sample set 30 minutes ago,
    # inside the default P_PROMQL_MAX_INGEST_DELAY of 60 minutes.
    now_ns = ((time.time_ns() - 1_800_000_000_000) // 1_000_000) * 1_000_000
    # Two samples for one series plus a second series to check label filtering.
    points = [
        (now_ns - 20_000_000_000, 1.25, "blue"),
        (now_ns - 10_000_000_000, 2.5, "blue"),
        (now_ns - 10_000_000_000, 9.0, "red"),
    ]
    counter_points = [
        (now_ns - 40_000_000_000, 100.0),
        (now_ns - 30_000_000_000, 115.0),
        (now_ns - 20_000_000_000, 3.0),
    ]
    payload = {
        "resourceMetrics": [
            {
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": job}},
                        {"key": "service.instance.id", "value": {"stringValue": suffix}},
                    ]
                },
                "scopeMetrics": [
                    {
                        "scope": {"name": "parseable-promql-smoke"},
                        "metrics": [
                            bucket_counter(now_ns),
                            histogram(now_ns),
                            # One earlier float exercises the switch from rolling
                            # numeric input to a series containing both types.
                            {
                                "name": "native_latency",
                                "gauge": {"dataPoints": [{
                                    "timeUnixNano": str(now_ns - 15_000_000_000),
                                    "asDouble": 1.,
                                    "attributes": [{"key": "host", "value": {"stringValue": "a"}}],
                                }]},
                            },
                            native_histogram(now_ns),
                            {
                                "name": metric,
                                "gauge": {
                                    "dataPoints": [
                                        {
                                            "timeUnixNano": str(timestamp),
                                            "asDouble": value,
                                            "attributes": [
                                                {"key": "scenario", "value": {"stringValue": scenario}}
                                            ],
                                        }
                                        for timestamp, value, scenario in points
                                    ]
                                },
                            },
                            {
                                "name": counter,
                                "sum": {
                                    "aggregationTemporality": 2,
                                    "isMonotonic": True,
                                    "dataPoints": [
                                        {
                                            "startTimeUnixNano": str(now_ns - 60_000_000_000),
                                            "timeUnixNano": str(timestamp),
                                            "asDouble": value,
                                            "attributes": [
                                                {"key": "scenario", "value": {"stringValue": "counter"}}
                                            ],
                                        }
                                        for timestamp, value in counter_points
                                    ],
                                },
                            },
                        ],
                    }
                ],
            }
        ]
    }

    ingest_url = f"{BASE_URL}/v1/metrics"
    token = base64.b64encode(f"{USERNAME}:{PASSWORD}".encode()).decode()
    ingest_req = urllib.request.Request(
        ingest_url,
        data=json.dumps(payload).encode(),
        headers={
            "Authorization": f"Basic {token}",
            "Content-Type": "application/json",
            "X-P-Stream": stream,
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(ingest_req, timeout=20) as response:
            if response.status not in (200, 202):
                fail(f"OTLP ingestion returned HTTP {response.status}")
    except urllib.error.HTTPError as exc:
        fail(f"OTLP ingestion failed with HTTP {exc.code}: {exc.read().decode(errors='replace')}")
    except urllib.error.URLError as exc:
        fail(f"cannot reach OTLP ingestion endpoint: {exc}")

    query = f'{metric}{{scenario="blue",job="{job}"}}'
    query_time = now_ns / 1_000_000_000 + 60
    instant_params = {"query": query, "time": f"{query_time:.3f}"}
    deadline = time.monotonic() + WAIT_SECONDS
    instant = None
    while time.monotonic() < deadline:
        status, body = request(
            "/prometheus/api/v1/query", instant_params, stream=stream
        )
        response = decode_json(status, body, "instant query")
        if status == 200 and response.get("status") == "success":
            data = response.get("data", {})
            result = data.get("result", [])
            if data.get("resultType") == "vector" and len(result) == 1:
                instant = result[0]
                break
        time.sleep(0.5)
    if instant is None:
        fail(f"ingested series did not become queryable within {WAIT_SECONDS:g}s")
    labels = instant.get("metric", {})
    if labels.get("__name__") != metric or labels.get("scenario") != "blue" or labels.get("job") != job:
        fail(f"instant query returned unexpected labels: {labels}")
    value = instant.get("value", [None, None])[1]
    if not abs(float(value) - 2.5) < 1e-9:
        fail(f"instant query returned {value!r}, expected latest blue sample 2.5")

    check_bucket_ranking(stream, now_ns)
    check_histogram(stream, now_ns)
    check_native_histogram(stream, now_ns)

    # The samples were ingested 30 minutes after their source timestamps.
    # Exercise both directions of time travel outside the ordinary lookback.
    base = now_ns / 1_000_000_000
    for expression, at, expected in [
        (f"{query} offset 615s", base + 600, 1.25),
        (f"{query} offset -595s", base - 600, 2.5),
        (f"{query} @ {base - 15:.3f}", base + 600, 1.25),
        (f"{query} @ end() offset 615s", base + 600, 1.25),
    ]:
        status, raw = request(
            "/prometheus/api/v1/query",
            {"query": expression, "time": f"{at:.3f}"},
            stream=stream,
        )
        data = assert_success(status, decode_json(status, raw, expression), expression)
        rows = data.get("result", [])
        if (len(rows) != 1 or rows[0]["metric"] != labels
                or abs(rows[0]["value"][0] - at) > 0.001 or float(rows[0]["value"][1]) != expected):
            fail(f"unexpected selector time for {expression}: {data}")

    anchored = {
        "query": f"{query} @ end() - {query} @ start()",
        "start": f"{base - 15:.3f}",
        "end": f"{base - 5:.3f}",
        "step": "5s",
    }
    status, raw = request(
        "/prometheus/api/v1/query_range", method="POST", body=anchored, stream=stream
    )
    rows = assert_success(status, decode_json(status, raw, "anchors"), "anchors")["result"]
    if len(rows) != 1 or [float(sample[1]) for sample in rows[0]["values"]] != [1.25] * 3:
        fail(f"start/end anchors moved between steps: {rows}")

    # The latest gauge values are 2.5 and 9. The blue window contains 1.25 and 2.5.
    for expression, expected, expected_labels in [
        (f'absent({metric}{{scenario="missing",job=~".+"}})', 1.0, {"scenario": "missing"}),
        (f'absent_over_time({metric}{{scenario="missing"}}[2m])', 1.0, {"scenario": "missing"}),
        (f"round(clamp_max({query}, 2.25), 0.5)", 2.5, None),
        (f'label_join({query}, "route", "/", "job", "scenario")', 2.5,
         {**labels, "route": f"{job}/blue"}),
        (f'label_replace({query}, "route", "$1-team", "scenario", "(.*)")', 2.5,
         {**labels, "route": "blue-team"}),
        (f"{query} and on(job) {counter}", 2.5, labels),
        (f"{query} or on(job) {counter}", 2.5, labels),
        (f"{query} unless on(scenario) {counter}", 2.5, labels),
        (f"{query} - on(job) group_left {counter}", -0.5, None),
        (f"{counter} - on(job) group_right {query}", 0.5, None),
        (f"sum_over_time(({query} * 2)[30s:5s])", 30.0, None),
        (f"sum_over_time(sum_over_time({query}[10s:5s])[10s:5s])", 10.0, None),
        (f"deriv({query}[2m])", 0.125, None),
        (f"predict_linear({query}[2m], 10)", 12.5, None),
        (f"quantile(0.5, {metric})", 5.75, {}),
        (f'count_values("reading", {query})', 1.0, {"reading": "2.5"}),
        (f"quantile_over_time(0.5, {query}[2m])", 1.875, None),
        (f"stddev_over_time({query}[2m])", 0.625, None),
        (f"stdvar_over_time({query}[2m])", 0.390625, None),
    ]:
        status, raw = request(
            "/prometheus/api/v1/query", {**instant_params, "query": expression}, stream=stream
        )
        data = assert_success(status, decode_json(status, raw, expression), expression)
        result = data.get("result", [])
        if expected_labels is None:
            expected_labels = {key: value for key, value in labels.items() if key != "__name__"}
        if (len(result) != 1 or result[0]["metric"] != expected_labels
                or float(result[0]["value"][1]) != expected):
            fail(f"unexpected {expression} result: {data}")

    counter_query = f'{counter}{{scenario="counter",job="{job}"}}'
    counter_time = now_ns / 1_000_000_000 + 2
    for function in ("rate", "increase", "resets"):
        status, body = request(
            "/prometheus/api/v1/query",
            {"query": f"{function}({counter_query}[1m])", "time": f"{counter_time:.3f}"},
            stream=stream,
        )
        response = decode_json(status, body, f"{function} query")
        data = assert_success(status, response, f"{function} query")
        result = data.get("result", [])
        if data.get("resultType") != "vector" or len(result) != 1:
            fail(f"{function} did not return the counter series: {data}")
        result_value = float(result[0]["value"][1])
        expected = {"rate": 0.45, "increase": 27.0, "resets": 1.0}[function]
        if not abs(result_value - expected) < 1e-9:
            fail(f"{function} returned {result[0]['value'][1]!r}, expected {expected:g}")

    # Both metrics must be included in storage planning. The reset count
    # supplies k=1, and bottomk must retain the source gauge labels.
    status, body = request(
        "/prometheus/api/v1/query",
        {"query": f"bottomk(scalar(resets({counter_query}[1m])), sort_desc({metric}))",
         "time": f"{counter_time:.3f}"},
        stream=stream,
    )
    data = assert_success(status, decode_json(status, body, "dynamic bottomk"), "dynamic bottomk")
    ranked = data.get("result", [])
    if len(ranked) != 1 or ranked[0]["metric"] != labels or float(ranked[0]["value"][1]) != 2.5:
        fail(f"dynamic bottomk expected the original blue series: {data}")

    range_params = {
        "query": query,
        "start": f"{now_ns / 1_000_000_000 - 30:.3f}",
        "end": f"{now_ns / 1_000_000_000 + 5:.3f}",
        "step": "5s",
    }
    status, body = request(
        "/prometheus/api/v1/query_range", method="POST", body=range_params, stream=stream
    )
    response = decode_json(status, body, "range query")
    data = assert_success(status, response, "range query")
    series = data.get("result", [])
    if data.get("resultType") != "matrix" or len(series) != 1:
        fail(f"range query did not return one filtered series: {data}")
    range_labels = series[0].get("metric", {})
    if range_labels.get("scenario") != "blue" or range_labels.get("job") != job:
        fail(f"range query returned unexpected labels: {range_labels}")
    values = series[0].get("values", [])
    if not values or not any(float(sample[1]) == 2.5 for sample in values):
        fail(f"range query did not include the blue sample: {values}")

    status, body = request(
        "/prometheus/api/v1/query",
        {"query": "sum("},
        stream=stream,
    )
    response = decode_json(status, body, "malformed-query response")
    if status != 400 or response.get("status") != "error" or not response.get("errorType"):
        fail(f"malformed query did not return a Prometheus error (HTTP 400): {response}")

    status, body = request(
        "/prometheus/api/v1/query",
        {"query": f"histogram_stddev({metric})"},
        stream=stream,
    )
    response = decode_json(status, body, "evaluation-error response")
    if status != 422 or response.get("status") != "error" or not response.get("errorType"):
        fail(f"invalid evaluation did not return a Prometheus error (HTTP 422): {response}")

    invalid_range = {
        "query": query,
        "start": f"{now_ns / 1_000_000_000 - 30:.3f}",
        "end": f"{now_ns / 1_000_000_000 + 5:.3f}",
        "step": "0",
    }
    status, body = request(
        "/prometheus/api/v1/query_range",
        method="POST",
        body=invalid_range,
        stream=stream,
    )
    response = decode_json(status, body, "invalid-step response")
    if status != 400 or response.get("status") != "error" or not response.get("errorType"):
        fail(f"invalid step did not return a Prometheus error (HTTP 400): {response}")

    status, _ = request(
        "/prometheus/api/v1/query",
        {"query": metric},
        stream=stream,
        auth=False,
    )
    if status not in (401, 403):
        fail(f"unauthenticated PromQL request returned HTTP {status}, expected 401 or 403")

    print(f"PASS: OTLP ingestion, instant/range PromQL, label filtering, rate/increase/reset, changing topk winners, parser errors, and auth check ({stream})")


if __name__ == "__main__":
    main()
