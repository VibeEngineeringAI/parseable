// SPDX-License-Identifier: AGPL-3.0-or-later

//! Run with cargo bench -p parseable-promql --bench rolling_scale -- 1000000
//! Repeat with 100000000 in a fresh process for independent Linux VmHWM.
//! 150000000 runs three bounded scans through the partition protocol.
//! Use merge-dense or merge-sparse in place of the row count to time
//! the coordinator after decoding three real shard replies.

#[path = "../../../tools/flatten-bench/src/alloc_counter.rs"]
pub mod alloc_counter;

use parseable_promql::{
    ExecutionBudget, Labels, QueryPlan, QueryValue, RollingInput, Sample, Spill,
    partition::{ScanPlan, ScanReply},
    shard::{SeriesShard, ShardReply, merge},
};
use std::io::{self, Write};
use std::time::Instant;

#[global_allocator]
static ALLOC: alloc_counter::CountingAlloc = alloc_counter::CountingAlloc;

struct Scratch(std::fs::File);

impl Write for Scratch {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Spill for Scratch {
    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.0, dst, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek};
            self.0.seek(io::SeekFrom::Start(offset))?;
            self.0.read_exact(dst)
        }
    }
}

const SERIES: usize = 1000;
const BUCKETS: usize = 100;
const BATCH: usize = 10000;
const NAME: &str = "tigris_request_duration_0000_count";

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("merge-dense") => return benchmark_merge(false),
        Some("merge-sparse") => return benchmark_merge(true),
        _ => {}
    }
    let rows: usize = std::env::args()
        .skip(1)
        .find_map(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    assert!(matches!(rows, 1_000_000 | 100_000_000 | 150_000_000));
    let plan = QueryPlan::parse(
        "topk(5, sum by (bucket) (rate(tigris_request_duration_0000_count[15s])))",
    )
    .unwrap();
    let mut times = Vec::with_capacity(rows / BATCH);
    let start = Instant::now();
    // This allocator guard counts cumulative allocations, including freed
    // buffers. Allow one allocation budget per independent scan while keeping
    // the same 64 MiB peak-live assertion across the entire run.
    let scans = if rows == 150_000_000 { 3 } else { 1 };
    let ((peak, steps), stats) = alloc_counter::measure_bounded(scans * 64 * 1024 * 1024, || {
        let end = (rows / SERIES - 1) as i64 * 100;
        let (first, stride, peak, output) = if scans > 1 {
            // 150 ticks per window, each evaluated once. No repeated warmup
            // rows, so this exceeds the per-scan ceiling in distinct samples.
            let first = 14_900;
            let stride = 15_000;
            let scan = ScanPlan::new(&plan, first, end, stride, scans as usize).unwrap();
            let mut collector = scan.collector();
            let mut peak = 0;
            for &part in scan.partitions().iter().rev() {
                let tick = part.sample_from_ms.div_euclid(100)
                    + i64::from(part.sample_from_ms.rem_euclid(100) != 0);
                let count = (part.sample_through_ms / 100 + 1 - tick) as usize * SERIES;
                let (result, state) = evaluate(
                    &plan,
                    tick as usize,
                    count,
                    (part.start_ms, part.end_ms, stride),
                    &mut times,
                );
                peak = peak.max(state);
                let bytes = ScanReply::new(part, count, count, result)
                    .unwrap()
                    .encode()
                    .unwrap();
                collector = collector.accept(part.index, &bytes).unwrap();
            }
            let (result, receipts) = collector.finish().unwrap();
            assert_eq!(receipts.iter().map(|r| r.scanned).sum::<usize>(), rows);
            (first, stride, peak, result)
        } else {
            let (result, peak) = evaluate(&plan, 0, rows, (15000, end, 1000), &mut times);
            (15000, 1000, peak, result)
        };
        let steps = (end - first) / stride + 1;
        let QueryValue::Matrix(result) = output else {
            panic!()
        };
        assert_eq!(result.len(), 5);
        for (i, series) in result.iter().enumerate() {
            let bucket = BUCKETS - 5 + i;
            assert_eq!(
                series.labels,
                Labels::from([("bucket".into(), bucket.to_string())])
            );
            assert_eq!(series.samples.len(), steps as usize);
            for (step, sample) in series.samples.iter().enumerate() {
                assert_eq!(sample.timestamp_ms, first + step as i64 * stride);
                assert!(
                    (sample.value - ((bucket + 1) * 10 * (SERIES / BUCKETS)) as f64).abs() < 1e-8
                );
            }
        }
        (peak, steps)
    });
    let elapsed = start.elapsed();
    times.sort_unstable();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let rss = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    println!(
        "rows={rows} steps={steps} elapsed={elapsed:?} ns_per_row={:.2} batch={BATCH} p50_ns={} p99_ns={} {rss} alloc_bytes={} peak_live={} peak_state={peak} retained={} allocations={}",
        elapsed.as_nanos() as f64 / rows as f64,
        times[times.len() / 2 - 1],
        times[times.len() * 99 / 100 - 1],
        stats.total_bytes,
        stats.peak_bytes,
        stats.net_bytes,
        stats.count
    );
    assert!(peak <= 64 * 1024 * 1024 && stats.peak_bytes <= 64 * 1024 * 1024);
    assert_eq!(stats.net_bytes, 0);
}

fn benchmark_merge(sparse: bool) {
    const SHARDS: usize = 3;
    const GROUPS: usize = 87;
    const ITERATIONS: usize = 100;
    let plan = QueryPlan::parse("topk(5,sum by(bucket)(rate(c[15s])))").unwrap();
    let scan = ScanPlan::new(&plan, 15_000, 15_000 + 12 * 3_600_000, 30_000, 1).unwrap();
    let part = scan.partitions()[0];
    let steps = ((part.end_ms - part.start_ms) / part.step_ms + 1) as usize;
    let present = |step: usize, group: usize, index: usize| {
        !sparse || (step + group * 7 + index * 11).is_multiple_of(64)
    };
    let mut packets = Vec::new();
    let mut partial_points = 0;
    for index in (0..SHARDS).rev() {
        let shard = SeriesShard::new(index, SHARDS).unwrap();
        let mut budget = ExecutionBudget::default();
        let mut input = RollingInput::new(|| panic!("unexpected spill"));
        let mut labels = Vec::new();
        let mut n = 0;
        for group in 0..GROUPS {
            labels.push(Labels::from([
                ("__name__".into(), "c".into()),
                ("bucket".into(), format!("g{group:04}")),
                ("instance".into(), index.to_string()),
            ]));
            let slope = ((group + 1) * (index + 1)) as f64;
            for step in 0..steps {
                if !present(step, group, index) {
                    continue;
                }
                let end = part.start_ms + step as i64 * part.step_ms;
                for timestamp_ms in [end - 10000, end] {
                    let value = 1e6 + slope * (timestamp_ms / 1000) as f64;
                    input
                        .push(
                            group,
                            Sample {
                                timestamp_ms,
                                value,
                            },
                            &mut budget,
                        )
                        .unwrap();
                    n += 1;
                }
            }
        }
        let reply = plan
            .rolling()
            .unwrap()
            .evaluate_partial(input, labels, part, shard, n, n, &mut budget)
            .unwrap();
        partial_points += n / 2;
        packets.push(reply.encode().unwrap());
    }
    // Keep fixture construction, decoding, allocation counting and result
    // comparisons out of the latency samples. VmHWM covers the whole process.
    let decode = || {
        packets
            .iter()
            .map(|p| ShardReply::decode(p).unwrap())
            .collect()
    };
    let run = |replies| {
        let mut budget = ExecutionBudget::default();
        let result = merge(&plan, part, SHARDS, replies, &mut budget).unwrap();
        (result, budget.peak_state_bytes())
    };
    let replies = decode();
    let (expected, stats) = alloc_counter::measure(|| run(replies));
    // Sparse steps have at most five contributors. On the full grid the
    // five highest slopes win every step. Check both against the input rates.
    let QueryValue::Matrix(rows) = &expected.0 else {
        panic!()
    };
    let first = if sparse { 0 } else { GROUPS - 5 };
    assert_eq!(rows.len(), GROUPS - first);
    for (group, row) in (first..GROUPS).zip(rows) {
        assert_eq!(row.labels["bucket"], format!("g{group:04}"));
        let mut samples = row.samples.iter();
        for step in 0..steps {
            let slope: usize = (0..SHARDS)
                .filter(|&index| present(step, group, index))
                .map(|index| (group + 1) * (index + 1))
                .sum();
            if slope != 0 {
                let sample = samples.next().unwrap();
                assert_eq!(
                    sample.timestamp_ms,
                    part.start_ms + step as i64 * part.step_ms
                );
                assert!((sample.value - slope as f64).abs() < 1e-8);
            }
        }
        assert!(samples.next().is_none());
    }

    let mut times = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let replies = decode();
        let start = Instant::now();
        let result = run(replies);
        times.push(start.elapsed().as_nanos());
        assert_eq!(result, expected);
    }
    times.sort_unstable();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let rss = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    println!(
        "shards={SHARDS} groups={GROUPS} steps={steps} partial_points={partial_points} p50_ns={} p99_ns={} {rss} alloc_bytes={} peak_state={}",
        times[ITERATIONS / 2 - 1],
        times[ITERATIONS * 99 / 100 - 1],
        stats.total_bytes,
        expected.1
    );
}

fn evaluate(
    plan: &QueryPlan,
    first_tick: usize,
    rows: usize,
    (start, end, step): (i64, i64, i64),
    times: &mut Vec<u128>,
) -> (QueryValue, usize) {
    assert_eq!(rows % BATCH, 0);
    let (mut budget, _cancel) = ExecutionBudget::cancellable();
    let mut input = RollingInput::new(|| {
        Ok(Box::new(Scratch(tempfile::tempfile_in(
            std::env::current_dir()?,
        )?)))
    });
    let labels: Vec<Labels> = (0..SERIES)
        .map(|i| {
            let labels: Labels = [
                ("__name__".into(), NAME.into()),
                ("bucket".into(), (i % BUCKETS).to_string()),
                ("instance".into(), i.to_string()),
            ]
            .into();
            budget
                .charge_state(
                    size_of::<Labels>()
                        + labels
                            .iter()
                            .map(|(k, v)| size_of::<(String, String)>() + k.len() + v.len())
                            .sum::<usize>(),
                )
                .unwrap();
            labels
        })
        .collect();
    // Newest first, interleaving all series. Each bucket contains ten
    // counters with known slopes, so every returned point has an oracle.
    for base in (0..rows).step_by(BATCH) {
        let t = Instant::now();
        for i in base..base + BATCH {
            let id = i % SERIES;
            let tick = first_tick + rows / SERIES - 1 - i / SERIES;
            input
                .push(
                    id,
                    Sample {
                        timestamp_ms: tick as i64 * 100,
                        value: 1e6 + (tick * (id % BUCKETS + 1)) as f64,
                    },
                    &mut budget,
                )
                .unwrap();
        }
        times.push(t.elapsed().as_nanos());
    }
    let result = plan
        .rolling()
        .unwrap()
        .evaluate(input, labels, start, end, Some(step), &mut budget)
        .unwrap();
    (result, budget.peak_state_bytes())
}
