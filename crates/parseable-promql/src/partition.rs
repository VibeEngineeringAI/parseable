// SPDX-License-Identifier: AGPL-3.0-or-later

//! Distribute evaluation instants. Each time partition ranks its complete
//! group sums, either on one node or after merging all of its series shards.
//! Input windows may overlap. Output timestamps must never overlap.

use std::collections::{BTreeMap, btree_map::Entry};

use serde::{Deserialize, Serialize};

use crate::{
    ExecutionBudget, Labels, MAX_OUTPUT_SAMPLES, MAX_ROLLING_SAMPLES, MAX_SERIES, PromqlError,
    QueryPlan, QueryValue, Sample, Series, evaluation, limit, shard, step_count, unsupported,
};

pub const MAX_PARTITIONS: usize = 128;
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
const MAX_SPAN_MS: i64 = 31 * 86_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Partition {
    pub index: usize,
    pub count: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub step_ms: i64,
    pub sample_from_ms: i64,
    pub sample_through_ms: i64,
}

pub struct ScanPlan {
    parts: Vec<Partition>,
    k: usize,
}

impl ScanPlan {
    pub fn new(
        plan: &QueryPlan,
        start: i64,
        end: i64,
        step: i64,
        count: usize,
    ) -> Result<Self, PromqlError> {
        let rolling = plan
            .rolling()
            .filter(|r| r.supports_workers())
            .ok_or_else(|| unsupported("partitioning requires topk over summed rates"))?;
        let selector = &plan.selectors()[0];
        // Rebinding @ start()/end() to a partition would change the query.
        if selector.time.anchored() {
            return Err(unsupported("partitioning an anchored selector"));
        }
        let n = step_count(start, end, step)? as usize;
        if start < 0
            || end > 253_402_300_799_000
            || end - start > MAX_SPAN_MS
            || step > MAX_SPAN_MS
            || plan.required_history_ms() > MAX_SPAN_MS
            || count == 0
            || count > MAX_PARTITIONS
            || count > n
        {
            return Err(limit("invalid scan partition count or range"));
        }
        let mut parts = Vec::with_capacity(count);
        for index in 0..count {
            // Index arithmetic preserves the original phase even when end is
            // off-grid. No empty partitions or rounding through float seconds.
            let first = start + (index * n / count) as i64 * step;
            let last = start + ((index + 1) * n / count - 1) as i64 * step;
            let (from, through) = selector.sample_bounds(first, last, Some(step))?;
            parts.push(Partition {
                index,
                count,
                start_ms: first,
                end_ms: last,
                step_ms: step,
                sample_from_ms: from,
                sample_through_ms: through,
            });
        }
        // When step > lookback, a boundary would otherwise skip samples the
        // unsplit SQL scan sees. Assign that gap to the preceding node so
        // conflicting duplicates are still detected and scan totals reconcile.
        // When step < lookback keep both copies of the necessary history.
        for i in 1..parts.len() {
            let previous = parts[i - 1].sample_through_ms;
            parts[i - 1].sample_through_ms = previous.max(parts[i].sample_from_ms - 1);
        }
        Ok(Self {
            parts,
            k: rolling.top.unwrap(),
        })
    }

    pub fn partitions(&self) -> &[Partition] {
        &self.parts
    }

    /// Bound the whole grid before scheduling or allocating per-request state.
    pub fn task_count(&self, series_shards: usize) -> Result<usize, PromqlError> {
        self.parts
            .len()
            .checked_mul(series_shards)
            .filter(|n| (1..=MAX_PARTITIONS).contains(n))
            .ok_or_else(|| {
                PromqlError::Limit(format!(
                    "time partitions × series shards must be between 1 and {MAX_PARTITIONS}"
                ))
            })
    }

    pub fn collector(&self) -> Collector<'_> {
        Collector {
            plan: self,
            receipts: vec![None; self.parts.len()],
            rows: BTreeMap::new(),
            points: 0,
            budget: ExecutionBudget::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub partition: Partition,
    pub scanned: usize,
    pub matched: usize,
    pub output_series: usize,
    pub output_samples: usize,
}

// Lossless milliseconds and f64 bits on the internal hop, including infinities
// and NaNs. Conversion to Prometheus JSON happens once after all nodes succeed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanReply {
    receipt: Receipt,
    rows: Vec<(Labels, Vec<(i64, u64)>)>,
}

impl ScanReply {
    pub fn new(
        partition: Partition,
        scanned: usize,
        matched: usize,
        data: QueryValue,
    ) -> Result<Self, PromqlError> {
        let QueryValue::Matrix(matrix) = data else {
            return Err(evaluation("expected a partition matrix"));
        };
        let mut rows = Vec::with_capacity(matrix.len());
        let mut output_samples = 0;
        for series in matrix {
            if !series.histograms.is_empty() {
                return Err(unsupported("native histogram scan partitions"));
            }
            output_samples += series.samples.len();
            rows.push((
                series.labels,
                series
                    .samples
                    .into_iter()
                    .map(|p| (p.timestamp_ms, p.value.to_bits()))
                    .collect(),
            ));
        }
        Ok(Self {
            receipt: Receipt {
                partition,
                scanned,
                matched,
                output_series: rows.len(),
                output_samples,
            },
            rows,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, PromqlError> {
        // Stop while serializing. Escaping large labels can expand the
        // payload many times beyond the logical output byte budget.
        struct Bounded(Vec<u8>);
        impl std::io::Write for Bounded {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() > MAX_REPLY_BYTES - self.0.len() {
                    return Err(std::io::ErrorKind::FileTooLarge.into());
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut out = Bounded(Vec::new());
        serde_json::to_writer(&mut out, self)
            .map_err(|_| limit("scan partition reply exceeds 8 MiB"))?;
        Ok(out.0)
    }
}

pub struct Collector<'a> {
    plan: &'a ScanPlan,
    receipts: Vec<Option<Receipt>>,
    rows: BTreeMap<Labels, Vec<Sample>>,
    points: usize,
    budget: ExecutionBudget,
}

impl Collector<'_> {
    fn pending(&self, index: usize) -> Result<Partition, PromqlError> {
        if !matches!(self.receipts.get(index), Some(None)) {
            return Err(evaluation("invalid or duplicate scan partition"));
        }
        Ok(self.plan.parts[index])
    }

    /// Consuming self makes a failed acknowledgement terminal. A caller
    /// cannot accidentally publish a partially mutated matrix after an error.
    pub fn accept(self, index: usize, bytes: &[u8]) -> Result<Self, PromqlError> {
        let invalid = || evaluation("invalid or duplicate scan partition");
        let part = self.pending(index)?;
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(invalid());
        }
        let ScanReply { receipt, rows } = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        // A worker must send each key exactly once, in canonical label order.
        if receipt.matched > receipt.scanned || rows.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(invalid());
        }
        let rows = rows.into_iter().map(|(labels, points)| {
            let samples = points
                .into_iter()
                .map(|(timestamp_ms, bits)| Sample {
                    timestamp_ms,
                    value: f64::from_bits(bits),
                })
                .collect();
            (labels, samples)
        });
        self.accept_rows(part, receipt, rows)
    }

    /// Rank only after all shards of this time partition have been validated.
    /// The merged result stays local, so it needs no JSON round trip. Each
    /// partition releases its merge state before the next one is ranked.
    pub fn accept_shards(
        self,
        plan: &QueryPlan,
        index: usize,
        count: usize,
        replies: Vec<shard::ShardReply>,
    ) -> Result<Self, PromqlError> {
        self.plan.task_count(count)?;
        let part = self.pending(index)?;
        // A stored histogram can expand to more matched samples than scanned
        // rows. The shard merge independently bounds and verifies both totals.
        let (rows, receipt) =
            shard::merge_partition(plan, part, count, replies, &mut ExecutionBudget::default())?;
        // The merge emits float samples in BTreeMap key order. Keep the
        // sample buffers intact instead of converting to wire tuples and back.
        self.accept_rows(
            part,
            receipt,
            rows.into_iter().map(|r| (r.labels, r.samples)),
        )
    }

    fn accept_rows(
        mut self,
        expected: Partition,
        receipt: Receipt,
        rows: impl ExactSizeIterator<Item = (Labels, Vec<Sample>)>,
    ) -> Result<Self, PromqlError> {
        let invalid = || evaluation("invalid or duplicate scan partition");
        if receipt.partition != expected
            || receipt.scanned > MAX_ROLLING_SAMPLES
            || receipt.output_series != rows.len()
            || (receipt.matched < 2 && rows.len() != 0)
        {
            return Err(invalid());
        }
        let steps = ((expected.end_ms - expected.start_ms) / expected.step_ms + 1) as usize;
        let mut widths = vec![0usize; steps];
        let before = self.points;
        for (labels, samples) in rows {
            if samples.is_empty() || labels.contains_key("__name__") {
                return Err(invalid());
            }
            self.points += samples.len();
            if self.points > MAX_OUTPUT_SAMPLES {
                return Err(limit("partitioned output sample limit exceeded"));
            }
            let at_capacity = self.rows.len() >= MAX_SERIES;
            let entry = self.rows.entry(labels);
            let fresh = matches!(entry, Entry::Vacant(_));
            if fresh && at_capacity {
                return Err(limit("partitioned output series limit exceeded"));
            }
            self.budget
                .output(fresh.then_some(entry.key()), samples.len())?;
            let mut previous = None;
            for sample in &samples {
                let time = sample.timestamp_ms;
                if time < expected.start_ms
                    || time > expected.end_ms
                    || previous.is_some_and(|last| last >= time)
                    || (time - expected.start_ms) % expected.step_ms != 0
                {
                    return Err(invalid());
                }
                let i = ((time - expected.start_ms) / expected.step_ms) as usize;
                widths[i] += 1;
                if widths[i] > self.plan.k {
                    return Err(invalid());
                }
                previous = Some(time);
            }
            match entry {
                Entry::Vacant(row) => {
                    row.insert(samples);
                }
                Entry::Occupied(mut row) => row.get_mut().extend(samples),
            }
        }
        if self.points - before != receipt.output_samples {
            return Err(invalid());
        }
        self.receipts[expected.index] = Some(receipt);
        Ok(self)
    }

    pub fn finish(self) -> Result<(QueryValue, Vec<Receipt>), PromqlError> {
        let receipts = self
            .receipts
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| evaluation("missing scan partition"))?;
        let rows = self
            .rows
            .into_iter()
            .map(|(labels, mut samples)| {
                samples.sort_unstable_by_key(|s| s.timestamp_ms);
                Series {
                    labels,
                    samples,
                    histograms: Vec::new(),
                }
            })
            .collect();
        Ok((QueryValue::Matrix(rows), receipts))
    }
}

#[cfg(test)]
mod tests;
