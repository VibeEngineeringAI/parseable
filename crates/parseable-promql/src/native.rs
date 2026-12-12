// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sparse exponential histograms. Indices use the OTLP convention (index
//! zero starts at 1). An index downscales with floor division, including for
//! buckets whose magnitude is smaller than one.

use std::{cmp::Reverse, collections::BTreeMap, sync::Arc};

use serde_json::{Value, json};

use super::{Context, PromqlError, Sample, evaluation, extrapolation_factor, sample_value};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Bucket {
    Negative(Reverse<i32>),
    Zero,
    Positive(i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    scale: i32,
    threshold: f64,
}

impl Layout {
    fn edge(self, index: i32) -> f64 {
        (f64::from(index) * 2f64.powi(-self.scale)).exp2()
    }

    fn bounds(self, key: Bucket) -> (f64, f64) {
        match key {
            Bucket::Zero => (-self.threshold, self.threshold),
            Bucket::Positive(i) => (self.edge(i).max(self.threshold), self.edge(i + 1)),
            Bucket::Negative(Reverse(i)) => (-self.edge(i + 1), -self.edge(i).max(self.threshold)),
        }
    }

    fn project(self, from: Self, key: Bucket) -> Bucket {
        let i = match key {
            Bucket::Negative(Reverse(i)) | Bucket::Positive(i) => i,
            Bucket::Zero => return key,
        };
        let i = i >> (from.scale - self.scale);
        if self.threshold > 0. && self.edge(i + 1) <= self.threshold {
            Bucket::Zero
        } else if matches!(key, Bucket::Positive(_)) {
            Bucket::Positive(i)
        } else {
            Bucket::Negative(Reverse(i))
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeHistogram {
    layout: Layout,
    count: f64,
    sum: Option<f64>,
    buckets: BTreeMap<Bucket, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistogramSample {
    pub timestamp_ms: i64,
    pub histogram: Arc<NativeHistogram>,
}

impl NativeHistogram {
    // Include sparse tree node space in the admission estimate.
    pub fn estimated_bytes(buckets: usize) -> usize {
        size_of::<Self>().saturating_add(buckets.saturating_mul(48))
    }

    pub(super) fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    pub fn bytes(&self) -> usize {
        Self::estimated_bytes(self.buckets.len())
    }

    pub fn from_otlp(
        scale: i32,
        threshold: f64,
        zero: f64,
        count: f64,
        sum: Option<f64>,
        positive: (i32, &[f64]),
        negative: (i32, &[f64]),
    ) -> Result<Self, PromqlError> {
        let valid = |v: f64| v >= 0. && v.fract() == 0.;
        if !(-10..=20).contains(&scale)
            || !threshold.is_finite()
            || threshold < 0.
            || !valid(zero)
            || !valid(count)
            || sum.is_some_and(|s| !s.is_finite())
        {
            return Err(evaluation("invalid exponential histogram metadata"));
        }
        let layout = Layout { scale, threshold };
        let mut buckets = BTreeMap::new();
        if zero > 0. {
            buckets.insert(Bucket::Zero, zero);
        }
        let mut total = zero;
        for (neg, (offset, counts)) in [(false, positive), (true, negative)] {
            for (pos, &n) in counts.iter().enumerate() {
                if n == 0. {
                    continue;
                }
                let i = i32::try_from(pos)
                    .ok()
                    .and_then(|p| offset.checked_add(p))
                    .filter(|&i| i < i32::MAX)
                    .ok_or_else(|| evaluation("exponential histogram bucket index overflow"))?;
                let key = if neg {
                    Bucket::Negative(Reverse(i))
                } else {
                    Bucket::Positive(i)
                };
                let (lo, hi) = layout.bounds(key);
                if !valid(n) || lo >= hi {
                    return Err(evaluation("invalid exponential histogram bucket"));
                }
                buckets.insert(key, n);
                total += n;
            }
        }
        if total != count {
            return Err(evaluation(
                "exponential histogram count does not match buckets",
            ));
        }
        Ok(Self {
            layout,
            count,
            sum,
            buckets,
        })
    }

    pub(super) fn json(&self, timestamp_ms: i64) -> Value {
        let buckets = self
            .buckets
            .iter()
            .filter(|(_, n)| **n != 0.)
            .map(|(&key, &n)| {
                let (lo, hi) = self.layout.bounds(key);
                let rule = match key {
                    Bucket::Negative(_) => 1,
                    Bucket::Zero => 3,
                    Bucket::Positive(_) => 0,
                };
                json!([rule, sample_value(lo), sample_value(hi), sample_value(n)])
            })
            .collect::<Vec<_>>();
        json!([timestamp_ms as f64 / 1000., {"count":sample_value(self.count),
            "sum":sample_value(self.sum.unwrap_or(f64::NAN)), "buckets":buckets}])
    }

    fn bounds(&self, key: Bucket) -> (f64, f64) {
        let (mut lo, mut hi) = self.layout.bounds(key);
        if key == Bucket::Zero {
            let negative = matches!(
                self.buckets.first_key_value(),
                Some((Bucket::Negative(_), _))
            );
            let positive = matches!(
                self.buckets.last_key_value(),
                Some((Bucket::Positive(_), _))
            );
            if positive && !negative {
                lo = 0.;
            }
            if negative && !positive {
                hi = 0.;
            }
        }
        (lo, hi)
    }

    pub(super) fn quantile(&self, q: f64) -> f64 {
        if q < 0. {
            return f64::NEG_INFINITY;
        }
        if q > 1. {
            return f64::INFINITY;
        }
        if self.count == 0. || q.is_nan() {
            return f64::NAN;
        }
        let rank = q * self.count;
        let mut total = 0.;
        for (&key, &n) in &self.buckets {
            if n <= 0. {
                continue;
            }
            if total + n >= rank
                || q == 1.
                    && self
                        .buckets
                        .last_key_value()
                        .is_some_and(|(k, _)| *k == key)
            {
                let (lo, hi) = self.bounds(key);
                let t = ((rank - total) / n).clamp(0., 1.);
                if t == 0. {
                    return lo;
                }
                if t == 1. {
                    return hi;
                }
                if key == Bucket::Zero || lo == 0. || hi == 0. {
                    return lo + t * (hi - lo);
                }
                let a = lo.abs().log2();
                let b = hi.abs().log2();
                return (a + t * (b - a)).exp2().copysign(lo);
            }
            total += n;
        }
        f64::NAN
    }

    fn below(&self, x: f64) -> f64 {
        let mut total = 0.;
        for (&key, &n) in &self.buckets {
            let (lo, hi) = self.bounds(key);
            if x >= hi {
                total += n;
                continue;
            }
            if x <= lo {
                break;
            }
            let t = if key == Bucket::Zero || lo == 0. || hi == 0. {
                (x - lo) / (hi - lo)
            } else {
                let a = lo.abs().log2();
                (x.abs().log2() - a) / (hi.abs().log2() - a)
            };
            total += n * t;
            break;
        }
        total
    }

    fn fraction(&self, lower: f64, upper: f64) -> f64 {
        if self.count == 0. || lower.is_nan() || upper.is_nan() {
            return f64::NAN;
        }
        if lower >= upper {
            return 0.;
        }
        (self.below(upper) - self.below(lower)) / self.count
    }

    fn empty(layout: Layout) -> Self {
        Self {
            layout,
            sum: Some(0.),
            count: 0.,
            buckets: BTreeMap::new(),
        }
    }

    fn accumulate(&mut self, other: &Self, factor: f64) {
        self.count += other.count * factor;
        self.sum = self.sum.zip(other.sum).map(|(x, y)| x + y * factor);
        for (&key, &n) in &other.buckets {
            let key = self.layout.project(other.layout, key);
            *self.buckets.entry(key).or_default() += factor * n;
        }
    }

    pub(super) fn scale(&mut self, factor: f64) {
        self.count *= factor;
        self.sum = self.sum.map(|s| s * factor);
        self.buckets.retain(|_, n| {
            *n *= factor;
            *n != 0.
        });
    }

    fn common<'a>(histograms: impl Iterator<Item = &'a Self> + Clone) -> Layout {
        let mut layout = Layout {
            scale: 20,
            threshold: 0.,
        };
        for h in histograms.clone() {
            layout.scale = layout.scale.min(h.layout.scale);
            layout.threshold = layout.threshold.max(h.layout.threshold);
        }
        // A larger zero region must swallow whole populated buckets. If its
        // edge cuts a bucket, widen to the next boundary at the common scale.
        if layout.threshold > 0. {
            for h in histograms {
                if h.layout.threshold == layout.threshold {
                    continue;
                }
                for &key in h.buckets.keys() {
                    let i = match layout.project(h.layout, key) {
                        Bucket::Zero => continue,
                        Bucket::Positive(i) | Bucket::Negative(Reverse(i)) => i,
                    };
                    if layout.edge(i) < layout.threshold {
                        layout.threshold = layout.edge(i + 1);
                    }
                }
            }
        }
        layout
    }

    fn reset_after(&self, before: &Self) -> bool {
        if self.count < before.count
            || self.layout.scale > before.layout.scale
            || self.layout.threshold < before.layout.threshold
        {
            return true;
        }
        let mut previous = Self::empty(self.layout);
        previous.accumulate(before, 1.);
        previous
            .buckets
            .iter()
            .any(|(k, n)| self.buckets.get(k).copied().unwrap_or(0.) < *n)
    }
}

impl Context<'_> {
    pub(super) fn charge_histogram(&mut self, h: &NativeHistogram) -> Result<(), PromqlError> {
        self.charge(h.buckets.len() + 1)?;
        self.budget.temporary(h.bytes())
    }

    pub(super) fn combine_histograms(
        &mut self,
        values: &[Arc<NativeHistogram>],
        average: bool,
    ) -> Result<Arc<NativeHistogram>, PromqlError> {
        for h in values {
            self.charge_histogram(h)?;
        }
        let layout = NativeHistogram::common(values.iter().map(Arc::as_ref));
        let mut result = NativeHistogram::empty(layout);
        for h in values {
            result.accumulate(h, 1.);
        }
        if average {
            result.scale(1. / values.len() as f64);
        }
        Ok(Arc::new(result))
    }

    pub(super) fn histogram_change(
        &mut self,
        values: &[HistogramSample],
        end: i64,
        range: i64,
        name: &str,
    ) -> Result<Option<Arc<NativeHistogram>>, PromqlError> {
        if values.len() < 2 {
            return Ok(None);
        }
        let instant = matches!(name, "irate" | "idelta");
        let counter = !matches!(name, "delta" | "idelta");
        let values = if instant {
            &values[values.len() - 2..]
        } else {
            values
        };
        for point in values {
            self.charge_histogram(&point.histogram)?;
        }
        let first = &values[0];
        let last = &values[values.len() - 1];
        let layout = NativeHistogram::common(values.iter().map(|p| p.histogram.as_ref()));
        let mut result = NativeHistogram::empty(layout);
        result.accumulate(&last.histogram, 1.);
        result.accumulate(&first.histogram, -1.);
        if counter {
            for pair in values.windows(2) {
                if pair[1].histogram.reset_after(&pair[0].histogram) {
                    result.accumulate(&pair[0].histogram, 1.);
                }
            }
        }
        let factor = if instant {
            if counter {
                1000. / (last.timestamp_ms - first.timestamp_ms) as f64
            } else {
                1.
            }
        } else {
            let sample = |p: &HistogramSample| Sample {
                timestamp_ms: p.timestamp_ms,
                value: p.histogram.count,
            };
            extrapolation_factor(
                &sample(first),
                &sample(last),
                values.len(),
                result.count,
                (end - range, end),
                counter,
                name == "rate",
            )
        };
        result.scale(factor);
        Ok(Some(Arc::new(result)))
    }
}

use super::{
    EvalSample, EvalValue, LabelModifier, Labels, grouping_labels, label_bytes, unique_eval_points,
};

pub(super) enum RangeValue {
    Float(f64),
    Histogram(Arc<NativeHistogram>),
}

impl Context<'_> {
    pub(super) fn histogram_stat(
        &mut self,
        name: &str,
        mut points: Vec<EvalSample>,
        bounds: Option<(f64, f64)>,
    ) -> Result<EvalValue, PromqlError> {
        self.charge(points.len())?;
        points.retain(|p| p.histogram.is_some());
        for point in &mut points {
            let h = point.histogram.take().unwrap();
            let sum = h.sum.unwrap_or(f64::NAN);
            point.sample.value = match name {
                "histogram_count" => h.count,
                "histogram_sum" => sum,
                "histogram_avg" => sum / h.count,
                "histogram_fraction" => {
                    self.charge(h.buckets.len() * 2)?;
                    let (lo, hi) = bounds.ok_or_else(|| evaluation("missing fraction bounds"))?;
                    h.fraction(lo, hi)
                }
                _ => return Err(evaluation("unexpected histogram operation")),
            };
            point.sample.timestamp_ms = self.timestamp_ms;
            self.remove_name(point)?;
        }
        unique_eval_points(&points)?;
        Ok(EvalValue::Vector(points))
    }

    pub(super) fn aggregate_native(
        &mut self,
        op: &str,
        points: Vec<EvalSample>,
        modifier: Option<&LabelModifier>,
    ) -> Result<EvalValue, PromqlError> {
        #[derive(Default)]
        struct Group {
            floats: Vec<f64>,
            histograms: Vec<Arc<NativeHistogram>>,
        }
        let mut groups = BTreeMap::<Labels, Group>::new();
        for point in points {
            let labels = grouping_labels(&point.labels, modifier, false);
            let entry = groups.entry(labels);
            if let std::collections::btree_map::Entry::Vacant(v) = &entry {
                self.budget.temporary(
                    label_bytes(v.key()) + size_of::<Group>() + size_of::<EvalSample>(),
                )?;
            }
            let group = entry.or_default();
            self.budget.temporary(size_of::<f64>())?;
            if let Some(h) = point.histogram {
                group.histograms.push(h);
            } else {
                group.floats.push(point.sample.value);
            }
        }
        let mut out = Vec::with_capacity(groups.len());
        for (labels, group) in groups {
            // A group cannot sum floats with histograms. Other groups survive.
            let (value, histogram) = if group.histograms.is_empty() {
                (super::aggregate(op, &group.floats), None)
            } else if group.floats.is_empty() {
                (
                    f64::NAN,
                    Some(self.combine_histograms(&group.histograms, op == "avg")?),
                )
            } else {
                continue;
            };
            out.push(EvalSample {
                labels: Arc::new(labels),
                sample: Sample {
                    timestamp_ms: self.timestamp_ms,
                    value,
                },
                histogram,
                series_idx: None,
            });
        }
        Ok(EvalValue::Vector(out))
    }

    pub(super) fn native_range(
        &mut self,
        name: &str,
        series: &super::EvalSeries,
        end: i64,
        range: i64,
    ) -> Result<Option<RangeValue>, PromqlError> {
        use RangeValue::{Float, Histogram};
        let hs = &series.histograms;
        let floats = &series.samples;
        let last = hs.last().unwrap();
        // Instant changes use only the two newest samples, even if a
        // different type occurred earlier in the selection window.
        if matches!(name, "irate" | "idelta")
            && let Some(f) = floats.last()
        {
            if floats.len() >= 2 && floats[floats.len() - 2].timestamp_ms > last.timestamp_ms {
                return Ok(super::range_function(name, floats, end, range).map(Float));
            }
            if hs.len() < 2 || hs[hs.len() - 2].timestamp_ms < f.timestamp_ms {
                return Ok(None);
            }
        }
        let result = match name {
            "count_over_time" => Float((hs.len() + floats.len()) as f64),
            "present_over_time" => Float(1.),
            "last_over_time" => match floats.last() {
                Some(f) if f.timestamp_ms > last.timestamp_ms => Float(f.value),
                _ => Histogram(last.histogram.clone()),
            },
            "sum_over_time" | "avg_over_time" if floats.is_empty() => {
                self.budget
                    .temporary(hs.len() * size_of::<Arc<NativeHistogram>>())?;
                let values: Vec<_> = hs.iter().map(|p| p.histogram.clone()).collect();
                Histogram(self.combine_histograms(&values, name == "avg_over_time")?)
            }
            "rate" | "increase" | "delta" if !floats.is_empty() => return Ok(None),
            "rate" | "increase" | "irate" | "delta" | "idelta" => {
                let Some(h) = self.histogram_change(hs, end, range, name)? else {
                    return Ok(None);
                };
                Histogram(h)
            }
            "changes" | "resets" => {
                let mut i = 0;
                let mut j = 0;
                let mut previous_hist = None;
                let mut changes = 0;
                while i < hs.len() || j < floats.len() {
                    let hist = i < hs.len()
                        && (j == floats.len() || hs[i].timestamp_ms < floats[j].timestamp_ms);
                    if hist {
                        self.charge_histogram(&hs[i].histogram)?;
                    }
                    if let Some(prev) = previous_hist {
                        let changed = if hist != prev {
                            true
                        } else if hist {
                            let a = &hs[i - 1].histogram;
                            let b = &hs[i].histogram;
                            if name == "resets" {
                                b.reset_after(a)
                            } else {
                                a != b
                            }
                        } else {
                            let a = floats[j - 1].value;
                            let b = floats[j].value;
                            if name == "resets" {
                                b < a
                            } else {
                                a != b && !(a.is_nan() && b.is_nan())
                            }
                        };
                        changes += usize::from(changed);
                    }
                    previous_hist = Some(hist);
                    if hist {
                        i += 1;
                    } else {
                        j += 1;
                    }
                }
                Float(changes as f64)
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }
}
