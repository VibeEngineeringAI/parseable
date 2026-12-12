// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{collections::BTreeMap, sync::Arc};

use super::{
    Context, EvalSample, EvalValue, Labels, PromqlError, Sample, label_bytes, unique_eval_points,
};

impl Context<'_> {
    pub(super) fn histogram_quantile(
        &mut self,
        q: f64,
        points: Vec<EvalSample>,
    ) -> Result<EvalValue, PromqlError> {
        let mut groups = BTreeMap::<Labels, Vec<(f64, f64)>>::new();
        let mut result = Vec::new();
        for mut point in points {
            if let Some(h) = point.histogram.take() {
                self.charge(h.bucket_count() + 1)?;
                point.sample.value = h.quantile(q);
                point.sample.timestamp_ms = self.timestamp_ms;
                self.remove_name(&mut point)?;
                result.push(point);
                continue;
            }
            self.charge(1)?;
            let Some(upper) = point
                .labels
                .get("le")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| !v.is_nan())
            else {
                continue;
            };
            let mut labels = Arc::unwrap_or_clone(point.labels);
            labels.remove("le");
            let entry = groups.entry(labels);
            if let std::collections::btree_map::Entry::Vacant(v) = &entry {
                self.budget.temporary(
                    label_bytes(v.key()) + size_of::<Vec<(f64, f64)>>() + size_of::<EvalSample>(),
                )?;
            }
            self.budget.temporary(size_of::<(f64, f64)>())?;
            entry.or_default().push((upper, point.sample.value));
        }
        result.reserve(groups.len());
        for (mut labels, mut buckets) in groups {
            self.charge_ordering(buckets.len(), buckets.len())?;
            labels.remove("__name__");
            result.push(EvalSample {
                histogram: None,
                labels: Arc::new(labels),
                sample: Sample {
                    timestamp_ms: self.timestamp_ms,
                    value: classic_quantile(q, &mut buckets),
                },
                series_idx: None,
            });
        }
        unique_eval_points(&result)?;
        Ok(EvalValue::Vector(result))
    }
}

fn classic_quantile(q: f64, buckets: &mut Vec<(f64, f64)>) -> f64 {
    if q.is_nan() {
        return f64::NAN;
    }
    if q < 0. {
        return f64::NEG_INFINITY;
    }
    if q > 1. {
        return f64::INFINITY;
    }
    buckets.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    // Different spellings of a boundary (1 and 1.0) are one numeric bucket.
    buckets.dedup_by(|next, prev| {
        if next.0 != prev.0 {
            return false;
        }
        prev.1 += next.1;
        true
    });
    if buckets.len() < 2 || buckets.last().unwrap().0 != f64::INFINITY {
        return f64::NAN;
    }
    // Rates can have tiny rounding differences. Ignore those, and repair
    // genuine decreases in cumulative counts before interpolating.
    let mut last = buckets[0].1;
    for (_, count) in &mut buckets[1..] {
        let rounding_error = count.is_finite()
            && last.is_finite()
            && (*count - last).abs() <= 1e-12 * count.abs() + 1e-12 * last.abs();
        if *count < last || rounding_error {
            *count = last;
        } else {
            last = *count;
        }
    }
    if last == 0. || last.is_nan() {
        return f64::NAN;
    }
    let rank = q * last;
    let finite = &buckets[..buckets.len() - 1];
    let index = finite.partition_point(|&(_, count)| count < rank);
    if index == finite.len() {
        return finite[index - 1].0;
    }
    let (upper, count) = finite[index];
    if index == 0 && upper <= 0. {
        return upper;
    }
    let (lower, previous) = if index == 0 {
        (0., 0.)
    } else {
        finite[index - 1]
    };
    lower + (upper - lower) * ((rank - previous) / (count - previous))
}
