<h2 align="center">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/parseablehq/.github/main/images/logo-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/parseablehq/.github/main/images/logo.svg">
      <a href="https://www.parseable.com" target="_blank"><img src="https://raw.githubusercontent.com/parseablehq/.github/main/images/logo.svg" alt="Parseable logo" /></a>
    </picture>
</h2>

<div class="title-block" style="text-align: center;" align="center">

[![Slack](https://img.shields.io/badge/slack-brightgreen.svg?logo=slack&label=Community&style=flat&color=%2373DC8C&)](https://logg.ing/community)
[![Docs](https://img.shields.io/badge/stable%20docs-parseable.com%2Fdocs-brightgreen?style=flat&color=%2373DC8C&label=Docs)](https://logg.ing/docs)
[![Build](https://img.shields.io/github/checks-status/parseablehq/parseable/main?style=flat&color=%2373DC8C&label=Build)](https://github.com/parseablehq/parseable/actions)

**[Introduction](https://www.parseable.com/docs/introduction) &nbsp;&nbsp;&bull;&nbsp;&nbsp;**
**[Docs](https://parseable.com/docs) &nbsp;&nbsp;&bull;&nbsp;&nbsp;**
**[Features](https://www.parseable.com/docs/features) &nbsp;&nbsp;&bull;&nbsp;&nbsp;**
**[Benchmarks](https://www.parseable.com/docs/benchmarks) &nbsp;&nbsp;&nbsp;&nbsp;**

</div>

Parseable is an open source, columnar data lake platform - purpose built for observability. Send logs, metrics & traces to Parseable via popular logging agents, OpenTelemetry, Kafka, eBPF or other integrations. Use native observability features like alerting, dashboards, anomaly detection, APM, PromQL & SQL - all within a single binary.

## Why Parseable?

Purpose built for observability and designed around proven data engineering patterns, Parseable gives you everything you need to make sense of your telemetry data, right out of the box.

Some of the key highlights include:

- [Data lake architecture](https://www.parseable.com/docs/architecture): Stateless compute over object storage as the backing store. Storage and compute scale independently, so you're not paying for one to grow the other.

- [Fully featured](https://www.parseable.com/docs/features): Parseable is feature complete with alerting, dashboards, anomaly detection, APM, and more, all from a single binary without stitching together multiple tools.

- [Agent ready](https://www.parseable.com/docs/integrations#ai-agents--llms): Whether you need to observe your AI agents or use LLMs to analyze your telemetry data, Parseable supports both natively.

- [OpenTelemetry native](https://www.parseable.com/docs/ingest-data/otel): With native OTel support, you can send telemetry data to Parseable without any custom modifications or plugins. Parseable can be used as a drop-in replacement for your existing OpenTelemetry Collector setup.

## Quickstart

Download the latest published binary from this fork (`VibeEngineeringAI/parseable`).
The installer requires a published release containing the asset for your platform;
it will fail if one is unavailable. On x86-64 Linux, the installer selects the
`-v3` asset when glibc reports x86-64-v3 support. Older CPUs, older loaders,
and releases without the v3 asset use the portable binary. To force a portable
installation, replace `| sh` below with `| PARSEABLE_PORTABLE=1 sh`.

```bash
curl -fsSL https://raw.githubusercontent.com/VibeEngineeringAI/parseable/main/scripts/download.sh | sh
```

<details> 
<summary>For Windows</summary>

```pwsh
powershell -c "irm https://raw.githubusercontent.com/VibeEngineeringAI/parseable/main/scripts/download.ps1 | iex"
```
</details>

Once you have Parseable running, ingest data with the command below. This will send logs to the `demo` stream. You can see the logs in the dashboard.

```bash
curl --location --request POST 'http://localhost:8000/api/v1/ingest' \
--header 'X-P-Stream: demo' \
--header 'Authorization: Basic YWRtaW46YWRtaW4=' \
--header 'Content-Type: application/json' \
--data-raw '[
    {
        "id": "434a5f5e-2f5f-11ed-a261-0242ac120002",
        "datetime": "24/Jun/2022:14:12:15 +0000",
        "host": "153.10.110.81"
    }
]'
```

Access the UI at http://localhost:8000. Log in with the default credentials `admin` / `admin`.

Source builds of this fork include a [community PromQL query API](docs/promql.md) for OTLP metrics, with instant and range queries and no Enterprise dependency. See the guide for the supported language subset and limits.

Query cumulative OTLP exponential histograms by their original metric name. For example, `histogram_quantile(0.95, sum by (job) (rate(request_duration[5m])))` calculates per-job p95 after reconciling bucket scales. Use `histogram_count`, `histogram_sum`, `histogram_avg`, `histogram_fraction` or `histogram_quantile` for numeric charts and alerts. The HTTP API also returns raw native buckets in `histogram` and `histograms`. Older rows without a recorded zero threshold use zero. Native and mixed queries use the bounded in-process evaluator. Binary vector joins and `count_values` on native samples are unsupported.

For missing-series alerts, `absent_over_time(up{job="api"}[5m])` returns a single sample with `job="api"` and value `1` when the window contains no live samples. The editor also supports set operators, grouped vector joins, label transformations, regression and calendar functions.

Use a subquery such as `max_over_time(sum by (job) (rate(requests_total[5m]))[1h:1m])` to find the peak per-job rate over an hour. Each inner grid aligns to the Unix epoch and defaults to a 60-second resolution when omitted. Each window allows up to 11,000 inner steps and 250,000 intermediate samples. Nested windows share the query's work and memory budgets.

Cumulative OTLP explicit histograms expose `<name>_count`, `<name>_sum` (when present) and `<name>_bucket` at query time. Each bucket includes all counts through its `le` bound, with `le="+Inf"` equal to the total count. Use `histogram_quantile(0.95, sum by (le) (rate(duration_bucket[5m])))` to handle counter resets per series before summing. Delta histograms are unsupported. Stored scalar names remain queryable. Queries reject collisions between stored and virtual series with identical names and labels, and bucket projections reserve `le`.

For optional multi-process ranking on Unix, build `cargo build --release -p parseable-promql --bin parseable-promql-worker`. Start one worker per private absolute socket path, for example `target/release/parseable-promql-worker /run/parseable/rates-1.sock`. Use a directory restricted to the service account. Set `P_PROMQL_WORKER_SOCKETS` on the query server to a comma-separated list of up to eight such paths. For remote workers, use a trusted encrypted Unix socket forward. The worker also accepts `--stdio` for a single supervised connection.

With workers configured, the server sends complete numeric series for supported `topk(k, sum by (...) (rate(metric[window])))` queries. It retains dataset access and labels, merges partial sums at each timestamp and then ranks globally. A failed worker fails that query. Leave the setting unset for in-process evaluation.

To replay 24 hours of synthetic OTLP histograms on Linux with two local workers, use Python 3.10+ and the default jemalloc build.

```sh
cargo build --locked -p parseable -p parseable-promql --bins
python3 scripts/test-promql-replay.py target/debug/parseable target/debug/parseable-promql-worker --repeats 100
```

The replay checks every 30-second step over 1, 2, 6 and 24 hours, then stops one worker to verify failure handling. It reports loopback HTTP p50 and p99, process peak RSS (VmHWM in KiB for the server followed by each worker), and maximum allocated bytes per query on the coordinator evaluation thread. RSS includes ingestion. Allocation counts exclude SQL execution on other threads, HTTP serialization and workers.

### Partitioned PromQL range scans

The optional `parseable-promql-scan` client partitions the evaluation of `topk(k, sum by (...) (rate(metric[window])))` across up to eight Parseable servers. Use trusted servers with the **same immutable dataset**, identical labels and the same access policy. Each server authorizes the query independently. The client cannot detect divergent replicas or provide a snapshot across concurrent writes.

Build the client and run it with `P_USERNAME` and `P_PASSWORD` set for those servers. Use HTTPS origins or loopback HTTP through private tunnels. The example uses Unix milliseconds and includes both endpoints.

```sh
cargo build --locked -p parseable-promql --features scan-client --bins
target/debug/parseable-promql-scan --node https://scan-a.example.org --node https://scan-b.example.org \
  --stream metrics --start-ms 1767225600000 --end-ms 1767312000000 --step-ms 30000 \
  --strategy hybrid --partitions 2 --series-shards 3 \
  --query 'topk(5, sum by (bucket) (rate(tigris_request_duration_0000_count[15s])))'
```

Choose a strategy for up to 128 scan tasks on `/prometheus/api/v1/query_range`. All strategies require unanchored selectors and numeric rolling input. Classic histogram count projections work on this path.

* `--strategy time --partitions 64` (default strategy) assigns disjoint evaluation timestamps using `scan_partition=index/count`. Each partition needs at least one step and may scan up to 100 million rows. Steps shorter than the rate window reread overlapping history. Longer steps assign gaps to the preceding scan to preserve duplicate checks.
* `--strategy series --partitions 3` sends `series_shard=index/count` for the full grid. Servers filter by the persisted UInt64 series hash, compute rates and return unranked group sums. The coordinator combines compensated sums in shard order and ranks once globally. Missing hashes or a logical series split across shards fail the request. This mode caps the combined input at 100 million rows and 100 million expanded samples. Changing shard count can change floating-point rounding near ties. Filtered row counts do not measure physical storage I/O.
* `--strategy hybrid` uses `--partitions` for time and `--series-shards` for the number of shards per time partition. The example runs six tasks. The product must be between 1 and 128. Each request sends the original range, `scan_partition` and `series_shard`. The coordinator merges all shard sums before ranking each time partition, then joins the disjoint timestamps. The series input limits apply per time partition. Output limits apply to the complete result.

Use hybrid mode when a shard produces too many group sums over a long range. For a peak of `G` groups per step on the busiest shard, keep each time partition to at most `floor(250000 / G)` steps. Count groups before `topk`. At a 30-second step, an inclusive 24-hour grid has 2,881 steps. A shard with 87 groups at every step would exceed the 250,000 partial-sample limit. Two time partitions reduce that to at most 125,367 partial samples per shard request. Shorter partitions can increase repeated history reads.

The client allows one request at a time per server and caps each reply at 8 MiB. Concurrent shard replies share limits of 64 MiB encoded and 64 MiB decoded. Use `--retries 1` with two or more replicas to retry a transient transport or availability failure on another node. Retries default to zero. Counts, node and attempts go to stderr in time partition then shard order. Use `--expect-scanned N` to check the total rows returned by the scans, including overlapping history. The client writes a Prometheus matrix to stdout only after every partition and count check succeeds.

For a local replay with two isolated servers and four workers, build the server as above and run `python3 scripts/test-promql-partitions.py target/debug/parseable target/debug/parseable-promql-worker target/debug/parseable-promql-scan`. Run `cargo test --locked -p parseable-promql --all-features` for seeded simulations and cancellation tests. The Linux command `cargo bench --locked -p parseable-promql --bench rolling_scale -- 150000000` checks three synthetic partitions in one process.

### Inspecting and reusing PromQL results

On ordinary instant and range requests, `explain=true` returns the authorized plan, selector bounds, steps, worker eligibility and limits without scanning samples. Use `stats=all` on an execution to see timings in seconds, input counts, spill bytes, peak logical state, worker counters and reused steps under `data.stats`.

Range caching is off by default. Add `cache_ttl=10s` (maximum 30 seconds) to opt into bounded staleness for the same unanchored queries supported by the partition client. Each request still requires authorization. A process holds up to 64 entries and 16 MiB of estimated cache state, keyed by tenant, dataset instance, expression and step. Aligned windows can reuse a prefix and evaluate the remaining steps with their full history. Extending an entry keeps its original deadline. Late writes and backfills may be invisible until expiry. Omit the option for fresh results. Partition requests use their own reply format and exclude these options.

Metrics Explorer displays native histogram samples as tables and range heatmaps with exact bucket boundaries. A dash marks a missing interval. To check Grafana, configure a Prometheus datasource at the server's `/prometheus` prefix with Basic authentication and a custom `X-P-Stream` header. Run `python3 scripts/test-promql-grafana.py target/debug/parseable target/debug/parseable-promql-worker --grafana-home /path/to/grafana` to test a local distribution. Omit the final option for HTTP contract checks alone.

Run `python3 scripts/test-promql-sparse.py target/debug/parseable target/debug/parseable-promql-worker --promtool /path/to/promtool` to compare the same sparse sample expectations against Parseable and Prometheus. A counter sampled every 30 minutes has too few points for a 15-second rate. The fixture checks that absence along with a longer rate window, stale markers, recovery and resets.

### Prometheus rule files

Install PyYAML and set `PARSEABLE_URL`, `P_USERNAME` and `P_PASSWORD`. Use distinct groups for recording rules and alerts. The server schedules imported alerts independently. Only static labels and annotations are supported. Alert intervals must be whole minutes and holds can last up to 30 days.

```sh
python3 scripts/prometheus_rules.py check rules.yml --stream metrics
python3 scripts/prometheus_rules.py import-alerts rules.yml --stream metrics
python3 scripts/prometheus_rules.py record-once rules.yml --stream metrics --state-dir ./rule-state
python3 scripts/prometheus_rules.py record rules.yml --stream metrics --state-dir ./rule-state
```

`check --offline` checks the file structure. Online checks also validate alerts through `POST /api/v1/alerts/validate` and evaluate recording expressions without writing results. Use a single importer. It preflights alert definitions, skips matching imports and refuses drift. Creation is per alert, so rerun after partial failures. Attach notification targets separately. Imported alerts fire on vector presence, including zero and negative values. Native histogram and non-finite members use 1 to indicate presence in numeric notifications.

Use a single POSIX recording writer and preserve its state directory across runs. It writes finite float gauges via OTLP, tracks acknowledged label sets and marks vanished series stale. Reserve output metric names for this writer. A crash between ingestion and checkpointing can require manual reconciliation. The scheduler skips missed ticks and continues independent groups after an error. Use `record-once --time UNIX_SECOND` for a specific tick. Check the integration with `PARSEABLE_RULE_TEST_BINARY=target/debug/parseable python3 -B scripts/test-prometheus-rules.py`.

For production deployments, refer to the [installation guide ↗︎](https://www.parseable.com/docs/self-hosted/installation) for best practices and hardening tips.

> [!TIP]
> Try out the [Parseable cloud](https://app.parseable.com) — 14 days free trial, no credit card required.

## Contributing

Pull requests use the [CI workflow](.github/workflows/ci.yaml) on GitHub-hosted
Ubuntu 24.04 runners. It selects frontend, Rust, and integration jobs from
the changed paths and reports one aggregate `CI passed` check. Frontend changes
still exercise the embedded UI through the integration image; Rust-only changes
skip the browser suite. A newer PR commit cancels its superseded CI run.

Browser tests run in four shards alongside production and Storybook checks.
Clippy runs alongside Rust tests. Integration builds one cached Docker image and
shares it between standalone and distributed Quest jobs. PRs keep Quest's
functional tests but exclude its six sustained k6 tests. Pushes to `main` and the
nightly run (06:17 UTC) run the full Quest load suite and upload Rust coverage.
Manual CI runs can select `full` to exercise those checks before merging.

Linux x86-64 releases include portable and x86-64-v3 binaries for both the
standard server and Kafka. The portable binaries retain their original asset
names. The optimized names end in `-v3` and `-v3-kafka`. Linux ARM64 keeps
the ARMv8.0 baseline and uses outlined atomics to take advantage of LSE on
capable CPUs. Apple Silicon releases target M1, including for native C/C++
dependencies.

The production Dockerfiles use fat LTO and default to portable Linux builds.
For a v3-only image, use
`docker buildx build --platform linux/amd64 --build-arg PARSEABLE_TARGET_CPU=x86-64-v3 .`.
For ARM64 fleets with a Neoverse N1 CPU floor, use `--platform linux/arm64`
with `--build-arg PARSEABLE_TARGET_CPU=neoverse-n1`.
The Kafka Dockerfile accepts the same CPU argument alongside its `LIB_DIR` argument.

Opt-in Profile-Guided Optimization (PGO) is supported by `scripts/build-release.sh`
via `PARSEABLE_PGO_GENERATE=/path/to/raw-dir` (instrumented build; always run with
`LLVM_PROFILE_FILE=/path/to/raw-dir/pgo-%p-%m.profraw` and graceful `SIGTERM`
shutdown, then merge with `llvm-profdata merge -o merged.profdata /path/to/raw-dir`)
and `PARSEABLE_PGO_USE=/path/to/merged.profdata`. PGO stays opt-in because training
corpus balance strongly affects small-batch burst ingest versus query/mixed workloads.

Release builds cache Rust dependencies per target, CPU tier, feature set, and profile.
The manual release workflow defaults to the existing fat-LTO profile. Its
`release-thin-lto` option is an experiment that only uploads workflow artifacts;
it accepts a tag, branch, or commit containing that Cargo profile and never
publishes release assets or images. Compare build times and runtime benchmarks
on the same source revision before changing the production profile.

<a href="https://github.com/parseablehq/parseable/graphs/contributors"><img src="https://contrib.rocks/image?repo=parseablehq/parseable" alt="Contributors" /></a>

[Contribution guide ↗︎](https://github.com/parseablehq/parseable/blob/main/CONTRIBUTING.md)

## Verify images

Parseable builds are attested for build provenance and integrity using the [attest-build-provenance](https://github.com/actions/attest-build-provenance) action. The attestations can be verified by having the latest version of [GitHub CLI](https://github.com/cli/cli/releases/latest) installed in your system. Then, execute the following command:

```sh
gh attestation verify PATH/TO/YOUR/PARSEABLE/ARTIFACT-BINARY -R parseablehq/parseable
```

### Editable frontend

The React/TypeScript frontend and reusable component library live in
[`frontend/`](frontend/README.md), with Logs Explore, SQL, datasets, dashboards,
Storybook, and browser tests. Billing and payment collection are excluded.

Parseable embeds only this native frontend and serves it at `/`. Links to the
earlier `/next/` mount redirect to the same path at the root. Classic Prism assets
are no longer downloaded or embedded; `P_UI_ROOT=classic` is rejected with
migration instructions. Docker images and build/release workflows build native
assets with Node 24 and embed `frontend/dist` through `NEXT_ASSETS_PATH`.
To build locally from the repository root:

```sh
(cd frontend && npm ci && npm run build)
NEXT_ASSETS_PATH="$PWD/frontend/dist" cargo build --release
```

Missing native assets fail the build. For backend-only debug development, explicitly
use `P_BUILD_NO_UI=1 cargo run -- local-store` with `NEXT_ASSETS_PATH` unset; UI
requests then explain that the UI is disabled. This mode cannot be used for release
builds. `/api/v1/about` reports `native-<server version>` or `disabled` as the UI
version, alongside the server commit/build metadata.

To run this checkout in Docker:

```sh
docker compose -f compose.yaml -f compose.source.yaml up -d --build
```

`docker compose up` alone uses the prebuilt upstream image from `compose.yaml`;
it does not build this checkout and can still show the old UI. The source override
uses the existing named data/staging volumes.

See the [native UI retirement notes](docs/native-ui.md) and
[frontend build instructions](frontend/README.md#build-and-embed-in-parseable)
for compatibility, backend development and PowerShell details.
