// SPDX-License-Identifier: AGPL-3.0-or-later

//! Run with cargo bench -p parseable-promql --bench rolling_scale -- 1000000
//! Repeat with 100000000 in a fresh process for independent Linux VmHWM.

#[path = "../../../tools/flatten-bench/src/alloc_counter.rs"]
pub mod alloc_counter;

use parseable_promql::{
    ExecutionBudget, Labels, QueryPlan, QueryValue, RollingInput, Sample, Spill,
};
use std::io::{self, Read, Seek, Write};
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
        self.0.seek(io::SeekFrom::Start(offset))?;
        self.0.read_exact(dst)
    }
}

const SERIES: usize = 1000;
const BUCKETS: usize = 100;
const BATCH: usize = 10000;
const NAME: &str = "tigris_request_duration_0000_count";

fn main() {
    let rows: usize = std::env::args()
        .skip(1)
        .find_map(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    assert!(matches!(rows, 1_000_000 | 100_000_000));
    let plan = QueryPlan::parse(
        "topk(5, sum by (bucket) (rate(tigris_request_duration_0000_count[15s])))",
    )
    .unwrap();
    let mut times = Vec::with_capacity(rows / BATCH);
    let start = Instant::now();
    let ((peak, steps), stats) = alloc_counter::measure_bounded(64 * 1024 * 1024, || {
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
                let tick = rows / SERIES - 1 - i / SERIES;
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
        let end = (rows / SERIES - 1) as i64 * 100;
        let steps = (end - 15000) / 1000 + 1;
        let QueryValue::Matrix(result) = plan
            .rolling()
            .unwrap()
            .evaluate(input, labels, 15000, end, Some(1000), &mut budget)
            .unwrap()
        else {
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
                assert_eq!(sample.timestamp_ms, 15000 + step as i64 * 1000);
                assert!(
                    (sample.value - ((bucket + 1) * 10 * (SERIES / BUCKETS)) as f64).abs() < 1e-8
                );
            }
        }
        (budget.peak_state_bytes(), steps)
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
