// SPDX-License-Identifier: AGPL-3.0-or-later

use promql_parser::parser::{Expr, LabelModifier};

use super::{Labels, PromqlError, grouping_labels, sample_value};

// Only count_values accepts a string parameter. Prometheus 3 supports
// arbitrary non-empty UTF-8 label names, including dotted OTLP names.
pub(super) fn value_label(mut expr: &Expr) -> Result<&str, PromqlError> {
    while let Expr::Paren(paren) = expr {
        expr = &paren.expr;
    }
    match expr {
        Expr::StringLiteral(name) if !name.val.is_empty() => Ok(&name.val),
        _ => Err(PromqlError::Invalid(
            "count_values requires a non-empty label name".into(),
        )),
    }
}

pub(super) fn count_labels(
    labels: &Labels,
    modifier: Option<&LabelModifier>,
    name: &str,
    value: f64,
) -> Labels {
    // The destination replaces any old value before grouping. It is implicitly
    // in 'by', but 'without' can explicitly discard it.
    let mut result = grouping_labels(labels, modifier, false);
    if !matches!(modifier, Some(LabelModifier::Exclude(excluded))
        if name == "__name__" || excluded.labels.iter().any(|label| label == name))
    {
        result.insert(name.to_owned(), sample_value(value));
    }
    result
}

// Sort owned groups/windows in place. Prometheus orders ordinary NaNs before
// numbers for quantiles. Stale samples have already been filtered out.
pub(super) fn quantile<T>(q: f64, values: &mut [T], value: impl Fn(&T) -> f64) -> f64 {
    if values.is_empty() || q.is_nan() {
        return f64::NAN;
    }
    if q < 0.0 {
        return f64::NEG_INFINITY;
    }
    if q > 1.0 {
        return f64::INFINITY;
    }
    values.sort_unstable_by(|a, b| {
        let (a, b) = (value(a), value(b));
        a.partial_cmp(&b)
            .unwrap_or_else(|| b.is_nan().cmp(&a.is_nan()))
    });
    let rank = q * (values.len() - 1) as f64;
    let lower = rank as usize;
    let upper = (lower + 1).min(values.len() - 1);
    let weight = rank - lower as f64;
    value(&values[lower]) * (1.0 - weight) + value(&values[upper]) * weight
}
