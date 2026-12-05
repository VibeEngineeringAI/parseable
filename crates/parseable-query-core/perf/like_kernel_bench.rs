/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! Kernel-level benchmark for `LIKE` / `ILIKE` over in-memory `Utf8View`
//! batches: no Parquet, no object store, one thread.
//!
//! Each case runs `SELECT count(*) FROM t WHERE message <predicate>` twice:
//! `stock` (DataFusion's own kernels) and `compiled` (with
//! [`CompiledILikeRule`]). The plan is built once; only execution is timed.
//! Both modes must return the same count or the run aborts.
//!
//! ```text
//! cargo run --release -p parseable-query-core --example like_kernel_bench -- \
//!     [--rows N] [--iters N] [--data dict|lowcard|unique] [--mode stock|compiled] [--only SUBSTR]
//! ```
//!
//! Datasets: `dict` = few distinct messages with repeated views (what a
//! dictionary-encoded Parquet column decodes to), `lowcard` = the same
//! messages stored once per row (plain-encoded pages), `unique` = mostly
//! distinct ~100-byte messages, a tenth of them with non-ASCII text.
//!
//! Output columns: p50 and p99 per execution, allocated bytes and allocation
//! count per execution, peak live bytes above the resting level. `VmHWM` of
//! the process is printed last. For instruction counts run one case and one
//! mode under `perf stat -e instructions:u` with `--iters K` and `--iters 2K`
//! and take the difference.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use datafusion::arrow::array::{ArrayRef, Int64Array, RecordBatch, StringViewBuilder};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::physical_plan::collect;
use datafusion::prelude::{SessionConfig, SessionContext};
use parseable_query_core::filter_optimizer::CompiledILikeRule;

struct Counting;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn on_alloc(size: usize) {
    ALLOCATED.fetch_add(size, Ordering::Relaxed);
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged; the counters never touch the returned memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        on_alloc(layout.size());
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        on_alloc(layout.size());
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        on_alloc(new_size);
        // SAFETY: forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const BATCH_ROWS: usize = 20_000;

/// (name, predicate). `{m}` is the column.
const CASES: &[(&str, &str)] = &[
    ("like_plain_hit", "{m} LIKE '%connection reset by peer%'"),
    ("like_plain_miss", "{m} LIKE '%no-such-fragment-here%'"),
    ("like_wild_needle", "{m} LIKE '%needle_994821%'"),
    ("like_escaped_needle", r"{m} LIKE '%needle\_994821%'"),
    ("like_two_fragments", "{m} LIKE '%connection%peer%'"),
    ("like_three_fragments", "{m} LIKE '%upstream%reset%peer%'"),
    ("like_wild_mid", "{m} LIKE '%timeout after ____ms%'"),
    ("like_short_fragments", "{m} LIKE '%a%e%'"),
    ("not_like_two_fragments", "{m} NOT LIKE '%connection%peer%'"),
    ("like_prefix", "{m} LIKE 'upstream%'"),
    ("ilike_plain_hit", "{m} ILIKE '%Connection Reset By Peer%'"),
    ("ilike_plain_miss_no_ks", "{m} ILIKE '%no-fragment-here%'"),
    ("ilike_wild_needle", "{m} ILIKE '%needle_994821%'"),
    ("ilike_escaped_needle", r"{m} ILIKE '%needle\_994821%'"),
    ("ilike_escaped_percent", r"{m} ILIKE '%threshold 85\%%'"),
    ("ilike_two_fragments", "{m} ILIKE '%connection%peer%'"),
    ("ilike_wild_mid", "{m} ILIKE '%timeout after ____ms%'"),
    (
        "not_ilike_two_fragments",
        "{m} NOT ILIKE '%connection%peer%'",
    ),
    ("ilike_non_ascii", "{m} ILIKE '%größe überschritten%'"),
];

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Rows every dataset carries so each case has hits.
fn planted(r: u64, out: &mut String) -> bool {
    if r % 1_000_003 == 77 {
        let _ = write!(out, "critical alert marker needle_994821 seen seq={r}");
    } else if r % 1_000_003 == 78 {
        let _ = write!(out, "critical alert marker needle-994821 decoy seq={r}");
    } else if r % 1000 == 13 {
        let _ = write!(
            out,
            "upstream read failed: connection reset by peer shard={}",
            r % 16
        );
    } else if r % 100_000 == 555 {
        let _ = write!(
            out,
            "Upstream Read Failed: Connection Reset By Peer shard={}",
            r % 16
        );
    } else if r % 2000 == 21 {
        let _ = write!(
            out,
            "request timeout after {}ms route=/api/v2/orders",
            1000 + r % 9000
        );
    } else {
        return false;
    }
    true
}

const BASE_MESSAGES: [&str; 10] = [
    "request completed successfully in the expected time window",
    "cache lookup finished for user profile key",
    "health check passed for downstream dependency",
    "scheduled job tick processed without errors",
    "connection pool resized after load change",
    "token refreshed for service account session",
    "batch flushed to object storage bucket",
    "metrics snapshot exported to the collector",
    "configuration reload completed with no changes",
    "background compaction finished for partition",
];

/// Few distinct messages (the `dict` and `lowcard` datasets).
fn dict_message(r: u64, out: &mut String) {
    if !planted(r, out) {
        out.push_str(BASE_MESSAGES[(r % 10) as usize]);
    }
}

/// Mostly distinct ~100-byte messages, about a tenth with non-ASCII text.
fn unique_message(r: u64, out: &mut String) {
    if planted(r, out) {
        return;
    }
    let h = mix(r);
    let (a, b, c) = ((h >> 8) & 0xFFFF, (h >> 24) & 0xFF_FFFF, h >> 48);
    let _ = match h % 10 {
        0 => write!(
            out,
            "GET /api/v2/orders/{b} HTTP/1.1 200 {a}B {}ms ua=Mozilla/5.0 req_id={:016x}",
            c % 900,
            mix(h)
        ),
        1 => write!(
            out,
            "user Bob_Smith logged in from 10.{}.{}.{} session={:016x}{h:016x}",
            c & 255,
            a & 255,
            b & 255,
            mix(h)
        ),
        2 => write!(
            out,
            "disk usage {}% on /dev/nvme{}n1p{} (threshold 85%) host=prod-a-app-{:03}",
            a % 100,
            a % 4,
            b % 8,
            c % 50
        ),
        3 => write!(
            out,
            "cache_miss key=user_profile:{b} ttl_ms={a} shard_id={}",
            c % 64
        ),
        4 => write!(
            out,
            "kafka consumer lag={b} topic=order-events partition={} group=cg-{} offset={}",
            a % 48,
            c % 20,
            h >> 20
        ),
        5 => write!(
            out,
            "db query took {}ms: SELECT * FROM orders WHERE customer_id = {b} LIMIT {}",
            a % 5000,
            a % 500
        ),
        6 => write!(
            out,
            "TLS handshake finished cipher=TLS_AES_256_GCM_SHA384 proto=h2 peer=10.0.{}.{}:{}",
            a & 255,
            b & 255,
            1024 + a
        ),
        7 => write!(
            out,
            "panicked at src/worker/pool.rs:{}:{}: called `Option::unwrap()` on a `None` value",
            a % 800,
            b % 80
        ),
        8 => write!(
            out,
            "retry scheduled attempt={} backoff_ms={a} queue=payments-{} job={b:x}",
            c % 5,
            c % 12
        ),
        _ => match a % 3 {
            0 => write!(
                out,
                "Benutzer M\u{00FC}ller hat die maximale Gr\u{00F6}\u{00DF}e \u{00FC}berschritten: {b} Bytes"
            ),
            1 => write!(
                out,
                "temperature sensor {} reads {}\u{212A} (limit 330\u{212A}) rack={}",
                a % 64,
                273 + a % 50,
                c % 40
            ),
            _ => write!(
                out,
                "\u{2705} deploy {b:x} finished in {}s \u{1F680} env=prod-{}",
                a % 600,
                c % 4
            ),
        },
    };
}

fn build_batches(data: &str, rows: usize) -> (Arc<Schema>, Vec<RecordBatch>) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("message", DataType::Utf8View, true),
    ]));
    let mut batches = Vec::new();
    let mut message = String::new();
    let mut row = 0u64;
    while (row as usize) < rows {
        let n = BATCH_ROWS.min(rows - row as usize);
        let mut builder = StringViewBuilder::with_capacity(n);
        if data == "dict" {
            builder = builder.with_deduplicate_strings();
        }
        let mut ids = Vec::with_capacity(n);
        for _ in 0..n {
            message.clear();
            match data {
                "dict" | "lowcard" => dict_message(row, &mut message),
                _ => unique_message(row, &mut message),
            }
            builder.append_value(&message);
            ids.push(row as i64);
            row += 1;
        }
        let columns: Vec<ArrayRef> =
            vec![Arc::new(Int64Array::from(ids)), Arc::new(builder.finish())];
        batches.push(RecordBatch::try_new(Arc::clone(&schema), columns).expect("batch"));
    }
    (schema, batches)
}

fn session(compiled: bool) -> SessionContext {
    let config = SessionConfig::default()
        .with_batch_size(BATCH_ROWS)
        .with_target_partitions(1);
    let mut builder = SessionStateBuilder::new()
        .with_default_features()
        .with_config(config);
    if compiled {
        builder = builder.with_optimizer_rule(Arc::new(CompiledILikeRule));
    }
    SessionContext::new_with_state(builder.build())
}

struct Measured {
    count: i64,
    p50_ms: f64,
    p99_ms: f64,
    alloc_bytes: usize,
    allocations: usize,
    peak_bytes: usize,
}

async fn measure(ctx: &SessionContext, sql: &str, iters: usize) -> Measured {
    let plan = ctx
        .sql(sql)
        .await
        .expect("plan")
        .create_physical_plan()
        .await
        .expect("physical plan");
    let run = || async {
        let batches = collect(Arc::clone(&plan), ctx.task_ctx())
            .await
            .expect("execute");
        batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count")
            .value(0)
    };
    let mut count = 0;
    for _ in 0..3 {
        count = run().await;
    }
    let mut times = Vec::with_capacity(iters);
    let (allocated, allocations) = (
        ALLOCATED.load(Ordering::Relaxed),
        ALLOCATIONS.load(Ordering::Relaxed),
    );
    let resting = LIVE.load(Ordering::Relaxed);
    PEAK.store(resting, Ordering::Relaxed);
    for _ in 0..iters {
        let start = Instant::now();
        let got = run().await;
        times.push(start.elapsed().as_secs_f64() * 1e3);
        assert_eq!(got, count, "unstable result for `{sql}`");
    }
    let alloc_bytes = (ALLOCATED.load(Ordering::Relaxed) - allocated) / iters;
    let allocations = (ALLOCATIONS.load(Ordering::Relaxed) - allocations) / iters;
    let peak_bytes = PEAK.load(Ordering::Relaxed).saturating_sub(resting);
    times.sort_by(f64::total_cmp);
    Measured {
        count,
        p50_ms: times[times.len() / 2],
        p99_ms: times[(times.len() * 99).div_ceil(100).saturating_sub(1)],
        alloc_bytes,
        allocations,
        peak_bytes,
    }
}

fn vm_hwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))
                .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let mut rows = 2_000_000usize;
    let mut iters = 30usize;
    let mut datasets = vec!["dict", "lowcard", "unique"];
    let mut modes = vec!["stock", "compiled"];
    let mut only: Option<String> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let value = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--rows" => rows = value.parse().expect("--rows N"),
            "--iters" => iters = value.parse::<usize>().expect("--iters N").max(1),
            "--data" => datasets.retain(|d| *d == value),
            "--mode" => modes.retain(|m| *m == value),
            "--only" => only = Some(value),
            other => panic!("unknown argument {other}"),
        }
        i += 2;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    println!(
        "data\tcase\tmode\trows\tmatched\tp50_ms\tp99_ms\tns_per_row\talloc_bytes\tallocs\tpeak_bytes"
    );
    for data in &datasets {
        let (schema, batches) = build_batches(data, rows);
        let contexts: Vec<(&str, SessionContext)> = modes
            .iter()
            .map(|mode| {
                let ctx = session(*mode == "compiled");
                let table =
                    MemTable::try_new(Arc::clone(&schema), vec![batches.clone()]).expect("table");
                ctx.register_table("t", Arc::new(table)).expect("register");
                (*mode, ctx)
            })
            .collect();
        for (name, predicate) in CASES {
            if only
                .as_ref()
                .is_some_and(|only| !name.contains(only.as_str()))
            {
                continue;
            }
            let sql = format!(
                "SELECT count(*) FROM t WHERE {}",
                predicate.replace("{m}", "message")
            );
            let mut counts = Vec::new();
            for (mode, ctx) in &contexts {
                let m = runtime.block_on(measure(ctx, &sql, iters));
                println!(
                    "{data}\t{name}\t{mode}\t{rows}\t{}\t{:.3}\t{:.3}\t{:.2}\t{}\t{}\t{}",
                    m.count,
                    m.p50_ms,
                    m.p99_ms,
                    m.p50_ms * 1e6 / rows as f64,
                    m.alloc_bytes,
                    m.allocations,
                    m.peak_bytes
                );
                counts.push(m.count);
            }
            assert!(
                counts.windows(2).all(|pair| pair[0] == pair[1]),
                "stock and compiled disagree for `{sql}`: {counts:?}"
            );
        }
    }
    println!("VmHWM_kB\t{}", vm_hwm_kb());
}
