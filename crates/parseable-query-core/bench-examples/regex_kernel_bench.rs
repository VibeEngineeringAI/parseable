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

//! Kernel microbenchmark for the compiled regex operators.
//!
//! Compares, on `Utf8View` batches of 20 000 rows:
//!
//! - `stock`: `arrow_string::regexp::regexp_is_match_scalar`, which compiles the
//!   regex for every batch (what DataFusion 55 does for `col ~ 'pattern'`);
//! - `regex-only`: one pre-compiled, warm `Regex` and a plain `is_match` per
//!   row (isolates what compiling once buys);
//! - `new`: `CompiledRegex::evaluate` (compile once, thread-local clone,
//!   required-literal prefilter, repeated-view memo).
//!
//! Run with:
//! `cargo run --release -p parseable-query-core --example regex_kernel_bench`
//!
//! Optional arguments: `--batches <n>` (default 50), `--rounds <n>` (default 5),
//! `--pattern <label>` runs one pattern only, `--threads <n>` adds a
//! multi-threaded pass, `--memory` prints retained bytes per compiled pattern
//! and per warm thread-local clone.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use datafusion::arrow::array::{Array, BooleanArray, StringViewArray, StringViewBuilder};
use datafusion::arrow::buffer::BooleanBuffer;
use datafusion::arrow::compute::kernels::regexp::regexp_is_match_scalar;
use parseable_query_core::regex_optimizer::CompiledRegex;
use regex::Regex;

struct CountingAllocator;

static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters are plain atomics and never influence the returned memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: same layout the caller handed us.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            let grown = new_size - layout.size();
            ALLOCATED_BYTES.fetch_add(grown, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(grown, Ordering::Relaxed);
        } else {
            LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const BATCH_ROWS: usize = 20_000;

const PATTERNS: &[(&str, &str)] = &[
    ("timeout-4digit", "timeout after [0-9]{4}ms"),
    ("alternation", "(deadline exceeded|connection reset)"),
    (
        "anchored-prefix",
        "^rpc deadline exceeded: timeout after [0-9]+ms",
    ),
    ("literal-suffix", "[0-9]{4}ms calling"),
    // No usable literal: most rows match, only compile-once and the memo help.
    ("high-hit-rate", "e[a-z ]"),
    // A literal nearly every varied row contains: the prefilter must get out
    // of the way.
    ("common-literal", "svc=[a-z-]+ "),
];

/// Small deterministic generator (xorshift64*), so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const BASE_MESSAGES: &[&str] = &[
    "request completed successfully in the expected time window",
    "cache miss for key, falling back to the origin store",
    "user session refreshed and token rotated without incident",
    "background compaction finished, segments merged cleanly",
    "health check passed for all downstream dependencies",
    "configuration reloaded from disk, no changes detected",
    "connection pool resized after sustained traffic increase",
    "scheduled job started on the primary worker node",
    "metrics flushed to the aggregation gateway on schedule",
    "inbound webhook accepted and queued for processing",
];

const SERVICES: &[&str] = &[
    "payments",
    "inventory",
    "auth-service",
    "checkout",
    "search-indexer",
    "notification-hub",
    "billing",
    "catalog",
];

const NON_ASCII: &[&str] = &[
    "caf\u{00E9} order",
    "\u{65E5}\u{672C}\u{8A9E}\u{30ED}\u{30B0}",
    "\u{00FC}ber-latency",
    "na\u{00EF}ve retry",
    "\u{1F680} deploy",
    "stra\u{00DF}e gateway",
];

/// Low-cardinality messages: ten repeated lines plus rare interesting ones,
/// mirroring the suite generator (0.1 % connection reset, 0.05 % four-digit
/// timeout, 5 % retry).
fn low_cardinality_message(rng: &mut Rng) -> String {
    let roll = rng.below(100_000);
    if roll < 50 {
        format!(
            "rpc deadline exceeded: timeout after {}ms calling payments",
            1000 + rng.below(9000)
        )
    } else if roll < 150 {
        "connection reset by peer while reading response body".to_owned()
    } else if roll < 5150 {
        "retry scheduled for upstream request after transient failure".to_owned()
    } else {
        rng.pick(BASE_MESSAGES).to_owned()
    }
}

/// Roughly 100-byte varied log lines, about 10 % with non-ASCII text.
fn high_cardinality_message(rng: &mut Rng) -> String {
    let service = rng.pick(SERVICES);
    let request = rng.next() & 0xFFFF_FFFF;
    let shard = rng.below(512);
    let roll = rng.below(10_000);
    let body = if roll < 5 {
        format!(
            "rpc deadline exceeded: timeout after {}ms calling {service}",
            1000 + rng.below(9000)
        )
    } else if roll < 15 {
        format!(
            "upstream {service} timeout after {}ms calling shard-{shard}",
            10 + rng.below(990)
        )
    } else if roll < 25 {
        "connection reset by peer while reading response body".to_owned()
    } else if roll < 30 {
        "deadline exceeded before the first byte arrived".to_owned()
    } else if roll < 1030 {
        format!(
            "{} handled for tenant-{} in {}us",
            rng.pick(NON_ASCII),
            rng.below(4000),
            rng.below(90_000)
        )
    } else {
        format!(
            "handled GET /api/v1/{service}/items/{} status=200 bytes={} in {}us",
            rng.below(1_000_000),
            rng.below(65_536),
            rng.below(90_000)
        )
    };
    format!("req={request:08x} shard={shard:03} svc={service} {body}")
}

fn build_batches(batches: usize, low_cardinality: bool) -> Vec<StringViewArray> {
    let mut rng = Rng(if low_cardinality {
        0x9E37_79B9_7F4A_7C15
    } else {
        0xD1B5_4A32_D192_ED03
    });
    (0..batches)
        .map(|_| {
            // Parquet dictionary pages decode equal values to equal views;
            // the de-duplicating builder reproduces that for the repeated set.
            let mut builder = if low_cardinality {
                StringViewBuilder::new().with_deduplicate_strings()
            } else {
                StringViewBuilder::new()
            };
            for _ in 0..BATCH_ROWS {
                if low_cardinality {
                    builder.append_value(low_cardinality_message(&mut rng));
                } else {
                    builder.append_value(high_cardinality_message(&mut rng));
                }
            }
            builder.finish()
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Measurement {
    ns_per_row: f64,
    alloc_bytes_per_batch: f64,
    matches: usize,
}

type Kernel<'a> = &'a dyn Fn(&StringViewArray) -> BooleanArray;

/// Best-of-`rounds` wall time and the allocation of one full pass, for each
/// kernel. The kernels take turns within every round, so slow drift of the
/// host (frequency, neighbours) hits all of them alike.
fn measure(batches: &[StringViewArray], rounds: usize, kernels: &[Kernel<'_>]) -> Vec<Measurement> {
    let rows: usize = batches.iter().map(|b| b.len()).sum();
    let mut results = vec![
        Measurement {
            ns_per_row: f64::INFINITY,
            alloc_bytes_per_batch: 0.0,
            matches: 0,
        };
        kernels.len()
    ];
    for _ in 0..rounds {
        for (kernel, result) in kernels.iter().zip(results.iter_mut()) {
            let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
            let start = Instant::now();
            let mut matches = 0;
            for batch in batches {
                let out = kernel(black_box(batch));
                matches += out.true_count();
                black_box(&out);
            }
            let elapsed = start.elapsed().as_nanos() as f64;
            let allocated = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
            result.ns_per_row = result.ns_per_row.min(elapsed / rows as f64);
            result.alloc_bytes_per_batch = allocated as f64 / batches.len() as f64;
            result.matches = matches;
        }
    }
    results
}

fn stock_kernel(pattern: &str, flag: Option<&str>) -> impl Fn(&StringViewArray) -> BooleanArray {
    move |array| regexp_is_match_scalar(array, pattern, flag).expect("stock regexp kernel")
}

fn regex_only_kernel(regex: &Regex) -> impl Fn(&StringViewArray) -> BooleanArray + '_ {
    move |array| {
        let values = BooleanBuffer::collect_bool(array.len(), |i| regex.is_match(array.value(i)));
        BooleanArray::new(values, array.nulls().cloned())
    }
}

fn run_dataset(
    name: &str,
    batches: &[StringViewArray],
    rounds: usize,
    case_insensitive: bool,
    only: Option<&str>,
) {
    let rows: usize = batches.iter().map(|b| b.len()).sum();
    let bytes: usize = batches
        .iter()
        .flat_map(|b| b.iter())
        .map(|v| v.map_or(0, str::len))
        .sum();
    println!(
        "\n## {name}{}: {} batches x {BATCH_ROWS} rows, avg {:.1} bytes/row",
        if case_insensitive {
            " (case-insensitive, `~*`)"
        } else {
            ""
        },
        batches.len(),
        bytes as f64 / rows as f64
    );
    println!(
        "| pattern | matches | stock ns/row | regex-only ns/row | new ns/row | speedup vs stock | \
         stock alloc B/batch | new alloc B/batch | prefilter |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---|");
    for (label, pattern) in PATTERNS {
        if only.is_some_and(|wanted| wanted != *label) {
            continue;
        }
        let flag = case_insensitive.then_some("i");
        let complete = if case_insensitive {
            format!("(?i){pattern}")
        } else {
            (*pattern).to_owned()
        };
        let regex = Regex::new(&complete).expect("pattern compiles");
        let compiled = CompiledRegex::try_new(pattern, case_insensitive).expect("pattern compiles");
        let stock_kernel = stock_kernel(pattern, flag);
        let regex_only_kernel = regex_only_kernel(&regex);
        let new_kernel =
            |array: &StringViewArray| compiled.evaluate(array, false).expect("compiled kernel");
        let results = measure(
            batches,
            rounds,
            &[&stock_kernel, &regex_only_kernel, &new_kernel],
        );
        let (stock, regex_only, new) = (results[0], results[1], results[2]);
        assert_eq!(stock.matches, new.matches, "{label}: results differ");
        assert_eq!(stock.matches, regex_only.matches, "{label}: results differ");
        println!(
            "| {label} `{pattern}` | {} | {:.1} | {:.1} | {:.1} | {:.2}x | {:.0} | {:.0} | {} |",
            stock.matches,
            stock.ns_per_row,
            regex_only.ns_per_row,
            new.ns_per_row,
            stock.ns_per_row / new.ns_per_row,
            stock.alloc_bytes_per_batch,
            new.alloc_bytes_per_batch,
            compiled.prefilter_description().replace('|', "\\|"),
        );
    }
}

/// Each thread evaluates every batch; reports wall ns per row summed over
/// threads, i.e. the per-row cost a worker thread sees under concurrency.
fn run_threaded(name: &str, batches: &Arc<[StringViewArray]>, threads: usize) {
    println!("\n## {name}: {threads} threads sharing one compiled pattern");
    println!("| pattern | stock ns/row | shared-regex ns/row | new ns/row |");
    println!("|---|---:|---:|---:|");
    let rows: usize = batches.iter().map(|b| b.len()).sum();
    for (label, pattern) in PATTERNS {
        let regex = Arc::new(Regex::new(pattern).expect("pattern compiles"));
        let compiled = Arc::new(CompiledRegex::try_new(pattern, false).expect("compiles"));
        let run = |kind: usize| -> f64 {
            let start = Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let batches = Arc::clone(batches);
                    let regex = Arc::clone(&regex);
                    let compiled = Arc::clone(&compiled);
                    let pattern = (*pattern).to_owned();
                    std::thread::Builder::new()
                        .stack_size(2 * 1024 * 1024)
                        .spawn(move || {
                            let mut matches = 0;
                            for batch in batches.iter() {
                                let out = match kind {
                                    0 => stock_kernel(&pattern, None)(batch),
                                    1 => regex_only_kernel(&regex)(batch),
                                    _ => compiled.evaluate(batch, false).expect("kernel"),
                                };
                                matches += out.true_count();
                            }
                            matches
                        })
                        .expect("spawn bench thread")
                })
                .collect();
            let total: usize = handles.into_iter().map(|h| h.join().expect("join")).sum();
            black_box(total);
            start.elapsed().as_nanos() as f64 / rows as f64
        };
        // Second run of each kind is the reported one (first warms caches).
        let (mut stock, mut shared, mut new) = (0.0, 0.0, 0.0);
        for _ in 0..2 {
            stock = run(0);
            shared = run(1);
            new = run(2);
        }
        println!("| {label} | {stock:.1} | {shared:.1} | {new:.1} |");
    }
}

/// Retained bytes per pattern, measured on a fresh thread each so the
/// thread-local clone map starts empty: the compiled program, and what one
/// worker thread keeps after evaluating batches (its clone's cache pool).
fn run_memory(batches: &Arc<[StringViewArray]>) {
    println!("\n## Retained memory per pattern");
    println!(
        "| pattern | estimated weight | compiled bytes | warm thread clone bytes | retainable |"
    );
    println!("|---|---:|---:|---:|---|");
    let patterns: Vec<String> = PATTERNS
        .iter()
        .map(|(_, p)| (*p).to_owned())
        .chain(
            [
                "\\w+ failed",
                "user=\\w+ id=\\d+",
                "\\w{8}",
                "\\pL{4}",
                "[a-z]{64}",
                "[a-z]{512}",
                "(?i)timeout after [0-9]{4}ms",
                "(?i)[a-z]{64}",
                "[a-z0-9]*[0-9][a-z0-9]{12} ",
                "\\b\\w+@\\w+\\.com\\b",
                "\\S+ handled for tenant-\\d+",
            ]
            .map(str::to_owned),
        )
        .collect();
    for pattern in patterns {
        let batches = Arc::clone(batches);
        let line = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let before = LIVE_BYTES.load(Ordering::Relaxed);
                let compiled = CompiledRegex::try_new(&pattern, false).expect("pattern compiles");
                let compiled_bytes = LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
                let before = LIVE_BYTES.load(Ordering::Relaxed);
                for batch in batches.iter().take(8) {
                    black_box(compiled.evaluate(batch, false).expect("kernel"));
                }
                let clone_bytes = LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
                format!(
                    "| `{}` | {} | {compiled_bytes} | {clone_bytes} | {} |",
                    pattern.replace('|', "\\|"),
                    compiled.estimated_weight(),
                    compiled.is_retainable(),
                )
            })
            .expect("spawn memory thread")
            .join()
            .expect("join");
        println!("{line}");
    }
}

fn arg_value(args: &[String], name: &str, default: usize) -> usize {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let batches = arg_value(&args, "--batches", 50);
    let rounds = arg_value(&args, "--rounds", 5);
    let threads = arg_value(&args, "--threads", 0);

    let low = build_batches(batches, true);
    let high = build_batches(batches, false);

    println!("# regex kernel microbench (Utf8View)");
    let only = args
        .iter()
        .position(|a| a == "--pattern")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    let (low_name, high_name) = (
        "(a) low-cardinality repeated messages",
        "(b) high-cardinality messages",
    );
    run_dataset(low_name, &low, rounds, false, only);
    run_dataset(high_name, &high, rounds, false, only);
    run_dataset(low_name, &low, rounds, true, only);
    run_dataset(high_name, &high, rounds, true, only);

    let high: Arc<[StringViewArray]> = high.into();
    if threads > 0 {
        run_threaded("(b) high-cardinality messages", &high, threads);
        let low: Arc<[StringViewArray]> = low.into();
        run_threaded("(a) low-cardinality repeated messages", &low, threads);
    }
    if args.iter().any(|a| a == "--memory") {
        run_memory(&high);
    }
}
