// SPDX-License-Identifier: AGPL-3.0-or-later

//! A bounded PromQL evaluator for float and native histogram samples.
//!
//! Parsing uses the independent `promql-parser` crate. Unsupported language
//! features are rejected during planning, before any storage query is issued.
//! All timestamps at this boundary are Unix milliseconds. Callers must load
//! each selector’s inclusive `sample_bounds()` for the requested evaluation grid.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use promql_parser::{
    label::{MatchOp, Matcher},
    parser::{self, Expr, LabelModifier, VectorMatchCardinality, VectorSelector},
};
use serde_json::{Value, json};
use thiserror::Error;

mod budget;
#[cfg(test)]
mod delivery_test;
mod histogram;
mod labels;
mod matching;
mod math;
mod native;
pub mod partition;
pub mod shard;
pub use native::{HistogramSample, NativeHistogram};
mod ranking;
mod rolling;
mod spill;
mod statistics;
mod subquery;
mod time;

use budget::label_bytes;
pub use budget::{CancelOnDrop, ExecutionBudget, MAX_SCAN_BYTES};
pub use rolling::{
    MAX_ROLLING_SAMPLES, RollingPlan,
    distributed::{MAX_RANK_WORKERS, RankWorker, WorkerStats, serve_rank_worker},
};
pub use spill::{RollingInput, Spill};

// promql-parser owns the argument and result types. Keep the supported subset
// explicit and check the editor's capability list against it in the crate tests.
const FUNCTIONS: &[&str] = &[
    "rate",
    "increase",
    "delta",
    "irate",
    "idelta",
    "sum_over_time",
    "avg_over_time",
    "count_over_time",
    "min_over_time",
    "max_over_time",
    "last_over_time",
    "present_over_time",
    "changes",
    "resets",
    "abs",
    "ceil",
    "floor",
    "sqrt",
    "exp",
    "ln",
    "log2",
    "log10",
    "timestamp",
    "scalar",
    "vector",
    "time",
    "sort",
    "sort_desc",
    "histogram_quantile",
    "histogram_count",
    "histogram_sum",
    "histogram_avg",
    "histogram_fraction",
    "quantile_over_time",
    "stddev_over_time",
    "label_join",
    "label_replace",
    "absent",
    "absent_over_time",
    "clamp",
    "clamp_min",
    "clamp_max",
    "round",
    "sgn",
    "deriv",
    "predict_linear",
    "year",
    "month",
    "day_of_month",
    "day_of_week",
    "day_of_year",
    "days_in_month",
    "hour",
    "minute",
    "pi",
    "deg",
    "rad",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atanh",
    "cos",
    "cosh",
    "sin",
    "sinh",
    "tan",
    "tanh",
    "stdvar_over_time",
];
const AGGREGATIONS: &[&str] = &[
    "sum",
    "avg",
    "count",
    "min",
    "max",
    "group",
    "stddev",
    "stdvar",
    "topk",
    "bottomk",
    "quantile",
    "count_values",
];

pub const DEFAULT_LOOKBACK_MS: i64 = 300_000;
pub const MAX_INPUT_SAMPLES: usize = 250_000;
pub const MAX_SERIES: usize = 10_000;
pub const MAX_STEPS: usize = 11_000;
pub const MAX_OUTPUT_SAMPLES: usize = 250_000;
const MAX_WORK: usize = 20_000_000;
const MAX_QUERY_BYTES: usize = 4096;
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 256;
// Prometheus's stale NaN is distinct from an ordinary NaN sample.
pub const STALE_NAN_BITS: u64 = 0x7ff0000000000002;

pub type Labels = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub timestamp_ms: i64,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    pub labels: Labels,
    /// Both sample lists are strictly ordered and cannot share timestamps.
    pub samples: Vec<Sample>,
    pub histograms: Vec<HistogramSample>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstantSample {
    pub labels: Labels,
    /// Carries the evaluation time. The numeric value is NaN for a histogram.
    pub sample: Sample,
    pub histogram: Option<Arc<NativeHistogram>>,
}

#[derive(Clone, Debug)]
pub struct Selector {
    pub metric: Option<String>,
    pub matchers: Vec<Matcher>,
    time: time::SelectorTime,
    grids: Vec<time::Grid>,
}

impl Selector {
    pub fn matches(&self, labels: &Labels) -> bool {
        self.metric
            .as_ref()
            .is_none_or(|metric| labels.get("__name__").is_some_and(|name| name == metric))
            && self.matchers.iter().all(|matcher| {
                matcher.is_match(labels.get(&matcher.name).map_or("", String::as_str))
            })
    }

    /// Matches against a borrowed metric name and canonically key-sorted
    /// `(key, value)` label pairs (excluding `"__name__"`), avoiding `Labels`
    /// allocation during row grouping.
    pub fn matches_borrowed(
        &self,
        metric_name: &str,
        sorted_labels: &[(&str, Cow<'_, str>)],
    ) -> bool {
        self.metric
            .as_ref()
            .is_none_or(|metric| metric == metric_name)
            && self.matchers.iter().all(|matcher| {
                let value = if matcher.name == "__name__" {
                    metric_name
                } else {
                    sorted_labels
                        .binary_search_by_key(&matcher.name.as_str(), |(k, _)| *k)
                        .map_or("", |idx| sorted_labels[idx].1.as_ref())
                };
                matcher.is_match(value)
            })
    }
}

#[derive(Debug, Error)]
pub enum PromqlError {
    #[error("PromQL ranking worker failed or returned incomplete data")]
    Worker,
    #[error("PromQL query cancelled")]
    Cancelled,
    #[error("invalid PromQL: {0}")]
    Invalid(String),
    #[error("unsupported PromQL feature: {0}")]
    Unsupported(String),
    #[error("PromQL query limit exceeded: {0}")]
    Limit(String),
    #[error("PromQL evaluation failed: {0}")]
    Evaluation(String),
}

const _: () = assert!(std::mem::size_of::<PromqlError>() <= 32);

#[derive(Debug)]
pub struct QueryPlan {
    // The AST stays at a stable address when the plan moves into a worker.
    // Selector and call addresses are identity keys only and are never dereferenced.
    expr: Box<Expr>,
    selector_ptrs: Vec<usize>,
    label_ops: BTreeMap<usize, labels::LabelOp>,
    selectors: Vec<Selector>,
    history_ms: i64,
}

impl QueryPlan {
    pub fn parse(query: &str) -> Result<Self, PromqlError> {
        if query.is_empty() {
            return Err(PromqlError::Invalid("query must not be empty".into()));
        }
        if query.len() > MAX_QUERY_BYTES {
            return Err(limit("query exceeds 4096 bytes"));
        }
        // Protect the parser itself from deeply nested untrusted expressions.
        let mut depth = 0usize;
        let mut quote = None;
        let mut escaped = false;
        let mut comment = false;
        for c in query.chars() {
            if comment {
                if c == '\n' {
                    comment = false;
                }
                continue;
            }
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q != '`' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '#' => comment = true,
                '"' | '\'' | '`' => quote = Some(c),
                '(' | '[' | '{' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(limit("expression nesting exceeds 64"));
                    }
                }
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let expr = parser::parse(query).map_err(PromqlError::Invalid)?;
        let mut plan = Self {
            expr: Box::new(expr),
            selector_ptrs: Vec::new(),
            label_ops: BTreeMap::new(),
            selectors: Vec::new(),
            history_ms: DEFAULT_LOOKBACK_MS,
        };
        let mut count = 0;
        validate_expr(
            &plan.expr,
            &mut plan.selectors,
            &mut plan.selector_ptrs,
            &mut plan.history_ms,
            &mut plan.label_ops,
            0,
            &mut count,
        )?;
        Ok(plan)
    }

    pub fn is_instant_vector(&self) -> bool {
        self.expr.value_type() == promql_parser::parser::value::ValueType::Vector
    }

    pub fn selectors(&self) -> &[Selector] {
        &self.selectors
    }

    /// Maximum unshifted window, for enforcing duration limits only.
    pub fn required_history_ms(&self) -> i64 {
        self.history_ms
    }
}

fn limit(message: &str) -> PromqlError {
    PromqlError::Limit(message.into())
}
fn unsupported(message: impl Into<String>) -> PromqlError {
    PromqlError::Unsupported(message.into())
}
fn evaluation(message: &str) -> PromqlError {
    PromqlError::Evaluation(message.into())
}

fn validate_selector(
    vs: &VectorSelector,
    window_ms: i64,
    selectors: &mut Vec<Selector>,
    selector_ptrs: &mut Vec<usize>,
) -> Result<(), PromqlError> {
    if !vs.matchers.or_matchers.is_empty() {
        return Err(unsupported("OR label matchers"));
    }
    let mut matchers = vs.matchers.matchers.clone();
    for matcher in &mut matchers {
        let negative = matches!(matcher.op, MatchOp::NotRe(_));
        if matches!(matcher.op, MatchOp::Re(_) | MatchOp::NotRe(_)) {
            validate_regex_subset(&matcher.value)?;
            let build = |pattern: &str| label_regex(pattern).build();
            // Like promql-parser, retry with literal `{` escaped, since Go accepts
            // `/api/{id}` but Rust rejects it as an invalid repetition.
            let regex = build(&matcher.value)
                .or_else(|_| build(&escape_literal_braces(&matcher.value)))
                .map_err(|e| unsupported(format!("label regex: {e}")))?;
            matcher.op = if negative {
                MatchOp::NotRe(regex)
            } else {
                MatchOp::Re(regex)
            };
        }
    }
    selector_ptrs.push(std::ptr::from_ref(vs).addr());
    selectors.push(Selector {
        metric: vs.name.clone(),
        time: time::SelectorTime::new(vs, window_ms)?,
        grids: Vec::new(),
        matchers,
    });
    Ok(())
}

// Both selectors and label_replace use fully anchored RE2 expressions,
// dot-newline matching and ASCII character classes.
fn label_regex(pattern: &str) -> regex::RegexBuilder {
    let mut builder = regex::RegexBuilder::new(&format!("^(?:{})$", re2_ascii_classes(pattern)));
    builder.dot_matches_new_line(true);
    builder
}

fn re2_ascii_classes(pattern: &str) -> String {
    let mut output = String::new();
    let mut chars = pattern.chars();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        if c != '\\' {
            if c == '[' {
                in_class = true;
            }
            if c == ']' {
                in_class = false;
            }
            output.push(c);
            continue;
        }
        match chars.next() {
            Some('d') => output.push_str("[0-9]"),
            Some('D') => output.push_str("[^0-9]"),
            Some('w') => output.push_str("[A-Za-z0-9_]"),
            Some('W') => output.push_str("[^A-Za-z0-9_]"),
            Some('s') => output.push_str("[\\t\\n\\f\\r ]"),
            Some('S') => output.push_str("[^\\t\\n\\f\\r ]"),
            Some('b') if !in_class => output.push_str("(?-u:\\b)"),
            Some('B') if !in_class => output.push_str("(?-u:\\B)"),
            Some(next) => {
                output.push('\\');
                output.push(next);
            }
            None => output.push('\\'),
        }
    }
    output
}

fn escape_literal_braces(pattern: &str) -> String {
    let mut output = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            output.push(c);
            output.extend(chars.next());
            continue;
        }
        if c != '{' {
            output.push(c);
            continue;
        }
        // A repetition is `{n}`, `{n,}` or `{n,m}`; anything else is literal in Go.
        let mut body = String::new();
        while let Some(&next) = chars.peek() {
            if !(next.is_ascii_digit() || next == ',') {
                break;
            }
            body.push(next);
            chars.next();
        }
        let mut bounds = body.splitn(2, ',');
        let min = bounds.next().unwrap_or_default();
        let max = bounds.next();
        let repeat = chars.peek() == Some(&'}')
            && !min.is_empty()
            && max.is_none_or(|max| !max.contains(','));
        if !repeat {
            output.push('\\');
        }
        output.push('{');
        output.push_str(&body);
    }
    output
}

fn validate_regex_subset(pattern: &str) -> Result<(), PromqlError> {
    // Rust regex accepts character-class set operations and flags that RE2
    // treats differently. Reject these instead of returning different matches.
    let mut in_class = false;
    let mut escaped = false;
    let chars: Vec<_> = pattern.chars().collect();
    for (index, &c) in chars.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == '[' {
            in_class = true;
        }
        if c == ']' {
            in_class = false;
        }
        if in_class && matches!(c, '&' | '-' | '~') && chars.get(index + 1) == Some(&c) {
            return Err(unsupported("label regex character-class set operations"));
        }
        if !in_class && c == '(' && chars.get(index + 1) == Some(&'?') {
            for &flag in chars.iter().skip(index + 2) {
                if flag == ':' || flag == ')' {
                    break;
                }
                if matches!(flag, 'P' | '<' | '=' | '!') {
                    break;
                }
                if !matches!(flag, 'i' | 'm' | 's' | 'U' | '-') {
                    return Err(unsupported("label regex flag outside the RE2 subset"));
                }
            }
        }
    }
    Ok(())
}

fn validate_expr(
    expr: &Expr,
    selectors: &mut Vec<Selector>,
    selector_ptrs: &mut Vec<usize>,
    history: &mut i64,
    label_ops: &mut BTreeMap<usize, labels::LabelOp>,
    depth: usize,
    count: &mut usize,
) -> Result<(), PromqlError> {
    *count += 1;
    if depth > MAX_DEPTH || *count > MAX_NODES {
        return Err(limit("expression is too complex"));
    }
    let mut child = |expr: &Expr| {
        validate_expr(
            expr,
            selectors,
            selector_ptrs,
            history,
            label_ops,
            depth + 1,
            count,
        )
    };
    match expr {
        Expr::NumberLiteral(_) => Ok(()),
        Expr::VectorSelector(vs) => {
            *history = (*history).max(DEFAULT_LOOKBACK_MS);
            validate_selector(vs, DEFAULT_LOOKBACK_MS, selectors, selector_ptrs)
        }
        Expr::MatrixSelector(ms) => {
            let range = i64::try_from(ms.range.as_millis())
                .map_err(|_| limit("range duration overflows milliseconds"))?;
            if range <= 0 {
                return Err(PromqlError::Invalid(
                    "range duration must be at least 1ms".into(),
                ));
            }
            *history = (*history).max(range);
            validate_selector(&ms.vs, range, selectors, selector_ptrs)
        }
        Expr::Paren(expr) => child(&expr.expr),
        Expr::Unary(expr) => child(&expr.expr),
        Expr::Aggregate(expr) => {
            if !AGGREGATIONS.contains(&expr.op.to_string().as_str()) {
                return Err(unsupported(format!("aggregation {}", expr.op)));
            }
            // A scalar parameter may itself contain selectors, including ranges.
            if let Some(param) = &expr.param {
                if expr.op.to_string() == "count_values" {
                    statistics::value_label(param)?;
                } else {
                    child(param)?;
                }
            }
            child(&expr.expr)
        }
        Expr::Binary(expr) => {
            if !matches!(
                expr.op.to_string().as_str(),
                "+" | "-"
                    | "*"
                    | "/"
                    | "%"
                    | "^"
                    | "atan2"
                    | "and"
                    | "or"
                    | "unless"
                    | "=="
                    | "!="
                    | ">"
                    | "<"
                    | ">="
                    | "<="
            ) {
                return Err(unsupported(format!("binary operator {}", expr.op)));
            }
            if let Some(modifier) = &expr.modifier
                && (modifier.fill_values.lhs.is_some() || modifier.fill_values.rhs.is_some())
            {
                return Err(unsupported("vector matching fill values"));
            }
            child(&expr.lhs)?;
            child(&expr.rhs)
        }
        Expr::Call(call) => {
            let name = call.func.name;
            if !FUNCTIONS.contains(&name) {
                return Err(unsupported(format!("function {name}")));
            }
            if matches!(name, "label_join" | "label_replace") {
                child(&call.args.args[0])?;
                *count += call.args.args.len() - 1;
                if *count > MAX_NODES {
                    return Err(limit("expression is too complex"));
                }
                label_ops.insert(
                    std::ptr::from_ref(call).addr(),
                    labels::LabelOp::compile(call)?,
                );
                return Ok(());
            }
            for arg in &call.args.args {
                child(arg)?;
            }
            Ok(())
        }
        Expr::Subquery(sub) => {
            let grid = time::Grid::new(sub)?;
            let first = selectors.len();
            let mut nested_history = 0;
            validate_expr(
                &sub.expr,
                selectors,
                selector_ptrs,
                &mut nested_history,
                label_ops,
                depth + 1,
                count,
            )?;
            *history = (*history).max(
                nested_history
                    .checked_add(grid.range)
                    .ok_or_else(|| limit("subquery history overflows"))?,
            );
            for selector in &mut selectors[first..] {
                selector.grids.push(grid);
            }
            Ok(())
        }
        Expr::StringLiteral(_) => Err(unsupported("string expressions")),
        Expr::Extension(_) => Err(unsupported("extension expressions")),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QueryValue {
    Scalar(Sample),
    Vector(Vec<InstantSample>),
    Matrix(Vec<Series>),
}

impl QueryValue {
    /// Prometheus's `data` object. Values are strings, including NaN and infinities.
    pub fn into_json(self) -> Value {
        match self {
            Self::Scalar(sample) => json!({"resultType": "scalar", "result": sample_json(&sample)}),
            Self::Vector(samples) => {
                let result = samples.into_iter().map(|point| match point.histogram {
                    Some(h) => json!({"metric":point.labels, "histogram":h.json(point.sample.timestamp_ms)}),
                    None => json!({"metric":point.labels, "value":sample_json(&point.sample)}),
                }).collect::<Vec<_>>();
                json!({"resultType":"vector","result":result})
            }
            Self::Matrix(series) => {
                let result = series
                    .into_iter()
                    .map(|series| {
                        let mut row = json!({"metric":series.labels});
                        if !series.samples.is_empty() || series.histograms.is_empty() {
                            row["values"] =
                                Value::Array(series.samples.iter().map(sample_json).collect());
                        }
                        if !series.histograms.is_empty() {
                            row["histograms"] = Value::Array(
                                series
                                    .histograms
                                    .iter()
                                    .map(|p| p.histogram.json(p.timestamp_ms))
                                    .collect(),
                            );
                        }
                        row
                    })
                    .collect::<Vec<_>>();
                json!({"resultType":"matrix","result":result})
            }
        }
    }
}

fn sample_value(value: f64) -> String {
    if value == f64::INFINITY {
        "+Inf".into()
    } else if value == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        value.to_string()
    }
}

fn sample_json(sample: &Sample) -> Value {
    json!([
        sample.timestamp_ms as f64 / 1000.0,
        sample_value(sample.value)
    ])
}

fn validate_series(series: &[Series]) -> Result<(), PromqlError> {
    if series.len() > MAX_SERIES {
        return Err(limit("more than 10000 input series"));
    }
    let mut count = 0usize;
    let mut labels = BTreeSet::new();
    for series in series {
        count = count
            .checked_add(series.samples.len() + series.histograms.len())
            .ok_or_else(|| limit("input samples overflow"))?;
        if count > MAX_INPUT_SAMPLES {
            return Err(limit("more than 250000 input samples"));
        }
        if series
            .histograms
            .windows(2)
            .any(|w| w[0].timestamp_ms >= w[1].timestamp_ms)
            || series.histograms.iter().any(|h| {
                series
                    .samples
                    .binary_search_by_key(&h.timestamp_ms, |s| s.timestamp_ms)
                    .is_ok()
            })
        {
            return Err(evaluation(
                "conflicting or unordered native histogram samples",
            ));
        }
        if !labels.insert(&series.labels) {
            return Err(evaluation("duplicate input label sets"));
        }
        if series
            .samples
            .windows(2)
            .any(|pair| pair[0].timestamp_ms >= pair[1].timestamp_ms)
        {
            return Err(evaluation(
                "input sample timestamps must be strictly increasing",
            ));
        }
    }
    Ok(())
}

pub fn evaluate(
    plan: &QueryPlan,
    series: &[Series],
    timestamp_ms: i64,
) -> Result<QueryValue, PromqlError> {
    evaluate_with_budget(plan, series, timestamp_ms, &mut ExecutionBudget::default())
}

pub fn evaluate_with_budget(
    plan: &QueryPlan,
    series: &[Series],
    timestamp_ms: i64,
    budget: &mut ExecutionBudget,
) -> Result<QueryValue, PromqlError> {
    budget.check()?;
    validate_series(series)?;
    let mut context = Context::new(plan, series, timestamp_ms, timestamp_ms, budget)?;
    let value = context.eval(&plan.expr)?;
    context.finish(value)
}

pub fn evaluate_range(
    plan: &QueryPlan,
    series: &[Series],
    start_ms: i64,
    end_ms: i64,
    step_ms: i64,
) -> Result<QueryValue, PromqlError> {
    evaluate_range_with_budget(
        plan,
        series,
        start_ms,
        end_ms,
        step_ms,
        &mut ExecutionBudget::default(),
    )
}

pub fn evaluate_range_with_budget(
    plan: &QueryPlan,
    series: &[Series],
    start_ms: i64,
    end_ms: i64,
    step_ms: i64,
    budget: &mut ExecutionBudget,
) -> Result<QueryValue, PromqlError> {
    let steps = step_count(start_ms, end_ms, step_ms)?;
    if matches!(
        plan.expr.value_type(),
        promql_parser::parser::value::ValueType::Matrix
    ) {
        return Err(PromqlError::Invalid(
            "range queries require a scalar or instant-vector expression".into(),
        ));
    }
    budget.check()?;
    validate_series(series)?;
    let mut context = Context::new(plan, series, start_ms, end_ms, budget)?;
    let empty_labels = Arc::new(Labels::new());
    let mut matrix = BTreeMap::<Arc<Labels>, SampleBuffer>::new();
    let mut output_samples = 0;
    for index in 0..steps {
        context.budget.start_step();
        context.timestamp_ms = start_ms + index * step_ms;
        let value = context.eval(&plan.expr)?;
        match value {
            EvalValue::Scalar(v) => {
                output_samples += 1;
                if output_samples > MAX_OUTPUT_SAMPLES {
                    return Err(limit("more than 250000 output samples"));
                }
                context
                    .budget
                    .output((index == 0).then_some(&empty_labels), 1)?;
                matrix
                    .entry(Arc::clone(&empty_labels))
                    .or_default()
                    .floats
                    .push(Sample {
                        timestamp_ms: context.timestamp_ms,
                        value: v,
                    });
            }
            EvalValue::Vector(points) => {
                unique_eval_points(&points)?;
                output_samples += points.len();
                if output_samples > MAX_OUTPUT_SAMPLES {
                    return Err(limit("more than 250000 output samples"));
                }
                for point in points {
                    let entry = matrix.entry(point.labels);
                    let labels = match &entry {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            Some(entry.key().as_ref())
                        }
                        _ => None,
                    };
                    context.budget.output(labels, 1)?;
                    if let Some(h) = &point.histogram {
                        context.budget.output_histogram(h)?;
                    }
                    entry.or_default().push(
                        context.timestamp_ms,
                        point.sample.value,
                        point.histogram,
                    );
                }
            }
            EvalValue::Matrix(_) => return Err(evaluation("matrix in range query")),
        }
        if matrix.len() > MAX_SERIES {
            return Err(limit("more than 10000 output series"));
        }
    }
    Ok(QueryValue::Matrix(
        matrix
            .into_iter()
            .map(|(labels, samples)| Series {
                labels: Arc::unwrap_or_clone(labels),
                samples: samples.floats,
                histograms: samples.histograms,
            })
            .collect(),
    ))
}

#[derive(Default)]
struct SampleBuffer {
    floats: Vec<Sample>,
    histograms: Vec<HistogramSample>,
}

impl SampleBuffer {
    fn push(&mut self, timestamp_ms: i64, value: f64, histogram: Option<Arc<NativeHistogram>>) {
        if let Some(histogram) = histogram {
            self.histograms.push(HistogramSample {
                timestamp_ms,
                histogram,
            });
        } else {
            self.floats.push(Sample {
                timestamp_ms,
                value,
            });
        }
    }
}

struct EvalSample {
    histogram: Option<Arc<NativeHistogram>>,
    labels: Arc<Labels>,
    sample: Sample,
    /// When `Some(i)`, `labels` equals `Context::series[i].labels`, allowing O(1)
    /// access to the cached `__name__`-stripped `Arc<Labels>` without cloning.
    series_idx: Option<usize>,
}

enum MatrixLabels {
    Input(usize),
    Computed(Arc<Labels>),
}

struct EvalSeries {
    histograms: Vec<HistogramSample>,
    labels: MatrixLabels,
    samples: Vec<Sample>,
}

enum EvalValue {
    Scalar(f64),
    Vector(Vec<EvalSample>),
    Matrix(Vec<EvalSeries>),
}

struct Context<'a> {
    budget: &'a mut ExecutionBudget,
    series: &'a [Series],
    timestamp_ms: i64,
    work: usize,
    selector_ptrs: &'a [usize],
    label_ops: &'a BTreeMap<usize, labels::LabelOp>,
    selectors: &'a [Selector],
    start_ms: i64,
    end_ms: i64,
    /// Pre-indexed matching series indices for each selector in `plan.selectors`.
    matched_series: Vec<Vec<usize>>,
    /// Lazily populated `Arc<Labels>` per input series (cloned at most once per query).
    series_labels: Vec<Option<Arc<Labels>>>,
    /// Lazily populated `Arc<Labels>` with `"__name__"` removed per input series.
    stripped_labels: Vec<Option<Arc<Labels>>>,
}

fn input_label_work<'a>(series: impl Iterator<Item = &'a Labels>) -> usize {
    series.fold(0usize, |total, labels| {
        labels
            .iter()
            .fold(total.saturating_add(1), |cost, (name, value)| {
                cost.saturating_add(name.len())
                    .saturating_add(value.len())
                    .saturating_add(16)
            })
    })
}

impl<'a> Context<'a> {
    fn new(
        plan: &'a QueryPlan,
        series: &'a [Series],
        start_ms: i64,
        end_ms: i64,
        budget: &'a mut ExecutionBudget,
    ) -> Result<Self, PromqlError> {
        budget.begin_evaluation(series)?;
        budget.charge_state(series.len() * 2 * size_of::<Option<Arc<Labels>>>())?;
        let label_work = input_label_work(series.iter().map(|s| &s.labels));

        let mut ctx = Self {
            budget,
            series,
            timestamp_ms: start_ms,
            start_ms,
            end_ms,
            selectors: &plan.selectors,
            work: 0,
            selector_ptrs: &plan.selector_ptrs,
            label_ops: &plan.label_ops,
            matched_series: Vec::with_capacity(plan.selectors.len()),
            series_labels: vec![None; series.len()],
            stripped_labels: vec![None; series.len()],
        };

        // Pre-index selector matches once for the entire query (and charge label
        // scanning work once before regex matching rather than on every range step).
        for selector in &plan.selectors {
            ctx.charge(label_work.saturating_mul(selector.matchers.len().max(1)))?;
            let mut matched = Vec::new();
            for (i, input) in series.iter().enumerate() {
                if i % 256 == 0 {
                    ctx.budget.check()?;
                }
                if selector.matches(&input.labels) {
                    ctx.budget.charge_state(size_of::<usize>())?;
                    matched.push(i);
                }
            }
            ctx.matched_series.push(matched);
        }

        Ok(ctx)
    }

    fn series_labels(&mut self, idx: usize) -> Result<Arc<Labels>, PromqlError> {
        if let Some(arc) = &self.series_labels[idx] {
            return Ok(Arc::clone(arc));
        }
        self.budget
            .charge_state(label_bytes(&self.series[idx].labels))?;
        let arc = Arc::new(self.series[idx].labels.clone());
        self.series_labels[idx] = Some(Arc::clone(&arc));
        Ok(arc)
    }

    fn stripped_labels(&mut self, idx: usize) -> Result<Arc<Labels>, PromqlError> {
        if let Some(arc) = &self.stripped_labels[idx] {
            return Ok(Arc::clone(arc));
        }
        let arc = if self.series[idx].labels.contains_key("__name__") {
            self.budget
                .charge_state(label_bytes(&self.series[idx].labels))?;
            let mut stripped = self.series[idx].labels.clone();
            stripped.remove("__name__");
            Arc::new(stripped)
        } else {
            self.series_labels(idx)?
        };
        self.stripped_labels[idx] = Some(Arc::clone(&arc));
        Ok(arc)
    }

    fn remove_name(&mut self, point: &mut EvalSample) -> Result<(), PromqlError> {
        if let Some(idx) = point.series_idx.take() {
            point.labels = self.stripped_labels(idx)?;
        } else if point.labels.contains_key("__name__") {
            self.budget.temporary(label_bytes(&point.labels))?;
            let mut labels = (*point.labels).clone();
            labels.remove("__name__");
            point.labels = Arc::new(labels);
        }
        Ok(())
    }

    fn charge(&mut self, amount: usize) -> Result<(), PromqlError> {
        self.budget.check()?;
        self.work = self.work.saturating_add(amount);
        if self.work > MAX_WORK {
            return Err(limit(
                "evaluation work exceeds 20000000 units; use a shorter range or larger step",
            ));
        }
        Ok(())
    }

    fn finish(&mut self, value: EvalValue) -> Result<QueryValue, PromqlError> {
        match &value {
            EvalValue::Scalar(_) => self.budget.output(None, 1)?,
            EvalValue::Vector(points) => {
                for point in points {
                    self.budget.output(Some(&point.labels), 1)?;
                    if let Some(h) = &point.histogram {
                        self.budget.output_histogram(h)?;
                    }
                }
            }
            EvalValue::Matrix(matrix) => {
                for row in matrix {
                    let labels = match &row.labels {
                        MatrixLabels::Input(i) => &self.series[*i].labels,
                        MatrixLabels::Computed(labels) => labels.as_ref(),
                    };
                    self.budget.output(Some(labels), row.samples.len())?;
                    for h in &row.histograms {
                        self.budget.output_histogram(&h.histogram)?;
                    }
                }
            }
        }
        match value {
            EvalValue::Scalar(value) => Ok(QueryValue::Scalar(Sample {
                timestamp_ms: self.timestamp_ms,
                value,
            })),
            EvalValue::Vector(points) => {
                unique_eval_points(&points)?;
                Ok(QueryValue::Vector(
                    points
                        .into_iter()
                        .map(|mut point| {
                            point.sample.timestamp_ms = self.timestamp_ms;
                            InstantSample {
                                histogram: point.histogram,
                                labels: Arc::unwrap_or_clone(point.labels),
                                sample: point.sample,
                            }
                        })
                        .collect(),
                ))
            }
            EvalValue::Matrix(matrix) => Ok(QueryValue::Matrix(
                matrix
                    .into_iter()
                    .map(|s| Series {
                        labels: match s.labels {
                            MatrixLabels::Input(i) => self.series[i].labels.clone(),
                            MatrixLabels::Computed(labels) => Arc::unwrap_or_clone(labels),
                        },
                        samples: s.samples,
                        histograms: s.histograms,
                    })
                    .collect(),
            )),
        }
    }

    fn selector_index(&self, vs: &VectorSelector) -> usize {
        let ptr = std::ptr::from_ref(vs).addr();
        self.selector_ptrs
            .iter()
            .position(|&p| p == ptr)
            .expect("validated selector")
    }

    fn select(
        &mut self,
        vs: &VectorSelector,
        matrix_selector: bool,
    ) -> Result<EvalValue, PromqlError> {
        let selector_idx = self.selector_index(vs);
        let matched_len = self.matched_series[selector_idx].len();
        self.charge(matched_len.max(1))?;
        let (start, end) = self.selectors[selector_idx].time.window(
            self.start_ms,
            self.end_ms,
            self.timestamp_ms,
        )?;
        if matrix_selector {
            self.budget
                .temporary(matched_len * size_of::<EvalSeries>())?;
            let mut matrix = Vec::with_capacity(matched_len);
            for pos in 0..matched_len {
                let series_idx = self.matched_series[selector_idx][pos];
                let series = &self.series[series_idx];
                let end_index = series
                    .samples
                    .partition_point(|sample| sample.timestamp_ms <= end);
                let start_index = series.samples[..end_index]
                    .partition_point(|sample| sample.timestamp_ms <= start);
                self.charge(end_index - start_index)?;
                self.budget
                    .temporary((end_index - start_index) * size_of::<Sample>())?;
                let samples: Vec<_> = series.samples[start_index..end_index]
                    .iter()
                    .filter(|sample| sample.value.to_bits() != STALE_NAN_BITS)
                    .cloned()
                    .collect();
                let hi = series.histograms.partition_point(|h| h.timestamp_ms <= end);
                let lo = series.histograms[..hi].partition_point(|h| h.timestamp_ms <= start);
                self.charge(hi - lo)?;
                self.budget
                    .temporary((hi - lo) * size_of::<HistogramSample>())?;
                if !samples.is_empty() || hi > lo {
                    matrix.push(EvalSeries {
                        histograms: series.histograms[lo..hi].to_vec(),
                        labels: MatrixLabels::Input(series_idx),
                        samples,
                    });
                }
            }
            Ok(EvalValue::Matrix(matrix))
        } else {
            self.budget
                .temporary(matched_len * size_of::<EvalSample>())?;
            let mut points = Vec::with_capacity(matched_len);
            for pos in 0..matched_len {
                let series_idx = self.matched_series[selector_idx][pos];
                let series = &self.series[series_idx];
                let end_index = series
                    .samples
                    .partition_point(|sample| sample.timestamp_ms <= end);
                let float = series.samples[..end_index].last();
                let hi = series.histograms.partition_point(|h| h.timestamp_ms <= end);
                let h = series.histograms[..hi].last();
                let (sample, histogram) = if let Some(h) = h
                    && h.timestamp_ms > start
                    && float.is_none_or(|f| h.timestamp_ms > f.timestamp_ms)
                {
                    (
                        Sample {
                            timestamp_ms: h.timestamp_ms,
                            value: f64::NAN,
                        },
                        Some(h.histogram.clone()),
                    )
                } else if let Some(sample) = float
                    && sample.timestamp_ms > start
                    && sample.value.to_bits() != STALE_NAN_BITS
                {
                    (sample.clone(), None)
                } else {
                    continue;
                };
                points.push(EvalSample {
                    labels: self.series_labels(series_idx)?,
                    sample,
                    histogram,
                    series_idx: Some(series_idx),
                });
            }
            Ok(EvalValue::Vector(points))
        }
    }

    fn eval(&mut self, expr: &Expr) -> Result<EvalValue, PromqlError> {
        self.charge(1)?;
        match expr {
            Expr::NumberLiteral(number) => Ok(EvalValue::Scalar(number.val)),
            Expr::VectorSelector(vs) => self.select(vs, false),
            Expr::MatrixSelector(ms) => self.select(&ms.vs, true),
            Expr::Subquery(sub) => self.subquery(sub),
            Expr::Paren(expr) => self.eval(&expr.expr),
            Expr::Unary(expr) => match self.eval(&expr.expr)? {
                EvalValue::Scalar(value) => Ok(EvalValue::Scalar(-value)),
                EvalValue::Vector(mut points) => {
                    for point in &mut points {
                        if let Some(h) = &mut point.histogram {
                            self.charge_histogram(h)?;
                            Arc::make_mut(h).scale(-1.);
                        } else {
                            point.sample.value = -point.sample.value;
                        }
                        point.sample.timestamp_ms = self.timestamp_ms;
                        self.remove_name(point)?;
                    }
                    unique_eval_points(&points)?;
                    Ok(EvalValue::Vector(points))
                }
                EvalValue::Matrix(_) => Err(evaluation(
                    "unary operator requires scalar or instant vector",
                )),
            },
            Expr::Aggregate(expr) => {
                let op = expr.op.to_string();
                let EvalValue::Vector(mut points) = self.eval(&expr.expr)? else {
                    return Err(evaluation("aggregation requires instant vector"));
                };
                if points.iter().any(|p| p.histogram.is_some()) {
                    self.charge(points.len())?;
                    match op.as_str() {
                        "sum" | "avg" => {
                            return self.aggregate_native(&op, points, expr.modifier.as_ref());
                        }
                        "count" | "group" => {}
                        "count_values" => {
                            return Err(unsupported("count_values on native histograms"));
                        }
                        _ => points.retain(|p| p.histogram.is_none()),
                    }
                }
                let mut quantile = None;
                let mut count_label = None;
                if let Some(param) = &expr.param {
                    match op.as_str() {
                        "count_values" => count_label = Some(statistics::value_label(param)?),
                        "quantile" => quantile = Some(self.scalar_argument(param)?),
                        "topk" | "bottomk" => {
                            let k = self.scalar_argument(param)?;
                            return self.rank(op == "topk", k, points, expr.modifier.as_ref());
                        }
                        _ => return Err(evaluation("unexpected aggregation parameter")),
                    }
                }
                self.charge(points.len())?;
                let mut groups: BTreeMap<Labels, Vec<f64>> = BTreeMap::new();
                for point in points {
                    let labels = if let Some(name) = count_label {
                        statistics::count_labels(
                            &point.labels,
                            expr.modifier.as_ref(),
                            name,
                            point.sample.value,
                        )
                    } else {
                        grouping_labels(&point.labels, expr.modifier.as_ref(), false)
                    };
                    let entry = groups.entry(labels);
                    if let std::collections::btree_map::Entry::Vacant(group) = &entry {
                        self.budget.temporary(
                            label_bytes(group.key())
                                + size_of::<EvalSample>()
                                + size_of::<Vec<f64>>(),
                        )?;
                    }
                    self.budget.temporary(size_of::<f64>())?;
                    entry.or_default().push(point.sample.value);
                }
                if quantile.is_some() {
                    for values in groups.values() {
                        self.charge_ordering(values.len(), values.len())?;
                    }
                }
                Ok(EvalValue::Vector(
                    groups
                        .into_iter()
                        .map(|(labels, mut values)| EvalSample {
                            labels: Arc::new(labels),
                            histogram: None,
                            sample: Sample {
                                timestamp_ms: self.timestamp_ms,
                                value: match quantile {
                                    Some(q) => statistics::quantile(q, &mut values, |v| *v),
                                    None => aggregate(&op, &values),
                                },
                            },
                            series_idx: None,
                        })
                        .collect(),
                ))
            }
            Expr::Binary(expr) => {
                let lhs = self.eval(&expr.lhs)?;
                let rhs = self.eval(&expr.rhs)?;
                self.binary(expr, lhs, rhs)
            }
            Expr::Call(call) => self.call(call),
            _ => Err(evaluation("unvalidated expression")),
        }
    }

    fn scalar_argument(&mut self, expr: &Expr) -> Result<f64, PromqlError> {
        match self.eval(expr)? {
            EvalValue::Scalar(value) => Ok(value),
            _ => Err(evaluation("expected a scalar argument")),
        }
    }

    fn call(&mut self, call: &parser::Call) -> Result<EvalValue, PromqlError> {
        let name = call.func.name;
        let mut upper = None;
        let (arg, parameter) = match (name, call.args.args.as_slice()) {
            ("time", []) => return Ok(EvalValue::Scalar(self.timestamp_ms as f64 / 1000.0)),
            ("label_join" | "label_replace", _) => return self.label_function(call),
            ("pi", []) => return Ok(EvalValue::Scalar(std::f64::consts::PI)),
            (_, []) => {
                let value = math::calendar(name, self.timestamp_ms as f64 / 1000.)?;
                return self.singleton(Labels::new(), value);
            }
            ("quantile_over_time" | "histogram_quantile", [q, arg]) => {
                (arg, Some(self.scalar_argument(q)?))
            }
            ("histogram_fraction", [min, max, arg]) => {
                let min = self.scalar_argument(min)?;
                upper = Some(self.scalar_argument(max)?);
                (arg, Some(min))
            }
            ("clamp", [arg, min, max]) => {
                let min = self.scalar_argument(min)?;
                upper = Some(self.scalar_argument(max)?);
                (arg, Some(min))
            }
            ("clamp_min" | "clamp_max" | "round" | "predict_linear", [arg, scalar]) => {
                (arg, Some(self.scalar_argument(scalar)?))
            }
            (_, [arg]) => (arg, None),
            _ => return Err(evaluation("unexpected function arguments")),
        };
        let value = self.eval(arg)?;
        match value {
            EvalValue::Scalar(value) if name == "vector" => self.singleton(Labels::new(), value),
            EvalValue::Vector(points) if name == "absent" => self.absent(arg, points.is_empty()),
            EvalValue::Matrix(matrix) if name == "absent_over_time" => {
                self.absent(arg, matrix.is_empty())
            }
            EvalValue::Vector(points) if name == "histogram_quantile" => self.histogram_quantile(
                parameter.ok_or_else(|| evaluation("expected quantile"))?,
                points,
            ),
            EvalValue::Vector(points)
                if matches!(
                    name,
                    "histogram_count" | "histogram_sum" | "histogram_avg" | "histogram_fraction"
                ) =>
            {
                self.histogram_stat(name, points, parameter.zip(upper))
            }
            EvalValue::Vector(mut points) if name == "scalar" => {
                points.retain(|p| p.histogram.is_none());
                Ok(EvalValue::Scalar(if points.len() == 1 {
                    points[0].sample.value
                } else {
                    f64::NAN
                }))
            }
            EvalValue::Vector(points) if matches!(name, "sort" | "sort_desc") => {
                self.sort_vector(points, name == "sort_desc")
            }
            EvalValue::Vector(points) => self.transform(points, name, parameter, upper),
            EvalValue::Matrix(matrix) => {
                let (range_ms, window_end) = self.range_window(arg)?;
                self.budget
                    .temporary(matrix.len() * size_of::<EvalSample>())?;
                let mut points = Vec::with_capacity(matrix.len());
                for mut series in matrix {
                    self.charge(series.samples.len())?;
                    self.charge(series.histograms.len())?;
                    let mut histogram = None;
                    let value = if !series.histograms.is_empty()
                        && matches!(
                            name,
                            "rate"
                                | "irate"
                                | "increase"
                                | "delta"
                                | "idelta"
                                | "sum_over_time"
                                | "avg_over_time"
                                | "count_over_time"
                                | "present_over_time"
                                | "last_over_time"
                                | "changes"
                                | "resets"
                        ) {
                        match self.native_range(name, &series, window_end, range_ms)? {
                            Some(native::RangeValue::Float(value)) => Some(value),
                            Some(native::RangeValue::Histogram(h)) => {
                                histogram = Some(h);
                                Some(f64::NAN)
                            }
                            None => None,
                        }
                    } else if series.samples.is_empty() {
                        None
                    } else if matches!(name, "deriv" | "predict_linear") {
                        math::regression(&series.samples, self.timestamp_ms, parameter)
                    } else if let Some(q) = parameter {
                        self.charge_ordering(series.samples.len(), series.samples.len())?;
                        Some(statistics::quantile(q, &mut series.samples, |s| s.value))
                    } else {
                        range_function(name, &series.samples, window_end, range_ms)
                    };
                    if let Some(value) = value {
                        let (labels, series_idx) = match series.labels {
                            MatrixLabels::Input(i) if name == "last_over_time" => {
                                (self.series_labels(i)?, Some(i))
                            }
                            MatrixLabels::Input(i) => (self.stripped_labels(i)?, None),
                            MatrixLabels::Computed(mut labels) => {
                                if name != "last_over_time" && labels.contains_key("__name__") {
                                    self.budget.temporary(label_bytes(&labels))?;
                                    Arc::make_mut(&mut labels).remove("__name__");
                                }
                                (labels, None)
                            }
                        };
                        points.push(EvalSample {
                            histogram,
                            labels,
                            sample: Sample {
                                timestamp_ms: self.timestamp_ms,
                                value,
                            },
                            series_idx,
                        });
                    }
                }
                unique_eval_points(&points)?;
                Ok(EvalValue::Vector(points))
            }
            _ => Err(evaluation("incorrect function argument type")),
        }
    }

    fn binary(
        &mut self,
        expr: &parser::BinaryExpr,
        lhs: EvalValue,
        rhs: EvalValue,
    ) -> Result<EvalValue, PromqlError> {
        let op = expr.op.to_string();
        let return_bool = expr.return_bool();
        let comparison = matches!(op.as_str(), "==" | "!=" | ">" | "<" | ">=" | "<=");
        match (lhs, rhs) {
            (EvalValue::Scalar(lhs), EvalValue::Scalar(rhs)) => Ok(EvalValue::Scalar(
                binary_value(&op, lhs, rhs, true).unwrap_or(f64::NAN),
            )),
            (EvalValue::Vector(points), EvalValue::Scalar(scalar))
            | (EvalValue::Scalar(scalar), EvalValue::Vector(points)) => {
                self.charge(points.len())?;
                let scalar_left = matches!(
                    expr.lhs.value_type(),
                    promql_parser::parser::value::ValueType::Scalar
                );
                self.budget
                    .temporary(points.len() * size_of::<EvalSample>())?;
                let mut result = Vec::with_capacity(points.len());
                for mut point in points {
                    if let Some(h) = &mut point.histogram {
                        let factor = match op.as_str() {
                            "*" => scalar,
                            "/" if !scalar_left => 1. / scalar,
                            _ => continue,
                        };
                        self.charge_histogram(h)?;
                        Arc::make_mut(h).scale(factor);
                        self.remove_name(&mut point)?;
                        point.sample.timestamp_ms = self.timestamp_ms;
                        result.push(point);
                        continue;
                    }
                    let (lhs, rhs) = if scalar_left {
                        (scalar, point.sample.value)
                    } else {
                        (point.sample.value, scalar)
                    };
                    if let Some(value) = binary_value(&op, lhs, rhs, return_bool) {
                        if !comparison || return_bool {
                            point.sample.value = value;
                            self.remove_name(&mut point)?;
                        }
                        point.sample.timestamp_ms = self.timestamp_ms;
                        result.push(point);
                    }
                }
                unique_eval_points(&result)?;
                Ok(EvalValue::Vector(result))
            }
            (EvalValue::Vector(lhs), EvalValue::Vector(rhs)) => {
                if matches!(op.as_str(), "and" | "or" | "unless") {
                    let matching = expr.modifier.as_ref().and_then(|m| m.matching.as_ref());
                    self.set_operation(&op, matching, lhs, rhs)
                } else {
                    self.join_vectors(expr, &op, comparison, &lhs, &rhs)
                }
            }
            _ => Err(evaluation(
                "binary operator requires scalars or instant vectors",
            )),
        }
    }
}

fn unique_eval_points(points: &[EvalSample]) -> Result<(), PromqlError> {
    let mut seen = BTreeSet::new();
    for point in points {
        if !seen.insert(point.labels.as_ref()) {
            return Err(evaluation(
                "vector contains duplicate label sets after metric name removal",
            ));
        }
    }
    Ok(())
}

fn grouping_labels(
    labels: &Labels,
    modifier: Option<&LabelModifier>,
    preserve_default: bool,
) -> Labels {
    match modifier {
        Some(LabelModifier::Include(include)) => labels
            .iter()
            .filter(|(name, _)| include.labels.contains(name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        Some(LabelModifier::Exclude(exclude)) => labels
            .iter()
            .filter(|(name, _)| {
                (preserve_default || name.as_str() != "__name__") && !exclude.labels.contains(name)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        None if preserve_default => labels.clone(),
        None => Labels::new(),
    }
}

fn aggregate(op: &str, values: &[f64]) -> f64 {
    match op {
        "sum" => compensated_sum(values.iter().copied()),
        "avg" => safe_mean(values.iter().copied()),
        "count" | "count_values" => values.len() as f64,
        "group" => 1.0,
        "min" => values.iter().copied().fold(f64::NAN, f64::min),
        "max" => values.iter().copied().fold(f64::NAN, f64::max),
        "stdvar" | "stddev" => {
            let variance = population_variance(values.iter().copied());
            if op == "stddev" {
                variance.sqrt()
            } else {
                variance
            }
        }
        _ => f64::NAN,
    }
}

/// Neumaier's compensated summation keeps small terms during cancellation.
#[derive(Clone, Copy, Default)]
struct CompensatedSum {
    sum: f64,
    correction: f64,
}

impl CompensatedSum {
    fn add(&mut self, value: f64) {
        let combined = self.sum + value;
        if combined.is_infinite() {
            // An infinite sum needs no finite rounding correction. This also
            // keeps +Inf plus finite samples at +Inf rather than producing NaN.
            self.correction = 0.0;
        } else if self.sum.abs() >= value.abs() {
            self.correction += (self.sum - combined) + value;
        } else {
            self.correction += (value - combined) + self.sum;
        }
        self.sum = combined;
    }

    fn total(self) -> f64 {
        self.sum + self.correction
    }
}

fn compensated_sum(values: impl Iterator<Item = f64>) -> f64 {
    let mut sum = CompensatedSum::default();
    for value in values {
        sum.add(value);
    }
    sum.total()
}

/// Preserve direct compensated averaging until its running sum overflows;
/// then update the mean using weighted terms that individually stay in range.
fn safe_mean(mut values: impl Iterator<Item = f64>) -> f64 {
    let Some(first) = values.next() else {
        return f64::NAN;
    };
    let mut sum = CompensatedSum {
        sum: first,
        correction: 0.0,
    };
    let mut count = 1.0;
    let mut incremental = false;
    for value in values {
        count += 1.0;
        if !incremental {
            let mut candidate = sum;
            candidate.add(value);
            if !candidate.sum.is_infinite() {
                sum = candidate;
                continue;
            }
            incremental = true;
            sum.sum /= count - 1.0;
            sum.correction /= count - 1.0;
        }
        let previous_weight = (count - 1.0) / count;
        sum.sum *= previous_weight;
        sum.correction *= previous_weight;
        sum.add(value / count);
    }
    if incremental {
        sum.total()
    } else {
        sum.sum / count + sum.correction / count
    }
}

/// Welford's population variance avoids constructing a potentially overflowing
/// total merely to calculate the mean, matching Prometheus aggregations.
fn population_variance(mut values: impl ExactSizeIterator<Item = f64>) -> f64 {
    let count = values.len();
    let Some(first) = values.next() else {
        return f64::NAN;
    };
    if !first.is_finite() {
        return f64::NAN;
    }
    let mut mean = first;
    let mut squared_deviations = 0.0;
    for (index, value) in values.enumerate() {
        let delta = value - mean;
        mean += delta / (index + 2) as f64;
        squared_deviations += delta * (value - mean);
    }
    squared_deviations / count as f64
}

fn binary_value(op: &str, lhs: f64, rhs: f64, return_bool: bool) -> Option<f64> {
    let comparison = match op {
        "+" => return Some(lhs + rhs),
        "-" => return Some(lhs - rhs),
        "*" => return Some(lhs * rhs),
        "/" => return Some(lhs / rhs),
        "%" => return Some(lhs % rhs),
        "^" => return Some(lhs.powf(rhs)),
        "atan2" => return Some(lhs.atan2(rhs)),
        "==" => lhs == rhs,
        "!=" => lhs != rhs,
        ">" => lhs > rhs,
        "<" => lhs < rhs,
        ">=" => lhs >= rhs,
        "<=" => lhs <= rhs,
        _ => return None,
    };
    if return_bool {
        Some(if comparison { 1.0 } else { 0.0 })
    } else if comparison {
        Some(lhs)
    } else {
        None
    }
}

fn matrix_selector(expr: &Expr) -> Option<&parser::MatrixSelector> {
    match expr {
        Expr::MatrixSelector(ms) => Some(ms),
        Expr::Paren(expr) => matrix_selector(&expr.expr),
        _ => None,
    }
}

fn range_function(name: &str, samples: &[Sample], timestamp_ms: i64, range_ms: i64) -> Option<f64> {
    let first = samples.first()?;
    let last = samples.last()?;
    match name {
        "rate" | "increase" | "delta" => extrapolated_change(
            samples,
            timestamp_ms,
            range_ms,
            name != "delta",
            name == "rate",
        ),
        "irate" | "idelta" => {
            if samples.len() < 2 {
                return None;
            }
            let previous = &samples[samples.len() - 2];
            let mut delta = last.value - previous.value;
            if name == "irate" && last.value < previous.value {
                delta = last.value;
            }
            Some(if name == "irate" {
                delta / ((last.timestamp_ms - previous.timestamp_ms) as f64 / 1000.0)
            } else {
                delta
            })
        }
        "stddev_over_time" | "stdvar_over_time" => {
            let variance = population_variance(samples.iter().map(|sample| sample.value));
            Some(if name == "stddev_over_time" {
                variance.sqrt()
            } else {
                variance
            })
        }
        "sum_over_time" => Some(compensated_sum(samples.iter().map(|sample| sample.value))),
        "avg_over_time" => Some(safe_mean(samples.iter().map(|sample| sample.value))),
        "min_over_time" => Some(
            samples
                .iter()
                .map(|sample| sample.value)
                .fold(f64::NAN, f64::min),
        ),
        "max_over_time" => Some(
            samples
                .iter()
                .map(|sample| sample.value)
                .fold(f64::NAN, f64::max),
        ),
        "count_over_time" => Some(samples.len() as f64),
        "last_over_time" => Some(last.value),
        "present_over_time" => Some(1.0),
        "changes" => Some(
            samples
                .windows(2)
                .filter(|pair| {
                    pair[0].value != pair[1].value
                        && !(pair[0].value.is_nan() && pair[1].value.is_nan())
                })
                .count() as f64,
        ),
        "resets" => Some(
            samples
                .windows(2)
                .filter(|pair| pair[1].value < pair[0].value)
                .count() as f64,
        ),
        _ => {
            let _ = first;
            None
        }
    }
}

// Implements the documented extrapolation rules for ordinary float counters,
// independently of Enterprise code: reset correction, the 1.1 sample-spacing
// threshold, half-interval extrapolation, and counter zero-point clipping.
fn extrapolated_change(
    samples: &[Sample],
    timestamp_ms: i64,
    range_ms: i64,
    counter: bool,
    rate: bool,
) -> Option<f64> {
    if samples.len() < 2 {
        return None;
    }
    let first = &samples[0];
    let last = &samples[samples.len() - 1];
    let mut delta = last.value - first.value;
    if counter {
        for pair in samples.windows(2) {
            if pair[1].value < pair[0].value {
                delta += pair[0].value;
            }
        }
    }
    Some(extrapolate(
        first,
        last,
        samples.len(),
        delta,
        (timestamp_ms - range_ms, timestamp_ms),
        counter,
        rate,
    ))
}

fn extrapolate(
    first: &Sample,
    last: &Sample,
    count: usize,
    delta: f64,
    (start, timestamp_ms): (i64, i64),
    counter: bool,
    rate: bool,
) -> f64 {
    delta
        * extrapolation_factor(
            first,
            last,
            count,
            delta,
            (start, timestamp_ms),
            counter,
            rate,
        )
}

fn extrapolation_factor(
    first: &Sample,
    last: &Sample,
    count: usize,
    delta: f64,
    (start, timestamp_ms): (i64, i64),
    counter: bool,
    rate: bool,
) -> f64 {
    let range_ms = timestamp_ms - start;
    let interval = (last.timestamp_ms - first.timestamp_ms) as f64 / 1000.0;
    let average = interval / (count - 1) as f64;
    let threshold = average * 1.1;
    let mut to_start = (first.timestamp_ms - start) as f64 / 1000.0;
    let mut to_end = (timestamp_ms - last.timestamp_ms) as f64 / 1000.0;
    if to_start >= threshold {
        to_start = average / 2.0;
    }
    if counter && delta > 0.0 && first.value >= 0.0 {
        to_start = to_start.min(interval * first.value / delta);
    }
    if to_end >= threshold {
        to_end = average / 2.0;
    }
    let mut factor = (interval + to_start + to_end) / interval;
    if rate {
        factor /= range_ms as f64 / 1000.0;
    }
    factor
}

fn step_count(start_ms: i64, end_ms: i64, step_ms: i64) -> Result<i64, PromqlError> {
    if step_ms <= 0 || end_ms < start_ms {
        return Err(PromqlError::Invalid(
            "step must be positive and end must not precede start".into(),
        ));
    }
    let span = end_ms
        .checked_sub(start_ms)
        .ok_or_else(|| limit("query time span overflows"))?;
    let steps = (span / step_ms)
        .checked_add(1)
        .ok_or_else(|| limit("evaluation step count overflows"))?;
    if steps > MAX_STEPS as i64 {
        return Err(limit("more than 11000 evaluation steps"));
    }
    Ok(steps)
}

#[cfg(test)]
mod tests;
