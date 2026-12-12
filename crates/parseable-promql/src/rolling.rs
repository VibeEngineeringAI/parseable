// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BinaryHeap, VecDeque};

use super::{
    CompensatedSum, ExecutionBudget, Expr, InstantSample, Labels, MAX_OUTPUT_SAMPLES, MAX_WORK,
    PromqlError, QueryPlan, QueryValue, RollingInput, STALE_NAN_BITS, Sample, Selector, Series,
    evaluation, extrapolate, grouping_labels, input_label_work, label_bytes, limit,
    matrix_selector, parser::AggregateExpr, ranking::Candidate, step_count,
};

pub(super) mod distributed;
use distributed::RankWorker;

pub const MAX_ROLLING_SAMPLES: usize = 100_000_000;

/// Only a single named metric can drop __name__ without producing collisions.
/// The parser and the storage planner still own selector and time semantics.
pub struct RollingPlan<'a> {
    selector: &'a Selector,
    sum: Option<&'a AggregateExpr>,
    pub(super) top: Option<usize>,
}

fn unparen(mut expr: &Expr) -> &Expr {
    while let Expr::Paren(p) = expr {
        expr = &p.expr;
    }
    expr
}

impl QueryPlan {
    pub fn rolling(&self) -> Option<RollingPlan<'_>> {
        let [selector] = self.selectors.as_slice() else {
            return None;
        };
        selector.metric.as_ref()?;
        let mut expr = unparen(&self.expr);
        let mut top = None;
        if let Expr::Aggregate(rank) = expr
            && rank.op.to_string() == "topk"
            && rank.modifier.is_none()
        {
            let Expr::NumberLiteral(k) = unparen(rank.param.as_deref()?) else {
                return None;
            };
            if !(1.0..i64::MAX as f64).contains(&k.val) {
                return None;
            }
            top = Some(k.val as usize);
            expr = unparen(&rank.expr);
        }
        let mut sum = None;
        if let Expr::Aggregate(agg) = expr
            && agg.op.to_string() == "sum"
        {
            sum = Some(agg);
            expr = unparen(&agg.expr);
        }
        let Expr::Call(call) = expr else { return None };
        let [arg] = call.args.args.as_slice() else {
            return None;
        };
        matrix_selector(arg)?;
        (call.func.name == "rate").then_some(RollingPlan { selector, sum, top })
    }
}

#[derive(Default)]
enum StepValue {
    #[default]
    Empty,
    Rate(f64),
    Sum(CompensatedSum),
}

struct Step {
    time: i64,
    bounds: (i64, i64),
    first: Option<(usize, Sample)>,
    value: StepValue,
    winners: BinaryHeap<Candidate<()>>,
}

impl RollingPlan<'_> {
    /// The producer supplies the same unique, matched label dictionary used
    /// when assigning dense IDs to the input. Consume it in reference order
    /// so compensating additions and ranking ties are independent of scan order.
    pub fn evaluate(
        &self,
        input: RollingInput,
        labels: Vec<Labels>,
        start: i64,
        end: i64,
        step: Option<i64>,
        budget: &mut ExecutionBudget,
    ) -> Result<QueryValue, PromqlError> {
        self.evaluate_with_workers(input, labels, (start, end, step), budget, &mut [])
    }

    pub fn supports_workers(&self) -> bool {
        self.top.is_some() && self.sum.is_some()
    }

    /// Keep one authorized scan and one label dictionary. Workers see only
    /// numeric samples, the evaluation grid and opaque group ordinals.
    pub fn evaluate_with_workers(
        &self,
        mut input: RollingInput,
        labels: Vec<Labels>,
        (start, end, step): (i64, i64, Option<i64>),
        budget: &mut ExecutionBudget,
        workers: &mut [RankWorker],
    ) -> Result<QueryValue, PromqlError> {
        if !workers.is_empty() && !self.supports_workers() {
            return Err(evaluation(
                "worker execution requires topk over summed rates",
            ));
        }
        budget.check()?;
        let start = if step.is_some() { start } else { end };
        let stride = step.unwrap_or(1);
        let count = step_count(start, end, stride)? as usize;
        input.prepare(labels.len(), budget)?;
        let label_work =
            input_label_work(labels.iter()).saturating_mul(self.selector.matchers.len().max(1));
        let work = label_work.saturating_add(count * labels.len());
        if work > MAX_WORK {
            return Err(limit("rolling evaluation work exceeds limit"));
        }
        let mut remaining = MAX_WORK - work;
        budget.charge_state(count * size_of::<Step>())?;
        let mut steps = Vec::with_capacity(count);
        for i in 0..count {
            let time = start + i as i64 * stride;
            steps.push(Step {
                time,
                bounds: self.selector.time.window(start, end, time)?,
                first: None,
                value: StepValue::Empty,
                winners: BinaryHeap::new(),
            });
        }
        let mut groups = BTreeMap::<Labels, Vec<usize>>::new();
        for (id, labels) in labels.iter().enumerate() {
            budget.check()?;
            if !self.selector.matches(labels) {
                return Err(evaluation("unmatched rolling series"));
            }
            let key = match self.sum {
                Some(agg) => {
                    let mut key = grouping_labels(labels, agg.modifier.as_ref(), false);
                    key.remove("__name__");
                    key
                }
                // Keep the original ordering for instant vectors and rank ties.
                None => labels.clone(),
            };
            let entry = groups.entry(key);
            if let std::collections::btree_map::Entry::Vacant(v) = &entry {
                budget.charge_state(label_bytes(v.key()) + size_of::<Series>())?;
            }
            budget.charge_state(size_of::<usize>())?;
            entry.or_default().push(id);
        }
        if let Some(k) = self.top {
            let width = k.min(groups.len()).max(1);
            let ordering = count * groups.len() * (width.ilog2() as usize + 1);
            remaining = remaining
                .checked_sub(ordering)
                .ok_or_else(|| limit("rolling ranking work exceeds limit"))?;
        }
        distributed::begin(workers, &steps, budget)?;
        let mut results = Vec::with_capacity(groups.len());
        let mut winners = 0;
        let mut output = 0;
        for (mut key, mut ids) in groups {
            key.remove("__name__");
            budget.check()?;
            ids.sort_unstable_by_key(|&id| &labels[id]);
            if ids.windows(2).any(|ids| labels[ids[0]] == labels[ids[1]]) {
                return Err(evaluation("duplicate rolling series"));
            }
            let position = results.len();
            if workers.is_empty() {
                for id in ids {
                    let mut window = Window::new(&mut steps, &mut remaining, self.sum.is_some());
                    input.drain_series(id, budget, |sample, b| window.push(sample, b))?;
                    window.finish(budget)?;
                }
            } else {
                distributed::merge_group(
                    workers,
                    position,
                    &ids,
                    &mut input,
                    &mut steps,
                    &mut remaining,
                    budget,
                )?;
            }
            let mut row = Series {
                histograms: Vec::new(),
                labels: key,
                samples: Vec::new(),
            };
            for s in &mut steps {
                let value = match std::mem::take(&mut s.value) {
                    StepValue::Empty => continue,
                    StepValue::Rate(rate) => rate,
                    StepValue::Sum(sum) => sum.total(),
                };
                if let Some(k) = self.top {
                    let candidate = Candidate {
                        key: -value,
                        position,
                        point: (),
                    };
                    if s.winners.len() < k {
                        // Each occupied slot is a guaranteed output sample.
                        winners += 1;
                        if winners > MAX_OUTPUT_SAMPLES {
                            return Err(limit("more than 250000 output samples"));
                        }
                        budget.charge_state(size_of::<Candidate<()>>())?;
                        s.winners.push(candidate);
                    } else if let Some(mut worst) = s.winners.peek_mut()
                        && candidate < *worst
                    {
                        *worst = candidate;
                    }
                } else {
                    append(&mut row, s.time, value, &mut output, budget)?;
                }
            }
            results.push(row);
        }
        distributed::finish(workers)?;
        let mut vector = Vec::new();
        for s in steps {
            budget.check()?;
            for winner in s.winners.into_sorted_vec() {
                let row = &mut results[winner.position];
                if step.is_none() {
                    budget.output(Some(&row.labels), 1)?;
                    vector.push(InstantSample {
                        histogram: None,
                        labels: std::mem::take(&mut row.labels),
                        sample: Sample {
                            timestamp_ms: s.time,
                            value: -winner.key,
                        },
                    });
                } else {
                    append(row, s.time, -winner.key, &mut output, budget)?;
                }
            }
        }
        results.retain(|row| !row.samples.is_empty());
        if step.is_some() {
            if self.sum.is_none() {
                results.sort_unstable_by(|a, b| a.labels.cmp(&b.labels));
            }
            return Ok(QueryValue::Matrix(results));
        }
        vector.extend(results.into_iter().map(|mut row| InstantSample {
            histogram: None,
            labels: row.labels,
            sample: row.samples.pop().unwrap(),
        }));
        Ok(QueryValue::Vector(vector))
    }
}

fn append(
    row: &mut Series,
    time: i64,
    value: f64,
    count: &mut usize,
    budget: &mut ExecutionBudget,
) -> Result<(), PromqlError> {
    *count += 1;
    if *count > MAX_OUTPUT_SAMPLES {
        return Err(limit("more than 250000 output samples"));
    }
    budget.output(row.samples.is_empty().then_some(&row.labels), 1)?;
    row.samples.push(Sample {
        timestamp_ms: time,
        value,
    });
    Ok(())
}

fn duplicate(previous: &mut Option<(i64, u64)>, sample: &Sample) -> Result<bool, PromqlError> {
    let current = (sample.timestamp_ms, sample.value.to_bits());
    if let Some((time, bits)) = previous.replace(current) {
        if time > current.0 {
            return Err(evaluation("unordered counter samples"));
        }
        if time == current.0 {
            if bits != current.1 {
                return Err(evaluation(
                    "conflicting samples at the same millisecond in one series",
                ));
            }
            return Ok(true);
        }
    }
    Ok(false)
}

// Both window edges advance monotonically. Record the first sample and its
// ordinal once per step. At the right edge the last sample and count are then
// known without retaining the full lookback, even for a dense single series.
struct Window<'a> {
    steps: &'a mut [Step],
    opened: usize,
    closed: usize,
    previous: Option<(i64, u64)>,
    last: Option<Sample>,
    seen: usize,
    resets: VecDeque<Sample>,
    remaining: &'a mut usize,
    aggregate: bool,
    rates: usize,
}

impl<'a> Window<'a> {
    fn new(steps: &'a mut [Step], remaining: &'a mut usize, aggregate: bool) -> Self {
        Self {
            steps,
            opened: 0,
            closed: 0,
            previous: None,
            last: None,
            seen: 0,
            resets: VecDeque::new(),
            remaining,
            aggregate,
            rates: 0,
        }
    }

    fn push(&mut self, sample: Sample, budget: &mut ExecutionBudget) -> Result<(), PromqlError> {
        budget.check()?;
        let t = sample.timestamp_ms;
        if duplicate(&mut self.previous, &sample)? {
            return Ok(());
        }
        if sample.value.to_bits() == STALE_NAN_BITS {
            return Ok(());
        }
        while self.closed < self.steps.len() && self.steps[self.closed].bounds.1 < t {
            self.close(budget)?;
        }
        self.opened = self.opened.max(self.closed);
        // Only remember decreases shared by at least one active window.
        if self.closed < self.opened
            && let Some(last) = &self.last
            && sample.value < last.value
        {
            if self.resets.len() == self.resets.capacity() {
                let extra = self.resets.len().max(4);
                budget.charge_state(extra * size_of::<Sample>())?;
                self.resets.reserve_exact(extra);
            }
            self.resets.push_back(last.clone());
        }
        while self.opened < self.steps.len() && self.steps[self.opened].bounds.0 < t {
            self.steps[self.opened].first = Some((self.seen, sample.clone()));
            self.opened += 1;
        }
        self.seen += 1;
        self.last = Some(sample);
        Ok(())
    }

    fn close(&mut self, budget: &ExecutionBudget) -> Result<(), PromqlError> {
        let step = &mut self.steps[self.closed];
        self.closed += 1;
        let Some((ordinal, first)) = step.first.take() else {
            return Ok(());
        };
        let count = self.seen - ordinal;
        if count < 2 {
            return Ok(());
        }
        let last = self.last.as_ref().unwrap();
        while self
            .resets
            .front()
            .is_some_and(|s| s.timestamp_ms < first.timestamp_ms)
        {
            self.resets.pop_front();
        }
        // Apply resets in reference order. Subtracting an expired correction
        // from a running float sum loses precision and poisons later windows
        // when an infinite sample expires.
        *self.remaining = self
            .remaining
            .checked_sub(self.resets.len())
            .ok_or_else(|| limit("rolling reset work exceeds limit"))?;
        let mut delta = last.value - first.value;
        for (i, reset) in self.resets.iter().enumerate() {
            if i % 1024 == 0 {
                budget.check()?;
            }
            delta += reset.value;
        }
        self.rates += 1;
        let rate = extrapolate(&first, last, count, delta, step.bounds, true, true);
        match &mut step.value {
            StepValue::Sum(sum) => sum.add(rate),
            value if self.aggregate => {
                let mut sum = CompensatedSum::default();
                sum.add(rate);
                *value = StepValue::Sum(sum);
            }
            value => *value = StepValue::Rate(rate),
        }
        Ok(())
    }

    fn finish(mut self, budget: &mut ExecutionBudget) -> Result<(usize, usize), PromqlError> {
        while self.closed < self.steps.len() {
            self.close(budget)?;
        }
        budget.release(self.resets.capacity() * size_of::<Sample>())?;
        Ok((self.seen, self.rates))
    }
}
