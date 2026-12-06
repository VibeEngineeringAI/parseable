/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! Compiled regex operators (`~`, `~*`, `!~`, `!~*`) with a required-literal
//! prefilter.
//!
//! DataFusion 55 evaluates `col ~ 'pattern'` by calling
//! `arrow_string::regexp::regexp_is_match_scalar` once per `RecordBatch`, and
//! that kernel calls `Regex::new` every time. Every batch therefore pays for a
//! compile and for re-warming the lazy DFA, and every row pays for the fixed
//! entry cost of `Regex::is_match`. `regexp_like(col, 'pattern')` is lowered to
//! the same operator by DataFusion's simplifier and inherits all of it.
//!
//! [`CompiledRegexRule`] rewrites the four regex operators, when the pattern is
//! a constant non-null string, into a scalar UDF that holds an
//! `Arc<CompiledRegex>`:
//!
//! - The regex is built exactly as the stock kernel builds it
//!   (`Regex::new(pattern)` or `Regex::new("(?i)" + pattern)`), once per
//!   pattern, and kept in a bounded process-wide cache.
//! - Each worker thread evaluates through its own clone of the regex, kept in
//!   a small thread-local map. A clone shares the compiled program but owns
//!   its cache pool, so the pool's owner fast path always applies and the lazy
//!   DFA stays warm across batches.
//! - A literal that every match must contain is extracted from the parsed
//!   pattern. Rows are tested for that literal first and the regex only runs
//!   on the rows that have it. If the literal is not selective for a batch the
//!   prefilter switches itself off for the rest of that batch.
//! - On `Utf8View` input, repeated views (low-cardinality columns decoded from
//!   Parquet dictionary pages) reuse the previous verdict for the same view.
//!
//! Results are identical to stock DataFusion: NULL in gives NULL out, an empty
//! case-sensitive pattern is true for every non-null row, and negation flips
//! values, never nulls. Anything unusual (non-constant or NULL pattern, a
//! pattern that fails to compile, an unsupported input type) is left untouched
//! so DataFusion keeps its own behaviour and error timing.
//!
//! The UDF is `Volatility::Immutable` and takes the input column as its only
//! argument, so Parquet row-filter pushdown keeps working.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter, Write};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use dashmap::DashMap;
use datafusion::arrow::array::{
    Array, BooleanArray, GenericStringArray, OffsetSizeTrait, StringViewArray, cast::AsArray,
};
use datafusion::arrow::buffer::{BooleanBuffer, Buffer, NullBuffer};
use datafusion::arrow::compute::take;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, Result, ScalarValue, exec_err, internal_err, plan_err};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use memchr::memmem;
use once_cell::sync::Lazy;
use regex::Regex;
use regex_syntax::hir::{Class, Hir, HirKind, Look};

use crate::filter_optimizer::{
    AsciiNeedle, extract_constant_pattern, has_unicode_ascii_fold_lead, input_schema_for_plan,
    is_supported_string_type, unwrap_dictionary_string_cast,
};

/// Upper bound on process-wide cached compiled regexes.
const MAX_CACHED_REGEXES: usize = 256;
/// Patterns longer than this are compiled per rewritten expression and never
/// retained in the process-wide cache.
const MAX_CACHED_PATTERN_LEN: usize = 4096;
/// Patterns whose estimated compiled size (see [`hir_weight`]) is above this
/// are neither retained in the process-wide cache nor in the per-thread clone
/// maps, so a few huge patterns cannot pin memory after their query finished.
///
/// Measured with the bench example's `--memory` mode, a compiled program takes
/// roughly 10 to 60 bytes per weight unit, so this admits programs of up to
/// about 1 MiB (`\w+` weighs about 6 000, `\b\w+@\w+\.com\b` about 13 000).
const MAX_RETAINED_HIR_WEIGHT: usize = 16 * 1024;
/// The process-wide cache is cleared when the summed weight of its entries
/// would exceed this.
const MAX_CACHED_TOTAL_WEIGHT: usize = 16 * MAX_RETAINED_HIR_WEIGHT;
/// Per-thread bound on retained regex clones (least recently used is evicted).
const MAX_LOCAL_REGEXES: usize = 8;
/// Per-thread bound on the summed weight of retained regex clones.
const MAX_LOCAL_TOTAL_WEIGHT: usize = 2 * MAX_RETAINED_HIR_WEIGHT;
/// A required literal shorter than this is not worth a prefilter scan.
const MIN_PREFILTER_LEN: usize = 3;
/// Folded needles are searched with a two-byte candidate scan plus a verify,
/// which is only linear for short needles. Longer runs are truncated to this
/// length (any part of a required run is itself required).
const MAX_FOLDED_NEEDLE_LEN: usize = 32;
/// Non-null rows evaluated through the prefilter before its pass rate is
/// judged for the rest of the batch.
const PREFILTER_PROBE_ROWS: u32 = 1024;
/// Stop walking a parsed pattern for literals after this many elements.
const MAX_PREFILTER_ATOMS: usize = 16 * 1024;
/// Slots in the per-batch repeated-view memo (direct mapped).
const VIEW_MEMO_SLOTS: usize = 256;
/// The memo's hit rate is checked every this many non-null rows; below 25 % it
/// is switched off for the rest of the batch.
const VIEW_MEMO_WINDOW: u32 = 256;

/// The only two non-ASCII code points that fold onto ASCII letters under
/// Unicode simple case folding: U+017F (`ſ` -> `s`, UTF-8 `C5 BF`) and U+212A
/// (Kelvin sign -> `k`, UTF-8 `E2 84 AA`). `has_unicode_ascii_fold_lead`
/// looks for exactly their lead bytes.
const LONG_S: char = '\u{017F}';
const KELVIN_SIGN: char = '\u{212A}';

static NEXT_REGEX_ID: AtomicU64 = AtomicU64::new(1);

/// Process-wide cache of compiled regexes, one map per case sensitivity so
/// lookups borrow the pattern.
///
/// Each UDF stores its `Arc<CompiledRegex>` directly, so execution never
/// touches these maps; they only avoid recompiling the same pattern across
/// queries and across duplicated plan nodes.
///
/// `None` records a pattern that failed to compile.
static REGEX_CACHE: Lazy<[DashMap<String, Option<Arc<CompiledRegex>>>; 2]> =
    Lazy::new(|| [DashMap::new(), DashMap::new()]);
/// Approximate summed weight of the entries of each cache map.
static CACHED_WEIGHT: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

#[cfg(test)]
static COMPILE_COUNTS: Lazy<DashMap<(String, bool), usize>> = Lazy::new(DashMap::new);

thread_local! {
    /// This thread's private regex clones, most recently used last.
    static LOCAL_REGEXES: RefCell<VecDeque<LocalRegex>> = const { RefCell::new(VecDeque::new()) };
}

struct LocalRegex {
    id: u64,
    weight: usize,
    regex: Regex,
}

#[cfg(test)]
thread_local! {
    static LOCAL_CLONE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Logical optimizer rule that rewrites constant-pattern regex operators into
/// [`CompiledRegexUdf`].
#[derive(Debug, Default)]
pub struct CompiledRegexRule;

impl OptimizerRule for CompiledRegexRule {
    fn name(&self) -> &str {
        "parseable_compiled_regex"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::BottomUp)
    }

    fn supports_rewrite(&self) -> bool {
        true
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        if !plan_has_constant_regex(&plan) {
            return Ok(Transformed::no(plan));
        }

        let schema = input_schema_for_plan(&plan)?;
        let name_preserver = NamePreserver::new(&plan);
        let mut rewrite_expr = |expr: Expr| {
            let saved = name_preserver.save(&expr);
            let rewritten = rewrite_regex_in_expr(expr, &schema)?;
            if rewritten.transformed {
                Ok(Transformed::yes(saved.restore(rewritten.data)))
            } else {
                Ok(rewritten)
            }
        };

        plan.map_expressions(|expr| {
            if let Expr::GroupingSet(_) = &expr {
                expr.map_children(&mut rewrite_expr)
            } else {
                rewrite_expr(expr)
            }
        })
    }
}

/// `(case_insensitive, negated)` for the four regex operators.
fn regex_operator_mode(op: Operator) -> Option<(bool, bool)> {
    match op {
        Operator::RegexMatch => Some((false, false)),
        Operator::RegexIMatch => Some((true, false)),
        Operator::RegexNotMatch => Some((false, true)),
        Operator::RegexNotIMatch => Some((true, true)),
        _ => None,
    }
}

/// Fast read-only check so plans without a constant-pattern regex operator
/// skip schema merging and expression rebuilding completely.
fn plan_has_constant_regex(plan: &LogicalPlan) -> bool {
    let mut found = false;
    let _ = plan.apply_expressions(|expr| {
        if found {
            return Ok(TreeNodeRecursion::Stop);
        }
        let _ = expr.apply(|node| {
            if let Expr::BinaryExpr(binary) = node
                && regex_operator_mode(binary.op).is_some()
                && extract_constant_pattern(&binary.right).is_some()
            {
                found = true;
                return Ok(TreeNodeRecursion::Stop);
            }
            Ok(TreeNodeRecursion::Continue)
        });
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    });
    found
}

fn rewrite_regex_in_expr(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|node| {
        let Expr::BinaryExpr(binary) = node else {
            return Ok(Transformed::no(node));
        };
        let Some((case_insensitive, negated)) = regex_operator_mode(binary.op) else {
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        };
        let Some(pattern) = extract_constant_pattern(&binary.right) else {
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        };

        // Output nullability of the stock operator is `left || right`. Only
        // rewrite when the pattern is provably non-null, so the UDF's
        // nullability (that of its single argument) is the same.
        if binary.right.nullable(schema).unwrap_or(true) {
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        }

        // `Null`-typed input is left to DataFusion: its kernel has no arm for it.
        let Ok(left_type) = binary.left.get_type(schema) else {
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        };
        if left_type == DataType::Null || !is_supported_string_type(&left_type) {
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        }

        let Some(compiled) = get_or_compile_regex(pattern, case_insensitive) else {
            // The pattern does not compile (syntax or size limit). Leave the
            // operator alone so DataFusion reports its own error, at execution,
            // and only if the predicate is ever evaluated.
            return Ok(Transformed::no(Expr::BinaryExpr(binary)));
        };

        // Type coercion turns `dict_col ~ 'p'` into `CAST(dict_col AS Utf8) ~ 'p'`.
        // Evaluating on the dictionary values and expanding by key gives the
        // same rows without materializing every string.
        let input_expr = unwrap_dictionary_string_cast(*binary.left, schema);

        let udf = Arc::new(ScalarUDF::from(CompiledRegexUdf::new(compiled, negated)));
        Ok(Transformed::yes(Expr::ScalarFunction(
            ScalarFunction::new_udf(udf, vec![input_expr]),
        )))
    })
}

/// Returns the compiled regex for `pattern`, or `None` when it does not
/// compile. Failures are remembered too, so a pattern that only fails after
/// building a large program is not rebuilt on every optimizer pass.
fn get_or_compile_regex(pattern: &str, case_insensitive: bool) -> Option<Arc<CompiledRegex>> {
    let cache = &REGEX_CACHE[usize::from(case_insensitive)];
    let cacheable_len = pattern.len() <= MAX_CACHED_PATTERN_LEN;
    if cacheable_len && let Some(cached) = cache.get(pattern) {
        return cached.value().clone();
    }
    let compiled = CompiledRegex::try_new(pattern, case_insensitive)
        .ok()
        .map(Arc::new);
    if cacheable_len && compiled.as_ref().is_none_or(|c| c.is_retainable()) {
        // A failure entry holds only the pattern text.
        let weight = compiled
            .as_ref()
            .map_or(pattern.len(), |c| c.retained_weight());
        let total = &CACHED_WEIGHT[usize::from(case_insensitive)];
        if cache.len() >= MAX_CACHED_REGEXES
            || total.load(Ordering::Relaxed).saturating_add(weight) > MAX_CACHED_TOTAL_WEIGHT
        {
            cache.clear();
            total.store(0, Ordering::Relaxed);
        }
        if cache.insert(pattern.to_owned(), compiled.clone()).is_none() {
            total.fetch_add(weight, Ordering::Relaxed);
        }
    }
    compiled
}

/// Scalar UDF holding a pre-compiled regex for one of the four operators.
struct CompiledRegexUdf {
    compiled: Arc<CompiledRegex>,
    negated: bool,
    signature: Signature,
}

impl CompiledRegexUdf {
    fn new(compiled: Arc<CompiledRegex>, negated: bool) -> Self {
        Self {
            compiled,
            negated,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    fn eval_scalar(&self, scalar: &ScalarValue) -> Result<ScalarValue> {
        match scalar {
            ScalarValue::Utf8(opt) | ScalarValue::LargeUtf8(opt) | ScalarValue::Utf8View(opt) => {
                Ok(ScalarValue::Boolean(
                    opt.as_deref()
                        .map(|s| self.compiled.is_match(s) != self.negated),
                ))
            }
            ScalarValue::Null => Ok(ScalarValue::Boolean(None)),
            ScalarValue::Dictionary(_, inner) => self.eval_scalar(inner),
            other => exec_err!(
                "{} does not support scalar type {}",
                self.name(),
                other.data_type()
            ),
        }
    }
}

impl Debug for CompiledRegexUdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledRegexUdf")
            .field("pattern", &self.compiled.pattern)
            .field("case_insensitive", &self.compiled.case_insensitive)
            .field("negated", &self.negated)
            .finish()
    }
}

impl PartialEq for CompiledRegexUdf {
    fn eq(&self, other: &Self) -> bool {
        self.negated == other.negated
            && self.compiled.case_insensitive == other.compiled.case_insensitive
            && self.compiled.pattern == other.compiled.pattern
    }
}

impl Eq for CompiledRegexUdf {}

impl Hash for CompiledRegexUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.negated.hash(state);
        self.compiled.case_insensitive.hash(state);
        self.compiled.pattern.hash(state);
    }
}

impl ScalarUDFImpl for CompiledRegexUdf {
    fn name(&self) -> &str {
        match (self.compiled.case_insensitive, self.negated) {
            (false, false) => "compiled_regex_match",
            (false, true) => "compiled_regex_not_match",
            (true, false) => "compiled_regex_imatch",
            (true, true) => "compiled_regex_not_imatch",
        }
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = format!("{}(", self.name());
        for arg in args {
            // Writing to a `String` cannot fail.
            let _ = write!(name, "{}, ", arg.schema_name());
        }
        let _ = write!(name, "{:?})", self.compiled.pattern);
        Ok(name)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        if arg_types.len() != 1 {
            return plan_err!(
                "{} expects 1 argument, got {}",
                self.name(),
                arg_types.len()
            );
        }
        if !is_supported_string_type(&arg_types[0]) {
            return plan_err!(
                "{} does not support argument type {}",
                self.name(),
                arg_types[0]
            );
        }
        Ok(arg_types.to_vec())
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let nullable = args
            .arg_fields
            .iter()
            .any(|f| f.is_nullable() || f.data_type().is_null());
        Ok(Arc::new(Field::new(
            self.name(),
            DataType::Boolean,
            nullable,
        )))
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [arg] = args.args.as_slice() else {
            return exec_err!(
                "{} expects exactly 1 argument, got {}",
                self.name(),
                args.args.len()
            );
        };
        match arg {
            ColumnarValue::Scalar(scalar) => Ok(ColumnarValue::Scalar(self.eval_scalar(scalar)?)),
            ColumnarValue::Array(array) => Ok(ColumnarValue::Array(Arc::new(
                self.compiled.evaluate(array.as_ref(), self.negated)?,
            ))),
        }
    }
}

/// A regex compiled once for a constant SQL pattern, with the prefilter that
/// was derived from it.
///
/// Matching is identical to
/// `arrow_string::regexp::regexp_is_match_scalar(array, pattern, flag)` with
/// `flag = Some("i")` when `case_insensitive` is set and `None` otherwise.
pub struct CompiledRegex {
    /// Process-unique and never reused, so a thread-local clone stored under
    /// this id can only ever be a clone of `matcher`'s regex.
    id: u64,
    pattern: Box<str>,
    case_insensitive: bool,
    /// See [`hir_weight`]; `usize::MAX` when the pattern could not be analysed.
    weight: usize,
    matcher: Matcher,
}

enum Matcher {
    /// The complete pattern is the empty string: true for every non-null row.
    MatchAll,
    Regex {
        /// Never matched against directly; threads evaluate through clones.
        regex: Regex,
        prefilter: Prefilter,
    },
}

impl Debug for CompiledRegex {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledRegex")
            .field("pattern", &self.pattern)
            .field("case_insensitive", &self.case_insensitive)
            .field("prefilter", &self.prefilter_description())
            .finish()
    }
}

impl CompiledRegex {
    /// Compiles `pattern` the way the stock kernel does. An error means the
    /// stock kernel would fail to compile it too.
    pub fn try_new(
        pattern: &str,
        case_insensitive: bool,
    ) -> std::result::Result<Self, regex::Error> {
        // Same pattern text as `regexp_is_match_scalar`: the flag is prepended
        // as an inline group, and only a completely empty result short-circuits.
        let complete = if case_insensitive {
            format!("(?i){pattern}")
        } else {
            pattern.to_owned()
        };
        let mut weight = 1;
        let matcher = if complete.is_empty() {
            Matcher::MatchAll
        } else {
            let regex = Regex::new(&complete)?;
            #[cfg(test)]
            {
                *COMPILE_COUNTS
                    .entry((pattern.to_owned(), case_insensitive))
                    .or_insert(0) += 1;
            }
            let prefilter = match parse_like_regex_crate(&complete) {
                Some(hir) => {
                    weight = hir_weight(&hir);
                    Prefilter::from_hir(&hir)
                }
                None => {
                    weight = usize::MAX;
                    Prefilter::None
                }
            };
            Matcher::Regex { regex, prefilter }
        };
        Ok(Self {
            id: NEXT_REGEX_ID.fetch_add(1, Ordering::Relaxed),
            pattern: pattern.into(),
            case_insensitive,
            weight,
            matcher,
        })
    }

    /// The pattern as written in SQL (without the `(?i)` prefix).
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Human-readable description of the prefilter, for tests and benchmarks.
    pub fn prefilter_description(&self) -> String {
        match &self.matcher {
            Matcher::MatchAll => "match-all".to_owned(),
            Matcher::Regex { prefilter, .. } => prefilter.describe(),
        }
    }

    /// Rough, monotone estimate of the size of the compiled program, in
    /// arbitrary units. Drives what the caches are allowed to keep.
    pub fn estimated_weight(&self) -> usize {
        self.weight
    }

    /// Whether this pattern is light enough to be kept in the process-wide
    /// cache and in the per-thread clone maps.
    pub fn is_retainable(&self) -> bool {
        // The charged weight includes the pattern text, so that one retained
        // entry can never exceed a per-thread or process-wide weight budget.
        self.retained_weight() <= MAX_RETAINED_HIR_WEIGHT
    }

    /// Weight charged to a cache for keeping this pattern.
    fn retained_weight(&self) -> usize {
        self.weight.saturating_add(self.pattern.len())
    }

    /// Whether `haystack` matches (before any negation).
    pub fn is_match(&self, haystack: &str) -> bool {
        match &self.matcher {
            Matcher::MatchAll => true,
            Matcher::Regex {
                regex, prefilter, ..
            } => {
                prefilter.may_match(haystack.as_bytes())
                    && self.with_thread_regex(regex, |local| local.is_match(haystack))
            }
        }
    }

    /// Evaluates the pattern over a string array. NULL rows stay NULL and
    /// `negated` flips values only.
    pub fn evaluate(&self, array: &dyn Array, negated: bool) -> Result<BooleanArray> {
        if array.is_empty() {
            return Ok(BooleanArray::new(BooleanBuffer::new_unset(0), None));
        }
        // An all-NULL array of an unsupported type still has to reach the type
        // check below, like the stock kernel.
        if array.data_type() == &DataType::Null
            || (array.null_count() == array.len() && is_supported_string_type(array.data_type()))
        {
            return Ok(BooleanArray::new_null(array.len()));
        }

        if let Some(dict) = array.as_any_dictionary_opt() {
            let values_result = self.evaluate(dict.values().as_ref(), negated)?;
            let taken = take(&values_result, dict.keys(), None)?;
            return Ok(taken.as_boolean().clone());
        }

        let (regex, prefilter) = match &self.matcher {
            Matcher::MatchAll => {
                if !matches!(
                    array.data_type(),
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                ) {
                    return exec_err!(
                        "compiled regex does not support array type {}",
                        array.data_type()
                    );
                }
                let values = if negated {
                    BooleanBuffer::new_unset(array.len())
                } else {
                    BooleanBuffer::new_set(array.len())
                };
                return Ok(BooleanArray::new(values, array.nulls().cloned()));
            }
            Matcher::Regex {
                regex, prefilter, ..
            } => (regex, prefilter),
        };

        match array.data_type() {
            DataType::Utf8 => Ok(self.with_thread_regex(regex, |local| {
                eval_generic_string(array.as_string::<i32>(), local, prefilter, negated)
            })),
            DataType::LargeUtf8 => Ok(self.with_thread_regex(regex, |local| {
                eval_generic_string(array.as_string::<i64>(), local, prefilter, negated)
            })),
            DataType::Utf8View => Ok(self.with_thread_regex(regex, |local| {
                eval_string_view(array.as_string_view(), local, prefilter, negated)
            })),
            other => exec_err!("compiled regex does not support array type {other}"),
        }
    }

    /// Runs `f` with this thread's private clone of `regex`.
    ///
    /// The clone is taken out of the thread-local map for the duration of `f`
    /// and put back afterwards, so no `RefCell` borrow is held while matching
    /// and nested or re-entrant evaluation simply works on another clone.
    fn with_thread_regex<R>(&self, regex: &Regex, f: impl FnOnce(&Regex) -> R) -> R {
        if !self.is_retainable() {
            return f(&clone_for_thread(regex));
        }
        let local = take_local_regex(self.id).unwrap_or_else(|| clone_for_thread(regex));
        debug_assert_eq!(local.as_str(), regex.as_str());
        let out = f(&local);
        put_local_regex(LocalRegex {
            id: self.id,
            weight: self.retained_weight(),
            regex: local,
        });
        out
    }
}

fn clone_for_thread(regex: &Regex) -> Regex {
    #[cfg(test)]
    LOCAL_CLONE_COUNT.with(|count| count.set(count.get() + 1));
    regex.clone()
}

fn take_local_regex(id: u64) -> Option<Regex> {
    LOCAL_REGEXES
        .try_with(|cell| {
            let mut local = cell.try_borrow_mut().ok()?;
            let position = local.iter().position(|entry| entry.id == id)?;
            local.remove(position).map(|entry| entry.regex)
        })
        .ok()
        .flatten()
}

fn put_local_regex(entry: LocalRegex) {
    // During thread teardown or re-entrant use the clone is simply dropped.
    let _ = LOCAL_REGEXES.try_with(|cell| {
        if let Ok(mut local) = cell.try_borrow_mut() {
            if local.iter().any(|existing| existing.id == entry.id) {
                return;
            }
            let mut total: usize = local.iter().map(|existing| existing.weight).sum();
            while local.len() >= MAX_LOCAL_REGEXES
                || (!local.is_empty()
                    && total.saturating_add(entry.weight) > MAX_LOCAL_TOTAL_WEIGHT)
            {
                total -= local.pop_front().map_or(0, |evicted| evicted.weight);
            }
            local.push_back(entry);
        }
    });
}

/// Parses `complete_pattern` with the syntax configuration `regex::Regex::new`
/// uses (`regex-1.12`'s builder: `syntax::Config::default().utf8(true)`, whose
/// defaults are the `regex-syntax` parser defaults).
fn parse_like_regex_crate(complete_pattern: &str) -> Option<Hir> {
    regex_syntax::ParserBuilder::new()
        .utf8(true)
        .build()
        .parse(complete_pattern)
        .ok()
}

/// Rough, monotone estimate of how large the compiled program for `hir` is.
/// Counted repetitions multiply (they are compiled by copying), and Unicode
/// classes are charged per range.
fn hir_weight(hir: &Hir) -> usize {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => 1,
        HirKind::Literal(literal) => literal.0.len(),
        HirKind::Class(Class::Unicode(class)) => class.ranges().len().saturating_mul(4),
        HirKind::Class(Class::Bytes(class)) => class.ranges().len(),
        HirKind::Repetition(repetition) => {
            let copies = repetition
                .max
                .unwrap_or_else(|| repetition.min.saturating_add(1))
                .max(1) as usize;
            hir_weight(&repetition.sub).saturating_mul(copies)
        }
        HirKind::Capture(capture) => hir_weight(&capture.sub).saturating_add(1),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs
            .iter()
            .fold(1usize, |acc, sub| acc.saturating_add(hir_weight(sub))),
    }
}

/// A cheap necessary condition for a match: when `may_match` is false the
/// regex cannot match that haystack.
enum Prefilter {
    None,
    /// Every match contains these exact bytes.
    Contains(Box<memmem::Finder<'static>>),
    /// Every match contains this ASCII run, where letters may appear in
    /// either case.
    ContainsFolded {
        run: FoldedRun,
        /// SIMD ASCII case-insensitive search for `run`. It folds every
        /// letter, also the ones `run` requires in one case; that only makes
        /// the condition weaker, never wrong.
        search: Box<AsciiNeedle>,
    },
    /// Every match starts at offset 0 with this run.
    StartsWith(FoldedRun),
}

impl Prefilter {
    /// Shortest haystack, in bytes, that can pass.
    #[inline]
    fn min_len(&self) -> usize {
        match self {
            Prefilter::None => 0,
            Prefilter::Contains(finder) => finder.needle().len(),
            Prefilter::ContainsFolded { run, .. } | Prefilter::StartsWith(run) => run.len(),
        }
    }

    #[inline]
    fn may_match(&self, haystack: &[u8]) -> bool {
        match self {
            Prefilter::None => true,
            Prefilter::Contains(finder) => finder.find(haystack).is_some(),
            Prefilter::ContainsFolded { run, search } => contains_folded(run, search, haystack),
            Prefilter::StartsWith(run) => run.is_prefix_of(haystack),
        }
    }

    fn describe(&self) -> String {
        match self {
            Prefilter::None => "none".to_owned(),
            Prefilter::Contains(finder) => {
                format!("contains({:?})", String::from_utf8_lossy(finder.needle()))
            }
            Prefilter::ContainsFolded { run, .. } => {
                format!("contains_folded({})", run.describe())
            }
            Prefilter::StartsWith(run) => format!("starts_with({})", run.describe()),
        }
    }

    /// Derives the prefilter from the parsed complete pattern.
    ///
    /// The pattern is flattened into a sequence of atoms. A maximal run of
    /// byte atoms is text that every match contains contiguously, so the
    /// haystack must contain it. Only constructs that must match are entered:
    /// concatenations, capture groups and repetitions with `min >= 1`.
    /// Alternations, optional repetitions, look-arounds and non-trivial
    /// classes contribute nothing and split runs.
    fn from_hir(hir: &Hir) -> Prefilter {
        let mut atoms = Vec::new();
        if !flatten_required(hir, &mut atoms) {
            return Prefilter::None;
        }

        // `Look::Start` as the very first atom pins every match to offset 0,
        // and the run right after it is then a prefix of the haystack.
        let anchored_prefix: &[Atom] = match atoms.first() {
            Some(Atom::Start) => {
                let end = atoms[1..]
                    .iter()
                    .position(|atom| !matches!(atom, Atom::Byte { .. }))
                    .map_or(atoms.len(), |offset| offset + 1);
                &atoms[1..end]
            }
            _ => &[],
        };
        if anchored_prefix.len() >= MIN_PREFILTER_LEN {
            return Prefilter::StartsWith(FoldedRun::new(anchored_prefix));
        }

        // Any contiguous part of a required run is itself required, so the
        // candidates are: exact parts (searched with `memmem`), ASCII parts
        // with letters in either case, and among those the parts that cannot
        // be spelled with U+017F / U+212A (no second pass over the haystack).
        let mut best_exact: &[Atom] = &[];
        let mut best_folded: &[Atom] = &[];
        let mut best_plain_folded: &[Atom] = &[];
        for run in atoms.split(|atom| !matches!(atom, Atom::Byte { .. })) {
            for exact in run.split(Atom::is_folded) {
                if exact.len() > best_exact.len() {
                    best_exact = exact;
                }
            }
            for ascii in run.split(|atom| !atom.byte().is_ascii()) {
                if !ascii.iter().any(Atom::is_folded) {
                    continue;
                }
                if ascii.len() > best_folded.len() {
                    best_folded = ascii;
                }
                for plain in ascii.split(Atom::has_unicode_partner) {
                    if plain.len() > best_plain_folded.len() {
                        best_plain_folded = plain;
                    }
                }
            }
        }
        if best_plain_folded.len() >= MIN_PREFILTER_LEN
            && best_plain_folded.len() * 2 >= best_folded.len()
        {
            best_folded = best_plain_folded;
        }
        let best_folded = &best_folded[..best_folded.len().min(MAX_FOLDED_NEEDLE_LEN)];

        // Prefer the exact needle unless the folded run is more than twice as
        // long.
        if best_exact.len() >= MIN_PREFILTER_LEN && best_exact.len() * 2 >= best_folded.len() {
            let bytes: Vec<u8> = best_exact.iter().map(Atom::byte).collect();
            return Prefilter::Contains(Box::new(memmem::Finder::new(&bytes).into_owned()));
        }
        if best_folded.len() >= MIN_PREFILTER_LEN {
            let run = FoldedRun::new(best_folded);
            // The run is ASCII by construction.
            let text = String::from_utf8_lossy(&run.bytes).into_owned();
            let search = Box::new(AsciiNeedle::new(&text, &text));
            return Prefilter::ContainsFolded { run, search };
        }
        if !anchored_prefix.is_empty() {
            // A one or two byte prefix check costs next to nothing.
            return Prefilter::StartsWith(FoldedRun::new(anchored_prefix));
        }
        Prefilter::None
    }
}

/// Whether `haystack` can contain an occurrence of `run`: an ASCII occurrence
/// in any letter case, or (when the run has letters with non-ASCII fold
/// partners) any haystack that contains one of the partners' lead bytes.
#[inline]
fn contains_folded(run: &FoldedRun, search: &AsciiNeedle, haystack: &[u8]) -> bool {
    // Every character of the run takes at least one byte.
    haystack.len() >= run.len()
        && (search.contains_ascii_ci(haystack)
            || (run.unicode && has_unicode_ascii_fold_lead(haystack)))
}

/// One element of the flattened pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Atom {
    /// Consumes exactly one character: the byte `byte` or, when `mask` is
    /// `0x20`, the same ASCII letter in the other case. With `unicode` the
    /// character may also be U+017F or U+212A.
    Byte { byte: u8, mask: u8, unicode: bool },
    /// `Look::Start`.
    Start,
    /// Anything that is not required text.
    Break,
}

impl Atom {
    fn is_folded(&self) -> bool {
        matches!(self, Atom::Byte { mask, .. } if *mask != 0)
    }

    fn has_unicode_partner(&self) -> bool {
        matches!(self, Atom::Byte { unicode: true, .. })
    }

    fn byte(&self) -> u8 {
        match self {
            Atom::Byte { byte, .. } => *byte,
            Atom::Start | Atom::Break => 0,
        }
    }
}

/// Appends the atoms of `hir` to `out`. Returns false when the pattern is too
/// large to be worth analysing.
fn flatten_required(hir: &Hir, out: &mut Vec<Atom>) -> bool {
    if out.len() > MAX_PREFILTER_ATOMS {
        return false;
    }
    match hir.kind() {
        HirKind::Literal(literal) => {
            // The entry check alone would let one huge literal through.
            if literal.0.len() > MAX_PREFILTER_ATOMS {
                return false;
            }
            out.extend(literal.0.iter().map(|&byte| Atom::Byte {
                byte,
                mask: 0,
                unicode: false,
            }));
        }
        HirKind::Class(class) => out.push(folded_letter_atom(class).unwrap_or(Atom::Break)),
        HirKind::Look(Look::Start) => out.push(Atom::Start),
        HirKind::Capture(capture) => return flatten_required(&capture.sub, out),
        HirKind::Concat(subs) => {
            for sub in subs {
                if !flatten_required(sub, out) {
                    return false;
                }
            }
        }
        HirKind::Repetition(repetition) if repetition.min >= 1 => {
            // The sub-expression matches at least once, so its own runs are
            // required, but they do not join the text around the repetition.
            out.push(Atom::Break);
            if !flatten_required(&repetition.sub, out) {
                return false;
            }
            out.push(Atom::Break);
        }
        HirKind::Empty | HirKind::Look(_) | HirKind::Repetition(_) | HirKind::Alternation(_) => {
            out.push(Atom::Break)
        }
    }
    true
}

/// Recognises a class that is exactly one ASCII letter in both cases,
/// optionally with the non-ASCII code points that fold onto ASCII letters.
/// This is what `(?i)x` and a hand-written `[xX]` parse to.
fn folded_letter_atom(class: &Class) -> Option<Atom> {
    let mut members = [0u32; 4];
    let mut count = 0usize;
    let mut push = |start: u32, end: u32| -> Option<()> {
        for code_point in start..=end {
            *members.get_mut(count)? = code_point;
            count += 1;
        }
        Some(())
    };
    match class {
        Class::Unicode(class) => {
            for range in class.ranges() {
                if range.end() as u32 - range.start() as u32 >= 4 {
                    return None;
                }
                push(range.start() as u32, range.end() as u32)?;
            }
        }
        Class::Bytes(class) => {
            for range in class.ranges() {
                if range.end() - range.start() >= 4 {
                    return None;
                }
                push(u32::from(range.start()), u32::from(range.end()))?;
            }
        }
    }
    // Ranges are sorted, so the members are in code point order.
    let (&[upper, lower], extra) = members[..count].split_first_chunk::<2>()?;
    if !(u32::from(b'A')..=u32::from(b'Z')).contains(&upper) || lower != upper + 0x20 {
        return None;
    }
    if !extra
        .iter()
        .all(|&c| c == LONG_S as u32 || c == KELVIN_SIGN as u32)
    {
        return None;
    }
    Some(Atom::Byte {
        byte: lower as u8,
        mask: 0x20,
        unicode: !extra.is_empty(),
    })
}

/// A run of required characters where some may appear in either ASCII case.
///
/// `(haystack[i] | mask[i]) == bytes[i]` holds for every position of an ASCII
/// occurrence. When `unicode` is set an occurrence may instead use U+017F or
/// U+212A for some character; such a haystack contains one of their UTF-8 lead
/// bytes (`0xC5`, `0xE2`).
struct FoldedRun {
    bytes: Box<[u8]>,
    mask: Box<[u8]>,
    unicode: bool,
}

impl FoldedRun {
    fn new(atoms: &[Atom]) -> Self {
        let mut bytes = Vec::with_capacity(atoms.len());
        let mut mask = Vec::with_capacity(atoms.len());
        let mut unicode = false;
        for atom in atoms {
            if let Atom::Byte {
                byte,
                mask: m,
                unicode: u,
            } = *atom
            {
                bytes.push(byte);
                mask.push(m);
                unicode |= u;
            }
        }
        Self {
            bytes: bytes.into(),
            mask: mask.into(),
            unicode,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn describe(&self) -> String {
        let folded = self.mask.iter().filter(|&&m| m != 0).count();
        format!(
            "{:?}, folded_letters={folded}, unicode_partners={}",
            String::from_utf8_lossy(&self.bytes),
            self.unicode
        )
    }

    /// Whether the haystack can start with an occurrence of this run.
    #[inline]
    fn is_prefix_of(&self, haystack: &[u8]) -> bool {
        let n = self.len();
        // Every character of the run takes at least one byte.
        if haystack.len() < n {
            return false;
        }
        let ascii_match = haystack[..n]
            .iter()
            .zip(self.bytes.iter())
            .zip(self.mask.iter())
            .all(|((&h, &b), &m)| (h | m) == b);
        // The first `n` characters span at most `3 * n` bytes (U+212A is the
        // longest partner, three bytes).
        ascii_match
            || (self.unicode && has_unicode_ascii_fold_lead(&haystack[..haystack.len().min(3 * n)]))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrefilterMode {
    /// No prefilter, or it was not selective on this batch.
    Off,
    /// Counting how often the prefilter passes.
    Probing,
    /// Selective on this batch: keep using it.
    On,
}

/// Row evaluator for the start of a batch: prefilter first, regex on the
/// survivors, while counting how often the prefilter passes.
struct RowEval<'a> {
    regex: &'a Regex,
    prefilter: &'a Prefilter,
    mode: PrefilterMode,
    probed: u32,
    passed: u32,
}

impl<'a> RowEval<'a> {
    fn new(regex: &'a Regex, prefilter: &'a Prefilter) -> Self {
        Self {
            regex,
            prefilter,
            mode: if matches!(prefilter, Prefilter::None) {
                PrefilterMode::Off
            } else {
                PrefilterMode::Probing
            },
            probed: 0,
            passed: 0,
        }
    }

    /// `haystack` must be at least `prefilter.min_len()` bytes long.
    #[inline]
    fn matches(&mut self, haystack: &str) -> bool {
        match self.mode {
            PrefilterMode::Off => self.regex.is_match(haystack),
            PrefilterMode::On => {
                self.prefilter.may_match(haystack.as_bytes()) && self.regex.is_match(haystack)
            }
            PrefilterMode::Probing => {
                let pass = self.prefilter.may_match(haystack.as_bytes());
                self.probed += 1;
                self.passed += u32::from(pass);
                if self.probed == PREFILTER_PROBE_ROWS {
                    // A prefilter that mostly passes only adds work.
                    self.mode = if self.passed * 2 > PREFILTER_PROBE_ROWS {
                        PrefilterMode::Off
                    } else {
                        PrefilterMode::On
                    };
                }
                pass && self.regex.is_match(haystack)
            }
        }
    }
}

/// Result bits for one batch, one `u64` per 64 rows, all initially false.
struct MatchBits {
    words: Vec<u64>,
    len: usize,
}

impl MatchBits {
    fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    #[inline]
    fn set(&mut self, row: usize) {
        self.words[row >> 6] |= 1u64 << (row & 63);
    }

    /// Sets the bit of every row in `rows` for which `matched` is true. Bits
    /// are accumulated in a register and stored once per 64 rows.
    #[inline]
    fn fill(&mut self, rows: std::ops::Range<usize>, mut matched: impl FnMut(usize) -> bool) {
        let mut row = rows.start;
        while row < rows.end {
            let word_index = row >> 6;
            let word_end = ((word_index + 1) << 6).min(rows.end);
            let mut word = 0u64;
            while row < word_end {
                word |= u64::from(matched(row)) << (row & 63);
                row += 1;
            }
            self.words[word_index] |= word;
        }
    }

    /// `negated` flips the value of every non-null row. NULL rows keep a
    /// false value bit either way, so a consumer that ignores the null mask
    /// still drops them.
    fn finish(mut self, negated: bool, nulls: Option<&NullBuffer>) -> BooleanArray {
        if negated {
            for word in &mut self.words {
                *word = !*word;
            }
            // Keep the bits past `len` clear.
            if let (Some(last), tail @ 1..) = (self.words.last_mut(), self.len % 64) {
                *last &= (1u64 << tail) - 1;
            }
        }
        // Arrow bitmaps are little-endian bit order within bytes.
        for word in &mut self.words {
            *word = word.to_le();
        }
        let mut values = BooleanBuffer::new(Buffer::from_vec(self.words), 0, self.len);
        if negated && let Some(nulls) = nulls {
            values = &values & nulls.inner();
        }
        BooleanArray::new(values, nulls.cloned())
    }
}

/// Evaluates rows `first_row..` once the batch-start phases are over.
///
/// `candidate(row)` yields the string of a row that can still match: `None`
/// for NULL rows and for rows shorter than the prefilter's minimum length.
/// While the prefilter is still being probed rows go through `eval`; after
/// that the loop is specialised for the outcome, with no per-row mode checks.
fn eval_remaining<'s>(
    bits: &mut MatchBits,
    mut first_row: usize,
    eval: &mut RowEval<'_>,
    candidate: impl Fn(usize) -> Option<&'s str>,
) {
    let len = bits.len;
    while first_row < len && eval.mode == PrefilterMode::Probing {
        if let Some(haystack) = candidate(first_row)
            && eval.matches(haystack)
        {
            bits.set(first_row);
        }
        first_row += 1;
    }
    let rows = first_row..len;
    let regex = eval.regex;
    match (eval.mode, eval.prefilter) {
        (PrefilterMode::Off, _) | (_, Prefilter::None) => {
            bits.fill(rows, |row| {
                candidate(row).is_some_and(|s| regex.is_match(s))
            });
        }
        (_, Prefilter::Contains(finder)) => bits.fill(rows, |row| {
            candidate(row).is_some_and(|s| finder.find(s.as_bytes()).is_some() && regex.is_match(s))
        }),
        (_, Prefilter::ContainsFolded { run, search }) => bits.fill(rows, |row| {
            candidate(row)
                .is_some_and(|s| contains_folded(run, search, s.as_bytes()) && regex.is_match(s))
        }),
        (_, Prefilter::StartsWith(run)) => bits.fill(rows, |row| {
            candidate(row).is_some_and(|s| run.is_prefix_of(s.as_bytes()) && regex.is_match(s))
        }),
    }
}

fn eval_generic_string<O: OffsetSizeTrait>(
    array: &GenericStringArray<O>,
    regex: &Regex,
    prefilter: &Prefilter,
    negated: bool,
) -> BooleanArray {
    let nulls = array.nulls();
    let min_len = prefilter.min_len();
    let mut bits = MatchBits::new(array.len());
    let mut eval = RowEval::new(regex, prefilter);
    eval_remaining(&mut bits, 0, &mut eval, |row| {
        if is_null_at(nulls, row) {
            return None;
        }
        let value = array.value(row);
        (value.len() >= min_len).then_some(value)
    });
    bits.finish(negated, nulls)
}

fn eval_string_view(
    array: &StringViewArray,
    regex: &Regex,
    prefilter: &Prefilter,
    negated: bool,
) -> BooleanArray {
    let nulls = array.nulls();
    let views = array.views();
    let min_len = prefilter.min_len();
    let candidate = |row: usize| -> Option<&str> {
        // The low 32 bits of a view are the string length, so short rows are
        // rejected without touching their bytes.
        if is_null_at(nulls, row) || ((views[row] as u32) as usize) < min_len {
            None
        } else {
            Some(array.value(row))
        }
    };

    let mut bits = MatchBits::new(array.len());
    let mut eval = RowEval::new(regex, prefilter);
    let mut memo = ViewMemo::new();
    let mut row = 0;
    // Batch start: reuse verdicts of repeated views for as long as that pays.
    while row < array.len() && memo.enabled {
        if let Some(haystack) = candidate(row)
            && memo.lookup_or_insert(views[row], || eval.matches(haystack))
        {
            bits.set(row);
        }
        row += 1;
    }
    eval_remaining(&mut bits, row, &mut eval, candidate);
    bits.finish(negated, nulls)
}

#[inline]
fn is_null_at(nulls: Option<&NullBuffer>, i: usize) -> bool {
    nulls.is_some_and(|n| n.is_null(i))
}

/// Per-batch memo of verdicts keyed by the raw 16-byte view.
///
/// Within one array, equal views denote equal strings: a view of at most 12
/// bytes holds the whole string inline, and a longer one holds length, buffer
/// index and offset. Parquet dictionary pages decode to identical views for
/// identical values, so low-cardinality columns hit this memo most of the time.
/// High-cardinality batches switch it off after the first window.
struct ViewMemo {
    keys: [u128; VIEW_MEMO_SLOTS],
    valid: [u64; VIEW_MEMO_SLOTS / 64],
    verdict: [u64; VIEW_MEMO_SLOTS / 64],
    enabled: bool,
    window_rows: u32,
    window_hits: u32,
}

impl ViewMemo {
    fn new() -> Self {
        Self {
            keys: [0; VIEW_MEMO_SLOTS],
            valid: [0; VIEW_MEMO_SLOTS / 64],
            verdict: [0; VIEW_MEMO_SLOTS / 64],
            enabled: true,
            window_rows: 0,
            window_hits: 0,
        }
    }

    #[inline]
    fn lookup_or_insert(&mut self, view: u128, compute: impl FnOnce() -> bool) -> bool {
        const _: () = assert!(VIEW_MEMO_SLOTS == 256);
        let folded = (view as u64) ^ ((view >> 64) as u64);
        // Top 8 bits of a multiplicative hash: 256 slots.
        let slot = (folded.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize;
        let (word, bit) = (slot / 64, 1u64 << (slot % 64));

        let hit = self.valid[word] & bit != 0 && self.keys[slot] == view;
        let matched = if hit {
            self.window_hits += 1;
            self.verdict[word] & bit != 0
        } else {
            let matched = compute();
            self.keys[slot] = view;
            self.valid[word] |= bit;
            if matched {
                self.verdict[word] |= bit;
            } else {
                self.verdict[word] &= !bit;
            }
            matched
        };

        self.window_rows += 1;
        if self.window_rows == VIEW_MEMO_WINDOW {
            if self.window_hits * 4 < VIEW_MEMO_WINDOW {
                self.enabled = false;
            }
            self.window_rows = 0;
            self.window_hits = 0;
        }
        matched
    }
}

pub(crate) mod fusion;
#[cfg(test)]
mod tests;
