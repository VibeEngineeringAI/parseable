// SPDX-License-Identifier: AGPL-3.0-or-later

use chrono::{DateTime, Datelike, Timelike, Utc};

use super::{
    CompensatedSum, Context, EvalSample, EvalValue, Expr, Labels, MatchOp, PromqlError, Sample,
    evaluation, label_bytes, unique_eval_points,
};
use std::sync::Arc;

impl Context<'_> {
    pub(super) fn singleton(
        &mut self,
        labels: Labels,
        value: f64,
    ) -> Result<EvalValue, PromqlError> {
        self.budget
            .temporary(size_of::<EvalSample>() + label_bytes(&labels))?;
        Ok(EvalValue::Vector(vec![EvalSample {
            histogram: None,
            labels: Arc::new(labels),
            sample: Sample {
                timestamp_ms: self.timestamp_ms,
                value,
            },
            series_idx: None,
        }]))
    }

    pub(super) fn absent(
        &mut self,
        mut expr: &Expr,
        empty: bool,
    ) -> Result<EvalValue, PromqlError> {
        if !empty {
            return Ok(EvalValue::Vector(Vec::new()));
        }
        while let Expr::Paren(p) = expr {
            expr = &p.expr;
        }
        let selector = match expr {
            Expr::VectorSelector(v) => v,
            Expr::MatrixSelector(m) => &m.vs,
            _ => return self.singleton(Labels::new(), 1.),
        };
        let matchers = &selector.matchers.matchers;
        self.charge(matchers.len())?;
        // Only a single equality matcher identifies a label on an absent series.
        let mut equal = std::collections::BTreeMap::new();
        for matcher in matchers {
            if matcher.name != "__name__" {
                let value = (matches!(matcher.op, MatchOp::Equal) && !matcher.value.is_empty())
                    .then_some(matcher.value.as_str());
                equal
                    .entry(matcher.name.as_str())
                    .and_modify(|v| *v = None)
                    .or_insert(value);
            }
        }
        let labels = equal
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
            .collect();
        self.singleton(labels, 1.)
    }

    pub(super) fn transform(
        &mut self,
        mut points: Vec<EvalSample>,
        name: &str,
        parameter: Option<f64>,
        upper: Option<f64>,
    ) -> Result<EvalValue, PromqlError> {
        self.charge(points.len())?;
        if name != "timestamp" {
            points.retain(|p| p.histogram.is_none());
        }
        if name == "clamp" && upper < parameter {
            return Ok(EvalValue::Vector(Vec::new()));
        }
        for point in &mut points {
            point.histogram = None;
            let x = point.sample.value;
            point.sample.value = match name {
                "timestamp" => point.sample.timestamp_ms as f64 / 1000.,
                "abs" => x.abs(),
                "ceil" => x.ceil(),
                "floor" => x.floor(),
                "sqrt" => x.sqrt(),
                "exp" => x.exp(),
                "ln" => x.ln(),
                "log2" => x.log2(),
                "log10" => x.log10(),
                "clamp" | "clamp_min" | "clamp_max" => {
                    let limit = parameter.ok_or_else(|| evaluation("expected clamp bound"))?;
                    let (min, max) = match name {
                        "clamp_min" => (limit, f64::INFINITY),
                        "clamp_max" => (f64::NEG_INFINITY, limit),
                        _ => (
                            limit,
                            upper.ok_or_else(|| evaluation("expected upper bound"))?,
                        ),
                    };
                    if min.is_nan() || max.is_nan() {
                        f64::NAN
                    } else {
                        x.clamp(min, max)
                    }
                }
                "round" => {
                    // PromQL rounds ties towards positive infinity.
                    let inverse = 1. / parameter.unwrap_or(1.);
                    (x * inverse + 0.5).floor() / inverse
                }
                "sgn" if x == 0. => 0.,
                "sgn" => x.signum(),
                "deg" => x.to_degrees(),
                "rad" => x.to_radians(),
                "acos" => x.acos(),
                "acosh" => x.acosh(),
                "asin" => x.asin(),
                "asinh" => x.asinh(),
                "atan" => x.atan(),
                "atanh" => x.atanh(),
                "cos" => x.cos(),
                "cosh" => x.cosh(),
                "sin" => x.sin(),
                "sinh" => x.sinh(),
                "tan" => x.tan(),
                "tanh" => x.tanh(),
                _ => calendar(name, x)?,
            };
            self.remove_name(point)?;
            point.sample.timestamp_ms = self.timestamp_ms;
        }
        unique_eval_points(&points)?;
        Ok(EvalValue::Vector(points))
    }
}

pub(super) fn calendar(name: &str, seconds: f64) -> Result<f64, PromqlError> {
    let Some(dt) =
        DateTime::<Utc>::from_timestamp(seconds as i64, 0).filter(|_| seconds.is_finite())
    else {
        return Ok(f64::NAN);
    };
    Ok(match name {
        "year" => dt.year() as f64,
        "month" => dt.month() as f64,
        "day_of_month" => dt.day() as f64,
        "day_of_week" => dt.weekday().num_days_from_sunday() as f64,
        "day_of_year" => dt.ordinal() as f64,
        "days_in_month" => dt.date_naive().num_days_in_month() as f64,
        "hour" => dt.hour() as f64,
        "minute" => dt.minute() as f64,
        _ => return Err(evaluation("function requires range vector")),
    })
}

// Subtract the first timestamp before converting to seconds to preserve
// millisecond differences on modern Unix timestamps.
pub(super) fn regression(samples: &[Sample], now: i64, horizon: Option<f64>) -> Option<f64> {
    if samples.len() < 2 {
        return None;
    }
    let first = &samples[0];
    let mut constant = true;
    let mut x = CompensatedSum::default();
    let mut y = CompensatedSum::default();
    let mut xy = CompensatedSum::default();
    let mut xx = CompensatedSum::default();
    for sample in samples {
        constant &= sample.value == first.value;
        let t = (i128::from(sample.timestamp_ms) - i128::from(first.timestamp_ms)) as f64 / 1000.;
        x.add(t);
        y.add(sample.value);
        xy.add(t * sample.value);
        xx.add(t * t);
    }
    if constant {
        return Some(if !first.value.is_finite() {
            f64::NAN
        } else {
            horizon.map_or(0., |h| first.value + 0. * h)
        });
    }
    let n = samples.len() as f64;
    let mean_x = x.total() / n;
    let slope = (xy.total() - mean_x * y.total()) / (xx.total() - mean_x * x.total());
    Some(horizon.map_or(slope, |h| {
        let elapsed = (i128::from(now) - i128::from(first.timestamp_ms)) as f64 / 1000.;
        y.total() / n + slope * (elapsed + h - mean_x)
    }))
}
