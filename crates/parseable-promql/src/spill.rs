// SPDX-License-Identifier: AGPL-3.0-or-later

//! External sort for an unordered, series-indexed sample stream. Each flush
//! appends a sorted run per active series to one request-owned scratch file.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{self, BufWriter, Write};

use super::{
    ExecutionBudget, MAX_ROLLING_SAMPLES, MAX_SERIES, PromqlError, Sample, evaluation, limit,
};

const BUFFER_BYTES: usize = 16 * 1024 * 1024;
const BLOCK: usize = 8192;
const RECORD: usize = 16;

/// Request-owned, quota-enforcing append sink. After flush, read_exact_at
/// must return the requested bytes or fail. Drop releases the underlying file.
pub trait Spill: Write {
    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()>;
}

fn spill_error(_: io::Error) -> PromqlError {
    evaluation("cannot write or read PromQL spill data")
}

#[derive(Default)]
struct SeriesBuffer {
    samples: Vec<Sample>,
    runs: Vec<Run>,
}

struct Run {
    offset: u64,
    remaining: usize,
}

type Factory = Box<dyn FnOnce() -> io::Result<Box<dyn Spill>>>;

pub struct RollingInput {
    series: Vec<SeriesBuffer>,
    create: Option<Factory>,
    cursors: Vec<Cursor>,
    file: Option<Box<dyn Spill>>,
    buffered: usize,
    spilled: u64,
    rows: usize,
    buffer_limit: usize,
}

impl RollingInput {
    pub fn new(create: impl FnOnce() -> io::Result<Box<dyn Spill>> + 'static) -> Self {
        Self {
            series: Vec::new(),
            create: Some(Box::new(create)),
            cursors: Vec::new(),
            file: None,
            buffered: 0,
            spilled: 0,
            rows: 0,
            buffer_limit: BUFFER_BYTES,
        }
    }

    /// Switch a mixed-type rate query to the bounded general evaluator.
    /// No histogram bucket ever enters the float-only spill format.
    pub fn materialize(
        mut self,
        rows: &mut [super::Series],
        budget: &mut ExecutionBudget,
    ) -> Result<(), PromqlError> {
        if self.rows > super::MAX_INPUT_SAMPLES {
            return Err(limit("mixed histogram input exceeds sample limit"));
        }
        self.prepare(rows.len(), budget)?;
        for (id, row) in rows.iter_mut().enumerate() {
            let n = self.series_len(id);
            budget.charge_state(n * size_of::<Sample>())?;
            row.samples.reserve_exact(n);
            self.drain_series(id, budget, |sample, _| {
                row.samples.push(sample);
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn spilled_bytes(&self) -> u64 {
        self.spilled
    }

    /// Once a file exists, prepare() must write the last buffered run too.
    /// This total is exact for a successfully completed rolling evaluation.
    pub fn evaluation_spill_bytes(&self) -> u64 {
        if self.file.is_some() {
            (self.rows * RECORD) as u64
        } else {
            0
        }
    }

    /// Series IDs are dense in order of first appearance. The producer owns
    /// the unique label dictionary and charges it to this same budget.
    #[inline]
    pub fn push(
        &mut self,
        id: usize,
        sample: Sample,
        budget: &mut ExecutionBudget,
    ) -> Result<(), PromqlError> {
        budget.check()?;
        if id > self.series.len() || id >= MAX_SERIES {
            return Err(limit("invalid rolling series index"));
        }
        if self.rows == MAX_ROLLING_SAMPLES {
            return Err(limit("rolling sample limit exceeded"));
        }
        if let Some(series) = self.series.get_mut(id)
            && series.samples.len() < series.samples.capacity()
        {
            series.samples.push(sample);
            self.rows += 1;
            return Ok(());
        }
        self.push_growing(id, sample, budget)
    }

    #[cold]
    #[inline(never)]
    fn push_growing(
        &mut self,
        id: usize,
        sample: Sample,
        budget: &mut ExecutionBudget,
    ) -> Result<(), PromqlError> {
        if id == self.series.len() {
            budget.charge_state(size_of::<SeriesBuffer>())?;
            self.series.push(SeriesBuffer::default());
        }
        let samples = &self.series[id].samples;
        let growth = samples.len().max(4) * size_of::<Sample>();
        if self.buffered > 0
            && (self.buffered + growth > self.buffer_limit || growth + BLOCK > budget.remaining())
        {
            // Stable series cardinality can reuse the same allocations
            // across runs. Release them for new series or memory pressure.
            // A skew change can leave one tiny vector forcing short
            // runs. Rebalance when less than half the capacity was used.
            let occupied = self.rows * RECORD - self.spilled as usize;
            let reuse = !samples.is_empty()
                && occupied >= self.buffered / 2
                && budget.remaining() > BLOCK + self.series.len() * size_of::<Run>() + growth;
            self.flush(budget, reuse)?;
        }
        let samples = &mut self.series[id].samples;
        if samples.capacity() == samples.len() {
            let extra = samples.len().max(4);
            let bytes = extra * size_of::<Sample>();
            budget.charge_state(bytes)?;
            samples.reserve_exact(extra);
            self.buffered += bytes;
        }
        samples.push(sample);
        self.rows += 1;
        Ok(())
    }

    fn flush(&mut self, budget: &mut ExecutionBudget, reuse: bool) -> Result<(), PromqlError> {
        budget.charge_state(BLOCK)?;
        if self.file.is_none() {
            let create = self
                .create
                .take()
                .ok_or_else(|| evaluation("spill unavailable"))?;
            self.file = Some(create().map_err(spill_error)?);
        }
        let mut writer = BufWriter::with_capacity(BLOCK, self.file.as_mut().unwrap());
        for series in &mut self.series {
            budget.check()?;
            let samples = &mut series.samples;
            let run = Run {
                offset: self.spilled,
                remaining: samples.len(),
            };
            samples.sort_unstable_by_key(|s| s.timestamp_ms);
            for block in samples.chunks(1024) {
                budget.check()?;
                for sample in block {
                    writer
                        .write_all(&sample.timestamp_ms.to_le_bytes())
                        .map_err(spill_error)?;
                    writer
                        .write_all(&sample.value.to_le_bytes())
                        .map_err(spill_error)?;
                }
            }
            self.spilled += (samples.len() * RECORD) as u64;
            if reuse && !samples.is_empty() {
                samples.clear();
            } else {
                let bytes = samples.capacity() * size_of::<Sample>();
                budget.release(bytes)?;
                self.buffered -= bytes;
                *samples = Vec::new();
            }
            if run.remaining > 0 {
                if series.runs.len() == series.runs.capacity() {
                    let extra = series.runs.len().max(1);
                    budget.charge_state(extra * size_of::<Run>())?;
                    series.runs.reserve_exact(extra);
                }
                series.runs.push(run);
            }
        }
        writer.flush().map_err(spill_error)?;
        budget.release(BLOCK)
    }

    pub(super) fn prepare(
        &mut self,
        count: usize,
        budget: &mut ExecutionBudget,
    ) -> Result<(), PromqlError> {
        if count != self.series.len() {
            return Err(evaluation("rolling label count mismatch"));
        }
        if self.file.is_some() && self.buffered > 0 {
            self.flush(budget, false)?;
        }
        Ok(())
    }

    pub(super) fn series_len(&self, id: usize) -> usize {
        let series = &self.series[id];
        series.samples.len() + series.runs.iter().map(|run| run.remaining).sum::<usize>()
    }

    pub(super) fn drain_series(
        &mut self,
        id: usize,
        budget: &mut ExecutionBudget,
        mut visit: impl FnMut(Sample, &mut ExecutionBudget) -> Result<(), PromqlError>,
    ) -> Result<(), PromqlError> {
        let SeriesBuffer { mut samples, runs } = std::mem::take(&mut self.series[id]);
        if runs.is_empty() {
            samples.sort_unstable_by_key(|s| s.timestamp_ms);
            let bytes = samples.capacity() * size_of::<Sample>();
            for sample in samples {
                visit(sample, budget)?;
            }
            return budget.release(bytes);
        }
        let file = self
            .file
            .as_deref_mut()
            .ok_or_else(|| evaluation("missing spill file"))?;
        let scratch = runs.len() * size_of::<(i64, usize)>();
        budget.charge_state(scratch)?;
        let mut queue = BinaryHeap::with_capacity(runs.len());
        let cursors = &mut self.cursors;
        if runs.len() > cursors.len() {
            let extra = runs.len() - cursors.len();
            budget.charge_state(extra * size_of::<Cursor>())?;
            cursors.reserve_exact(extra);
        }
        let run_capacity = runs.capacity();
        for (i, run) in runs.into_iter().enumerate() {
            budget.check()?;
            if i == cursors.len() {
                cursors.push(Cursor {
                    run,
                    block: [0; BLOCK],
                    pos: 0,
                });
            } else {
                cursors[i].run = run;
            }
            cursors[i].refill(file)?;
            queue.push(Reverse((cursors[i].time(), i)));
        }
        while let Some(Reverse((mut timestamp_ms, i))) = queue.pop() {
            let cursor = &mut cursors[i];
            // Other runs cannot advance while this one wins. Keep the same
            // run-index tie break as the heap, including across refills.
            let next = queue.peek().map_or((i64::MAX, usize::MAX), |key| key.0);
            loop {
                let value = f64::from_le_bytes(
                    cursor.block[cursor.pos + 8..cursor.pos + RECORD]
                        .try_into()
                        .unwrap(),
                );
                visit(
                    Sample {
                        timestamp_ms,
                        value,
                    },
                    budget,
                )?;
                cursor.pos += RECORD;
                cursor.run.remaining -= 1;
                if cursor.run.remaining == 0 {
                    break;
                }
                if cursor.pos == BLOCK {
                    cursor.refill(file)?;
                }
                timestamp_ms = cursor.time();
                if (timestamp_ms, i) > next {
                    queue.push(Reverse((timestamp_ms, i)));
                    break;
                }
            }
        }
        budget.release(scratch + run_capacity * size_of::<Run>())
    }
}

struct Cursor {
    run: Run,
    block: [u8; BLOCK],
    pos: usize,
}

impl Cursor {
    fn refill(&mut self, file: &mut dyn Spill) -> Result<(), PromqlError> {
        let bytes = BLOCK.min(self.run.remaining * RECORD);
        file.read_exact_at(self.run.offset, &mut self.block[..bytes])
            .map_err(spill_error)?;
        self.run.offset += bytes as u64;
        self.pos = 0;
        Ok(())
    }

    fn time(&self) -> i64 {
        i64::from_le_bytes(self.block[self.pos..self.pos + 8].try_into().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CancelOnDrop, Labels, QueryPlan, QueryValue, STALE_NAN_BITS, Series, evaluate,
        evaluate_range,
    };
    use std::io::Read;

    #[derive(Default)]
    struct Memory {
        data: Vec<u8>,
        cancel_on_read: Option<CancelOnDrop>,
        truncated: bool,
        _lifetime: Option<std::rc::Rc<()>>,
    }

    impl Write for Memory {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.data.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Spill for Memory {
        fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
            drop(self.cancel_on_read.take());
            if self.truncated {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            (&self.data[offset as usize..]).read_exact(dst)
        }
    }

    fn run(
        plan: &QueryPlan,
        series: &[Series],
        grid: (i64, i64, Option<i64>),
        spill: bool,
    ) -> QueryValue {
        let mut input = RollingInput::new(move || {
            assert!(spill, "small queries must not touch disk");
            Ok(Box::new(Memory::default()))
        });
        if spill {
            input.buffer_limit = 4 * size_of::<Sample>();
        }
        let mut budget = ExecutionBudget::default();
        let mut labels = Vec::new();
        for (id, row) in series.iter().rev().enumerate() {
            labels.push(row.labels.clone());
            for s in row.samples.iter().rev() {
                input.push(id, s.clone(), &mut budget).unwrap();
            }
            // Identical boundary from another chunk, possibly in another run.
            input
                .push(id, row.samples.last().unwrap().clone(), &mut budget)
                .unwrap();
        }
        assert_eq!(input.spilled_bytes() > 0, spill);
        let total = input.evaluation_spill_bytes();
        input.prepare(labels.len(), &mut budget).unwrap();
        assert_eq!(input.spilled_bytes(), total);
        let (start, end, step) = grid;
        plan.rolling()
            .unwrap()
            .evaluate(input, labels, start, end, step, &mut budget)
            .unwrap()
    }

    #[test]
    fn every_rolling_step_matches_reference_across_runs_gaps_resets_and_staleness() {
        let mut series = Vec::new();
        for id in 0..8 {
            let mut labels = Labels::from([
                ("__name__".into(), "requests".into()),
                ("instance".into(), id.to_string()),
            ]);
            if id != 0 {
                labels.insert("bucket".into(), (id % 4).to_string());
            }
            let samples = (0..80)
                .filter(|i| (i + id) % 7 != 0)
                .map(|i| Sample {
                    timestamp_ms: i * 1000 + id * 13,
                    value: match i {
                        7 | 31 | 64 => f64::from_bits(STALE_NAN_BITS),
                        14 => f64::INFINITY,
                        21 => f64::NAN,
                        _ => ((i % 11) * (id + 1)) as f64 * 0.13,
                    },
                })
                .collect();
            series.push(Series {
                labels,
                samples,
                histograms: Vec::new(),
            });
        }
        series.sort_by(|a, b| a.labels.cmp(&b.labels));
        for expr in [
            "rate(requests[15s])",
            "sum(rate(requests[2s] offset -1s))",
            "sum without(instance)(rate(requests[15s] offset 1s))",
            "topk(3,sum by(bucket)(rate(requests[15s])))",
            "topk(2,rate(requests[19s] @ start()))",
            "sum by(bucket)(rate(requests[6s] @ end()))",
            "rate(requests[3s] @ 32)",
        ] {
            let plan = QueryPlan::parse(expr).unwrap();
            for (start, end, step) in [
                (0, 82753, Some(700)),
                (13000, 81123, Some(17000)),
                (75123, 75123, None),
            ] {
                let expected = match step {
                    Some(stride) => evaluate_range(&plan, &series, start, end, stride),
                    None => evaluate(&plan, &series, end),
                }
                .unwrap()
                .into_json();
                for spill in [false, true] {
                    let got = run(&plan, &series, (start, end, step), spill).into_json();
                    assert_eq!(got, expected, "{expr} spill={spill} step={step:?}");
                }
            }
        }
    }

    #[test]
    fn ranked_bucket_rates_match_promtool_after_spill() {
        let name = "tigris_request_duration_0000_count";
        let rows = [
            ("a", "1", [100, 115, 130, 200, 5, 10]),
            ("a", "2", [100, 120, 140, 200, 200, 200]),
            ("b", "1", [100, 130, 160, 200, 230, 260]),
            ("c", "1", [100, 125, 150, 200, 225, 250]),
            ("d", "1", [100, 120, 140, 200, 220, 240]),
            ("e", "1", [100, 115, 130, 200, 215, 230]),
            ("f", "1", [100, 105, 110, 200, 235, 270]),
        ]
        .into_iter()
        .map(|(bucket, instance, values)| Series {
            histograms: Vec::new(),
            labels: Labels::from([
                ("__name__".into(), name.into()),
                ("bucket".into(), bucket.into()),
                ("instance".into(), instance.into()),
            ]),
            samples: values
                .into_iter()
                .enumerate()
                .map(|(i, value)| Sample {
                    timestamp_ms: i as i64 * 5000,
                    value: f64::from(value),
                })
                .collect(),
        })
        .collect::<Vec<_>>();
        let plan = QueryPlan::parse(
            "topk(5,sum by(bucket)(rate(tigris_request_duration_0000_count[15s])))",
        )
        .unwrap();
        for (t, buckets) in [(10000, "abcde"), (25000, "fbcde")] {
            let QueryValue::Vector(points) = run(&plan, &rows, (t, t, None), true) else {
                panic!()
            };
            assert_eq!(points.len(), 5);
            for (i, (point, bucket)) in points.iter().zip(buckets.chars()).enumerate() {
                assert_eq!(
                    point.labels,
                    Labels::from([("bucket".into(), bucket.to_string())])
                );
                assert_eq!(
                    point.sample,
                    Sample {
                        timestamp_ms: t,
                        value: (7 - i) as f64
                    }
                );
            }
        }
    }

    #[test]
    fn cancellation_corruption_and_conflicting_duplicates_never_return_partial_data() {
        for failure in ["cancel", "truncated", "conflict", "unavailable"] {
            let (mut budget, guard) = ExecutionBudget::cancellable();
            let mut guard = Some(guard);
            let lifetime = std::rc::Rc::new(());
            let memory = Memory {
                _lifetime: Some(lifetime.clone()),
                cancel_on_read: if failure == "cancel" {
                    guard.take()
                } else {
                    None
                },
                truncated: failure == "truncated",
                ..Default::default()
            };
            let mut input = RollingInput::new(move || {
                if failure == "unavailable" {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                Ok(Box::new(memory))
            });
            input.buffer_limit = 64;
            let result = (|| {
                for t in [0, 1, 2, 3, 4, 5, 0] {
                    input.push(
                        0,
                        Sample {
                            timestamp_ms: t,
                            value: input.rows as f64,
                        },
                        &mut budget,
                    )?;
                }
                QueryPlan::parse("rate(c[1s])")?
                    .rolling()
                    .unwrap()
                    .evaluate(
                        input,
                        vec![Labels::from([("__name__".into(), "c".into())])],
                        0,
                        5,
                        None,
                        &mut budget,
                    )
            })();
            assert_eq!(
                std::rc::Rc::strong_count(&lifetime),
                1,
                "spill retained on {failure}"
            );
            match failure {
                "cancel" => assert!(matches!(result, Err(PromqlError::Cancelled))),
                "conflict" => assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("conflicting samples")
                ),
                _ => assert!(result.unwrap_err().to_string().contains("spill")),
            }
        }
    }

    #[test]
    fn instant_ties_use_input_order_and_unaggregated_rate_keeps_signed_zero() {
        let mut series = Vec::new();
        for extra in [true, false] {
            let mut labels = Labels::from([("__name__".into(), "c".into())]);
            if extra {
                labels.insert("A".into(), "first".into());
            }
            series.push(Series {
                histograms: Vec::new(),
                labels,
                samples: (0..6)
                    .map(|timestamp_ms| Sample {
                        timestamp_ms,
                        value: if timestamp_ms == 5 { -0.0 } else { 0.0 },
                    })
                    .collect(),
            });
        }
        for expr in ["rate(c[1s])", "topk(1,rate(c[1s]))"] {
            let plan = QueryPlan::parse(expr).unwrap();
            assert_eq!(
                run(&plan, &series, (5, 5, None), true).into_json(),
                evaluate(&plan, &series, 5).unwrap().into_json()
            );
            assert_eq!(
                run(&plan, &series, (1, 5, Some(1)), true).into_json(),
                evaluate_range(&plan, &series, 1, 5, 1).unwrap().into_json()
            );
        }
    }

    #[test]
    fn overlapping_windows_consume_each_input_record_once() {
        use std::{cell::Cell, rc::Rc};
        struct Counted {
            store: Memory,
            bytes: Rc<Cell<usize>>,
        }
        impl Write for Counted {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.store.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Spill for Counted {
            fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
                self.bytes.set(self.bytes.get() + dst.len());
                self.store.read_exact_at(offset, dst)
            }
        }
        for n in [1000, 20000] {
            let reads = Rc::new(Cell::new(0));
            let bytes = reads.clone();
            let mut input = RollingInput::new(move || {
                Ok(Box::new(Counted {
                    store: Memory::default(),
                    bytes,
                }))
            });
            input.buffer_limit = 8 * 1024;
            let mut budget = ExecutionBudget::default();
            // Alternate even and odd runs to force overlapping merge cursors.
            for t in (0..n).step_by(2).chain((1..n).step_by(2)) {
                input
                    .push(
                        0,
                        Sample {
                            timestamp_ms: t,
                            value: 100000.0 + t as f64,
                        },
                        &mut budget,
                    )
                    .unwrap();
            }
            let plan = QueryPlan::parse("sum(rate(c[30s]))").unwrap();
            let QueryValue::Matrix(rows) = plan
                .rolling()
                .unwrap()
                .evaluate(
                    input,
                    vec![Labels::from([("__name__".into(), "c".into())])],
                    1,
                    n - 1,
                    Some(2),
                    &mut budget,
                )
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(rows[0].samples.len(), n as usize / 2);
            assert_eq!(reads.get(), n as usize * RECORD);
            assert!(budget.peak_state_bytes() < 2 * 1024 * 1024);
        }
    }

    #[test]
    fn drain_merges_alternating_and_tied_runs_in_run_order_across_refills() {
        // Bit r places a timestamp in run r: solo winners, pairs, and full ties.
        const RUNS_AT: [u8; 8] = [0b111, 0b001, 0b010, 0b100, 0b011, 0b110, 0b101, 0b001];
        let sample = |i: usize, run: usize| Sample {
            timestamp_ms: i as i64 - 1800,
            value: match (i / 8 % 2, run) {
                (0, 1) => -0.0,
                (0, _) => 0.0,
                _ => (run * 10_000 + i) as f64,
            },
        };
        // Run 0 also wins a long streak that refills while the others wait.
        let has = |i: usize, run: usize| match i {
            800..2000 => run == 0,
            _ => RUNS_AT[i % 8] & (1 << run) != 0,
        };
        let mut input = RollingInput::new(|| Ok(Box::new(Memory::default())));
        let mut budget = ExecutionBudget::default();
        for run in 0..3 {
            let mut pushed = 0;
            for i in (0..3600).rev().filter(|&i| has(i, run)) {
                input.push(0, sample(i, run), &mut budget).unwrap();
                pushed += 1;
            }
            assert!(pushed > 2 * BLOCK / RECORD, "each run must refill twice");
            input.flush(&mut budget, false).unwrap();
        }
        input.prepare(1, &mut budget).unwrap();

        let bits = |s: Sample| (s.timestamp_ms, s.value.to_bits());
        let expected: Vec<_> = (0..3600)
            .flat_map(|i| (0..3).map(move |run| (i, run)))
            .filter(|&(i, run)| has(i, run))
            .map(|(i, run)| bits(sample(i, run)))
            .collect();
        let mut got = Vec::new();
        input
            .drain_series(0, &mut budget, |s, _| {
                got.push(bits(s));
                Ok(())
            })
            .unwrap();
        assert_eq!(got.len(), expected.len());
        for (at, (got, expected)) in got.iter().zip(&expected).enumerate() {
            assert_eq!(got, expected, "record {at}");
        }
    }

    #[test]
    fn memory_pressure_spills_before_growth_and_rejects_oversized_merge_state() {
        let mut budget = ExecutionBudget::default();
        budget.charge_state(budget.remaining() - 16384).unwrap();
        let mut input = RollingInput::new(|| Ok(Box::new(Memory::default())));
        for timestamp_ms in 0..2048 {
            input
                .push(
                    0,
                    Sample {
                        timestamp_ms,
                        value: 1.,
                    },
                    &mut budget,
                )
                .unwrap();
        }
        assert!(input.spilled_bytes() > 0);
        input.prepare(1, &mut budget).unwrap();
        let err = input
            .drain_series(0, &mut budget, |_, _| Ok(()))
            .unwrap_err();
        assert!(matches!(err, PromqlError::Limit(_)));
    }
}
