// SPDX-License-Identifier: AGPL-3.0-or-later

//! Series-sharded rolling rates. Each owner reads its partition's full history.
//! Only sparse compensated group sums and series identity receipts cross the wire.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::{
    CompensatedSum, ExecutionBudget, Labels, MAX_OUTPUT_SAMPLES, MAX_ROLLING_SAMPLES, MAX_SERIES,
    MAX_WORK, PromqlError, QueryPlan, QueryValue, Sample, Series, evaluation, label_bytes, limit,
    partition::{MAX_PARTITIONS, MAX_REPLY_BYTES, Partition},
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

type PartialRow = (Labels, Vec<(usize, u64, u64)>);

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
    merge_with_counts(plan, partition, count, replies, budget).map(|(data, _, _)| data)
}

pub(crate) fn merge_with_counts(
    plan: &QueryPlan,
    partition: Partition,
    count: usize,
    mut replies: Vec<ShardReply>,
    budget: &mut ExecutionBudget,
) -> Result<(QueryValue, usize, usize), PromqlError> {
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
    let mut sums = BTreeMap::<Labels, BTreeMap<usize, CompensatedSum>>::new();
    let mut identities = BTreeSet::new();
    let mut scanned = 0usize;
    let mut matched = 0usize;
    let mut work = 0usize;
    replies.sort_unstable_by_key(|r| r.shard.index);
    for (index, reply) in replies.into_iter().enumerate() {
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
        for identity in reply.identities {
            if !identities.insert(identity) {
                return Err(evaluation("logical series spans multiple shards"));
            }
        }
        let mut partial_count = 0usize;
        for (labels, points) in reply.rows {
            partial_count += points.len();
            if partial_count > MAX_OUTPUT_SAMPLES {
                return Err(limit("series shard partial sample limit exceeded"));
            }
            budget.check()?;
            if points.is_empty()
                || !rolling.valid_shard_group(&labels)
                || points.len() > steps
                || points.windows(2).any(|p| p[0].0 >= p[1].0)
            {
                return Err(invalid());
            }
            let entry = sums.entry(labels);
            if let std::collections::btree_map::Entry::Vacant(v) = &entry {
                budget.charge_state(label_bytes(v.key()) + size_of::<Series>())?;
            }
            let group = entry.or_default();
            work += points.len();
            if work > MAX_WORK {
                return Err(limit("series shard merge exceeds work limit"));
            }
            for (i, sum, correction) in points {
                if i >= steps {
                    return Err(invalid());
                }
                let entry = group.entry(i);
                if matches!(entry, std::collections::btree_map::Entry::Vacant(_)) {
                    budget.charge_state(size_of::<(usize, CompensatedSum)>())?;
                }
                let total = entry.or_default();
                total.add(f64::from_bits(sum));
                total.add(f64::from_bits(correction));
            }
        }
    }
    let width = k.min(sums.len()).max(1);
    if work.saturating_mul(width.ilog2() as usize + 1) > MAX_WORK {
        return Err(limit("series shard ranking exceeds work limit"));
    }
    budget.charge_state(steps * size_of::<BinaryHeap<Candidate<()>>>())?;
    let mut winners: Vec<BinaryHeap<Candidate<()>>> =
        (0..steps).map(|_| BinaryHeap::new()).collect();
    let mut rows = Vec::with_capacity(sums.len());
    let mut output = 0;
    for (position, (labels, points)) in sums.into_iter().enumerate() {
        budget.check()?;
        rows.push(Series {
            labels,
            histograms: vec![],
            samples: vec![],
        });
        for (i, sum) in points {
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
        }
    }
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
    Ok((QueryValue::Matrix(rows), scanned, matched))
}

#[cfg(test)]
mod tests;
