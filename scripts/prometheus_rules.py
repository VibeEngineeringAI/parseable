#!/usr/bin/env python3
"""Validate Prometheus rules, import native alerts or run recording rules."""
import argparse
import base64
import contextlib
import hashlib
import http.client
import json
import math
import os
import re
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

import yaml


class RuleError(ValueError):
    pass


class Loader(yaml.BaseLoader):
    """Keep YAML scalars as text (including label values like 'on')."""
    def compose_node(self, parent, index):
        if self.check_event(yaml.AliasEvent):
            raise RuleError("YAML aliases are unsupported")
        return super().compose_node(parent, index)

    def construct_mapping(self, node, deep=False):
        mapping = super().construct_mapping(node, deep)
        if len(mapping) != len(node.value):
            raise RuleError("duplicate YAML mapping key")
        return mapping


def fields(data, allowed):
    if not isinstance(data, dict):
        raise RuleError("expected a mapping")
    extra = data.keys() - set(allowed.split())
    if extra:
        raise RuleError(f"unsupported fields: {sorted(extra)}")


def string(value, field):
    if not isinstance(value, str) or not value.strip():
        raise RuleError(f"{field} must be a nonempty string")
    return value


def items(value, field):
    if not isinstance(value, list) or not value:
        raise RuleError(f"{field} must be a nonempty list")
    return value


def duration(value):
    match = re.fullmatch(r"(\d+)(s|m|h|d|w)", string(value, "duration"))
    if not match:
        raise RuleError(f"unsupported duration {value!r}, expected integer s/m/h/d/w")
    return int(match[1]) * {"s": 1, "m": 60, "h": 3600, "d": 86400, "w": 604800}[match[2]]


def labels(value):
    if not isinstance(value, dict):
        raise RuleError("labels and annotations must be mappings")
    for name, val in value.items():
        if not re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]*", name) or name.startswith("__"):
            raise RuleError(f"invalid or reserved label/annotation {name!r}")
        if not isinstance(val, str) or "{{" in val or "}}" in val:
            raise RuleError(f"only static string labels/annotations supported: {name}")
    return value


# These OTLP fields carry point metadata, not queryable series labels.
RESERVED = set("""
metric_name metric_description metric_unit metric_type start_time_unix_nano time_unix_nano exemplars
exemplar_time_unix_nano exemplar_span_id exemplar_trace_id exemplar_value data_point_value
data_point_count data_point_sum data_point_bucket_counts data_point_explicit_bounds data_point_quantile_values
data_point_quantile_values_quantile data_point_quantile_values_value data_point_min data_point_max data_point_scale
data_point_zero_count data_point_zero_threshold data_point_flags data_point_flags_description positive_offset
positive_bucket_count negative_offset negative_bucket_count is_monotonic aggregation_temporality
aggregation_temporality_description scope_name scope_version scope_schema_url scope_dropped_attributes_count
resource_dropped_attributes_count resource_schema_url p_timestamp p_tags p_metadata p_user_agent p_src_ip
p_format p_format_verified __series_hash_u64
""".split())


def check_record_labels(names):
    for name in names:
        if name in RESERVED or name.startswith("exemplars_"):
            raise RuleError(f"recording label collides with an OTLP metadata field: {name}")


def read_rules(path):
    with Path(path).open("rb") as source:
        raw = source.read(2**20 + 1)
    if len(raw) > 2**20:
        raise RuleError("rule file exceeds 1 MiB")
    doc = yaml.load(raw, Loader=Loader)
    fields(doc, "groups")
    groups = {}
    names = set()
    for group in items(doc.get("groups"), "groups"):
        fields(group, "name interval rules labels")
        name = string(group.get("name"), "group name")
        if name in groups:
            raise RuleError(f"duplicate group {name}")
        interval = duration(group.get("interval", "1m"))
        if not 1 <= interval <= 86400:
            raise RuleError("group interval must be between 1s and 1d")
        group_labels = labels(group.get("labels", {}))
        rules = []
        for rule in items(group.get("rules"), "rules"):
            if not isinstance(rule, dict):
                raise RuleError("each rule must be a mapping")
            record = "record" in rule
            fields(rule, "record expr labels" if record else "alert expr labels annotations for")
            kind = "record" if record else "alert"
            title = string(rule.get(kind), kind)
            if (kind, title) in names:
                raise RuleError(f"duplicate {kind} name {title!r}")
            names.add((kind, title))
            if record and not re.fullmatch(r"[a-zA-Z_:][a-zA-Z_:0-9]*", title):
                raise RuleError(f"invalid recording metric name {title!r}")
            rule = dict(rule, labels=group_labels | labels(rule.get("labels", {})))
            string(rule.get("expr"), "expr")
            if record:
                check_record_labels(rule["labels"])
            else:
                if interval % 60:
                    raise RuleError("alert group intervals must be whole minutes")
                if duration(rule.get("for", "0s")) > 30 * 86400:
                    raise RuleError("alert hold exceeds 30d")
                rule["annotations"] = labels(rule.get("annotations", {}))
                if set(rule["labels"]) & {"alertname", "deployment_id", "deployment_mode", "deployment_instance"}:
                    raise RuleError("alert rule overrides a Parseable identity label")
            rules.append(rule)
        if any("record" in rule for rule in rules) and any("alert" in rule for rule in rules):
            raise RuleError(f"group {name!r} mixes native alerts and recording rules; use separate groups")
        groups[name] = interval, rules
    return groups


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class Client:
    def __init__(self, url, stream):
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme not in {"http", "https"} or not parsed.hostname or parsed.username is not None:
            raise RuleError("expected HTTP(S) server URL without credentials")
        self.url = url.rstrip("/")
        self.stream = string(stream, "stream")
        self.user = os.environ.get("P_USERNAME", "admin")
        credentials = f"{self.user}:{os.environ.get('P_PASSWORD', 'admin')}"
        self.auth = "Basic " + base64.b64encode(credentials.encode()).decode()
        self.opener = urllib.request.build_opener(NoRedirect())

    def request(self, path, method="GET", body=None):
        headers = {"X-P-Stream": self.stream, "Authorization": self.auth}
        data = None
        if body is not None:
            data = json.dumps(body, allow_nan=False).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(self.url + path, data, headers, method=method)
        try:
            with self.opener.open(req, timeout=45) as response:
                raw = response.read()
        except http.client.HTTPException as exc:
            raise RuleError(f"{method} {path.split('?')[0]}: incomplete HTTP response ({exc})") from exc
        except urllib.error.HTTPError as exc:
            raise RuleError(f"{method} {path.split('?')[0]}: HTTP {exc.code} {exc.read(1024).decode(errors='replace')}") from exc
        if path == "/v1/metrics":
            if raw.strip().startswith(b"{"):
                partial = json.loads(raw).get("partialSuccess", {})
                if int(partial.get("rejectedDataPoints", 0)):
                    raise RuleError(f"OTLP rejected points: {partial}")
            return None
        return json.loads(raw)

    def query(self, expression, tick):
        params = urllib.parse.urlencode({"query": expression, "time": tick})
        response = self.request("/prometheus/api/v1/query?" + params)
        if (not isinstance(response, dict) or response.get("status") != "success"
                or not isinstance(response.get("data"), dict) or response.get("warnings")):
            raise RuleError(f"query failed or incomplete: {response}")
        return response["data"]


def alert_body(stream, group, interval, rule):
    severity = rule["labels"].get("severity")
    identity = json.dumps([stream, group, rule["alert"]], ensure_ascii=False).encode()
    return {
        "title": rule["alert"], "severity": severity if severity in {"low", "medium", "high", "critical"} else "medium",
        "query": rule["expr"], "queryType": "promql", "datasets": [stream],
        "alertType": "threshold", "thresholdConfig": {"operator": ">", "value": 0},
        "evalConfig": {"rollingWindow": {"evalStart": "1m", "evalEnd": "now", "evalFrequency": interval // 60}},
        "notificationConfig": {"interval": 1}, "targets": [],
        "promqlConfig": {"holdDuration": f"{duration(rule.get('for', '0s'))}s",
                         "prometheusRule": {"labels": rule["labels"], "annotations": rule["annotations"]}},
        "tags": ["prometheus-rule-" + hashlib.sha256(identity).hexdigest()],
    }


def alert_plan(client, groups):
    plan = []
    for group, (interval, rules) in groups.items():
        for rule in rules:
            if "alert" in rule:
                body = alert_body(client.stream, group, interval, rule)
                if client.request("/api/v1/alerts/validate", "POST", body) != {"valid": True}:
                    raise RuleError("server did not confirm alert validation")
                plan.append(body)
    return plan


def import_alerts(client, bodies):
    if not bodies:
        return
    existing = {}
    offset = 0
    while True:
        page = client.request(f"/api/v1/alerts?limit=1000&offset={offset}")
        for row in page:
            for tag in row.get("tags") or []:
                existing.setdefault(tag, []).append(row["id"])
        if len(page) < 1000:
            break
        offset += len(page)
    create = []
    for body in bodies:
        ids = existing.get(body["tags"][0], [])
        if not ids:
            create.append(body)
            continue
        if len(ids) != 1:
            raise RuleError(f"ambiguous imported alert {body['title']}")
        current = client.request("/api/v1/alerts/" + ids[0])
        for key in ("title", "query", "datasets", "queryType", "promqlConfig", "evalConfig", "thresholdConfig"):
            if body[key] != current.get(key):
                raise RuleError(f"existing alert {ids[0]} differs in {key}; review it before importing")
        print(f"existing {body['title']} {ids[0]}")
    for body in create:
        created = client.request("/api/v1/alerts", "POST", body)
        print(f"created {body['title']} {created['id']}", flush=True)


def label_identity(labels):
    return tuple(sorted((k, v) for k, v in labels.items() if k != "__name__" and v))


def samples(data, override):
    if data["resultType"] == "scalar":
        rows = [{"metric": {}, "value": data["result"]}]
    elif data["resultType"] == "vector":
        rows = data["result"]
    else:
        raise RuleError("recording expression must return an instant vector or scalar")
    points = {}
    for row in rows:
        if "value" not in row:
            raise RuleError("recording native histograms requires a float reduction")
        value = float(row["value"][1])
        if not math.isfinite(value):
            raise RuleError("recording non-finite values is unsupported")
        identity = label_identity(row["metric"] | override)
        check_record_labels(k for k, _ in identity)
        if identity in points:
            raise RuleError("recording labels collapse multiple samples onto one series")
        points[identity] = value
    return points


class Ownership:
    """Keep acknowledged recording label sets across restarts and CLI calls."""
    def __init__(self, directory, client):
        self.directory = directory
        self.scope = [client.url, client.user, client.stream]

    @contextlib.contextmanager
    def locked(self, group, name):
        # flock is process-scoped here and automatically released on exit.
        import fcntl

        key = hashlib.sha256(json.dumps(self.scope + [group, name]).encode()).hexdigest()
        self.directory.mkdir(parents=True, exist_ok=True, mode=0o700)
        path = self.directory / (key + ".json")
        with (self.directory / (key + ".lock")).open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                state = json.loads(path.read_bytes())
            except FileNotFoundError:
                state = {"tick": -1, "series": [], "digest": ""}
            yield path, state

    @staticmethod
    def save(path, tick, points, digest):
        state = {"tick": tick, "series": sorted(points), "digest": digest}
        with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as out:
            tmp = Path(out.name)
            try:
                json.dump(state, out, separators=(",", ":"))
                out.flush()
                os.fsync(out.fileno())
                os.replace(tmp, path)
                parent_fd = os.open(path.parent, os.O_RDONLY)
                try:
                    os.fsync(parent_fd)
                finally:
                    os.close(parent_fd)
            finally:
                tmp.unlink(missing_ok=True)


def record(client, group, rule, tick, ownership):
    name = rule["record"]
    with ownership.locked(group, name) as (path, state):
        if tick < state["tick"]:
            raise RuleError(f"{name} evaluation precedes the last acknowledged tick {state['tick']}")
        points = samples(client.query(rule["expr"], tick), rule["labels"])
        digest = hashlib.sha256(json.dumps(sorted(points.items())).encode()).hexdigest()
        if tick == state["tick"]:
            if digest != state["digest"]:
                raise RuleError(f"{name} already evaluated at {tick} with different output")
            print(f"{tick} {name} already recorded", flush=True)
            return
        previous = {tuple((k, v) for k, v in identity) for identity in state["series"]}
        unclaimed = points.keys() - previous
        if unclaimed:
            selector = "{__name__=" + json.dumps(name) + "}"
            rows = client.query(selector, tick)["result"]
            if any(label_identity(row["metric"]) in unclaimed for row in rows):
                raise RuleError(f"{name} would overwrite existing series outside this rule's ownership state")
        stale = previous - points.keys()
        rows = []
        for labels_ in sorted(points.keys() | stale):
            value = points.get(labels_)
            point = {"attributes": [{"key": k, "value": {"stringValue": v}} for k, v in labels_],
                     "timeUnixNano": str(tick * 10**9), "asDouble": value if value is not None else 0.0}
            if value is None:
                point["flags"] = 1
            rows.append(point)
        if rows:
            metric = {"name": name, "gauge": {"dataPoints": rows}}
            client.request("/v1/metrics", "POST", {"resourceMetrics": [{"scopeMetrics": [{"metrics": [metric]}]}]})
        Ownership.save(path, tick, points, digest)
        print(f"{tick} {name} samples={len(points)} stale={len(stale)}", flush=True)


def run(client, groups, once, stamp, ownership):
    recording = {name: (interval, [r for r in rules if "record" in r])
                 for name, (interval, rules) in groups.items() if any("record" in r for r in rules)}
    if not recording:
        return
    now = int(time.time()) if stamp is None else stamp
    due = {name: now if once else (now // interval + 1) * interval
           for name, (interval, _) in recording.items()}
    while True:
        tick = min(due.values())
        if not once:
            time.sleep(max(0, tick - time.time()))
        for name, (interval, rules) in recording.items():
            if due[name] == tick:
                for rule in rules:
                    try:
                        record(client, name, rule, tick, ownership)
                    except (OSError, ValueError) as exc:
                        if once:
                            raise
                        print(f"{tick} {name}/{rule['record']}: {exc}", file=sys.stderr, flush=True)
                        # Later rules in this group may depend on this result.
                        break
                due[name] = max(tick + interval, (int(time.time()) // interval + 1) * interval)
        if once:
            return


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["check", "import-alerts", "record-once", "record"])
    parser.add_argument("file", type=Path)
    parser.add_argument("--stream", required=True)
    parser.add_argument("--url", default=os.environ.get("PARSEABLE_URL", "http://127.0.0.1:8000"))
    parser.add_argument("--state-dir", type=Path, default=Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state"))
                        / "parseable" / "recording-rules", help="persistent recording ownership directory")
    parser.add_argument("--time", type=int, help="evaluation Unix second for record-once")
    parser.add_argument("--offline", action="store_true", help="check YAML only, without server expression validation")
    args = parser.parse_args()
    if args.offline and args.command != "check":
        parser.error("--offline only applies to check")
    if args.time is not None and (args.command != "record-once" or args.time <= 0):
        parser.error("--time requires record-once and a positive Unix second")
    try:
        groups = read_rules(args.file)
        client = Client(args.url, args.stream)
        if args.command == "check" and not args.offline:
            alert_plan(client, groups)
            for _, rules in groups.values():
                for rule in rules:
                    if "record" in rule:
                        samples(client.query(rule["expr"], int(time.time())), rule["labels"])
        if args.command == "check":
            print(f"validated {sum(len(rules) for _, rules in groups.values())} rule(s)")
        elif args.command == "import-alerts":
            import_alerts(client, alert_plan(client, groups))
        else:
            run(client, groups, args.command == "record-once", args.time, Ownership(args.state_dir, client))
    except (OSError, ValueError, yaml.YAMLError, RecursionError) as exc:
        parser.exit(1, f"rules: {exc}\n")


if __name__ == "__main__":
    main()
