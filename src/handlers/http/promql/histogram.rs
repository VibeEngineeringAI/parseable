// SPDX-License-Identifier: AGPL-3.0-or-later

//! Read-time views of cumulative OTLP explicit histograms. Keep the stored
//! metric name intact. The same suffixes and bounds drive discovery and scans.

use arrow_array::{Array, ArrayRef, BooleanArray, LargeListArray, ListArray, RecordBatch};

use super::{ApiError, NumericColumn, QueryPlan, find_numeric_column, promql, sql_string};

const COUNT: &str = "data_point_count";
const SUM: &str = "data_point_sum";
const COUNTS: &str = "data_point_bucket_counts";
pub(super) const BOUNDS: &str = "data_point_explicit_bounds";

pub(super) fn predicate(name: &str, schema: &arrow_schema::Schema) -> String {
    let exact = format!(r#""metric_name" = {}"#, sql_string(name));
    let Some(base) = ["_count", "_sum", "_bucket"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
    else {
        return exact;
    };
    if schema.field_with_name(COUNT).is_err() || schema.field_with_name("metric_type").is_err() {
        return exact;
    }
    format!(
        r#"({exact} OR ("metric_type" = 'histogram' AND "metric_name" = {}))"#,
        sql_string(base)
    )
}

fn wants(plan: &QueryPlan, suffix: &str) -> bool {
    plan.selectors()
        .iter()
        .any(|s| s.metric.as_ref().is_none_or(|name| name.ends_with(suffix)))
}

pub(super) fn projection(plan: &QueryPlan) -> Vec<&'static str> {
    let mut columns = vec![
        "metric_name",
        "metric_type",
        "aggregation_temporality",
        "data_point_flags",
        "time_unix_nano",
        "data_point_value",
        COUNT,
        SUM,
        "data_point_scale",
        "data_point_zero_count",
        "data_point_zero_threshold",
        "positive_bucket_count",
        "positive_offset",
        "negative_bucket_count",
        "negative_offset",
    ];
    if wants(plan, "_bucket") {
        columns.extend([COUNTS, BOUNDS]);
    }
    columns
}

fn list(batch: &RecordBatch, name: &str, row: usize) -> Result<Option<ArrayRef>, ApiError> {
    let Some(column) = batch.column_by_name(name).filter(|a| !a.is_null(row)) else {
        return Ok(None);
    };
    if let Some(list) = column.as_any().downcast_ref::<ListArray>() {
        return Ok(Some(list.value(row)));
    }
    if let Some(list) = column.as_any().downcast_ref::<LargeListArray>() {
        return Ok(Some(list.value(row)));
    }
    Err(ApiError::execution(
        "expected a numeric list in OTLP histogram",
    ))
}

fn malformed() -> ApiError {
    ApiError::execution("invalid OTLP histogram bounds or bucket counts")
}

fn count(v: f64) -> bool {
    v >= 0. && v.fract() == 0.
}

fn le(value: f64) -> String {
    if value.fract() == 0. {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

pub(super) struct Histogram<'a> {
    batch: &'a RecordBatch,
    counts: Option<NumericColumn<'a>>,
    sums: Option<NumericColumn<'a>>,
    has_sum: Option<&'a BooleanArray>,
    emit_count: bool,
    emit_sum: bool,
    buckets: bool,
    discovery: bool,
    name: String,
}

impl<'a> Histogram<'a> {
    pub(super) fn new(batch: &'a RecordBatch, plan: Option<&QueryPlan>) -> Self {
        Self {
            batch,
            counts: find_numeric_column(batch, COUNT),
            sums: find_numeric_column(batch, SUM),
            has_sum: batch
                .column_by_name(SUM)
                .and_then(|a| a.as_any().downcast_ref()),
            emit_count: plan.is_none_or(|plan| wants(plan, "_count")),
            emit_sum: plan.is_none_or(|plan| wants(plan, "_sum")),
            buckets: plan.is_none_or(|plan| wants(plan, "_bucket")),
            discovery: plan.is_none(),
            name: String::new(),
        }
    }

    pub(super) fn visit(
        &mut self,
        row: usize,
        base: &str,
        stale: bool,
        mut emit: impl FnMut(&str, Option<String>, Option<f64>) -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        self.name.clear();
        self.name.push_str(base);
        // Buckets still need the total for validation and the +Inf sample.
        let total = if self.emit_count || self.buckets {
            self.counts
                .as_ref()
                .and_then(|c| c.value_at(row))
                .filter(|v| count(*v))
        } else {
            None
        };
        if self.emit_count {
            self.name.push_str("_count");
            emit(&self.name, None, total)?;
        }
        if self.emit_sum {
            let sum = self.sums.as_ref().and_then(|c| c.value_at(row));
            if sum.is_some()
                || self
                    .has_sum
                    .is_some_and(|a| a.is_valid(row) && a.value(row))
                || stale
            {
                self.name.truncate(base.len());
                self.name.push_str("_sum");
                emit(&self.name, None, sum)?;
            }
        }
        if !self.buckets {
            return Ok(());
        }
        self.name.truncate(base.len());
        self.name.push_str("_bucket");
        let bounds = list(self.batch, BOUNDS, row)?;
        let counts = list(self.batch, COUNTS, row)?;
        let n = bounds.as_ref().map_or(0, |a| a.len());
        if n >= promql::MAX_SERIES {
            return Err(ApiError::execution("histogram exceeds series limit"));
        }
        let sizes = counts.as_ref().map_or(0, |a| a.len());
        let validate = !self.discovery && !stale;
        if validate && sizes != n + 1 && !(n == 0 && sizes == 0) {
            return Err(malformed());
        }
        let bounds = bounds.as_deref().and_then(NumericColumn::from_array);
        let counts = counts.as_deref().and_then(NumericColumn::from_array);
        let mut previous = f64::NEG_INFINITY;
        let mut running = 0.;
        for i in 0..=n {
            if validate && sizes > 0 {
                running += counts
                    .as_ref()
                    .and_then(|c| c.value_at(i))
                    .filter(|v| count(*v))
                    .ok_or_else(malformed)?;
            }
            if i == n {
                if validate && sizes > 0 && total != Some(running) {
                    return Err(malformed());
                }
                emit(&self.name, Some("+Inf".into()), total)?;
            } else {
                let bound = bounds
                    .as_ref()
                    .and_then(|b| b.value_at(i))
                    .filter(|v| *v > previous)
                    .ok_or_else(malformed)?;
                previous = bound;
                emit(&self.name, Some(le(bound)), Some(running))?;
            }
        }
        Ok(())
    }
}

/// Read native buckets only after label matching. Older datasets omitted the
/// zero threshold, so the only recoverable default for those rows is zero.
pub(super) fn native(
    batch: &RecordBatch,
    row: usize,
    budget: &mut promql::ExecutionBudget,
) -> Result<promql::NativeHistogram, ApiError> {
    let invalid = || ApiError::execution("invalid OTLP exponential histogram");
    let number = |name: &str| -> Result<Option<f64>, ApiError> {
        if batch.column_by_name(name).is_none_or(|c| c.is_null(row)) {
            return Ok(None);
        }
        find_numeric_column(batch, name)
            .and_then(|c| c.value_at(row))
            .map(Some)
            .ok_or_else(invalid)
    };
    let integer = |name: &str| -> Result<i32, ApiError> {
        let n = number(name)?.ok_or_else(invalid)?;
        if n != f64::from(n as i32) {
            return Err(invalid());
        }
        Ok(n as i32)
    };
    let pos = list(batch, "positive_bucket_count", row)?;
    let neg = list(batch, "negative_bucket_count", row)?;
    let len = pos
        .as_ref()
        .map_or(0, |a| a.len())
        .saturating_add(neg.as_ref().map_or(0, |a| a.len()));
    let bytes = promql::NativeHistogram::estimated_bytes(len.saturating_add(1));
    budget.charge_state(bytes.saturating_add(len.saturating_mul(size_of::<f64>())))?;
    let decode = |array: Option<ArrayRef>, offset: &str| -> Result<(i32, Vec<f64>), ApiError> {
        let Some(array) = array.filter(|a| !a.is_empty()) else {
            return Ok((0, Vec::new()));
        };
        let column = NumericColumn::from_array(array.as_ref()).ok_or_else(invalid)?;
        let mut counts = Vec::with_capacity(array.len());
        for i in 0..array.len() {
            if i % 1024 == 0 {
                budget.check()?;
            }
            counts.push(column.value_at(i).ok_or_else(invalid)?);
        }
        Ok((integer(offset)?, counts))
    };
    let (po, positive) = decode(pos, "positive_offset")?;
    let (no, negative) = decode(neg, "negative_offset")?;
    let histogram = promql::NativeHistogram::from_otlp(
        integer("data_point_scale")?,
        number("data_point_zero_threshold")?.unwrap_or(0.),
        number("data_point_zero_count")?.ok_or_else(invalid)?,
        number(COUNT)?.ok_or_else(invalid)?,
        number(SUM)?,
        (po, &positive),
        (no, &negative),
    )?;
    Ok(histogram)
}
