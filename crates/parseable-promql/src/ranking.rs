// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use promql_parser::parser::LabelModifier;

use super::{Context, EvalSample, EvalValue, PromqlError, evaluation, grouping_labels};

// Smaller keys win. NaN ranks last in both directions, and signed zeros tie.
fn compare(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

pub(super) struct Candidate<T = EvalSample> {
    pub(super) key: f64,
    pub(super) position: usize,
    pub(super) point: T,
}

impl<T> Ord for Candidate<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        compare(self.key, other.key).then_with(|| self.position.cmp(&other.position))
    }
}

impl<T> PartialOrd for Candidate<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> PartialEq for Candidate<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl<T> Eq for Candidate<T> {}

impl Context<'_> {
    pub(super) fn charge_ordering(&mut self, len: usize, width: usize) -> Result<(), PromqlError> {
        self.charge(len.saturating_mul(width.max(1).ilog2() as usize + 1))
    }

    pub(super) fn sort_vector(
        &mut self,
        mut points: Vec<EvalSample>,
        descending: bool,
    ) -> Result<EvalValue, PromqlError> {
        self.charge_ordering(points.len(), points.len())?;
        points.retain(|point| point.histogram.is_none());
        points.sort_by(|a, b| {
            if descending {
                compare(-a.sample.value, -b.sample.value)
            } else {
                compare(a.sample.value, b.sample.value)
            }
        });
        for point in &mut points {
            point.sample.timestamp_ms = self.timestamp_ms;
        }
        Ok(EvalValue::Vector(points))
    }

    pub(super) fn rank(
        &mut self,
        descending: bool,
        k: f64,
        points: Vec<EvalSample>,
        modifier: Option<&LabelModifier>,
    ) -> Result<EvalValue, PromqlError> {
        if k < 1.0 {
            return Ok(EvalValue::Vector(Vec::new()));
        }
        if k.is_nan() || k >= i64::MAX as f64 {
            return Err(evaluation("ranking parameter is NaN or exceeds int64"));
        }
        let k = (k as usize).min(points.len());
        self.charge_ordering(points.len(), k)?;
        let mut groups = BTreeMap::<_, BinaryHeap<Candidate>>::new();
        for (position, mut point) in points.into_iter().enumerate() {
            let group = grouping_labels(&point.labels, modifier, false);
            // Grow each heap on demand. Reserving k per group can be quadratic.
            let entry = groups.entry(group);
            if let std::collections::btree_map::Entry::Vacant(group) = &entry {
                self.budget.temporary(
                    super::label_bytes(group.key()) + size_of::<BinaryHeap<Candidate>>(),
                )?;
            }
            let heap = entry.or_default();
            point.sample.timestamp_ms = self.timestamp_ms;
            let value = point.sample.value;
            let candidate = Candidate {
                key: if descending { -value } else { value },
                position,
                point,
            };
            if heap.len() < k {
                self.budget
                    .temporary(size_of::<Candidate>() + size_of::<EvalSample>())?;
                heap.push(candidate);
            } else if let Some(mut worst) = heap.peek_mut()
                && candidate < *worst
            {
                *worst = candidate;
            }
        }
        let mut result = Vec::with_capacity(groups.values().map(BinaryHeap::len).sum());
        for heap in groups.into_values() {
            result.extend(
                heap.into_sorted_vec()
                    .into_iter()
                    .map(|winner| winner.point),
            );
        }
        Ok(EvalValue::Vector(result))
    }
}
