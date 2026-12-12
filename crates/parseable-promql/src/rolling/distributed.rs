// SPDX-License-Identifier: AGPL-3.0-or-later

//! One duplex stream per worker per request. All words are little endian.
//! A grid is followed by groups of complete series. Each group must produce
//! one acknowledged, sparse stream of compensated sums, never a local top-k.

use std::io::{self, BufReader, BufWriter, Read, Write};

use super::{
    CompensatedSum, ExecutionBudget, MAX_ROLLING_SAMPLES, MAX_WORK, PromqlError, RollingInput,
    Sample, Step, StepValue, Window, limit,
};
use crate::{MAX_SERIES, MAX_STEPS};

pub const MAX_RANK_WORKERS: usize = 8;
const BUFFER: usize = 16 * 1024;
const MAGIC: u64 = u64::from_le_bytes(*b"PQLRATE1");

#[derive(Default, Debug, Clone, Copy)]
pub struct WorkerStats {
    pub series: usize,
    pub samples: usize,
    pub live_samples: usize,
    pub rates: usize,
    pub partial_sums: usize,
    pub peak_state_bytes: usize,
}

pub struct RankWorker {
    reader: BufReader<Box<dyn Read>>,
    writer: BufWriter<Box<dyn Write>>,
    stats: WorkerStats,
    sent: usize,
}

impl RankWorker {
    pub fn new(reader: impl Read + 'static, writer: impl Write + 'static) -> Self {
        Self {
            reader: BufReader::with_capacity(BUFFER, Box::new(reader)),
            writer: BufWriter::with_capacity(BUFFER, Box::new(writer)),
            stats: WorkerStats::default(),
            sent: 0,
        }
    }

    pub fn stats(&self) -> WorkerStats {
        self.stats
    }
}

fn io_error(error: io::Error) -> PromqlError {
    if matches!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<PromqlError>()),
        Some(PromqlError::Cancelled)
    ) {
        return PromqlError::Cancelled;
    }
    PromqlError::Worker
}

fn send(out: &mut impl Write, word: u64) -> Result<(), PromqlError> {
    out.write_all(&word.to_le_bytes()).map_err(io_error)
}
fn receive(input: &mut impl Read) -> Result<u64, PromqlError> {
    let mut word = [0; 8];
    input.read_exact(&mut word).map_err(io_error)?;
    Ok(u64::from_le_bytes(word))
}
fn bounded(input: &mut impl Read, max: usize) -> Result<usize, PromqlError> {
    let n = receive(input)?;
    if n > max as u64 {
        return Err(PromqlError::Worker);
    }
    Ok(n as usize)
}

pub(super) fn begin(
    workers: &mut [RankWorker],
    steps: &[Step],
    budget: &mut ExecutionBudget,
) -> Result<(), PromqlError> {
    if workers.len() > MAX_RANK_WORKERS {
        return Err(limit("too many PromQL ranking workers"));
    }
    budget.charge_state(workers.len() * (2 * BUFFER + size_of::<RankWorker>()))?;
    for worker in workers {
        budget.check()?;
        let out = &mut worker.writer;
        send(out, MAGIC)?;
        send(out, steps.len() as u64)?;
        for step in steps {
            send(out, step.time as u64)?;
            send(out, step.bounds.0 as u64)?;
            send(out, step.bounds.1 as u64)?;
        }
        out.flush().map_err(io_error)?;
    }
    Ok(())
}

// IDs are sorted by the complete label set, independently of arrival order.
// Rotate the first owner to distribute singleton groups. A series, including
// all overlapping run boundaries, is sent to exactly one owner.
pub(super) fn merge_group(
    workers: &mut [RankWorker],
    group: usize,
    ids: &[usize],
    input: &mut RollingInput,
    steps: &mut [Step],
    remaining: &mut usize,
    budget: &mut ExecutionBudget,
) -> Result<(), PromqlError> {
    let width = workers.len();
    let active = width.min(ids.len());
    for offset in 0..active {
        let worker = &mut workers[(group + offset) % width];
        let out = &mut worker.writer;
        let partition = ids.iter().skip(offset).step_by(width);
        send(out, (group + 1) as u64)?;
        send(out, partition.len() as u64)?;
        worker.sent = 0;
        for &id in partition {
            budget.check()?;
            let rows = input.series_len(id);
            send(out, rows as u64)?;
            let mut previous = None;
            input.drain_series(id, budget, |sample, b| {
                b.check()?;
                // Detect conflicting boundary rows here as a data error even
                // if the worker closes its connection on the same conflict.
                super::duplicate(&mut previous, &sample)?;
                send(out, sample.timestamp_ms as u64)?;
                send(out, sample.value.to_bits())?;
                worker.sent += 1;
                Ok(())
            })?;
        }
        out.flush().map_err(io_error)?;
    }
    for offset in 0..active {
        budget.check()?;
        let worker = &mut workers[(group + offset) % width];
        let reader = &mut worker.reader;
        let series = (ids.len() - offset).div_ceil(width);
        if receive(reader)? != (group + 1) as u64 || receive(reader)? != worker.sent as u64 {
            return Err(PromqlError::Worker);
        }
        let live = bounded(reader, worker.sent)?;
        let rates = bounded(reader, series * steps.len())?;
        let cost = bounded(reader, MAX_WORK)?;
        *remaining = remaining
            .checked_sub(cost)
            .ok_or_else(|| limit("rolling reset work exceeds limit"))?;
        let peak = bounded(reader, usize::MAX)?;
        let sums = bounded(reader, steps.len().min(rates))?;
        if rates > series * sums || (live < 2 && rates != 0) {
            return Err(PromqlError::Worker);
        }
        let mut next = 0;
        for _ in 0..sums {
            budget.check()?;
            let time = receive(reader)? as i64;
            while next < steps.len() && steps[next].time < time {
                next += 1;
            }
            let step = steps
                .get_mut(next)
                .filter(|s| s.time == time)
                .ok_or(PromqlError::Worker)?;
            next += 1;
            let partial = CompensatedSum {
                sum: f64::from_bits(receive(reader)?),
                correction: f64::from_bits(receive(reader)?),
            };
            match &mut step.value {
                StepValue::Empty => step.value = StepValue::Sum(partial),
                StepValue::Sum(sum) => {
                    sum.add(partial.sum);
                    sum.add(partial.correction);
                }
                StepValue::Rate(_) => return Err(PromqlError::Worker),
            }
        }
        if receive(reader)? != MAGIC {
            return Err(PromqlError::Worker);
        }
        worker.stats.series += series;
        worker.stats.samples += worker.sent;
        worker.stats.live_samples += live;
        worker.stats.rates += rates;
        worker.stats.partial_sums += sums;
        worker.stats.peak_state_bytes = worker.stats.peak_state_bytes.max(peak);
    }
    Ok(())
}

/// Serve exactly one query on a private connection. No storage, tenant data,
/// query text or credentials are needed at this boundary.
pub fn serve_rank_worker(reader: impl Read, writer: impl Write) -> Result<(), PromqlError> {
    let mut reader = BufReader::with_capacity(BUFFER, reader);
    let mut out = BufWriter::with_capacity(BUFFER, writer);
    if receive(&mut reader)? != MAGIC {
        return Err(PromqlError::Worker);
    }
    let count = bounded(&mut reader, MAX_STEPS)?;
    if count == 0 {
        return Err(PromqlError::Worker);
    }
    let mut budget = ExecutionBudget::default();
    budget.charge_state(count * size_of::<Step>() + 2 * BUFFER)?;
    let mut steps = Vec::<Step>::with_capacity(count);
    for _ in 0..count {
        let time = receive(&mut reader)? as i64;
        let left = receive(&mut reader)? as i64;
        let right = receive(&mut reader)? as i64;
        if right.checked_sub(left).is_none_or(|n| n <= 0)
            || steps
                .last()
                .is_some_and(|s| s.time >= time || s.bounds.0 > left || s.bounds.1 > right)
        {
            return Err(PromqlError::Worker);
        }
        steps.push(Step {
            time,
            bounds: (left, right),
            first: None,
            value: StepValue::Empty,
            winners: Default::default(),
        });
    }
    let mut remaining = MAX_WORK;
    let mut series_left = MAX_SERIES;
    let mut rows_left = MAX_ROLLING_SAMPLES;
    let mut last_group = 0;
    loop {
        let group = bounded(&mut reader, MAX_SERIES)?;
        if group == 0 {
            send(&mut out, MAGIC)?;
            out.flush().map_err(io_error)?;
            return Ok(());
        }
        if group <= last_group {
            return Err(PromqlError::Worker);
        }
        last_group = group;
        let series = bounded(&mut reader, series_left)?;
        if series == 0 {
            return Err(PromqlError::Worker);
        }
        series_left -= series;
        remaining = remaining
            .checked_sub(series * count)
            .ok_or_else(|| limit("rolling evaluation work exceeds limit"))?;
        let before = remaining;
        let mut rows = 0;
        let mut live = 0;
        let mut rates = 0;
        for _ in 0..series {
            let n = bounded(&mut reader, rows_left)?;
            if n == 0 {
                return Err(PromqlError::Worker);
            }
            rows_left -= n;
            rows += n;
            let mut window = Window::new(&mut steps, &mut remaining, true);
            for _ in 0..n {
                let timestamp_ms = receive(&mut reader)? as i64;
                let value = f64::from_bits(receive(&mut reader)?);
                window.push(
                    Sample {
                        timestamp_ms,
                        value,
                    },
                    &mut budget,
                )?;
            }
            let (seen, produced) = window.finish(&mut budget)?;
            live += seen;
            rates += produced;
        }
        let sums = steps
            .iter()
            .filter(|s| matches!(s.value, StepValue::Sum(_)))
            .count();
        for n in [
            group,
            rows,
            live,
            rates,
            before - remaining,
            budget.peak_state_bytes(),
            sums,
        ] {
            send(&mut out, n as u64)?;
        }
        for step in &mut steps {
            if let StepValue::Sum(sum) = std::mem::take(&mut step.value) {
                send(&mut out, step.time as u64)?;
                send(&mut out, sum.sum.to_bits())?;
                send(&mut out, sum.correction.to_bits())?;
            }
        }
        send(&mut out, MAGIC)?;
        out.flush().map_err(io_error)?;
    }
}

pub(super) fn finish(workers: &mut [RankWorker]) -> Result<(), PromqlError> {
    for worker in workers {
        send(&mut worker.writer, 0)?;
        worker.writer.flush().map_err(io_error)?;
        if receive(&mut worker.reader)? != MAGIC {
            return Err(PromqlError::Worker);
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Labels, QueryPlan, QueryValue, STALE_NAN_BITS, Series, evaluate, evaluate_range};
    use std::{os::unix::net::UnixStream, thread};

    const EXPR: &str = "topk(5, sum by(bucket)(rate(c[15s])))";

    fn series(bucket: &str, instance: &str, slope: f64) -> Series {
        Series {
            histograms: Vec::new(),
            labels: Labels::from([
                ("__name__".into(), "c".into()),
                ("bucket".into(), bucket.into()),
                ("instance".into(), instance.into()),
            ]),
            samples: (0..6)
                .map(|i| Sample {
                    timestamp_ms: i * 5000,
                    value: 100.0 + slope * (i * 5) as f64,
                })
                .collect(),
        }
    }

    fn run(
        rows: &[Series],
        grid: (i64, i64, Option<i64>),
        workers: &mut [RankWorker],
    ) -> Result<QueryValue, PromqlError> {
        let plan = QueryPlan::parse(EXPR)?;
        let mut budget = ExecutionBudget::default();
        let mut input = RollingInput::new(|| panic!("unexpected spill"));
        let mut labels = Vec::new();
        for (id, row) in rows.iter().rev().enumerate() {
            labels.push(row.labels.clone());
            for s in row.samples.iter().rev().chain(&row.samples[2..3]) {
                input.push(id, s.clone(), &mut budget)?;
            }
        }
        plan.rolling()
            .unwrap()
            .evaluate_with_workers(input, labels, grid, &mut budget, workers)
    }

    fn worker() -> (RankWorker, thread::JoinHandle<Result<(), PromqlError>>) {
        let (client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || serve_rank_worker(&server, &server));
        (RankWorker::new(client.try_clone().unwrap(), client), worker)
    }

    #[test]
    fn a_bucket_below_both_local_top_fives_wins_globally() {
        let mut rows: Vec<_> = ('a'..='j')
            .map(|key| series(&key.to_string(), "first", 10.))
            .collect();
        rows.push(series("z", "first", 6.));
        rows.push(series("z", "second", 6.));
        let plan = QueryPlan::parse(EXPR).unwrap();
        for i in 0..2 {
            let local: Vec<_> = rows.iter().skip(i).step_by(2).cloned().collect();
            let QueryValue::Vector(points) = evaluate(&plan, &local, 10000).unwrap() else {
                panic!()
            };
            assert_eq!(points.len(), 5);
            assert!(points.iter().all(|p| p.labels["bucket"] != "z"));
        }
        let (first, a) = worker();
        let (second, b) = worker();
        let mut workers = [first, second];
        let result = run(&rows, (10000, 10000, None), &mut workers).unwrap();
        a.join().unwrap().unwrap();
        b.join().unwrap().unwrap();
        assert_eq!(result, evaluate(&plan, &rows, 10000).unwrap());
        let QueryValue::Vector(points) = result else {
            panic!()
        };
        assert_eq!(points[0].labels["bucket"], "z");
        assert_eq!(points[0].sample.value, 12.);
        for worker in workers {
            let stats = worker.stats();
            assert_eq!(
                (
                    stats.series,
                    stats.samples,
                    stats.live_samples,
                    stats.rates,
                    stats.partial_sums
                ),
                (6, 42, 36, 6, 6)
            );
        }
    }

    #[test]
    fn sparse_steps_resets_and_staleness_match_the_reference_with_skew() {
        let mut rows: Vec<_> = (0..9).map(|i| series("a", &i.to_string(), 3.)).collect();
        rows.push(series("b", "one", 2.));
        rows.push(series("c", "one", 1.));
        for (i, row) in rows.iter_mut().enumerate() {
            row.samples[3].value = 1.;
            row.samples[i % 5].value = f64::from_bits(STALE_NAN_BITS);
        }
        let (mut workers, threads): (Vec<_>, Vec<_>) = (0..3).map(|_| worker()).unzip();
        let result = run(&rows, (0, 46000, Some(1000)), &mut workers).unwrap();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        assert_eq!(
            result,
            evaluate_range(&QueryPlan::parse(EXPR).unwrap(), &rows, 0, 46000, 1000).unwrap()
        );
        assert_eq!(
            workers.iter().map(|w| w.stats().series).sum::<usize>(),
            rows.len()
        );
        assert!(
            workers
                .iter()
                .any(|w| w.stats().rates > w.stats().partial_sums)
        );
    }

    #[test]
    fn worker_failure_after_a_valid_partial_aborts_the_whole_query() {
        let rows = [series("a", "1", 1.), series("a", "2", 2.)];
        let (first, thread) = worker();
        let failed = RankWorker::new(io::empty(), io::sink());
        let mut workers = [first, failed];
        assert!(matches!(
            run(&rows, (10000, 10000, None), &mut workers),
            Err(PromqlError::Worker)
        ));
        assert_eq!(workers[0].stats().partial_sums, 1);
        drop(workers);
        assert!(thread.join().unwrap().is_err());
    }

    #[test]
    fn malformed_or_truncated_responses_cannot_supply_winners() {
        let row = series("a", "1", 1.);
        // One group, seven rows, six unique, one rate and one partial.
        let valid = [1, 7, 6, 1, 0, 1, 1, 10000, 0, 0, MAGIC, MAGIC];
        for (index, replacement) in [(0, 2), (1, 6), (6, 0), (7, 9999), (10, 0), (11, 0)] {
            let mut words = valid;
            words[index] = replacement;
            let bytes: Vec<_> = words.into_iter().flat_map(u64::to_le_bytes).collect();
            let worker = RankWorker::new(io::Cursor::new(bytes), io::sink());
            assert!(matches!(
                run(
                    std::slice::from_ref(&row),
                    (10000, 10000, None),
                    &mut [worker]
                ),
                Err(PromqlError::Worker)
            ));
        }
        let mut conflict = row;
        conflict.samples.push(Sample {
            timestamp_ms: 10000,
            value: -1.,
        });
        let worker = RankWorker::new(io::empty(), io::sink());
        assert!(matches!(
            run(&[conflict], (10000, 10000, None), &mut [worker]),
            Err(PromqlError::Evaluation(_))
        ));
    }
}
