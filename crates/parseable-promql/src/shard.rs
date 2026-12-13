// SPDX-License-Identifier: AGPL-3.0-or-later

//! Series-sharded rolling rates. Each owner reads its partition's full history.
//! Only sparse compensated group sums and series identity receipts cross the wire.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::{
    CompensatedSum, ExecutionBudget, Labels, MAX_OUTPUT_SAMPLES, MAX_ROLLING_SAMPLES, MAX_SERIES,
    MAX_WORK, PromqlError, QueryPlan, QueryValue, Sample, Series, evaluation, label_bytes, limit,
    partition::{MAX_PARTITIONS, MAX_REPLY_BYTES, Partition, Receipt},
    ranking::Candidate,
    step_count,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesShard {
    pub index: usize,
    pub count: usize,
}

impl SeriesShard {
    pub fn new(index: usize, count: usize) -> Result<Self, PromqlError> {
        if count > MAX_PARTITIONS || index >= count {
            return Err(limit("invalid series shard index or count"));
        }
        Ok(Self { index, count })
    }

    pub fn owns(self, stored_hash: u64) -> bool {
        self.count != 0 && stored_hash % self.count as u64 == self.index as u64
    }
}

type PartialPoints = Vec<(usize, u64, u64)>;
type PartialRow = (Labels, PartialPoints);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShardReply {
    pub partition: Partition,
    pub shard: SeriesShard,
    pub scanned: usize,
    pub matched: usize,
    identities: Vec<u64>,
    pub(crate) rows: Vec<PartialRow>,
}

impl ShardReply {
    pub(crate) fn new(
        partition: Partition,
        shard: SeriesShard,
        scanned: usize,
        matched: usize,
    ) -> Result<Self, PromqlError> {
        SeriesShard::new(shard.index, shard.count)?;
        step_count(partition.start_ms, partition.end_ms, partition.step_ms)?;
        if scanned > MAX_ROLLING_SAMPLES
            || matched > MAX_ROLLING_SAMPLES
            || (scanned == 0 && matched != 0)
        {
            return Err(limit("invalid series shard input counts"));
        }
        Ok(Self {
            partition,
            shard,
            scanned,
            matched,
            rows: Vec::new(),
            identities: Vec::new(),
        })
    }

    pub(crate) fn identify(
        &mut self,
        labels: &[Labels],
        budget: &mut ExecutionBudget,
    ) -> Result<(), PromqlError> {
        if labels.len() > MAX_SERIES || labels.len() > self.matched {
            return Err(limit("invalid series shard dictionary size"));
        }
        budget.charge_state(labels.len() * size_of::<u64>())?;
        for series in labels {
            budget.check()?;
            // FNV-1a over length-prefixed canonical label pairs. Prometheus
            // treats absent and empty labels identically. A collision fails closed.
            let mut hash = 0xcbf29ce484222325u64;
            for (key, value) in series.iter().filter(|(_, value)| !value.is_empty()) {
                for field in [key, value] {
                    for byte in (field.len() as u64)
                        .to_le_bytes()
                        .iter()
                        .chain(field.as_bytes())
                    {
                        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
                    }
                }
            }
            self.identities.push(hash);
        }
        self.identities.sort_unstable();
        if self.identities.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(evaluation("duplicate series shard identity"));
        }
        Ok(())
    }

    /// Conservative retained size of the decoded reply, including vector spare
    /// capacity and a per-label allowance for partially occupied B-tree nodes.
    pub fn resident_bytes(&self) -> usize {
        let base = size_of::<Self>()
            + self.identities.capacity() * size_of::<u64>()
            + self.rows.capacity() * size_of::<PartialRow>();
        self.rows.iter().fold(base, |bytes, (labels, points)| {
            bytes
                + points.capacity() * size_of::<(usize, u64, u64)>()
                + labels
                    .iter()
                    .map(|(key, value)| 640 + key.capacity() + value.capacity())
                    .sum::<usize>()
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, PromqlError> {
        struct Bounded(Vec<u8>);
        impl Write for Bounded {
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
        let mut writer = Bounded(Vec::new());
        serde_json::to_writer(&mut writer, self)
            .map_err(|_| limit("series shard reply exceeds 8 MiB"))?;
        Ok(writer.0)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PromqlError> {
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(limit("series shard reply exceeds 8 MiB"));
        }
        let reply: Self =
            serde_json::from_slice(bytes).map_err(|_| evaluation("invalid series shard reply"))?;
        if reply.resident_bytes() > crate::MAX_SCAN_BYTES {
            return Err(limit("decoded series shard reply exceeds 64 MiB"));
        }
        Ok(reply)
    }
}

/// Merge in shard ordinal order so completion order and retried requests cannot
/// change floating-point sums or ties. Empty shard replies are required.
pub fn merge(
    plan: &QueryPlan,
    partition: Partition,
    count: usize,
    replies: Vec<ShardReply>,
    budget: &mut ExecutionBudget,
) -> Result<QueryValue, PromqlError> {
    merge_partition(plan, partition, count, replies, budget)
        .map(|(rows, _)| QueryValue::Matrix(rows))
}

pub(crate) fn merge_partition(
    plan: &QueryPlan,
    partition: Partition,
    count: usize,
    mut replies: Vec<ShardReply>,
    budget: &mut ExecutionBudget,
) -> Result<(Vec<Series>, Receipt), PromqlError> {
    SeriesShard::new(0, count)?;
    let invalid = || evaluation("missing, duplicate or invalid series shard reply");
    if replies.len() != count {
        return Err(invalid());
    }
    let rolling = plan
        .rolling()
        .filter(|p| p.supports_workers())
        .ok_or_else(invalid)?;
    rolling.validate_shard_grid(partition)?;
    let k = rolling.top.ok_or_else(invalid)?;
    let reply_bytes = replies
        .iter()
        .fold(0usize, |n, r| n.saturating_add(r.resident_bytes()));
    budget.charge_state(reply_bytes)?;
    let steps = step_count(partition.start_ms, partition.end_ms, partition.step_ms)? as usize;
    let indexed = fits_indexed_merge(&replies, reply_bytes, steps, k, budget);
    let mut groups = BTreeMap::<Labels, Group<'_>>::new();
    let mut identities = BTreeSet::new();
    let mut scanned = 0usize;
    let mut matched = 0usize;
    let mut work = 0usize;
    replies.sort_unstable_by_key(|r| r.shard.index);
    for (index, reply) in replies.iter_mut().enumerate() {
        budget.check()?;
        if reply.partition != partition
            || reply.shard != (SeriesShard { index, count })
            || (reply.scanned == 0 && reply.matched != 0)
            || reply.identities.len() > reply.matched
            || reply.rows.len() > reply.identities.len()
            || reply.identities.windows(2).any(|p| p[0] >= p[1])
            || reply.rows.windows(2).any(|p| p[0].0 >= p[1].0)
            || (reply.matched < 2 && !reply.rows.is_empty())
        {
            return Err(invalid());
        }
        scanned = scanned.saturating_add(reply.scanned);
        matched = matched.saturating_add(reply.matched);
        if scanned > MAX_ROLLING_SAMPLES
            || matched > MAX_ROLLING_SAMPLES
            || identities.len().saturating_add(reply.identities.len()) > MAX_SERIES
        {
            return Err(limit("series shard input limit exceeded"));
        }
        budget.charge_state(reply.identities.len() * size_of::<u64>())?;
        for identity in std::mem::take(&mut reply.identities) {
            if !identities.insert(identity) {
                return Err(evaluation("logical series spans multiple shards"));
            }
        }
        let mut partial_count = 0usize;
        for (labels, points) in &mut reply.rows {
            partial_count += points.len();
            if partial_count > MAX_OUTPUT_SAMPLES {
                return Err(limit("series shard partial sample limit exceeded"));
            }
            budget.check()?;
            if points.is_empty()
                || points.len() > steps
                || points.windows(2).any(|p| p[0].0 >= p[1].0)
            {
                return Err(invalid());
            }
            let entry = groups.entry(std::mem::take(labels));
            if let std::collections::btree_map::Entry::Vacant(v) = &entry {
                // Group validity depends only on the plan and the full label key.
                if !rolling.valid_shard_group(v.key()) {
                    return Err(invalid());
                }
                budget.charge_state(label_bytes(v.key()) + size_of::<Series>())?;
            }
            work += points.len();
            if work > MAX_WORK {
                return Err(limit("series shard merge exceeds work limit"));
            }
            let group = entry.or_insert_with(|| {
                if indexed {
                    Group::Pending(Vec::new())
                } else {
                    Group::Ready(BTreeMap::new())
                }
            });
            match group {
                Group::Pending(rows) => {
                    // The ordinals are strictly increasing and the row is nonempty.
                    if points.last().is_some_and(|point| point.0 >= steps) {
                        return Err(invalid());
                    }
                    rows.push(points);
                }
                Group::Ready(totals) => {
                    for (i, sum, correction) in std::mem::take(points) {
                        if i >= steps {
                            return Err(invalid());
                        }
                        let entry = totals.entry(i);
                        if matches!(entry, std::collections::btree_map::Entry::Vacant(_)) {
                            budget.charge_state(STEP_BYTES)?;
                        }
                        let total = entry.or_default();
                        total.add(f64::from_bits(sum));
                        total.add(f64::from_bits(correction));
                    }
                }
            }
        }
    }
    drop(identities);
    let width = k.min(groups.len()).max(1);
    if work.saturating_mul(width.ilog2() as usize + 1) > MAX_WORK {
        return Err(limit("series shard ranking exceeds work limit"));
    }
    budget.charge_state(steps * size_of::<BinaryHeap<Candidate<()>>>())?;
    let mut winners: Vec<BinaryHeap<Candidate<()>>> =
        (0..steps).map(|_| BinaryHeap::new()).collect();
    let mut rows = Vec::with_capacity(groups.len());
    let mut output = 0;
    let mut merger = GroupMerger::default();
    for (position, (labels, partials)) in groups.into_iter().enumerate() {
        budget.check()?;
        rows.push(Series {
            labels,
            histograms: vec![],
            samples: vec![],
        });
        merger.fold(partials, steps, budget, |i, sum, budget| {
            let candidate = Candidate {
                key: -sum.total(),
                position,
                point: (),
            };
            let heap = &mut winners[i];
            if heap.len() < k {
                output += 1;
                if output > MAX_OUTPUT_SAMPLES {
                    return Err(limit("series shard output limit exceeded"));
                }
                budget.charge_state(size_of::<Candidate<()>>())?;
                heap.push(candidate);
            } else if let Some(mut worst) = heap.peek_mut()
                && candidate < *worst
            {
                *worst = candidate;
            }
            Ok(())
        })?;
    }
    drop(merger);
    drop(replies);
    for (i, heap) in winners.into_iter().enumerate() {
        budget.check()?;
        let timestamp_ms = partition.start_ms + i as i64 * partition.step_ms;
        for candidate in heap {
            let row = &mut rows[candidate.position];
            budget.output(row.samples.is_empty().then_some(&row.labels), 1)?;
            row.samples.push(Sample {
                timestamp_ms,
                value: -candidate.key,
            });
        }
    }
    rows.retain(|r| !r.samples.is_empty());
    let receipt = Receipt {
        partition,
        scanned,
        matched,
        output_series: rows.len(),
        output_samples: output,
    };
    Ok((rows, receipt))
}

const STEP_BYTES: usize = size_of::<(usize, CompensatedSum)>();

enum Group<'a> {
    // Full label keys are canonical. Within each group, borrow rows in shard order.
    Pending(Vec<&'a PartialPoints>),
    Ready(BTreeMap<usize, CompensatedSum>),
}

/// Defer summation only if state exhaustion cannot change which error occurs
/// first. Otherwise keep the original, eager validation and charging order.
fn fits_indexed_merge(
    replies: &[ShardReply],
    reply_bytes: usize,
    steps: usize,
    k: usize,
    budget: &ExecutionBudget,
) -> bool {
    // The reply size already bounds the cost of billing every identity, label
    // and point again, even if every input point has a distinct group and step.
    const _: () = assert!(STEP_BYTES <= size_of::<(usize, u64, u64)>());
    let rows: usize = replies.iter().map(|reply| reply.rows.len()).sum();
    let winners = steps.saturating_mul(k).min(MAX_OUTPUT_SAMPLES);
    let upper = reply_bytes
        .saturating_add(rows * size_of::<Series>())
        .saturating_add(steps * (size_of::<BinaryHeap<Candidate<()>>>() + size_of::<u16>()))
        .saturating_add(winners * size_of::<Candidate<()>>());
    upper <= budget.remaining()
}

/// Keep one entry per observed step and reuse its index across label groups.
/// The step index is bounded by MAX_STEPS even for an almost-empty matrix.
#[derive(Default)]
struct GroupMerger {
    index: Vec<u16>,
    active: Vec<(usize, CompensatedSum)>,
}

impl GroupMerger {
    fn fold(
        &mut self,
        group: Group<'_>,
        steps: usize,
        budget: &mut ExecutionBudget,
        mut emit: impl FnMut(usize, CompensatedSum, &mut ExecutionBudget) -> Result<(), PromqlError>,
    ) -> Result<(), PromqlError> {
        const _: () = assert!(crate::MAX_STEPS <= u16::MAX as usize);
        let partials = match group {
            Group::Pending(rows) => rows,
            Group::Ready(totals) => {
                for (i, sum) in totals {
                    emit(i, sum, budget)?;
                }
                return Ok(());
            }
        };
        self.index.resize(steps, u16::MAX);
        for points in partials {
            budget.check()?;
            for &(i, sum, correction) in points {
                let slot = &mut self.index[i];
                if *slot == u16::MAX {
                    budget.charge_state(STEP_BYTES)?;
                    *slot = self.active.len() as u16;
                    self.active.push((i, CompensatedSum::default()));
                }
                let total = &mut self.active[usize::from(*slot)].1;
                total.add(f64::from_bits(sum));
                total.add(f64::from_bits(correction));
            }
        }
        // Only the touched steps need clearing. Each ranking heap is independent,
        // and the caller emits samples in timestamp order after all groups.
        for (i, sum) in self.active.drain(..) {
            self.index[i] = u16::MAX;
            emit(i, sum, budget)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
