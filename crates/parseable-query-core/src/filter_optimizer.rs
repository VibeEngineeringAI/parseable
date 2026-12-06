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

//! Compiled `LIKE` / `ILIKE` optimizer rule and fast-path UDF.
//!
//! DataFusion 55 evaluates `LikeExpr { case_insensitive: true, .. }` by calling
//! `arrow_string::like::ilike` / `nilike` on every `RecordBatch`. Inside
//! `arrow_string::predicate::Predicate::ilike`:
//!
//! 1. Every batch scans `array.is_ascii()` across all rows (especially costly
//!    for `StringViewArray`, which walks every out-of-line buffer).
//! 2. `Predicate::ilike` has no `Contains` fast path at all, so `ILIKE '%lit%'`
//!    falls through to `RegexBuilder::build` on **every single `RecordBatch`**
//!    (in both Parquet `DatafusionArrowPredicate` row filters and `FilterExec`).
//!
//! [`CompiledILikeRule`] rewrites constant-pattern `Expr::Like { case_insensitive: true }`
//! expressions into [`CompiledILikeUdf`], which:
//!
//! - Preserves Parquet `pushdown_filters` (`DatafusionArrowPredicate`) because
//!   `CompiledILikeUdf` is `Volatility::Immutable` and exposes its input column
//!   directly as its sole argument.
//! - Pre-compiles and caches each pattern once (never per `RecordBatch`).
//! - Uses a Unicode-sound SIMD/SWAR ASCII case-insensitive fast path for
//!   `ILIKE '%lit%'`, `'lit%'`, `'%lit'`, `'lit'`, and `'%'` / `'%%'` when the
//!   literal needle is ASCII (no `_`, no `\`, no inner `%`):
//!   - Under Unicode simple case folding (used by `regex` and `arrow-string`),
//!     only `U+212A` (`K` -> `k`) and `U+017F` (`ſ` -> `s`) fold from non-ASCII
//!     onto ASCII letters.
//!   - Needles containing neither `k`/`K` nor `s`/`S` run the raw-byte ASCII
//!     fast path unconditionally on all UTF-8 haystacks (zero regex compilation).
//!   - Needles containing `k`/`K` or `s`/`S` run the ASCII fast path on ASCII
//!     rows and fall back to a lazily compiled, cached `Regex` only on
//!     non-ASCII rows.
//! - Resolves backslash escapes before classifying the pattern, so escaped
//!   literals (`'%a\_b%'`, what the alert builder and the log explorer emit)
//!   take the same literal fast paths.
//! - Runs every remaining regex-class pattern (`_`, several `%`-separated
//!   fragments, non-ASCII `ILIKE`) behind a required-literal prefilter: a row
//!   that does not contain the pattern's longest literal run cannot match and
//!   never reaches the regex.
//!
//! Case-sensitive `LIKE` is rewritten only where stock DataFusion would build a
//! regex for every `RecordBatch` *and* the pattern starts with a wildcard:
//! Arrow's `Eq` / `StartsWith` / `EndsWith` / `Contains` kernels are already
//! regex-free, and patterns with a constant prefix (`LIKE 'prefix%...'`) stay
//! `Expr::Like` because that is the shape DataFusion prunes row groups with.
//! Literal-only patterns then run as ordered `memmem` searches, the rest
//! behind the same prefilter.
//!
//! `LIKE ... ESCAPE '<c>'` with an escape character other than the backslash is
//! rejected by DataFusion's physical planner. The rule rewrites such constant
//! patterns to the equivalent backslash-escaped pattern first, so standard SQL
//! (and search predicates saved by older UI builds, which used `ESCAPE '!'`)
//! executes instead of failing.

pub(crate) mod fusion;
mod like_kernels;
pub mod multi_literal;
mod text_funcs;

use std::fmt::{self, Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use dashmap::DashMap;
use datafusion::arrow::array::{
    Array, BooleanArray, GenericStringArray, OffsetSizeTrait, StringViewArray, cast::AsArray,
};
use datafusion::arrow::buffer::BooleanBuffer;
use datafusion::arrow::compute::take;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{
    DFSchema, DFSchemaRef, DataFusionError, Result, ScalarValue, exec_err, internal_err, plan_err,
};
use datafusion::logical_expr::expr::{BinaryExpr, Cast, Like, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::utils::merge_schema;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use memchr::memchr2;
use once_cell::sync::{Lazy, OnceCell};
use regex::{Regex, RegexBuilder};

use like_kernels::{
    LikeShape, LiteralChain, Prefilter, PrefilteredEval, SharedRegex, ViewMemo,
    has_unicode_ascii_fold_partner,
};
pub use text_funcs::{TextFuncRewriteRule, with_text_func_rewrite_rule};

/// Upper bound on process-wide cached compiled matchers (per case mode) to bound
/// memory under arbitrary ad-hoc search traffic.
const MAX_CACHED_MATCHERS: usize = 1024;
/// Patterns longer than this are compiled per expression rather than retained
/// in the process-wide cache.
const MAX_CACHED_PATTERN_LEN: usize = 4096;

/// Process-wide caches of compiled matchers keyed by pattern string, indexed
/// by `case_insensitive as usize` (`LIKE` and `ILIKE` compile differently).
///
/// Each [`CompiledILikeUdf`] stores its `Arc<CompiledMatcher>` directly, so
/// execution never touches these maps; they only avoid recompiling identical
/// patterns across queries and across duplicated `TableScan`/`Filter` nodes.
static MATCHER_CACHE: Lazy<[DashMap<String, Arc<CompiledMatcher>>; 2]> =
    Lazy::new(|| [DashMap::new(), DashMap::new()]);

#[cfg(test)]
static REGEX_COMPILE_COUNTS: Lazy<DashMap<String, usize>> = Lazy::new(DashMap::new);

/// Logical optimizer rule that rewrites constant-pattern `ILIKE` / `NOT ILIKE`
/// expressions, and the case-sensitive `LIKE` / `NOT LIKE` patterns stock
/// DataFusion evaluates with a per-batch regex, into [`CompiledILikeUdf`].
#[derive(Debug, Default)]
pub struct CompiledILikeRule;

impl OptimizerRule for CompiledILikeRule {
    fn name(&self) -> &str {
        "parseable_compiled_ilike"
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
        if !plan_has_rewritable_like(&plan) {
            return Ok(Transformed::no(plan));
        }

        let schema = input_schema_for_plan(&plan)?;
        let name_preserver = NamePreserver::new(&plan);
        let mut rewrite_expr = |expr: Expr| {
            let saved = name_preserver.save(&expr);
            let rewritten = rewrite_ilike_in_expr(expr, &schema)?;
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

/// Fast read-only check so plans without any rewritable `LIKE` / `ILIKE` skip
/// schema merging and expression rebuilding completely.
fn plan_has_rewritable_like(plan: &LogicalPlan) -> bool {
    let mut found = false;
    let _ = plan.apply_expressions(|expr| {
        if found {
            return Ok(TreeNodeRecursion::Stop);
        }
        let _ = expr.apply(|node| {
            if let Expr::Like(like) = node
                && let Some(pattern) = extract_constant_pattern(&like.pattern)
                && (like.escape_char.unwrap_or('\\') != '\\'
                    || like_is_rewritable(pattern, like.case_insensitive))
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

pub(crate) fn input_schema_for_plan(plan: &LogicalPlan) -> Result<DFSchemaRef> {
    if !plan.inputs().is_empty() {
        Ok(DFSchemaRef::new(merge_schema(&plan.inputs())))
    } else if let LogicalPlan::TableScan(scan) = plan {
        Ok(Arc::new(DFSchema::try_from_qualified_schema(
            scan.table_name.clone(),
            &scan.source.schema(),
        )?))
    } else {
        Ok(Arc::new(DFSchema::empty()))
    }
}

fn rewrite_ilike_in_expr(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|node| {
        let Expr::Like(like) = node else {
            return Ok(Transformed::no(node));
        };
        let (like, normalized) = normalize_escape_char(like, schema);
        let mut rewritten = rewrite_like(like, schema)?;
        rewritten.transformed |= normalized;
        Ok(rewritten)
    })
}

/// Rewrites `pattern ESCAPE '<c>'` (`c` not a backslash) to the equivalent
/// pattern under the backslash escape, the only one DataFusion's physical
/// planner accepts. Returns the expression and whether it changed.
///
/// Anything unusual is left alone so DataFusion keeps reporting its own error:
/// a non-constant or NULL pattern, a pattern that ends in a dangling escape
/// character, or a pattern type other than a plain string scalar.
fn normalize_escape_char(mut like: Like, schema: &DFSchema) -> (Like, bool) {
    let Some(escape) = like.escape_char.filter(|c| *c != '\\') else {
        return (like, false);
    };
    let Some(pattern) = extract_constant_pattern(&like.pattern) else {
        return (like, false);
    };
    let Some(translated) = backslash_escaped_pattern(pattern, escape) else {
        return (like, false);
    };
    let Ok(pattern_type) = like.pattern.get_type(schema) else {
        return (like, false);
    };
    let Some(scalar) = string_scalar_for_type(&pattern_type, translated) else {
        return (like, false);
    };
    like.pattern = Box::new(Expr::Literal(scalar, None));
    like.escape_char = None;
    (like, true)
}

/// Translates a `LIKE` pattern written for `escape` into the same pattern
/// written for the backslash escape: `<escape><x>` is the literal character
/// `x` for any `x` (PostgreSQL's reading; the SQL standard only defines it
/// for `%`, `_` and the escape character itself), and a backslash is an
/// ordinary character. `None` if the pattern ends in a dangling escape
/// character.
fn backslash_escaped_pattern(pattern: &str, escape: char) -> Option<String> {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let literal = if c == escape {
            chars.next()?
        } else if c == '\\' {
            c
        } else {
            out.push(c);
            continue;
        };
        if matches!(literal, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(literal);
    }
    Some(out)
}

fn rewrite_like(like: Like, schema: &DFSchema) -> Result<Transformed<Expr>> {
    {
        // Non-backslash escape chars that could not be normalized stay untouched
        // so DataFusion emits its standard error.
        if like.escape_char.unwrap_or('\\') != '\\' {
            return Ok(Transformed::no(Expr::Like(like)));
        }

        let Some(pattern) = extract_constant_pattern(&like.pattern) else {
            return Ok(Transformed::no(Expr::Like(like)));
        };

        // Case-sensitive LIKE stays on the stock path wherever Arrow already has
        // a regex-free kernel or DataFusion can prune on a constant prefix, and
        // so does any oversized pattern.
        if !like_is_rewritable(pattern, like.case_insensitive) {
            return Ok(Transformed::no(Expr::Like(like)));
        }

        // Preserve exact Expr::Like nullability semantics: only rewrite when the
        // constant pattern itself is non-nullable, so output nullability equals
        // input expr nullability.
        if like.pattern.nullable(schema).unwrap_or(true) {
            return Ok(Transformed::no(Expr::Like(like)));
        }

        let Ok(expr_type) = like.expr.get_type(schema) else {
            return Ok(Transformed::no(Expr::Like(like)));
        };
        if !is_supported_string_type(&expr_type) {
            return Ok(Transformed::no(Expr::Like(like)));
        }

        // Rewrite letter-free exact `ILIKE 'literal'` / `NOT ILIKE 'literal'`
        // (no wildcards and no ASCII/Unicode case-folding letters) to `=` / `!=`
        // so Parquet bloom filters and min/max row-group pruning activate.
        if like.case_insensitive
            && let Some(literal) = extract_case_invariant_exact_literal(pattern)
            && let Some(scalar) = string_scalar_for_type(&expr_type, literal)
        {
            let op = if like.negated {
                Operator::NotEq
            } else {
                Operator::Eq
            };
            return Ok(Transformed::yes(Expr::BinaryExpr(BinaryExpr::new(
                like.expr,
                op,
                Box::new(Expr::Literal(scalar, None)),
            ))));
        }

        let Ok(matcher) = get_or_compile_matcher(pattern, like.case_insensitive) else {
            // If regex compilation fails (e.g. adversarial multi-MB pattern),
            // defer to DataFusion's standard runtime error path without mutating `like.expr`.
            return Ok(Transformed::no(Expr::Like(like)));
        };

        // Unwrap a type-preserving Cast(Dictionary(_, V), V) inserted by DataFusion's
        // LIKE type coercion for Utf8View/LargeUtf8 dictionaries only once the rewrite
        // is guaranteed to succeed, so we evaluate directly on the unique dictionary
        // values instead of materializing every row.
        let input_expr = unwrap_dictionary_string_cast(*like.expr, schema);

        let udf = Arc::new(ScalarUDF::from(CompiledILikeUdf::new(
            pattern.to_owned(),
            like.case_insensitive,
            like.negated,
            matcher,
        )));

        Ok(Transformed::yes(Expr::ScalarFunction(
            ScalarFunction::new_udf(udf, vec![input_expr]),
        )))
    }
}

/// Patterns longer than this are left to stock DataFusion. The regex-free
/// kernels never build the pattern's regex, so for a literal of several
/// hundred kilobytes they would return rows where stock DataFusion reports
/// "Compiled regex exceeds size limit"; below this length the stock regex
/// always compiles.
///
/// This is a rewrite-safety limit that happens to equal the cache-retention
/// limit; if the cache limit is ever raised for other reasons, keep this one
/// where the stock regex is known to compile. It also applies to wildcard-free
/// `ILIKE` literals, which above this length stay on the stock path.
const MAX_REWRITE_PATTERN_LEN: usize = MAX_CACHED_PATTERN_LEN;

/// True if the rule takes over `[NOT] LIKE` / `[NOT] ILIKE` with this pattern.
fn like_is_rewritable(pattern: &str, case_insensitive: bool) -> bool {
    pattern.len() <= MAX_REWRITE_PATTERN_LEN
        && (case_insensitive || case_sensitive_like_is_rewritable(pattern))
}

/// True for the case-sensitive patterns the rule takes over: Arrow's
/// `Predicate::like` would build a regex for them (on every `RecordBatch`), and
/// they start with a wildcard, so no constant prefix exists for DataFusion's
/// `PruningPredicate` to turn into row-group / page min-max bounds.
fn case_sensitive_like_is_rewritable(pattern: &str) -> bool {
    (pattern.starts_with('%') || pattern.starts_with('_')) && arrow_like_uses_regex(pattern)
}

/// Mirrors the classification in `arrow_string::predicate::Predicate::like`:
/// false for the `Eq` / `StartsWith` / `EndsWith` / `Contains` shapes.
fn arrow_like_uses_regex(pattern: &str) -> bool {
    let plain = |s: &str| memchr::memchr3(b'%', b'_', b'\\', s.as_bytes()).is_none();
    let starts = pattern.starts_with('%');
    let ends = pattern.ends_with('%');
    !(plain(pattern)
        || (ends && plain(&pattern[..pattern.len() - 1]))
        || (starts && plain(&pattern[1..]))
        || (starts && ends && pattern.len() >= 2 && plain(&pattern[1..pattern.len() - 1])))
}

pub(crate) fn unwrap_dictionary_string_cast(expr: Expr, schema: &DFSchema) -> Expr {
    if let Expr::Cast(Cast {
        expr: inner,
        ref field,
    }) = expr
    {
        let target = field.data_type();
        if matches!(
            target,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ) && let Ok(DataType::Dictionary(_, inner_val)) = inner.get_type(schema)
            && inner_val.as_ref() == target
        {
            return *inner;
        }
        return Expr::Cast(Cast {
            expr: inner,
            field: Arc::clone(field),
        });
    }
    expr
}

pub(crate) fn extract_constant_pattern(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Literal(scalar, _) => extract_scalar_str(scalar),
        Expr::Cast(Cast { expr, field })
            if matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            ) =>
        {
            extract_constant_pattern(expr)
        }
        _ => None,
    }
}

fn extract_scalar_str(scalar: &ScalarValue) -> Option<&str> {
    match scalar {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s.as_str()),
        ScalarValue::Dictionary(_, inner) => extract_scalar_str(inner),
        _ => None,
    }
}

pub(crate) fn is_supported_string_type(dt: &DataType) -> bool {
    match dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null => true,
        DataType::Dictionary(_, inner) => matches!(
            inner.as_ref(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ),
        _ => false,
    }
}

/// If `pattern` has no wildcards (unescaped `%` or `_`) and every character in
/// the unescaped literal is a non-alphabetic ASCII byte (guaranteed case-folding
/// invariant across all Unicode scalar values), returns the exact literal string.
fn extract_case_invariant_exact_literal(pattern: &str) -> Option<String> {
    if !pattern.is_ascii() {
        return None;
    }
    let bytes = pattern.as_bytes();
    if !bytes.contains(&b'\\') {
        if bytes
            .iter()
            .any(|&b| b == b'%' || b == b'_' || b.is_ascii_alphabetic())
        {
            return None;
        }
        return Some(pattern.to_owned());
    }
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let ch = if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                // Trailing unescaped backslash: let standard LIKE/regex decide.
                return None;
            }
            bytes[i]
        } else if b == b'%' || b == b'_' {
            return None;
        } else {
            b
        };
        if ch.is_ascii_alphabetic() {
            return None;
        }
        out.push(ch as char);
        i += 1;
    }
    Some(out)
}

fn string_scalar_for_type(dt: &DataType, value: String) -> Option<ScalarValue> {
    match dt {
        DataType::Utf8 => Some(ScalarValue::Utf8(Some(value))),
        DataType::LargeUtf8 => Some(ScalarValue::LargeUtf8(Some(value))),
        DataType::Utf8View => Some(ScalarValue::Utf8View(Some(value))),
        _ => None,
    }
}

fn get_or_compile_matcher(pattern: &str, case_insensitive: bool) -> Result<Arc<CompiledMatcher>> {
    let cache = &MATCHER_CACHE[usize::from(case_insensitive)];
    if pattern.len() <= MAX_CACHED_PATTERN_LEN
        && let Some(cached) = cache.get(pattern)
    {
        return Ok(Arc::clone(cached.value()));
    }
    let compiled = Arc::new(CompiledMatcher::try_new(pattern, case_insensitive)?);
    if pattern.len() <= MAX_CACHED_PATTERN_LEN {
        if cache.len() >= MAX_CACHED_MATCHERS {
            cache.clear();
        }
        cache.insert(pattern.to_owned(), Arc::clone(&compiled));
    }
    Ok(compiled)
}

/// Scalar UDF holding a pre-compiled `[NOT] LIKE` / `[NOT] ILIKE` matcher.
struct CompiledILikeUdf {
    pattern: String,
    case_insensitive: bool,
    negated: bool,
    matcher: Arc<CompiledMatcher>,
    signature: Signature,
}

impl CompiledILikeUdf {
    fn new(
        pattern: String,
        case_insensitive: bool,
        negated: bool,
        matcher: Arc<CompiledMatcher>,
    ) -> Self {
        Self {
            pattern,
            case_insensitive,
            negated,
            matcher,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    fn eval_scalar(&self, scalar: &ScalarValue) -> Result<ScalarValue> {
        match scalar {
            ScalarValue::Utf8(opt) | ScalarValue::LargeUtf8(opt) | ScalarValue::Utf8View(opt) => {
                Ok(ScalarValue::Boolean(match opt {
                    Some(s) => Some(self.matcher.is_match(s)? != self.negated),
                    None => None,
                }))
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

    fn eval_array(&self, array: &dyn Array) -> Result<BooleanArray> {
        if array.is_empty() {
            return Ok(BooleanArray::new(BooleanBuffer::new_unset(0), None));
        }
        if array.data_type() == &DataType::Null || array.null_count() == array.len() {
            return Ok(BooleanArray::new_null(array.len()));
        }

        if let Some(dict) = array.as_any_dictionary_opt() {
            let values_result = self.eval_array(dict.values().as_ref())?;
            let taken = take(&values_result, dict.keys(), None)?;
            return Ok(taken.as_boolean().clone());
        }

        match array.data_type() {
            DataType::Utf8 => self
                .matcher
                .eval_generic_string(array.as_string::<i32>(), self.negated),
            DataType::LargeUtf8 => self
                .matcher
                .eval_generic_string(array.as_string::<i64>(), self.negated),
            DataType::Utf8View => self
                .matcher
                .eval_string_view(array.as_string_view(), self.negated),
            other => exec_err!("{} does not support array type {other}", self.name()),
        }
    }
}

impl Debug for CompiledILikeUdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledILikeUdf")
            .field("pattern", &self.pattern)
            .field("case_insensitive", &self.case_insensitive)
            .field("negated", &self.negated)
            .finish()
    }
}

impl PartialEq for CompiledILikeUdf {
    fn eq(&self, other: &Self) -> bool {
        self.negated == other.negated
            && self.case_insensitive == other.case_insensitive
            && self.pattern == other.pattern
    }
}

impl Eq for CompiledILikeUdf {}

impl Hash for CompiledILikeUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.negated.hash(state);
        self.case_insensitive.hash(state);
        self.pattern.hash(state);
    }
}

impl ScalarUDFImpl for CompiledILikeUdf {
    fn name(&self) -> &str {
        match (self.case_insensitive, self.negated) {
            (true, false) => "compiled_ilike",
            (true, true) => "compiled_not_ilike",
            (false, false) => "compiled_like",
            (false, true) => "compiled_not_like",
        }
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut arg_names = String::new();
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                arg_names.push(',');
            }
            arg_names.push_str(&arg.schema_name().to_string());
        }
        Ok(format!(
            "{}({}, {:?})",
            self.name(),
            arg_names,
            self.pattern
        ))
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
                self.eval_array(array.as_ref())?,
            ))),
        }
    }
}

/// Pre-compiled matcher for a constant SQL `LIKE` / `ILIKE` pattern.
#[derive(Debug)]
struct CompiledMatcher {
    kind: MatcherKind,
}

#[derive(Debug)]
enum MatcherKind {
    /// Pattern consists only of `%` characters (e.g. `"%"`, `"%%"`).
    MatchAll,
    /// `ILIKE` with one ASCII literal and no wildcards: `ILIKE 'lit'`.
    AsciiExact(AsciiNeedle),
    /// `ILIKE` with one ASCII literal and a trailing `%`: `ILIKE 'lit%'`.
    AsciiStartsWith(AsciiNeedle),
    /// `ILIKE` with one ASCII literal and a leading `%`: `ILIKE '%lit'`.
    AsciiEndsWith(AsciiNeedle),
    /// `ILIKE` with one ASCII literal between `%`: `ILIKE '%lit%'`.
    AsciiContains(AsciiNeedle),
    /// Case-sensitive pattern of literals and `%` only (`LIKE '%a\_b%'`,
    /// `LIKE '%a%b%'`): ordered substring searches, no regex.
    LiteralChain(LiteralChain),
    /// Any other pattern with a usable literal run (`_`, several fragments,
    /// non-ASCII `ILIKE`): rows without the run cannot match, the rest are
    /// decided by the regex Arrow would have built.
    Prefiltered {
        prefilter: Prefilter,
        regex: SharedRegex,
    },
    /// Pattern without a usable literal run: pre-compiled regex only.
    Regex(SharedRegex),
}

impl CompiledMatcher {
    fn try_new(pattern: &str, case_insensitive: bool) -> Result<Self> {
        let shape = LikeShape::parse(pattern);
        if shape.matches_everything() {
            return Ok(Self {
                kind: MatcherKind::MatchAll,
            });
        }

        if let Some(parts) = shape.literal_parts() {
            if !case_insensitive {
                return Ok(Self {
                    kind: MatcherKind::LiteralChain(LiteralChain::new(
                        shape.anchored_start,
                        shape.anchored_end,
                        &parts,
                    )),
                });
            }
            // One ASCII literal (possibly empty, possibly written with escapes)
            // runs on the ASCII case-insensitive kernels.
            if parts.len() <= 1 && parts.iter().all(|part| part.is_ascii()) {
                let core = parts.first().map_or("", String::as_str);
                let kind = match (shape.anchored_start, shape.anchored_end) {
                    (true, true) => Some(MatcherKind::AsciiExact(AsciiNeedle::new(core, pattern))),
                    (true, false) => Some(MatcherKind::AsciiStartsWith(AsciiNeedle::new(
                        core, pattern,
                    ))),
                    (false, true) => {
                        Some(MatcherKind::AsciiEndsWith(AsciiNeedle::new(core, pattern)))
                    }
                    // The first+last-byte contains scan is quadratic in the worst
                    // case: long needles go behind a (truncated) prefilter instead.
                    (false, false) if core.len() <= 64 => {
                        Some(MatcherKind::AsciiContains(AsciiNeedle::new(core, pattern)))
                    }
                    (false, false) => None,
                };
                if let Some(kind) = kind {
                    return Ok(Self { kind });
                }
            }
        }

        let regex = SharedRegex::new(compile_like_regex(pattern, case_insensitive)?);
        let kind = match Prefilter::for_shape(&shape, case_insensitive) {
            Some(prefilter) => MatcherKind::Prefiltered { prefilter, regex },
            None => MatcherKind::Regex(regex),
        };
        Ok(Self { kind })
    }

    #[inline]
    fn is_match(&self, haystack: &str) -> Result<bool> {
        match &self.kind {
            MatcherKind::MatchAll => Ok(true),
            MatcherKind::AsciiExact(needle) => needle.matches_exact(haystack),
            MatcherKind::AsciiStartsWith(needle) => needle.matches_starts_with(haystack),
            MatcherKind::AsciiEndsWith(needle) => needle.matches_ends_with(haystack),
            MatcherKind::AsciiContains(needle) => needle.matches_contains(haystack),
            MatcherKind::LiteralChain(chain) => Ok(chain.is_match(haystack.as_bytes())),
            MatcherKind::Prefiltered { prefilter, regex } => {
                Ok(prefilter.may_match(haystack.as_bytes()) && regex.shared().is_match(haystack))
            }
            MatcherKind::Regex(regex) => Ok(regex.shared().is_match(haystack)),
        }
    }

    fn eval_generic_string<O: OffsetSizeTrait>(
        &self,
        array: &GenericStringArray<O>,
        negated: bool,
    ) -> Result<BooleanArray> {
        let len = array.len();
        let nulls = array.logical_nulls();

        match &self.kind {
            MatcherKind::MatchAll => {
                let values = if negated {
                    BooleanBuffer::new_unset(len)
                } else {
                    BooleanBuffer::new_set(len)
                };
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::Regex(regex) => {
                let values = regex.with_local(|regex| {
                    eval_null_aware(len, nulls.as_ref(), |i| {
                        regex.is_match(array.value(i)) != negated
                    })
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::Prefiltered { prefilter, regex } => {
                let values = regex.with_local(|regex| {
                    let mut eval = PrefilteredEval::new(prefilter, regex);
                    eval_null_aware(len, nulls.as_ref(), |i| {
                        eval.is_match(array.value(i)) != negated
                    })
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::LiteralChain(chain) => {
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    chain.is_match(array.value(i).as_bytes()) != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiExact(needle) if !needle.needs_unicode_fallback => {
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    needle.matches_exact_bytes(array.value(i).as_bytes()) != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiExact(needle) => {
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    Ok(needle.matches_exact(array.value(i))? != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiStartsWith(needle) if !needle.needs_unicode_fallback => {
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    needle.matches_starts_with_bytes(array.value(i).as_bytes()) != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiStartsWith(needle) => {
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    Ok(needle.matches_starts_with(array.value(i))? != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiEndsWith(needle) if !needle.needs_unicode_fallback => {
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    needle.matches_ends_with_bytes(array.value(i).as_bytes()) != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiEndsWith(needle) => {
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    Ok(needle.matches_ends_with(array.value(i))? != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiContains(needle) if !needle.needs_unicode_fallback => {
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    needle.contains_ascii_ci(array.value(i).as_bytes()) != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiContains(needle) => {
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    Ok(needle.matches_contains(array.value(i))? != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
        }
    }

    fn eval_string_view(&self, array: &StringViewArray, negated: bool) -> Result<BooleanArray> {
        let len = array.len();
        let nulls = array.logical_nulls();
        let views = array.views();

        match &self.kind {
            MatcherKind::MatchAll => {
                let values = if negated {
                    BooleanBuffer::new_unset(len)
                } else {
                    BooleanBuffer::new_set(len)
                };
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::Regex(regex) => {
                let values = regex.with_local(|regex| {
                    eval_views(views, nulls.as_ref(), negated, |i| {
                        regex.is_match(array.value(i))
                    })
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::Prefiltered { prefilter, regex } => {
                let values = regex.with_local(|regex| {
                    let mut eval = PrefilteredEval::new(prefilter, regex);
                    eval_views(views, nulls.as_ref(), negated, |i| {
                        eval.is_match(array.value(i))
                    })
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::LiteralChain(chain) => {
                let values = eval_views(views, nulls.as_ref(), negated, |i| {
                    chain.is_match(array.value(i).as_bytes())
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiExact(needle) if !needle.needs_unicode_fallback => {
                let needle_len = needle.lower.len();
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len != needle_len {
                        false
                    } else if needle_len <= 12 {
                        let vb = v.to_le_bytes();
                        eq_masked(&vb[4..4 + needle_len], &needle.lower, &needle.mask)
                    } else {
                        let vb = v.to_le_bytes();
                        eq_masked(&vb[4..8], &needle.lower[..4], &needle.mask[..4])
                            && eq_masked(
                                &array.value(i).as_bytes()[4..],
                                &needle.lower[4..],
                                &needle.mask[4..],
                            )
                    };
                    matched != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiExact(needle) => {
                let needle_len = needle.lower.len();
                let max_len = needle.max_exact_utf8_len;
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len == needle_len {
                        // A non-ASCII string of byte length `needle_len` has fewer
                        // than `needle_len` Unicode chars and can never match.
                        if needle_len <= 12 {
                            let vb = v.to_le_bytes();
                            eq_masked(&vb[4..4 + needle_len], &needle.lower, &needle.mask)
                        } else {
                            let vb = v.to_le_bytes();
                            eq_masked(&vb[4..8], &needle.lower[..4], &needle.mask[..4])
                                && eq_masked(
                                    &array.value(i).as_bytes()[4..],
                                    &needle.lower[4..],
                                    &needle.mask[4..],
                                )
                        }
                    } else if row_len < needle_len || row_len > max_len {
                        false
                    } else {
                        let s = array.value(i);
                        if !has_unicode_ascii_fold_lead(s.as_bytes()) {
                            false
                        } else {
                            needle.fallback_regex()?.is_match(s)
                        }
                    };
                    Ok(matched != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiStartsWith(needle) if !needle.needs_unicode_fallback => {
                let needle_len = needle.lower.len();
                let p4_len = needle_len.min(4);
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len < needle_len {
                        false
                    } else {
                        let vb = v.to_le_bytes();
                        if !eq_masked(
                            &vb[4..4 + p4_len],
                            &needle.lower[..p4_len],
                            &needle.mask[..p4_len],
                        ) {
                            false
                        } else if needle_len <= 4 {
                            true
                        } else if row_len <= 12 {
                            eq_masked(
                                &vb[8..4 + needle_len],
                                &needle.lower[4..],
                                &needle.mask[4..],
                            )
                        } else {
                            eq_masked(
                                &array.value(i).as_bytes()[4..needle_len],
                                &needle.lower[4..],
                                &needle.mask[4..],
                            )
                        }
                    };
                    matched != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiStartsWith(needle) => {
                let needle_len = needle.lower.len();
                let p4_len = needle_len.min(4);
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len < needle_len {
                        false
                    } else {
                        let vb = v.to_le_bytes();
                        let p4 = &vb[4..4 + p4_len];
                        if eq_masked(p4, &needle.lower[..p4_len], &needle.mask[..p4_len]) {
                            if needle_len <= 4 {
                                true
                            } else {
                                let rest = if row_len <= 12 {
                                    &vb[8..4 + needle_len]
                                } else {
                                    &array.value(i).as_bytes()[4..needle_len]
                                };
                                if eq_masked(rest, &needle.lower[4..], &needle.mask[4..]) {
                                    true
                                } else if !has_unicode_ascii_fold_lead(rest) {
                                    false
                                } else {
                                    needle.fallback_regex()?.is_match(array.value(i))
                                }
                            }
                        } else if !has_unicode_ascii_fold_lead(p4) {
                            false
                        } else {
                            needle.fallback_regex()?.is_match(array.value(i))
                        }
                    };
                    Ok(matched != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiEndsWith(needle) if !needle.needs_unicode_fallback => {
                let needle_len = needle.lower.len();
                let values = eval_null_aware(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len < needle_len {
                        false
                    } else if row_len <= 12 {
                        let vb = v.to_le_bytes();
                        eq_masked(
                            &vb[4 + row_len - needle_len..4 + row_len],
                            &needle.lower,
                            &needle.mask,
                        )
                    } else {
                        needle.matches_ends_with_bytes(array.value(i).as_bytes())
                    };
                    matched != negated
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiEndsWith(needle) => {
                let needle_len = needle.lower.len();
                let values = eval_null_aware_result(len, nulls.as_ref(), |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    let matched = if row_len < needle_len {
                        false
                    } else if row_len <= 12 {
                        let vb = v.to_le_bytes();
                        let tail = &vb[4 + row_len - needle_len..4 + row_len];
                        let window_start = row_len.saturating_sub(needle.max_exact_utf8_len);
                        let window = &vb[4 + window_start..4 + row_len];
                        if eq_masked(tail, &needle.lower, &needle.mask) {
                            true
                        } else if !has_unicode_ascii_fold_lead(window) {
                            false
                        } else {
                            needle.fallback_regex()?.is_match(array.value(i))
                        }
                    } else {
                        needle.matches_ends_with(array.value(i))?
                    };
                    Ok(matched != negated)
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiContains(needle) if !needle.needs_unicode_fallback => {
                let needle_len = needle.lower.len();
                let values = eval_views(views, nulls.as_ref(), negated, |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    if row_len < needle_len {
                        false
                    } else if row_len <= 12 {
                        let vb = v.to_le_bytes();
                        needle.contains_ascii_ci(&vb[4..4 + row_len])
                    } else {
                        needle.contains_ascii_ci(array.value(i).as_bytes())
                    }
                });
                Ok(BooleanArray::new(values, nulls))
            }
            MatcherKind::AsciiContains(needle) => {
                let needle_len = needle.lower.len();
                let values = try_eval_views(views, nulls.as_ref(), negated, |i| {
                    let v = views[i];
                    let row_len = (v as u32) as usize;
                    Ok(if row_len < needle_len {
                        false
                    } else if row_len <= 12 {
                        let vb = v.to_le_bytes();
                        let bytes = &vb[4..4 + row_len];
                        if needle.contains_ascii_ci(bytes) {
                            true
                        } else if !has_unicode_ascii_fold_partner(bytes) {
                            false
                        } else {
                            needle.fallback_regex()?.is_match(array.value(i))
                        }
                    } else {
                        needle.matches_contains(array.value(i))?
                    })
                })?;
                Ok(BooleanArray::new(values, nulls))
            }
        }
    }
}

#[inline]
fn eval_null_aware(
    len: usize,
    nulls: Option<&datafusion::arrow::buffer::NullBuffer>,
    mut f: impl FnMut(usize) -> bool,
) -> BooleanBuffer {
    if let Some(nb) = nulls {
        BooleanBuffer::collect_bool(len, |i| nb.is_valid(i) && f(i))
    } else {
        BooleanBuffer::collect_bool(len, f)
    }
}

/// Evaluates `row` for every non-null slot of a `StringViewArray` and applies
/// `negated`. When the batch's views repeat (dictionary-encoded pages), each
/// distinct view is evaluated once per [`ViewMemo`] slot lifetime; otherwise
/// this is exactly [`eval_null_aware`].
#[inline]
fn eval_views(
    views: &[u128],
    nulls: Option<&datafusion::arrow::buffer::NullBuffer>,
    negated: bool,
    mut row: impl FnMut(usize) -> bool,
) -> BooleanBuffer {
    match ViewMemo::for_views(views) {
        None => eval_null_aware(views.len(), nulls, |i| row(i) != negated),
        Some(mut memo) => eval_null_aware(views.len(), nulls, |i| {
            memo.eval(views[i], || row(i)) != negated
        }),
    }
}

/// Fallible [`eval_views`].
#[inline]
fn try_eval_views(
    views: &[u128],
    nulls: Option<&datafusion::arrow::buffer::NullBuffer>,
    negated: bool,
    mut row: impl FnMut(usize) -> Result<bool>,
) -> Result<BooleanBuffer> {
    match ViewMemo::for_views(views) {
        None => eval_null_aware_result(views.len(), nulls, |i| Ok(row(i)? != negated)),
        Some(mut memo) => eval_null_aware_result(views.len(), nulls, |i| {
            Ok(memo.try_eval(views[i], || row(i))? != negated)
        }),
    }
}

#[inline]
fn eval_null_aware_result(
    len: usize,
    nulls: Option<&datafusion::arrow::buffer::NullBuffer>,
    mut f: impl FnMut(usize) -> Result<bool>,
) -> Result<BooleanBuffer> {
    let mut err: Option<DataFusionError> = None;
    let buf = if let Some(nb) = nulls {
        BooleanBuffer::collect_bool(len, |i| {
            if err.is_some() || !nb.is_valid(i) {
                return false;
            }
            match f(i) {
                Ok(v) => v,
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        })
    } else {
        BooleanBuffer::collect_bool(len, |i| {
            if err.is_some() {
                return false;
            }
            match f(i) {
                Ok(v) => v,
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        })
    };
    if let Some(e) = err {
        return Err(e);
    }
    Ok(buf)
}

/// Pre-processed ASCII literal needle for exact case-insensitive matching.
#[derive(Debug)]
pub(crate) struct AsciiNeedle {
    /// Pre-lowercased ASCII bytes of the literal needle.
    lower: Box<[u8]>,
    /// Per-byte bitmask: `0x20` for `b'a'..=b'z'`, `0x00` otherwise.
    /// `(h | mask[i]) == lower[i]` is exact across all 256 byte values.
    mask: Box<[u8]>,
    /// True iff `lower` contains `b'k'` or `b's'` (`K` U+212A / `ſ` U+017F).
    needs_unicode_fallback: bool,
    /// Upper bound on UTF-8 byte length for an exact match (`k` -> +2, `s` -> +1).
    max_exact_utf8_len: usize,
    rare1_pos: usize,
    rare1_mask: u8,
    rare1_target: u8,
    rare2_pos: usize,
    rare2_mask: u8,
    rare2_target: u8,
    pattern: String,
    fallback_regex: OnceCell<Regex>,
}

/// Heuristic byte frequency ranks for English/log text (lower = rarer).
const fn byte_freq_rank(b: u8) -> u8 {
    match b {
        b' ' => 255,
        b'e' => 250,
        b't' => 245,
        b'a' => 240,
        b'o' => 235,
        b'i' => 230,
        b'n' => 225,
        b's' => 220,
        b'r' => 215,
        b'h' => 210,
        b'l' => 205,
        b'd' => 200,
        b'c' => 195,
        b'u' => 190,
        b'm' => 185,
        b'f' => 180,
        b'p' => 175,
        b'g' => 170,
        b'w' => 165,
        b'y' => 160,
        b'b' => 155,
        b'v' => 150,
        b'k' => 140,
        b'j' => 130,
        b'x' => 125,
        b'q' => 120,
        b'z' => 115,
        b'0'..=b'9' => 100,
        b'.' | b'-' | b'_' | b'/' | b':' | b'"' | b',' => 90,
        _ => 50,
    }
}

impl AsciiNeedle {
    pub(crate) fn new(core: &str, original_pattern: &str) -> Self {
        debug_assert!(core.is_ascii());
        let lower: Box<[u8]> = core.as_bytes().iter().map(u8::to_ascii_lowercase).collect();
        let mask: Box<[u8]> = lower
            .iter()
            .map(|&b| if b.is_ascii_lowercase() { 0x20 } else { 0x00 })
            .collect();

        let mut needs_unicode_fallback = false;
        let mut extra_bytes: usize = 0;
        for &b in lower.iter() {
            match b {
                b'k' => {
                    needs_unicode_fallback = true;
                    extra_bytes = extra_bytes.saturating_add(2);
                }
                b's' => {
                    needs_unicode_fallback = true;
                    extra_bytes = extra_bytes.saturating_add(1);
                }
                _ => {}
            }
        }
        let max_exact_utf8_len = lower.len().saturating_add(extra_bytes);

        let (rare1_pos, rare2_pos) = select_rare_positions(&lower);
        let (rare1_mask, rare1_target) = if lower.is_empty() {
            (0, 0)
        } else {
            (mask[rare1_pos], lower[rare1_pos])
        };
        let (rare2_mask, rare2_target) = if lower.len() < 2 {
            (rare1_mask, rare1_target)
        } else {
            (mask[rare2_pos], lower[rare2_pos])
        };

        Self {
            lower,
            mask,
            needs_unicode_fallback,
            max_exact_utf8_len,
            rare1_pos,
            rare1_mask,
            rare1_target,
            rare2_pos,
            rare2_mask,
            rare2_target,
            pattern: original_pattern.to_owned(),
            fallback_regex: OnceCell::new(),
        }
    }

    #[cold]
    fn fallback_regex(&self) -> Result<&Regex> {
        self.fallback_regex
            .get_or_try_init(|| compile_like_regex(&self.pattern, true))
    }

    #[inline]
    fn matches_exact_bytes(&self, haystack: &[u8]) -> bool {
        eq_masked(haystack, &self.lower, &self.mask)
    }

    #[inline]
    fn matches_exact(&self, haystack: &str) -> Result<bool> {
        let bytes = haystack.as_bytes();
        if bytes.len() == self.lower.len() {
            // If byte lengths match, any non-ASCII haystack has fewer Unicode
            // scalar values than `self.lower.len()` and can never match.
            return Ok(eq_masked(bytes, &self.lower, &self.mask));
        }
        if !self.needs_unicode_fallback
            || bytes.len() < self.lower.len()
            || bytes.len() > self.max_exact_utf8_len
            || !has_unicode_ascii_fold_lead(bytes)
        {
            return Ok(false);
        }
        Ok(self.fallback_regex()?.is_match(haystack))
    }

    #[inline]
    fn matches_starts_with_bytes(&self, haystack: &[u8]) -> bool {
        haystack.len() >= self.lower.len()
            && eq_masked(&haystack[..self.lower.len()], &self.lower, &self.mask)
    }

    #[inline]
    fn matches_starts_with(&self, haystack: &str) -> Result<bool> {
        let bytes = haystack.as_bytes();
        let m = self.lower.len();
        if bytes.len() < m {
            return Ok(false);
        }
        let prefix = &bytes[..m];
        if eq_masked(prefix, &self.lower, &self.mask) {
            return Ok(true);
        }
        if !self.needs_unicode_fallback || !has_unicode_ascii_fold_lead(prefix) {
            return Ok(false);
        }
        Ok(self.fallback_regex()?.is_match(haystack))
    }

    #[inline]
    fn matches_ends_with_bytes(&self, haystack: &[u8]) -> bool {
        haystack.len() >= self.lower.len()
            && eq_masked(
                &haystack[haystack.len() - self.lower.len()..],
                &self.lower,
                &self.mask,
            )
    }

    #[inline]
    fn matches_ends_with(&self, haystack: &str) -> Result<bool> {
        let bytes = haystack.as_bytes();
        let m = self.lower.len();
        if bytes.len() < m {
            return Ok(false);
        }
        let suffix = &bytes[bytes.len() - m..];
        if eq_masked(suffix, &self.lower, &self.mask) {
            return Ok(true);
        }
        // Any matching trailing sequence has UTF-8 byte length <= max_exact_utf8_len,
        // so the lead byte (`0xE2` / `0xC5`) of any folding partner must lie within
        // that trailing window.
        let window_start = bytes.len().saturating_sub(self.max_exact_utf8_len);
        if !self.needs_unicode_fallback || !has_unicode_ascii_fold_lead(&bytes[window_start..]) {
            return Ok(false);
        }
        Ok(self.fallback_regex()?.is_match(haystack))
    }

    #[inline]
    fn matches_contains(&self, haystack: &str) -> Result<bool> {
        let bytes = haystack.as_bytes();
        if bytes.len() < self.lower.len() {
            return Ok(false);
        }
        if self.contains_ascii_ci(bytes) {
            return Ok(true);
        }
        // The whole haystack is in view, so test for the two fold partners
        // themselves rather than for their lead bytes: accented Latin, dashes,
        // arrows or emoji share those lead bytes and are far more common.
        if !self.needs_unicode_fallback || !has_unicode_ascii_fold_partner(bytes) {
            return Ok(false);
        }
        Ok(self.fallback_regex()?.is_match(haystack))
    }

    #[inline]
    pub(crate) fn contains_ascii_ci(&self, haystack: &[u8]) -> bool {
        let m = self.lower.len();
        if m == 0 {
            return true;
        }
        if haystack.len() < m {
            return false;
        }
        let n_starts = haystack.len() - m + 1;

        if m == 1 {
            return contains_single_byte_ci(haystack, self.rare1_mask, self.rare1_target);
        }

        #[cfg(target_arch = "x86_64")]
        {
            if n_starts >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability verified above and `n_starts >= 32`.
                return unsafe { self.contains_avx2(haystack, n_starts) };
            }
            if n_starts >= 16 {
                // SAFETY: SSE2 is guaranteed on x86_64 and `n_starts >= 16`.
                return unsafe { self.contains_sse2(haystack, n_starts) };
            }
        }

        if n_starts >= 8 {
            return self.contains_swar(haystack, n_starts);
        }

        self.contains_scalar(haystack, n_starts)
    }

    #[inline]
    fn contains_scalar(&self, haystack: &[u8], n_starts: usize) -> bool {
        let m = self.lower.len();
        let r1 = self.rare1_pos;
        let r2 = self.rare2_pos;
        let m1 = self.rare1_mask;
        let t1 = self.rare1_target;
        let m2 = self.rare2_mask;
        let t2 = self.rare2_target;

        for pos in 0..n_starts {
            if (haystack[pos + r1] | m1) == t1
                && (haystack[pos + r2] | m2) == t2
                && eq_masked(&haystack[pos..pos + m], &self.lower, &self.mask)
            {
                return true;
            }
        }
        false
    }

    fn contains_swar(&self, haystack: &[u8], n_starts: usize) -> bool {
        debug_assert!(n_starts >= 8);
        const LO: u64 = 0x0101_0101_0101_0101;
        const HI: u64 = 0x8080_8080_8080_8080;

        let m = self.lower.len();
        let r1 = self.rare1_pos;
        let r2 = self.rare2_pos;
        let mask1 = u64::from_ne_bytes([self.rare1_mask; 8]);
        let target1 = u64::from_ne_bytes([self.rare1_target; 8]);
        let mask2 = u64::from_ne_bytes([self.rare2_mask; 8]);
        let target2 = u64::from_ne_bytes([self.rare2_target; 8]);

        let check_chunk = |pos: usize| -> bool {
            let w1 = u64::from_le_bytes(haystack[pos + r1..pos + r1 + 8].try_into().unwrap());
            let w2 = u64::from_le_bytes(haystack[pos + r2..pos + r2 + 8].try_into().unwrap());
            let d1 = (w1 | mask1) ^ target1;
            let d2 = (w2 | mask2) ^ target2;
            let z1 = d1.wrapping_sub(LO) & !d1 & HI;
            let z2 = d2.wrapping_sub(LO) & !d2 & HI;
            let mut bits = z1 & z2;
            while bits != 0 {
                let offset = (bits.trailing_zeros() >> 3) as usize;
                let start = pos + offset;
                if eq_masked(&haystack[start..start + m], &self.lower, &self.mask) {
                    return true;
                }
                bits &= bits - 1;
            }
            false
        };

        let mut pos = 0;
        while pos + 8 <= n_starts {
            if check_chunk(pos) {
                return true;
            }
            pos += 8;
        }
        if pos < n_starts && check_chunk(n_starts - 8) {
            return true;
        }
        false
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse2")]
    unsafe fn contains_sse2(&self, haystack: &[u8], n_starts: usize) -> bool {
        use std::arch::x86_64::{
            __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8,
            _mm_or_si128, _mm_set1_epi8,
        };

        debug_assert!(n_starts >= 16);
        let m = self.lower.len();
        let r1 = self.rare1_pos;
        let r2 = self.rare2_pos;
        let mask1 = _mm_set1_epi8(self.rare1_mask as i8);
        let target1 = _mm_set1_epi8(self.rare1_target as i8);
        let mask2 = _mm_set1_epi8(self.rare2_mask as i8);
        let target2 = _mm_set1_epi8(self.rare2_target as i8);
        let base = haystack.as_ptr();

        let check_chunk = |pos: usize| -> bool {
            // SAFETY: `pos + 16 <= n_starts = haystack.len() - m + 1`, and
            // `r1, r2 < m`, so `pos + r{1,2} + 16 <= haystack.len()`.
            let mut bits = unsafe {
                let v1 = _mm_or_si128(_mm_loadu_si128(base.add(pos + r1) as *const __m128i), mask1);
                let v2 = _mm_or_si128(_mm_loadu_si128(base.add(pos + r2) as *const __m128i), mask2);
                let eq1 = _mm_cmpeq_epi8(v1, target1);
                let eq2 = _mm_cmpeq_epi8(v2, target2);
                _mm_movemask_epi8(_mm_and_si128(eq1, eq2)) as u32
            };
            while bits != 0 {
                let offset = bits.trailing_zeros() as usize;
                let start = pos + offset;
                if eq_masked(&haystack[start..start + m], &self.lower, &self.mask) {
                    return true;
                }
                bits &= bits - 1;
            }
            false
        };

        let mut pos = 0;
        while pos + 16 <= n_starts {
            if check_chunk(pos) {
                return true;
            }
            pos += 16;
        }
        if pos < n_starts && check_chunk(n_starts - 16) {
            return true;
        }
        false
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn contains_avx2(&self, haystack: &[u8], n_starts: usize) -> bool {
        use std::arch::x86_64::{
            __m256i, _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
            _mm256_or_si256, _mm256_set1_epi8,
        };

        debug_assert!(n_starts >= 32);
        let m = self.lower.len();
        let r1 = self.rare1_pos;
        let r2 = self.rare2_pos;
        let mask1 = _mm256_set1_epi8(self.rare1_mask as i8);
        let target1 = _mm256_set1_epi8(self.rare1_target as i8);
        let mask2 = _mm256_set1_epi8(self.rare2_mask as i8);
        let target2 = _mm256_set1_epi8(self.rare2_target as i8);
        let base = haystack.as_ptr();

        let check_chunk = |pos: usize| -> bool {
            // SAFETY: `pos + 32 <= n_starts = haystack.len() - m + 1`, and
            // `r1, r2 < m`, so `pos + r{1,2} + 32 <= haystack.len()`.
            let mut bits = unsafe {
                let v1 = _mm256_or_si256(
                    _mm256_loadu_si256(base.add(pos + r1) as *const __m256i),
                    mask1,
                );
                let v2 = _mm256_or_si256(
                    _mm256_loadu_si256(base.add(pos + r2) as *const __m256i),
                    mask2,
                );
                let eq1 = _mm256_cmpeq_epi8(v1, target1);
                let eq2 = _mm256_cmpeq_epi8(v2, target2);
                _mm256_movemask_epi8(_mm256_and_si256(eq1, eq2)) as u32
            };
            while bits != 0 {
                let offset = bits.trailing_zeros() as usize;
                let start = pos + offset;
                if eq_masked(&haystack[start..start + m], &self.lower, &self.mask) {
                    return true;
                }
                bits &= bits - 1;
            }
            false
        };

        let mut pos = 0;
        while pos + 32 <= n_starts {
            if check_chunk(pos) {
                return true;
            }
            pos += 32;
        }
        if pos < n_starts && check_chunk(n_starts - 32) {
            return true;
        }
        false
    }
}

fn select_rare_positions(lower: &[u8]) -> (usize, usize) {
    if lower.len() < 2 {
        return (0, 0);
    }

    let mut r1 = 0;
    let mut best1 = byte_freq_rank(lower[0]);
    for (i, &b) in lower.iter().enumerate().skip(1) {
        let rank = byte_freq_rank(b);
        if rank < best1 {
            best1 = rank;
            r1 = i;
        }
    }

    // Prefer a distinct byte value for the second anchor; fall back to the
    // farthest index if all bytes in `lower` are identical (e.g. `"aaaa"`).
    let mut r2: Option<(usize, u8)> = None;
    for (i, &b) in lower.iter().enumerate() {
        if i == r1 || b == lower[r1] {
            continue;
        }
        let rank = byte_freq_rank(b);
        if r2.is_none_or(|(_, best)| rank < best) {
            r2 = Some((i, rank));
        }
    }

    let r2 = match r2 {
        Some((idx, _)) => idx,
        None => {
            if r1 == 0 {
                lower.len() - 1
            } else {
                0
            }
        }
    };
    (r1, r2)
}

/// Returns `true` iff `bytes` contains either UTF-8 lead byte of the only two
/// non-ASCII Unicode simple-case-folding partners of ASCII letters:
/// - `U+212A` (KELVIN SIGN `K`, UTF-8 `E2 84 AA` -> `'k'`)
/// - `U+017F` (LATIN SMALL LETTER LONG S `ſ`, UTF-8 `C5 BF` -> `'s'`)
///
/// Uses SIMD `memchr2` so non-ASCII UTF-8 rows without `K`/`ſ` (e.g. CJK,
/// Cyrillic, Arabic, emoji, accented Latin) never compile or run the regex fallback.
#[inline]
pub(crate) fn has_unicode_ascii_fold_lead(bytes: &[u8]) -> bool {
    memchr2(0xE2, 0xC5, bytes).is_some()
}

#[inline]
fn eq_masked(haystack: &[u8], lower: &[u8], mask: &[u8]) -> bool {
    haystack.len() == lower.len()
        && haystack
            .iter()
            .zip(lower.iter().zip(mask.iter()))
            .all(|(&h, (&l, &m))| (h | m) == l)
}

#[inline]
fn contains_single_byte_ci(haystack: &[u8], mask: u8, target: u8) -> bool {
    let len = haystack.len();
    #[cfg(target_arch = "x86_64")]
    {
        if len >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability verified above and `len >= 32`.
            return unsafe { contains_single_byte_avx2(haystack, mask, target) };
        }
        if len >= 16 {
            // SAFETY: SSE2 is guaranteed on x86_64 and `len >= 16`.
            return unsafe { contains_single_byte_sse2(haystack, mask, target) };
        }
    }
    if len >= 8 {
        return contains_single_byte_swar(haystack, mask, target);
    }
    haystack.iter().any(|&b| (b | mask) == target)
}

fn contains_single_byte_swar(haystack: &[u8], mask: u8, target: u8) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    let len = haystack.len();
    let mask_v = u64::from_ne_bytes([mask; 8]);
    let target_v = u64::from_ne_bytes([target; 8]);

    let check_chunk = |pos: usize| -> bool {
        let w = u64::from_le_bytes(haystack[pos..pos + 8].try_into().unwrap());
        let d = (w | mask_v) ^ target_v;
        let mut bits = d.wrapping_sub(LO) & !d & HI;
        while bits != 0 {
            let offset = (bits.trailing_zeros() >> 3) as usize;
            if (haystack[pos + offset] | mask) == target {
                return true;
            }
            bits &= bits - 1;
        }
        false
    };

    let mut pos = 0;
    while pos + 8 <= len {
        if check_chunk(pos) {
            return true;
        }
        pos += 8;
    }
    if pos < len && check_chunk(len - 8) {
        return true;
    }
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn contains_single_byte_sse2(haystack: &[u8], mask: u8, target: u8) -> bool {
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };

    let len = haystack.len();
    debug_assert!(len >= 16);
    let mask_v = _mm_set1_epi8(mask as i8);
    let target_v = _mm_set1_epi8(target as i8);
    let base = haystack.as_ptr();

    let mut pos = 0;
    while pos + 16 <= len {
        // SAFETY: `pos + 16 <= len`.
        let bits = unsafe {
            let v = _mm_or_si128(_mm_loadu_si128(base.add(pos) as *const __m128i), mask_v);
            _mm_movemask_epi8(_mm_cmpeq_epi8(v, target_v))
        };
        if bits != 0 {
            return true;
        }
        pos += 16;
    }
    if pos < len {
        // SAFETY: `len >= 16`, so `(len - 16) + 16 == len`.
        let bits = unsafe {
            let v = _mm_or_si128(
                _mm_loadu_si128(base.add(len - 16) as *const __m128i),
                mask_v,
            );
            _mm_movemask_epi8(_mm_cmpeq_epi8(v, target_v))
        };
        if bits != 0 {
            return true;
        }
    }
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn contains_single_byte_avx2(haystack: &[u8], mask: u8, target: u8) -> bool {
    use std::arch::x86_64::{
        __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256,
        _mm256_set1_epi8,
    };

    let len = haystack.len();
    debug_assert!(len >= 32);
    let mask_v = _mm256_set1_epi8(mask as i8);
    let target_v = _mm256_set1_epi8(target as i8);
    let base = haystack.as_ptr();

    let mut pos = 0;
    while pos + 32 <= len {
        // SAFETY: `pos + 32 <= len`.
        let bits = unsafe {
            let v = _mm256_or_si256(_mm256_loadu_si256(base.add(pos) as *const __m256i), mask_v);
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, target_v))
        };
        if bits != 0 {
            return true;
        }
        pos += 32;
    }
    if pos < len {
        // SAFETY: `len >= 32`, so `(len - 32) + 32 == len`.
        let bits = unsafe {
            let v = _mm256_or_si256(
                _mm256_loadu_si256(base.add(len - 32) as *const __m256i),
                mask_v,
            );
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, target_v))
        };
        if bits != 0 {
            return true;
        }
    }
    false
}

/// Exact mirror of `regex_syntax::is_meta_character`.
#[inline]
fn is_regex_meta_character(c: char) -> bool {
    matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    )
}

/// Compiles a `LIKE` / `ILIKE` pattern to the `Regex` that
/// `arrow_string::predicate::regex_like(pattern, case_insensitive)` builds.
fn compile_like_regex(pattern: &str, case_insensitive: bool) -> Result<Regex> {
    #[cfg(test)]
    {
        *REGEX_COMPILE_COUNTS.entry(pattern.to_owned()).or_insert(0) += 1;
    }

    let mut result = String::with_capacity(pattern.len() * 2 + 2);
    let mut chars_iter = pattern.chars().peekable();
    match chars_iter.peek() {
        Some('%') => {
            chars_iter.next();
        }
        _ => result.push('^'),
    }

    while let Some(c) = chars_iter.next() {
        match c {
            '\\' => match chars_iter.peek() {
                Some(&next) => {
                    if is_regex_meta_character(next) {
                        result.push('\\');
                    }
                    result.push(next);
                    chars_iter.next();
                }
                None => {
                    result.push('\\');
                    result.push('\\');
                }
            },
            '%' => result.push_str(".*"),
            '_' => result.push('.'),
            c => {
                if is_regex_meta_character(c) {
                    result.push('\\');
                }
                result.push(c);
            }
        }
    }

    if result.ends_with(".*") {
        result.pop();
        result.pop();
    } else {
        result.push('$');
    }

    RegexBuilder::new(&result)
        .case_insensitive(case_insensitive)
        .dot_matches_new_line(true)
        .build()
        .map_err(|e| {
            DataFusionError::Execution(format!("Unable to build regex from LIKE pattern: {e}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use datafusion::arrow::array::{
        ArrayRef, BooleanArray, DictionaryArray, Int32Array, LargeStringArray, NullArray,
        StringArray, StringViewArray,
    };
    use datafusion::arrow::datatypes::{Int32Type, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::datasource::MemTable;
    use datafusion::execution::SessionStateBuilder;
    use datafusion::parquet::arrow::ArrowWriter;
    use datafusion::parquet::file::properties::WriterProperties;
    use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
    use tempfile::TempDir;

    fn regex_compile_count(pattern: &str) -> usize {
        REGEX_COMPILE_COUNTS
            .get(pattern)
            .map(|v| *v.value())
            .unwrap_or(0)
    }

    fn make_session(with_rule: bool, batch_size: usize) -> SessionContext {
        let mut config = SessionConfig::default()
            .with_batch_size(batch_size)
            .with_target_partitions(2);
        config.options_mut().execution.parquet.pushdown_filters = true;
        config.options_mut().execution.parquet.reorder_filters = true;
        config
            .options_mut()
            .execution
            .parquet
            .schema_force_view_types = true;

        let mut builder = SessionStateBuilder::new()
            .with_default_features()
            .with_config(config);
        if with_rule {
            builder = builder.with_optimizer_rule(Arc::new(CompiledILikeRule));
        }
        SessionContext::new_with_state(builder.build())
    }

    fn corpus_values() -> Vec<Option<String>> {
        vec![
            None,
            Some(String::new()),
            Some("a".to_owned()),
            Some("A".to_owned()),
            Some("e".to_owned()),
            Some("E".to_owned()),
            Some("k".to_owned()),
            Some("K".to_owned()),
            Some("\u{212A}".to_owned()), // K Kelvin sign -> folds to k/K
            Some("s".to_owned()),
            Some("S".to_owned()),
            Some("\u{017F}".to_owned()), // ſ Latin small letter long s -> folds to s/S
            Some("i".to_owned()),
            Some("I".to_owned()),
            Some("\u{0130}".to_owned()), // İ Latin capital I with dot above (does NOT fold to i)
            Some("\u{0131}".to_owned()), // ı Latin small dotless i (does NOT fold to I)
            Some("\u{00DF}".to_owned()), // ß sharp s (does NOT fold to SS in simple folding)
            Some("\u{FB00}".to_owned()), // ﬀ ligature (does NOT fold to FF)
            Some(" ".to_owned()),
            Some("\x00".to_owned()),
            Some("@".to_owned()),
            Some("`".to_owned()),
            Some("[".to_owned()),
            Some("{".to_owned()),
            Some("0".to_owned()),
            Some("err".to_owned()),
            Some("ERR".to_owned()),
            Some("Error".to_owned()),
            Some("ERROR".to_owned()),
            Some("error".to_owned()),
            Some("erRor".to_owned()),
            Some("eXror".to_owned()),
            Some("disk".to_owned()),
            Some("DISK".to_owned()),
            Some("di\u{017F}k".to_owned()),               // diſk
            Some("di\u{017F}\u{212A}".to_owned()),        // diſK
            Some("di\u{212A}".to_owned()),                // diK (missing s)
            Some("DI\u{017F}K_FULL".to_owned()),          // starts with disk (via ſ)
            Some("prefix_di\u{017F}\u{212A}".to_owned()), // ends with disk (via ſK)
            Some("\u{212A}elvin".to_owned()),             // Kelvin
            Some("kelvin".to_owned()),
            Some("KELVIN".to_owned()),
            Some("x\u{212A}elvin".to_owned()),
            Some("\u{017F}erver".to_owned()), // ſerver
            Some("SERVER".to_owned()),
            Some("my_\u{017F}erver".to_owned()),
            Some("status_ok".to_owned()),
            Some("STATUS_O\u{212A}".to_owned()),
            Some("STATUS_OK \u{1F680}".to_owned()),
            Some("STATUS_NO \u{1F680}".to_owned()),
            Some("\u{1F680} disk".to_owned()),
            Some("\u{1F680} info".to_owned()),
            Some("\u{1F680}x".to_owned()),
            Some("\u{1F680} ERROR in service".to_owned()),
            Some("\u{1F680} di\u{017F}\u{212A} full".to_owned()),
            Some("caf\u{00E9}".to_owned()),
            Some("CAF\u{00C9}".to_owned()),
            Some("\u{00FC}ber".to_owned()),
            Some("\u{00DC}BER".to_owned()),
            Some("stra\u{00DF}e".to_owned()),
            Some("STRASSE".to_owned()),
            Some("\u{0130}stanbul".to_owned()),
            Some("istanbul".to_owned()),
            Some("\u{0131}stanbul".to_owned()),
            Some("\u{65E5}\u{672C}\u{8A9E} ERROR \u{30C6}\u{30B9}\u{30C8}".to_owned()),
            Some("\u{65E5}\u{672C}\u{8A9E} \u{212A}elvin \u{017F}erver".to_owned()),
            Some("prefix\nERROR\nsuffix".to_owned()),
            Some("ERROR\n".to_owned()),
            Some("a\nb".to_owned()),
            Some("A\nB".to_owned()),
            Some("A\nB\n".to_owned()),
            Some("100% done_now\\end".to_owned()),
            Some("1000 doneXnow\\end".to_owned()),
            Some("a\\".to_owned()),
            Some("a.b+c*d?e(f)[g]{h}^i$j|k\\l#m&n-o~p".to_owned()),
            Some("aaaa".to_owned()),
            Some("AA".to_owned()),
            Some("long-prefix-12345-middle-long-suffix-12345".to_owned()),
            Some("LONG-EXACT-MATCH-12345".to_owned()),
            Some("long-needle-over-twelve-bytes".to_owned()),
            // Long strings (> 32 and > 64 bytes) to exercise AVX2, SSE2, SWAR, and tails
            Some(format!("{}ERROR{}", "x".repeat(31), "y".repeat(20))),
            Some(format!("{}ErRoR{}", "x".repeat(32), "y".repeat(20))),
            Some(format!("{}error", "x".repeat(67))),
            Some(format!(
                "{}di\u{017F}\u{212A}{}",
                "x".repeat(45),
                "y".repeat(19)
            )),
            Some(format!(
                "{}LONG-NEEDLE-OVER-TWELVE-BYTES{}",
                "z".repeat(40),
                "w".repeat(40)
            )),
            Some("q".repeat(95)),
        ]
    }

    fn build_batches_for_type(dt: &DataType) -> (Arc<Schema>, Vec<RecordBatch>) {
        let values = corpus_values();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("s", dt.clone(), true),
        ]));

        // Split into multiple small batches to ensure multi-batch execution paths are hit.
        let mut batches = Vec::new();
        for (chunk_idx, chunk) in values.chunks(17).enumerate() {
            let base_id = (chunk_idx * 17) as i32;
            let ids = Arc::new(Int32Array::from_iter_values(
                base_id..base_id + chunk.len() as i32,
            )) as ArrayRef;
            let col: ArrayRef = match dt {
                DataType::Utf8 => Arc::new(StringArray::from(
                    chunk.iter().map(|v| v.as_deref()).collect::<Vec<_>>(),
                )),
                DataType::LargeUtf8 => Arc::new(LargeStringArray::from(
                    chunk.iter().map(|v| v.as_deref()).collect::<Vec<_>>(),
                )),
                DataType::Utf8View => Arc::new(StringViewArray::from(
                    chunk.iter().map(|v| v.as_deref()).collect::<Vec<_>>(),
                )),
                DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8 => {
                    // Include both NULL keys and a NULL dictionary value slot (index 0).
                    let mut dict_vals: Vec<Option<&str>> = vec![None];
                    let mut keys: Vec<Option<i32>> = Vec::with_capacity(chunk.len());
                    for (i, item) in chunk.iter().enumerate() {
                        match item {
                            None if i % 2 == 0 => keys.push(None), // NULL key
                            None => keys.push(Some(0)),            // key pointing to NULL value
                            Some(s) => {
                                let idx = dict_vals.len() as i32;
                                dict_vals.push(Some(s.as_str()));
                                keys.push(Some(idx));
                            }
                        }
                    }
                    let keys_arr = Int32Array::from(keys);
                    let vals_arr = Arc::new(StringArray::from(dict_vals)) as ArrayRef;
                    Arc::new(DictionaryArray::<Int32Type>::try_new(keys_arr, vals_arr).unwrap())
                }
                DataType::Dictionary(k, v)
                    if **k == DataType::Int32 && **v == DataType::Utf8View =>
                {
                    let mut dict_vals: Vec<Option<&str>> = vec![None];
                    let mut keys: Vec<Option<i32>> = Vec::with_capacity(chunk.len());
                    for (i, item) in chunk.iter().enumerate() {
                        match item {
                            None if i % 2 == 0 => keys.push(None),
                            None => keys.push(Some(0)),
                            Some(s) => {
                                let idx = dict_vals.len() as i32;
                                dict_vals.push(Some(s.as_str()));
                                keys.push(Some(idx));
                            }
                        }
                    }
                    let keys_arr = Int32Array::from(keys);
                    let vals_arr = Arc::new(StringViewArray::from(dict_vals)) as ArrayRef;
                    Arc::new(DictionaryArray::<Int32Type>::try_new(keys_arr, vals_arr).unwrap())
                }
                other => panic!("unexpected test type: {other:?}"),
            };

            batches.push(RecordBatch::try_new(Arc::clone(&schema), vec![ids, col]).unwrap());
        }
        (schema, batches)
    }

    fn collect_id_bool(batches: &[RecordBatch]) -> Vec<(i32, Option<bool>)> {
        let mut out = Vec::new();
        for batch in batches {
            let ids = batch.column(0).as_primitive::<Int32Type>();
            let flags = batch.column(1).as_boolean();
            for i in 0..batch.num_rows() {
                out.push((ids.value(i), flags.is_valid(i).then(|| flags.value(i))));
            }
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }

    fn collect_ids(batches: &[RecordBatch]) -> Vec<i32> {
        let mut out = Vec::new();
        for batch in batches {
            let ids = batch.column(0).as_primitive::<Int32Type>();
            for i in 0..batch.num_rows() {
                out.push(ids.value(i));
            }
        }
        out.sort_unstable();
        out
    }

    #[tokio::test]
    async fn differential_ilike_matches_native_datafusion_across_all_types_and_patterns() {
        let types = [
            DataType::Utf8,
            DataType::LargeUtf8,
            DataType::Utf8View,
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
        ];

        let patterns = [
            // Contains (no k/s)
            "%error%",
            "%err%",
            "%e%",
            "%0%",
            "% %",
            "%@%",
            "%`%",
            "%[%",
            "%{%",
            "%a.b+c*%",
            "%aa%",
            "%aaaa%",
            "%long-needle-over-twelve-bytes%",
            // Contains (with k/s)
            "%k%",
            "%s%",
            "%disk%",
            "%kelvin%",
            "%server%",
            "%status_ok%",
            // StartsWith
            "err%",
            "error%",
            "long-prefix-12345%",
            "k%",
            "s%",
            "disk%",
            "kelvin%",
            "server%",
            "status_ok%",
            // EndsWith
            "%err",
            "%error",
            "%long-suffix-12345",
            "%k",
            "%s",
            "%disk",
            "%kelvin",
            "%server",
            "%status_ok",
            // Exact
            "",
            "e",
            "error",
            " ",
            "@",
            "k",
            "s",
            "disk",
            "kelvin",
            "server",
            "a\nb",
            "long-exact-match-12345",
            // Wildcard-only / repeated %
            "%",
            "%%",
            "%%%",
            "%%error%%",
            "%%disk%%",
            // `_`, inner `%`, and backslash escape fallback
            "e_ror",
            "%e_r%",
            "err%xyz",
            "%long%suffix%",
            r"%100\%%",
            r"%done\_now%",
            r"%end\\%",
            r"%\\end",
            r"a\",
            // Non-ASCII patterns
            "%caf\u{00E9}%",
            "%\u{00FC}ber%",
            "%\u{212A}%",
            "%\u{017F}%",
            "%\u{0130}%",
            "%\u{0131}%",
            "%\u{00DF}%",
            "%\u{65E5}\u{672C}\u{8A9E}%",
            "%\u{1F680}%",
        ];

        for dt in &types {
            let (schema, batches) = build_batches_for_type(dt);
            let native_ctx = make_session(false, 16);
            let opt_ctx = make_session(true, 16);

            native_ctx
                .register_table(
                    "t",
                    Arc::new(
                        MemTable::try_new(Arc::clone(&schema), vec![batches.clone()]).unwrap(),
                    ),
                )
                .unwrap();
            opt_ctx
                .register_table(
                    "t",
                    Arc::new(MemTable::try_new(Arc::clone(&schema), vec![batches]).unwrap()),
                )
                .unwrap();

            for pattern in patterns {
                let sql_lit = pattern.replace('\'', "''");
                for op in ["ILIKE", "NOT ILIKE"] {
                    // 1. Projection test: verifies NULL propagation, exact boolean values,
                    //    and output column schema name preservation.
                    let proj_sql = format!("SELECT id, s {op} '{sql_lit}' FROM t");
                    let native_df = native_ctx.sql(&proj_sql).await.unwrap();
                    let opt_df = opt_ctx.sql(&proj_sql).await.unwrap();
                    assert_eq!(
                        native_df.schema().fields(),
                        opt_df.schema().fields(),
                        "schema mismatch for {dt:?} / `{proj_sql}`"
                    );
                    let native_rows = collect_id_bool(&native_df.collect().await.unwrap());
                    let opt_rows = collect_id_bool(&opt_df.collect().await.unwrap());
                    assert_eq!(
                        native_rows, opt_rows,
                        "projection mismatch for {dt:?} / `{proj_sql}`"
                    );

                    // 2. FilterExec WHERE test.
                    let where_sql = format!("SELECT id FROM t WHERE s {op} '{sql_lit}'");
                    let native_ids = collect_ids(
                        &native_ctx
                            .sql(&where_sql)
                            .await
                            .unwrap()
                            .collect()
                            .await
                            .unwrap(),
                    );
                    let opt_ids = collect_ids(
                        &opt_ctx
                            .sql(&where_sql)
                            .await
                            .unwrap()
                            .collect()
                            .await
                            .unwrap(),
                    );
                    assert_eq!(
                        native_ids, opt_ids,
                        "filter mismatch for {dt:?} / `{where_sql}`"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn differential_explicit_escape_and_compound_queries() {
        let (schema, batches) = build_batches_for_type(&DataType::Utf8View);
        let native_ctx = make_session(false, 16);
        let opt_ctx = make_session(true, 16);

        native_ctx
            .register_table(
                "t",
                Arc::new(MemTable::try_new(Arc::clone(&schema), vec![batches.clone()]).unwrap()),
            )
            .unwrap();
        opt_ctx
            .register_table(
                "t",
                Arc::new(MemTable::try_new(Arc::clone(&schema), vec![batches]).unwrap()),
            )
            .unwrap();

        let queries = [
            // Parseable alert-style ESCAPE '\'
            r"SELECT id FROM t WHERE s ILIKE '%error%' ESCAPE '\'",
            r"SELECT id FROM t WHERE s ILIKE '%disk%' ESCAPE '\'",
            r"SELECT id FROM t WHERE s NOT ILIKE '%error%' ESCAPE '\'",
            r"SELECT id FROM t WHERE s ILIKE '%done\_now%' ESCAPE '\'",
            // Multiple distinct ILIKE predicates in one query (tests Eq/Hash/schema_name isolation)
            "SELECT id FROM t WHERE s ILIKE '%e%' AND s NOT ILIKE '%disk%'",
            "SELECT id FROM t WHERE s ILIKE '%error%' OR s ILIKE '%kelvin%'",
            "SELECT id FROM t WHERE NOT (s ILIKE '%error%')",
            // Scalar / NULL constant folding
            "SELECT 'Hello World' ILIKE '%WORLD%' AS a, 'Hello World' NOT ILIKE '%WORLD%' AS b",
            "SELECT CAST(NULL AS VARCHAR) ILIKE '%a%' AS a, CAST(NULL AS VARCHAR) NOT ILIKE '%a%' AS b",
            // Aggregate FILTER and CASE
            "SELECT COUNT(*) FILTER (WHERE s ILIKE '%error%') AS c1, COUNT(*) FILTER (WHERE s ILIKE '%disk%') AS c2 FROM t",
            "SELECT id, CASE WHEN s ILIKE '%error%' THEN 1 WHEN s ILIKE '%disk%' THEN 2 ELSE 0 END AS tag FROM t ORDER BY id",
        ];

        for sql in queries {
            let native = native_ctx.sql(sql).await.unwrap().collect().await.unwrap();
            let opt = opt_ctx.sql(sql).await.unwrap().collect().await.unwrap();
            let native_pretty = datafusion::arrow::util::pretty::pretty_format_batches(&native)
                .unwrap()
                .to_string();
            let opt_pretty = datafusion::arrow::util::pretty::pretty_format_batches(&opt)
                .unwrap()
                .to_string();
            assert_eq!(native_pretty, opt_pretty, "mismatch for `{sql}`");
        }

        // A non-backslash ESCAPE is normalized by the rule; stock DataFusion
        // rejects it, and so does the rule when the pattern cannot be translated.
        let ids = |sql: &'static str| {
            let ctx = opt_ctx.clone();
            async move { ctx.sql(sql).await.unwrap().collect().await }
        };
        assert_eq!(
            collect_ids(
                &ids("SELECT id FROM t WHERE s ILIKE '%error%' ESCAPE '/' ORDER BY id")
                    .await
                    .unwrap()
            ),
            collect_ids(
                &ids("SELECT id FROM t WHERE s ILIKE '%error%' ORDER BY id")
                    .await
                    .unwrap()
            ),
        );
        for (ctx, sql) in [
            (
                &native_ctx,
                "SELECT id FROM t WHERE s ILIKE '%error%' ESCAPE '/'",
            ),
            (
                &opt_ctx,
                "SELECT id FROM t WHERE s ILIKE '%error/' ESCAPE '/'",
            ),
        ] {
            let err = ctx.sql(sql).await.unwrap().collect().await.unwrap_err();
            assert!(
                err.to_string().contains("escape_char"),
                "unexpected error for `{sql}`: {err}"
            );
        }
    }

    #[test]
    fn unicode_simple_case_folding_only_k_and_s_have_non_ascii_partners() {
        // Verify exhaustively across all 1,112,064 Unicode scalar values that
        // ONLY U+212A (K -> k/K) and U+017F (ſ -> s/S) fold from non-ASCII onto
        // any ASCII byte under regex's Unicode simple case folding.
        let any_ascii = RegexBuilder::new(r"^[\x00-\x7f]$")
            .case_insensitive(true)
            .dot_matches_new_line(true)
            .build()
            .unwrap();

        let mut non_ascii_folding_to_ascii = Vec::new();
        let mut buf = [0u8; 4];
        for cp in 0x80u32..=0x10FFFFu32 {
            if let Some(c) = char::from_u32(cp) {
                let s = c.encode_utf8(&mut buf);
                if any_ascii.is_match(s) {
                    non_ascii_folding_to_ascii.push(c);
                }
            }
        }
        assert_eq!(non_ascii_folding_to_ascii, vec!['\u{017F}', '\u{212A}']);

        // Confirm the exact ASCII bytes each of those two code points matches.
        for (non_ascii, expected_ascii) in [
            ("\u{017F}", vec![b'S', b's']),
            ("\u{212A}", vec![b'K', b'k']),
        ] {
            let mut matched_bytes = Vec::new();
            for b in 0u8..=127u8 {
                let ch = b as char;
                let mut pat = String::from("^");
                if is_regex_meta_character(ch) {
                    pat.push('\\');
                }
                pat.push(ch);
                pat.push('$');
                let re = RegexBuilder::new(&pat)
                    .case_insensitive(true)
                    .dot_matches_new_line(true)
                    .build()
                    .unwrap();
                if re.is_match(non_ascii) {
                    matched_bytes.push(b);
                }
            }
            assert_eq!(matched_bytes, expected_ascii);
        }
    }

    #[test]
    fn simd_swar_and_scalar_contains_agree_across_all_lengths_and_alignments() {
        let needles = [
            "e",
            "0",
            " ",
            "@",
            "ab",
            "aa",
            "err",
            "error",
            "aaaa",
            "Error-42_Test",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdefX",
        ];

        for raw_needle in needles {
            let pat = format!("%{raw_needle}%");
            let needle = AsciiNeedle::new(raw_needle, &pat);
            let m = raw_needle.len();

            for hay_len in 0..=96 {
                // Non-matching filler that cannot accidentally contain any needle byte.
                let filler = b'~';
                let base = vec![filler; hay_len];

                assert!(
                    !needle.contains_ascii_ci(&base),
                    "false positive on filler len={hay_len} needle={raw_needle:?}"
                );
                if hay_len >= m && m >= 2 && hay_len - m + 1 >= 8 {
                    assert!(!needle.contains_swar(&base, hay_len - m + 1));
                }

                // Near-match with flipped case-mask trap bytes (@ vs `, NUL vs space).
                if hay_len >= m {
                    let mut trap = base.clone();
                    for (j, &nb) in needle.lower.iter().enumerate() {
                        trap[j] = match nb {
                            b' ' => 0x00,
                            b'`' => b'@',
                            b'{' => b'[',
                            other => other ^ 0x01,
                        };
                    }
                    assert!(
                        !needle.contains_ascii_ci(&trap),
                        "false positive on trap len={hay_len} needle={raw_needle:?}"
                    );
                }

                if hay_len < m {
                    continue;
                }

                // Match at every valid start position with alternating case.
                let n_starts = hay_len - m + 1;
                let mixed: Vec<u8> = raw_needle
                    .bytes()
                    .enumerate()
                    .map(|(i, b)| {
                        if i % 2 == 0 {
                            b.to_ascii_uppercase()
                        } else {
                            b.to_ascii_lowercase()
                        }
                    })
                    .collect();

                for pos in 0..n_starts {
                    let mut hay = base.clone();
                    hay[pos..pos + m].copy_from_slice(&mixed);

                    assert!(
                        needle.contains_ascii_ci(&hay),
                        "missed match needle={raw_needle:?} hay_len={hay_len} pos={pos}"
                    );
                    if m == 1 && hay_len >= 8 {
                        assert!(contains_single_byte_swar(
                            &hay,
                            needle.rare1_mask,
                            needle.rare1_target
                        ));
                    } else if m >= 2 && n_starts >= 8 {
                        assert!(needle.contains_swar(&hay, n_starts));
                    }
                    #[cfg(target_arch = "x86_64")]
                    if m >= 2 && n_starts >= 16 {
                        // SAFETY: SSE2 is baseline on x86_64 and `n_starts >= 16`.
                        assert!(unsafe { needle.contains_sse2(&hay, n_starts) });
                        if n_starts >= 32 && std::arch::is_x86_feature_detected!("avx2") {
                            // SAFETY: AVX2 was detected above and `n_starts >= 32`.
                            assert!(unsafe { needle.contains_avx2(&hay, n_starts) });
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn regex_is_compiled_at_most_once_across_many_batches() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("msg", DataType::Utf8View, true),
        ]));

        // 25 separate RecordBatches to verify zero per-batch recompilation.
        let ascii_batches: Vec<RecordBatch> = (0..25)
            .map(|b| {
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int32Array::from(vec![b * 2, b * 2 + 1])),
                        Arc::new(StringViewArray::from(vec![
                            Some("alpha-uniq-beta-gamma-timeout-socket-uniq"),
                            Some("plain-line-without-match"),
                        ])),
                    ],
                )
                .unwrap()
            })
            .collect();

        let unicode_batches: Vec<RecordBatch> = (0..25)
            .map(|b| {
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int32Array::from(vec![b * 2, b * 2 + 1])),
                        Arc::new(StringViewArray::from(vec![
                            Some("alpha-uniq-beta-gamma \u{1F680} \u{017F}ocket-uniq"),
                            Some("plain \u{65E5}\u{672C}\u{8A9E} line"),
                        ])),
                    ],
                )
                .unwrap()
            })
            .collect();

        let ctx = make_session(true, 2);
        ctx.register_table(
            "t_ascii",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![ascii_batches]).unwrap()),
        )
        .unwrap();
        ctx.register_table(
            "t_unicode",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![unicode_batches]).unwrap()),
        )
        .unwrap();

        // 1. ASCII needle without k/s: 0 regex compiles even on Unicode batches.
        let pat_no_ks = "%alpha-uniq%";
        let out = ctx
            .sql(&format!(
                "SELECT COUNT(*) FROM t_unicode WHERE msg ILIKE '{pat_no_ks}'"
            ))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(regex_compile_count(pat_no_ks), 0);
        assert_eq!(
            out[0]
                .column(0)
                .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                .value(0),
            25
        );

        // 2. ASCII needle WITH k/s on all-ASCII batches: 0 regex compiles (lazy fallback unused).
        let pat_ks = "%socket-uniq%";
        let out = ctx
            .sql(&format!(
                "SELECT COUNT(*) FROM t_ascii WHERE msg ILIKE '{pat_ks}'"
            ))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(regex_compile_count(pat_ks), 0);
        assert_eq!(
            out[0]
                .column(0)
                .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                .value(0),
            25
        );

        // 3. Same k/s needle on 25 Unicode batches: compiles fallback regex ONCE total (not 25x).
        let out = ctx
            .sql(&format!(
                "SELECT COUNT(*) FROM t_unicode WHERE msg ILIKE '{pat_ks}'"
            ))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(regex_compile_count(pat_ks), 1);
        assert_eq!(
            out[0]
                .column(0)
                .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                .value(0),
            25
        );

        // 4. Wildcard/regex pattern across 25 batches: compiles ONCE total (not 25x).
        let pat_wc = "%alpha-uniq_beta%gamma%";
        let out = ctx
            .sql(&format!(
                "SELECT COUNT(*) FROM t_unicode WHERE msg ILIKE '{pat_wc}'"
            ))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(regex_compile_count(pat_wc), 1);
        assert_eq!(
            out[0]
                .column(0)
                .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                .value(0),
            25
        );
    }

    #[tokio::test]
    async fn parquet_filter_pushdown_preserved_in_explain_and_execution() {
        let dir = TempDir::new().unwrap();
        let file1 = dir.path().join("part1.parquet");
        let file2 = dir.path().join("part2.parquet");

        // File 1: full schema with multiple small row groups.
        let schema1 = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("msg", DataType::Utf8, true),
        ]));
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(8))
            .build();
        let mut writer1 = ArrowWriter::try_new(
            std::fs::File::create(&file1).unwrap(),
            Arc::clone(&schema1),
            Some(props),
        )
        .unwrap();
        let vals = corpus_values();
        let ids = Arc::new(Int32Array::from_iter_values(0..vals.len() as i32)) as ArrayRef;
        let msgs = Arc::new(StringArray::from(
            vals.iter().map(|v| v.as_deref()).collect::<Vec<_>>(),
        )) as ArrayRef;
        writer1
            .write(&RecordBatch::try_new(Arc::clone(&schema1), vec![ids, msgs]).unwrap())
            .unwrap();
        writer1.close().unwrap();

        // File 2: schema evolution — missing `msg` column (all NULLs for `msg`).
        let schema2 = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
        let mut writer2 = ArrowWriter::try_new(
            std::fs::File::create(&file2).unwrap(),
            Arc::clone(&schema2),
            None,
        )
        .unwrap();
        let extra_ids = Arc::new(Int32Array::from(vec![1000, 1001, 1002])) as ArrayRef;
        writer2
            .write(&RecordBatch::try_new(Arc::clone(&schema2), vec![extra_ids]).unwrap())
            .unwrap();
        writer2.close().unwrap();

        let native_ctx = make_session(false, 8);
        let opt_ctx = make_session(true, 8);

        let dir_url = format!("{}/", dir.path().display());
        native_ctx
            .register_parquet("logs", &dir_url, ParquetReadOptions::default())
            .await
            .unwrap();
        opt_ctx
            .register_parquet("logs", &dir_url, ParquetReadOptions::default())
            .await
            .unwrap();

        // Verify EXPLAIN shows predicate pushed down into Parquet DataSourceExec with no FilterExec.
        for (sql, expected_udf) in [
            (
                "EXPLAIN SELECT id, msg FROM logs WHERE msg ILIKE '%error%'",
                "compiled_ilike(",
            ),
            (
                "EXPLAIN SELECT id FROM logs WHERE msg ILIKE '%error%'",
                "compiled_ilike(",
            ),
            (
                "EXPLAIN SELECT id FROM logs WHERE msg NOT ILIKE '%disk%'",
                "compiled_not_ilike(",
            ),
            (
                r"EXPLAIN SELECT id FROM logs WHERE msg ILIKE '%error%' ESCAPE '\'",
                "compiled_ilike(",
            ),
        ] {
            let batches = opt_ctx.sql(sql).await.unwrap().collect().await.unwrap();
            let explain = datafusion::arrow::util::pretty::pretty_format_batches(&batches)
                .unwrap()
                .to_string();
            assert!(
                explain.contains("DataSourceExec:") && explain.contains("predicate="),
                "expected Parquet DataSourceExec predicate in EXPLAIN for `{sql}`:\n{explain}"
            );
            assert!(
                explain.contains(expected_udf),
                "expected `{expected_udf}` in Parquet predicate for `{sql}`:\n{explain}"
            );
            assert!(
                !explain.contains("FilterExec:"),
                "filter was NOT pushed down to ParquetSource for `{sql}`:\n{explain}"
            );
        }

        // Verify case-sensitive LIKE is NOT rewritten (preserves Parquet prefix pruning).
        let like_explain = datafusion::arrow::util::pretty::pretty_format_batches(
            &opt_ctx
                .sql("EXPLAIN SELECT id FROM logs WHERE msg LIKE 'err%'")
                .await
                .unwrap()
                .collect()
                .await
                .unwrap(),
        )
        .unwrap()
        .to_string();
        assert!(
            !like_explain.contains("compiled_ilike") && like_explain.contains("LIKE"),
            "case-sensitive LIKE should remain untouched:\n{like_explain}"
        );

        // Verify Parquet execution results (including multi-row-group + missing-column file2)
        // match native DataFusion identically.
        for sql in [
            "SELECT id FROM logs WHERE msg ILIKE '%error%'",
            "SELECT id FROM logs WHERE msg NOT ILIKE '%error%'",
            "SELECT id FROM logs WHERE msg ILIKE '%disk%'",
            "SELECT id FROM logs WHERE msg NOT ILIKE '%disk%'",
            "SELECT id FROM logs WHERE msg ILIKE 'status_ok%'",
            "SELECT id FROM logs WHERE msg ILIKE '%kelvin'",
            "SELECT id FROM logs WHERE msg ILIKE 'disk'",
            "SELECT id FROM logs WHERE msg ILIKE '%%'",
            "SELECT id FROM logs WHERE msg NOT ILIKE '%%'",
            "SELECT id FROM logs WHERE msg ILIKE '%e_r%'",
            r"SELECT id FROM logs WHERE msg ILIKE '%100\%%' ESCAPE '\'",
        ] {
            let native_ids =
                collect_ids(&native_ctx.sql(sql).await.unwrap().collect().await.unwrap());
            let opt_ids = collect_ids(&opt_ctx.sql(sql).await.unwrap().collect().await.unwrap());
            assert_eq!(
                native_ids, opt_ids,
                "Parquet execution mismatch for `{sql}`"
            );
        }
    }

    #[test]
    fn direct_matcher_handles_null_array_empty_and_match_all() {
        let matcher = CompiledMatcher::try_new("%%", true).unwrap();
        assert!(matches!(matcher.kind, MatcherKind::MatchAll));

        let udf = CompiledILikeUdf::new("%%".to_owned(), true, false, Arc::new(matcher));
        let null_arr = NullArray::new(4);
        let out = udf.eval_array(&null_arr).unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out.null_count(), 4);

        let empty = StringViewArray::from(Vec::<Option<&str>>::new());
        let out = udf.eval_array(&empty).unwrap();
        assert!(out.is_empty());

        let mixed = StringViewArray::from(vec![Some("abc"), None, Some("")]);
        let out = udf.eval_array(&mixed).unwrap();
        assert_eq!(out, BooleanArray::from(vec![Some(true), None, Some(true)]));

        let negated = CompiledILikeUdf::new(
            "%%".to_owned(),
            true,
            true,
            Arc::new(CompiledMatcher::try_new("%%", true).unwrap()),
        );
        let out = negated.eval_array(&mixed).unwrap();
        assert_eq!(
            out,
            BooleanArray::from(vec![Some(false), None, Some(false)])
        );

        // Sliced array checks across Utf8, LargeUtf8, Utf8View, and Dictionary.
        let sliced_view = mixed.slice(1, 2);
        let out = udf.eval_array(&sliced_view).unwrap();
        assert_eq!(out, BooleanArray::from(vec![None, Some(true)]));

        let err_udf = CompiledILikeUdf::new(
            "%disk%".to_owned(),
            true,
            false,
            Arc::new(CompiledMatcher::try_new("%disk%", true).unwrap()),
        );
        let not_err_udf = CompiledILikeUdf::new(
            "%disk%".to_owned(),
            true,
            true,
            Arc::new(CompiledMatcher::try_new("%disk%", true).unwrap()),
        );

        let utf8 = StringArray::from(vec![
            Some("ok"),
            Some("di\u{017F}\u{212A}"),
            None,
            Some("DISK"),
        ]);
        let large_utf8 = LargeStringArray::from(vec![
            Some("ok"),
            Some("di\u{017F}\u{212A}"),
            None,
            Some("DISK"),
        ]);
        let view = StringViewArray::from(vec![
            Some("ok"),
            Some("long_prefix_di\u{017F}\u{212A}_suffix"),
            None,
            Some("DISK"),
        ]);
        for arr in [
            Arc::new(utf8) as ArrayRef,
            Arc::new(large_utf8) as ArrayRef,
            Arc::new(view) as ArrayRef,
        ] {
            let sliced = arr.slice(1, 3);
            assert_eq!(
                err_udf.eval_array(sliced.as_ref()).unwrap(),
                BooleanArray::from(vec![Some(true), None, Some(true)])
            );
            assert_eq!(
                not_err_udf.eval_array(sliced.as_ref()).unwrap(),
                BooleanArray::from(vec![Some(false), None, Some(false)])
            );
        }

        // Direct Dictionary tests across multiple key/value types with NULL keys & values.
        use datafusion::arrow::array::{Int16Array, UInt8Array};
        use datafusion::arrow::datatypes::{Int16Type, UInt8Type};

        let u8_dict = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), None, Some(1), Some(2)]),
            Arc::new(StringArray::from(vec![
                None,
                Some("di\u{017F}k"),
                Some("other"),
            ])),
        )
        .unwrap();
        assert_eq!(
            err_udf.eval_array(&u8_dict).unwrap(),
            BooleanArray::from(vec![None, None, Some(true), Some(false)])
        );
        assert_eq!(
            not_err_udf.eval_array(&u8_dict).unwrap(),
            BooleanArray::from(vec![None, None, Some(false), Some(true)])
        );

        let i16_large_dict = DictionaryArray::<Int16Type>::try_new(
            Int16Array::from(vec![Some(0), None, Some(1), Some(2)]),
            Arc::new(LargeStringArray::from(vec![
                None,
                Some("DISK"),
                Some("other"),
            ])),
        )
        .unwrap();
        assert_eq!(
            err_udf.eval_array(&i16_large_dict).unwrap(),
            BooleanArray::from(vec![None, None, Some(true), Some(false)])
        );

        let i32_view_dict = DictionaryArray::<Int32Type>::try_new(
            Int32Array::from(vec![Some(0), None, Some(1), Some(2)]),
            Arc::new(StringViewArray::from(vec![
                None,
                Some("very_long_prefix_di\u{017F}\u{212A}_suffix"),
                Some("other"),
            ])),
        )
        .unwrap();
        let sliced_dict = i32_view_dict.slice(1, 3);
        assert_eq!(
            err_udf.eval_array(&sliced_dict).unwrap(),
            BooleanArray::from(vec![None, Some(true), Some(false)])
        );
        assert_eq!(
            not_err_udf.eval_array(&sliced_dict).unwrap(),
            BooleanArray::from(vec![None, Some(false), Some(true)])
        );
    }

    #[tokio::test]
    async fn dictionary_utf8_view_unwraps_redundant_cast_in_plan() {
        let dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View));
        let (schema, batches) = build_batches_for_type(&dt);
        let ctx = make_session(true, 16);
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
        )
        .unwrap();

        let explain = datafusion::arrow::util::pretty::pretty_format_batches(
            &ctx.sql("EXPLAIN SELECT id FROM t WHERE s ILIKE '%error%'")
                .await
                .unwrap()
                .collect()
                .await
                .unwrap(),
        )
        .unwrap()
        .to_string();
        assert!(
            explain.contains("compiled_ilike(s@1)") || explain.contains("compiled_ilike(t.s)"),
            "expected unwrapped dictionary column in compiled_ilike:\n{explain}"
        );
        assert!(
            !explain.contains("CAST(s@1 AS Utf8View)"),
            "redundant dictionary-to-Utf8View cast should be unwrapped:\n{explain}"
        );
    }

    #[test]
    fn exhaustive_unicode_bmp_case_folding_differential_against_arrow_ilike() {
        use datafusion::arrow::array::{LargeStringArray, StringArray};
        use datafusion::arrow::compute::kernels::comparison::{ilike, nilike};

        // Build all valid Unicode BMP scalar values (0x0000..=0xFFFF) plus NULLs
        // and multi-character edge cases (prefix/suffix/contains/long StringView).
        let mut rows: Vec<Option<String>> = Vec::with_capacity(65_600);
        rows.push(None);
        rows.push(Some(String::new()));
        for cp in 0u32..=0xFFFF {
            if let Some(ch) = char::from_u32(cp) {
                rows.push(Some(ch.to_string()));
            }
        }
        // Add multi-char strings exercising exact, starts_with, ends_with, contains,
        // non-ASCII without 0xE2/0xC5 (CJK/emoji/Latin-1), and long out-of-line views.
        for extra in [
            "K",
            "ſ",
            "aK",
            "Ka",
            "aKb",
            "aſs",
            "ſa",
            "a\u{017F}",
            "01234567890123456789K",
            "01234567890123456789ſ",
            "K01234567890123456789",
            "ſ01234567890123456789",
            "日本語のログメッセージエラー",
            "🔥🚀 café résumé naïve",
            "123-456_789",
            "10.0.0.1:8080",
            "k",
            "K",
            "s",
            "S",
            "disk",
            "diſK",
            "prefix_diſK_suffix",
        ] {
            rows.push(Some(extra.to_owned()));
        }
        rows.push(None);

        let utf8 = StringArray::from(rows.clone());
        let large = LargeStringArray::from(rows.clone());
        let view = StringViewArray::from(rows.clone());

        let patterns = [
            "k",
            "s",
            "k%",
            "s%",
            "%k",
            "%s",
            "%k%",
            "%s%",
            "disk",
            "%disk%",
            "disk%",
            "%disk",
            "a",
            "0",
            "123-456\\_789",
            "10.0.0.1:8080",
            "",
        ];

        for pattern in patterns {
            let matcher = Arc::new(CompiledMatcher::try_new(pattern, true).unwrap());
            let pat_utf8 = StringArray::new_scalar(pattern);
            let pat_large = LargeStringArray::new_scalar(pattern);
            let pat_view = StringViewArray::new_scalar(pattern);

            for negated in [false, true] {
                let udf =
                    CompiledILikeUdf::new(pattern.to_owned(), true, negated, Arc::clone(&matcher));

                let expected_utf8 = if negated {
                    nilike(&utf8, &pat_utf8).unwrap()
                } else {
                    ilike(&utf8, &pat_utf8).unwrap()
                };
                assert_eq!(
                    udf.eval_array(&utf8).unwrap(),
                    expected_utf8,
                    "Utf8 mismatch for pattern={pattern:?} negated={negated}"
                );

                let expected_large = if negated {
                    nilike(&large, &pat_large).unwrap()
                } else {
                    ilike(&large, &pat_large).unwrap()
                };
                assert_eq!(
                    udf.eval_array(&large).unwrap(),
                    expected_large,
                    "LargeUtf8 mismatch for pattern={pattern:?} negated={negated}"
                );

                let expected_view = if negated {
                    nilike(&view, &pat_view).unwrap()
                } else {
                    ilike(&view, &pat_view).unwrap()
                };
                assert_eq!(
                    udf.eval_array(&view).unwrap(),
                    expected_view,
                    "StringView mismatch for pattern={pattern:?} negated={negated}"
                );
            }
        }
    }

    #[tokio::test]
    async fn letter_free_ilike_literal_rewrites_to_equality_for_pruning_with_3vl_parity() {
        for dt in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
            let (schema, batches) = build_batches_for_type(&dt);
            let ctx_opt = make_session(true, 16);
            let ctx_ref = make_session(false, 16);
            ctx_opt
                .register_table(
                    "t",
                    Arc::new(MemTable::try_new(schema.clone(), vec![batches.clone()]).unwrap()),
                )
                .unwrap();
            ctx_ref
                .register_table(
                    "t",
                    Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
                )
                .unwrap();

            for sql in [
                "SELECT id, s ILIKE '12345' FROM t ORDER BY id",
                "SELECT id, s NOT ILIKE '12345' FROM t ORDER BY id",
                "SELECT id, s ILIKE '' FROM t ORDER BY id",
                "SELECT id, s ILIKE '10.0.0.1:8080' FROM t ORDER BY id",
                "SELECT id, s ILIKE '100\\%' FROM t ORDER BY id",
            ] {
                let explain = datafusion::arrow::util::pretty::pretty_format_batches(
                    &ctx_opt
                        .sql(&format!("EXPLAIN {sql}"))
                        .await
                        .unwrap()
                        .collect()
                        .await
                        .unwrap(),
                )
                .unwrap()
                .to_string();
                assert!(
                    !explain.contains("compiled_ilike"),
                    "letter-free literal ILIKE should rewrite to = / !=, not compiled_ilike:\n{explain}"
                );
                let got =
                    collect_id_bool(&ctx_opt.sql(sql).await.unwrap().collect().await.unwrap());
                let want =
                    collect_id_bool(&ctx_ref.sql(sql).await.unwrap().collect().await.unwrap());
                assert_eq!(got, want, "3VL parity mismatch for {dt:?} sql={sql}");
            }
        }
    }

    // ---------------------------------------------------------------------
    // Escaped literals, case-sensitive LIKE, prefilter, per-thread regexes
    // and the repeated-view memo.
    // ---------------------------------------------------------------------

    use datafusion::arrow::array::StringViewBuilder;
    use datafusion::arrow::compute::kernels::comparison::{ilike, like, nilike, nlike};
    use proptest::prelude::*;

    /// What stock DataFusion computes for `haystacks [NOT] [I]LIKE pattern`.
    fn arrow_like(
        haystacks: &dyn Array,
        pattern: &str,
        case_insensitive: bool,
        negated: bool,
    ) -> BooleanArray {
        let kernel = match (case_insensitive, negated) {
            (false, false) => like,
            (false, true) => nlike,
            (true, false) => ilike,
            (true, true) => nilike,
        };
        match haystacks.data_type() {
            DataType::Utf8 => kernel(
                haystacks.as_string::<i32>(),
                &StringArray::new_scalar(pattern),
            ),
            DataType::LargeUtf8 => kernel(
                haystacks.as_string::<i64>(),
                &LargeStringArray::new_scalar(pattern),
            ),
            DataType::Utf8View => kernel(
                haystacks.as_string_view(),
                &StringViewArray::new_scalar(pattern),
            ),
            other => panic!("unexpected haystack type {other}"),
        }
        .unwrap()
    }

    fn compiled_like(
        haystacks: &dyn Array,
        pattern: &str,
        case_insensitive: bool,
        negated: bool,
    ) -> BooleanArray {
        let matcher = Arc::new(CompiledMatcher::try_new(pattern, case_insensitive).unwrap());
        CompiledILikeUdf::new(pattern.to_owned(), case_insensitive, negated, matcher)
            .eval_array(haystacks)
            .unwrap()
    }

    /// Asserts the compiled matcher agrees with Arrow's kernels for every
    /// string layout, both case modes and both polarities.
    fn assert_matches_arrow(rows: &[Option<String>], pattern: &str) {
        let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
        let mut deduplicated = StringViewBuilder::new().with_deduplicate_strings();
        for row in &refs {
            deduplicated.append_option(*row);
        }
        let arrays: [(&str, ArrayRef); 4] = [
            ("Utf8", Arc::new(StringArray::from(refs.clone()))),
            ("LargeUtf8", Arc::new(LargeStringArray::from(refs.clone()))),
            ("Utf8View", Arc::new(StringViewArray::from(refs.clone()))),
            ("Utf8View(dedup)", Arc::new(deduplicated.finish())),
        ];
        for (layout, array) in &arrays {
            for case_insensitive in [false, true] {
                for negated in [false, true] {
                    let want = arrow_like(array.as_ref(), pattern, case_insensitive, negated);
                    let got = compiled_like(array.as_ref(), pattern, case_insensitive, negated);
                    assert_eq!(
                        got, want,
                        "{layout} pattern={pattern:?} case_insensitive={case_insensitive} \
                         negated={negated} rows={rows:?}"
                    );
                }
            }
        }
        // Scalar evaluation takes a separate code path.
        for case_insensitive in [false, true] {
            let matcher = CompiledMatcher::try_new(pattern, case_insensitive).unwrap();
            let want = arrow_like(
                &StringArray::from(refs.clone()),
                pattern,
                case_insensitive,
                false,
            );
            for (i, row) in refs.iter().enumerate() {
                if let Some(row) = row {
                    assert_eq!(
                        matcher.is_match(row).unwrap(),
                        want.value(i),
                        "scalar pattern={pattern:?} case_insensitive={case_insensitive} row={row:?}"
                    );
                }
            }
        }
    }

    /// Patterns covering every matcher kind in both case modes.
    const LIKE_PATTERNS: &[&str] = &[
        // literal-only with escapes
        r"%done\_now%",
        r"%100\%%",
        r"%end\\%",
        r"%\\end",
        r"a\",
        r"\%",
        r"\_",
        r"%\%\_\\%",
        r"status\_ok",
        r"status\_ok%",
        r"%status\_ok",
        r"%status\_ok%",
        // several fragments
        "%err%xyz%",
        "%long%suffix%",
        "err%xyz",
        "%err%xyz",
        "err%xyz%",
        "e%r%r%o%r",
        "%a%a%",
        "a%a",
        "%ab%b",
        "%%a%%b%%",
        "%disk%kelvin%",
        // `_` wildcards
        "e_ror",
        "%e_r%",
        "%needle_994821%",
        "%status_ok%",
        "_",
        "__",
        "%_",
        "_%",
        "%_%",
        "%___%",
        "_rror",
        "%a_\u{00E9}%",
        "%\u{65E5}_\u{8A9E}%",
        "%line_two%",
        // plain shapes
        "",
        "%",
        "%%",
        "error",
        "%error%",
        "error%",
        "%error",
        "%k%",
        "%s%",
        "%disk%",
        "%long-needle-over-twelve-bytes%",
        // non-ASCII literals
        "%caf\u{00E9}%",
        "%\u{212A}%",
        "%\u{017F}%",
        "\u{00FC}ber%",
        "%\u{1F680}",
        // regex metacharacters must stay literal
        "%a.b+c*%",
        "%[%",
        "%(x)|y%",
        "%^$%",
        "%.%",
        "%.*%",
    ];

    fn like_corpus() -> Vec<Option<String>> {
        let mut rows = corpus_values();
        for extra in [
            "done_now",
            "doneXnow",
            "all done_now here, more than twelve bytes",
            "100% sure",
            "100 percent",
            r"path\end",
            r"path\\end",
            r"\end",
            r"a\",
            "%",
            "_",
            r"%_\",
            "status_ok",
            "statusXok",
            "STATUS_OK and more text to leave the inline view",
            "an error then xyz, in that order, long enough",
            "xyz before err",
            "errxyz",
            "err",
            "error",
            "eror",
            "e\u{00E9}ror",
            "e\nror",
            "aba",
            "ab",
            "abb",
            "a",
            "aa",
            "needle_994821",
            "needle-994821",
            "needle\u{00E9}994821",
            "needle994821",
            "xx needle\n994821 yy across a newline, long row",
            "disk then kelvin",
            "DISK then \u{212A}elvin",
            "di\u{017F}k then kelvin",
            "kelvin then disk",
            "a_\u{00E9}",
            "a\u{00E9}\u{00E9}",
            "\u{65E5}\u{672C}\u{8A9E}",
            "line\ntwo",
            "a.b+c*",
            "aXb+c*",
            "(x)|y",
            "^$",
            ".*",
            "\u{00DC}BER alles",
            "caf\u{00C9} au lait, a longer row with an accent",
        ] {
            rows.push(Some(extra.to_owned()));
        }
        rows
    }

    #[test]
    fn compiled_matcher_agrees_with_arrow_for_every_pattern_class() {
        let rows = like_corpus();
        for pattern in LIKE_PATTERNS {
            assert_matches_arrow(&rows, pattern);
        }
    }

    #[test]
    fn patterns_are_classified_onto_the_expected_kernels() {
        let kind = |pattern: &str, ci: bool| CompiledMatcher::try_new(pattern, ci).unwrap().kind;

        // Escaped literals are plain literals: no regex is ever compiled for them.
        for (pattern, core) in [
            (r"%needle\_994821%", "needle_994821"),
            (r"%100\%%", "100%"),
            (r"%c:\\tmp\\a\_b%", r"c:\tmp\a_b"),
        ] {
            let before = regex_compile_count(pattern);
            match kind(pattern, true) {
                MatcherKind::AsciiContains(needle) => {
                    assert_eq!(&*needle.lower, core.as_bytes(), "{pattern}")
                }
                other => panic!("{pattern}: expected AsciiContains, got {other:?}"),
            }
            assert!(matches!(kind(pattern, false), MatcherKind::LiteralChain(_)));
            assert_eq!(regex_compile_count(pattern), before, "{pattern}");
        }
        assert!(matches!(
            kind(r"status\_ok", true),
            MatcherKind::AsciiExact(_)
        ));
        assert!(matches!(
            kind(r"status\_ok%", true),
            MatcherKind::AsciiStartsWith(_)
        ));
        assert!(matches!(
            kind(r"%status\_ok", true),
            MatcherKind::AsciiEndsWith(_)
        ));
        assert!(matches!(kind("%a%b%", false), MatcherKind::LiteralChain(_)));
        assert!(matches!(
            kind("%caf\u{00E9} au lait%", false),
            MatcherKind::LiteralChain(_)
        ));
        assert!(matches!(
            kind("%caf\u{00E9}%", false),
            MatcherKind::LiteralChain(_)
        ));

        // `_`, several case-insensitive fragments and non-ASCII ILIKE keep the
        // exact regex, behind the longest literal run.
        for (pattern, ci, run) in [
            ("%needle_994821%", false, "needle"),
            ("%needle_994821%", true, "needle"),
            ("%ab_994821%", false, "994821"),
            ("%connection%peer%", true, "connection"),
            ("%caf\u{00E9} au lait%", true, " au lait"),
        ] {
            match kind(pattern, ci) {
                MatcherKind::Prefiltered {
                    prefilter: Prefilter::Bytes(finder),
                    ..
                } => assert_eq!(finder.needle(), run.as_bytes(), "{pattern}"),
                MatcherKind::Prefiltered {
                    prefilter: Prefilter::AsciiCi(needle),
                    ..
                } => assert_eq!(
                    &*needle.lower,
                    run.to_ascii_lowercase().as_bytes(),
                    "{pattern}"
                ),
                other => panic!("{pattern}: expected Prefiltered, got {other:?}"),
            }
        }
        // A long case-insensitive literal keeps a 64-byte prefilter.
        let long = format!("%{}%", "abcdefgh".repeat(12));
        match kind(&long, true) {
            MatcherKind::Prefiltered {
                prefilter: Prefilter::AsciiCi(needle),
                ..
            } => assert_eq!(needle.lower.len(), 64),
            other => panic!("expected Prefiltered, got {other:?}"),
        }
        // Nothing literal enough to filter on.
        for pattern in ["%_%", "%a_b%", "__", "%\u{00E9}_\u{00E9}%"] {
            assert!(
                matches!(kind(pattern, true), MatcherKind::Regex(_)),
                "{pattern}"
            );
        }
        assert!(matches!(kind("%a_b%", false), MatcherKind::Regex(_)));
        assert!(matches!(kind("%%", false), MatcherKind::MatchAll));
    }

    #[test]
    fn only_wildcard_led_regex_class_case_sensitive_patterns_are_rewritten() {
        for pattern in [
            "%needle_994821%",
            r"%needle\_994821%",
            "%connection%peer%",
            "%a%b",
            "_rror",
            "_",
            r"%\%",
        ] {
            assert!(case_sensitive_like_is_rewritable(pattern), "{pattern}");
        }
        for pattern in [
            // Arrow's own regex-free kernels.
            "",
            "error",
            "%error%",
            "%error",
            "error%",
            "%",
            "%%",
            // A constant prefix: the shape DataFusion prunes row groups with.
            "err%xyz",
            "err_r",
            r"status\_ok%",
            r"a\%%b",
        ] {
            assert!(!case_sensitive_like_is_rewritable(pattern), "{pattern}");
        }
    }

    #[test]
    fn fold_partner_scan_finds_only_kelvin_sign_and_long_s() {
        assert!(has_unicode_ascii_fold_partner("x\u{212A}".as_bytes()));
        assert!(has_unicode_ascii_fold_partner("\u{017F}x".as_bytes()));
        assert!(has_unicode_ascii_fold_partner(
            "\u{2014}\u{0141}\u{2705} then \u{212A}".as_bytes()
        ));
        // Same lead bytes (0xE2 / 0xC5), different characters.
        for other in [
            "",
            "plain",
            "\u{2014}",
            "\u{2705}",
            "\u{0141}ukasz",
            "\u{212B}",
            "\u{017E}",
        ] {
            assert!(
                !has_unicode_ascii_fold_partner(other.as_bytes()),
                "{other:?}"
            );
        }
        // Every scalar value: exactly the two partners are reported.
        let mut buf = [0u8; 4];
        for c in (0..=0x10FFFFu32).filter_map(char::from_u32) {
            assert_eq!(
                has_unicode_ascii_fold_partner(c.encode_utf8(&mut buf).as_bytes()),
                c == '\u{212A}' || c == '\u{017F}',
                "U+{:04X}",
                c as u32
            );
        }
    }

    #[test]
    fn prefilter_bypass_and_view_memo_keep_results_exact_on_large_batches() {
        // More rows than the prefilter probe (1024) and many memo windows (128),
        // with three regimes: the literal run is everywhere, nowhere, and mixed.
        let mut rows: Vec<Option<String>> = Vec::new();
        for i in 0..6000usize {
            rows.push(match i % 7 {
                0 => None,
                1 => Some(format!(
                    "needle_994821 seq={i} with the needle and the id present"
                )),
                2 => Some(format!(
                    "needle-994821 seq={i} decoy, still has both literal runs"
                )),
                3 => Some(format!("needle only, without the number, row {i}")),
                4 => Some(format!("994821 only, row number {i}, no first fragment")),
                5 => Some("a repeated base message without either run".to_owned()),
                _ => Some(format!(
                    "N\u{00C9}EDLE_994821 mixed case and accent, row {i}"
                )),
            });
        }
        for pattern in [
            "%needle_994821%",
            "%needle_99482_%",
            "%needle%994821%",
            "%row%",
            "%e%",
            "%_e%",
            "%zzz_zzz%",
            r"%needle\_994821%",
        ] {
            assert_matches_arrow(&rows, pattern);
        }
        // Dictionary-like batches: few distinct values, each repeated many times.
        let repeated: Vec<Option<String>> = (0..5000usize)
            .map(|i| rows[(i * 31) % 40].clone())
            .collect();
        for pattern in ["%needle_994821%", "%needle%seq%", "%ROW%", r"%needle\_9%"] {
            assert_matches_arrow(&repeated, pattern);
        }
    }

    /// An out-of-line view: 100 bytes at `offset` of buffer 0.
    fn long_view(offset: u32) -> u128 {
        100 | (u128::from(offset) << 96)
    }

    #[test]
    fn view_memo_reuses_results_and_switches_off_without_repeats() {
        // A repeated view: the predicate runs once.
        let mut memo = ViewMemo::new();
        let mut calls = 0;
        for _ in 0..1000 {
            assert!(memo.eval(long_view(77), || {
                calls += 1;
                true
            }));
        }
        assert_eq!(calls, 1);
        // Several repeated views: each answer is its own (two views may share
        // a slot and evict each other, which costs calls but never correctness).
        let mut calls = 0;
        for round in 0..1000u32 {
            for offset in [1u32, 2, 3, u32::MAX] {
                let got = memo.eval(long_view(offset), || {
                    calls += 1;
                    offset % 2 == 0
                });
                assert_eq!(got, offset % 2 == 0, "round {round} offset {offset}");
            }
        }
        assert!((4..=4000).contains(&calls));

        // Inline views (the string is in the view) always run the predicate.
        let mut calls = 0;
        for _ in 0..10 {
            for len in 0..=12u128 {
                memo.eval(len | (0xABCD << 32), || {
                    calls += 1;
                    true
                });
            }
        }
        assert_eq!(calls, 130);

        // No repeats: after the first window every lookup goes straight through.
        let mut memo = ViewMemo::new();
        let mut calls = 0;
        for offset in 0..10_000u32 {
            assert!(memo.eval(long_view(offset), || {
                calls += 1;
                true
            }));
        }
        assert_eq!(calls, 10_000);
        // Once off, a repeated view is evaluated again rather than remembered.
        let mut calls = 0;
        for _ in 0..3 {
            memo.eval(long_view(7), || {
                calls += 1;
                false
            });
        }
        assert_eq!(calls, 3);

        // Colliding views never return each other's answer.
        let mut memo = ViewMemo::new();
        for offset in 0..100_000u32 {
            let small = offset % 257;
            assert_eq!(
                memo.eval(long_view(small), || small % 3 == 0),
                small % 3 == 0
            );
            assert_eq!(
                memo.eval(long_view(offset), || offset % 3 == 0),
                offset % 3 == 0
            );
        }

        // A failed predicate is reported and not remembered as a result.
        let mut memo = ViewMemo::new();
        assert_eq!(
            memo.try_eval(long_view(9), || Err::<bool, &str>("boom")),
            Err("boom")
        );
        assert_eq!(
            memo.try_eval(long_view(9), || Ok::<bool, &str>(true)),
            Ok(true)
        );
    }

    #[test]
    fn view_memo_is_only_handed_out_for_batches_with_repeated_views() {
        let distinct: Vec<u128> = (0..2000).map(long_view).collect();
        assert!(ViewMemo::for_views(&distinct).is_none());
        let repeated: Vec<u128> = (0..2000).map(|i| long_view(i % 10)).collect();
        assert!(ViewMemo::for_views(&repeated).is_some());
        // Too few out-of-line views to judge, however often they repeat.
        assert!(ViewMemo::for_views(&repeated[..15]).is_none());
        let inline: Vec<u128> = (0..2000u32).map(|i| u128::from(i % 3 + 1)).collect();
        assert!(ViewMemo::for_views(&inline).is_none());
        assert!(ViewMemo::for_views(&[]).is_none());

        // Real arrays: one string per row vs. deduplicated (dictionary-like) views.
        let rows: Vec<String> = (0..1000)
            .map(|i| format!("a row that is longer than twelve bytes {}", i % 5))
            .collect();
        let plain = StringViewArray::from(rows.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(ViewMemo::for_views(plain.views()).is_none());
        let mut deduplicated = StringViewBuilder::new().with_deduplicate_strings();
        for row in &rows {
            deduplicated.append_value(row);
        }
        assert!(ViewMemo::for_views(deduplicated.finish().views()).is_some());
    }

    #[test]
    fn prefilter_is_bypassed_only_when_most_rows_pass_it() {
        let shape = LikeShape::parse("%needle_994821%");
        let prefilter = Prefilter::for_shape(&shape, false).unwrap();
        let regex = compile_like_regex("%needle_994821%", false).unwrap();
        let hit = "xx needle_994821 yy";
        // Holds the literal run but not the pattern (`_` is exactly one character).
        let near = "xx needle--994821 yy";
        let miss = "nothing to see here";

        // Mostly rows without the literal run: the prefilter stays on.
        let mut eval = PrefilteredEval::new(&prefilter, &regex);
        for i in 0..5000 {
            let row = if i % 3 == 0 { near } else { miss };
            assert!(!eval.is_match(row));
        }
        assert!(eval.is_match(hit));
        assert!(!eval.bypassed());

        // Mostly rows with the literal run: it is switched off after the probe,
        // and results stay exact either way.
        let mut eval = PrefilteredEval::new(&prefilter, &regex);
        for i in 0..5000 {
            assert!(!eval.is_match(near), "row {i}");
            assert_eq!(eval.bypassed(), i >= 1023, "row {i}");
        }
        assert!(eval.is_match(hit));
        assert!(!eval.is_match(miss));

        // Exactly half is not "most".
        let mut eval = PrefilteredEval::new(&prefilter, &regex);
        for i in 0..5000 {
            assert_eq!(
                eval.is_match(if i % 2 == 0 { hit } else { miss }),
                i % 2 == 0
            );
        }
        assert!(!eval.bypassed());
    }

    #[test]
    fn regexes_are_cloned_per_thread_and_survive_eviction() {
        let rows: Vec<Option<String>> = (0..300)
            .map(|i| Some(format!("row {i} a{}b tail text beyond inline", i % 10)))
            .collect();
        let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
        let array = Arc::new(StringViewArray::from(refs));
        // More regex-only patterns than a thread keeps clones for, interleaved.
        let patterns: Vec<String> = (0..10).map(|d| format!("%a_b%{d}%")).collect();
        let matchers: Vec<Arc<CompiledMatcher>> = patterns
            .iter()
            .map(|p| Arc::new(CompiledMatcher::try_new(p, false).unwrap()))
            .collect();
        let want: Vec<BooleanArray> = patterns
            .iter()
            .map(|p| arrow_like(array.as_ref(), p, false, false))
            .collect();

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for round in 0..20 {
                        for (i, pattern) in patterns.iter().enumerate() {
                            let udf = CompiledILikeUdf::new(
                                pattern.clone(),
                                false,
                                false,
                                Arc::clone(&matchers[i]),
                            );
                            assert_eq!(
                                udf.eval_array(array.as_ref()).unwrap(),
                                want[i],
                                "{pattern} round {round}"
                            );
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn regex_free_kernels_allocate_only_their_result() {
        let rows: Vec<Option<String>> = (0..20_000usize)
            .map(|i| {
                Some(format!(
                    "GET /api/v2/orders/{i} completed status_ok=true shard={}",
                    i % 16
                ))
            })
            .collect();
        let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
        let array = StringViewArray::from(refs);
        // One bit per row, rounded up to Arrow's 64-byte buffer granularity.
        let result_bytes = 20_000 / 8 + 64;
        for (pattern, case_insensitive) in [
            (r"%status\_ok%", false),
            (r"%status\_ok%", true),
            ("%orders%shard%", false),
            ("%orders_1%", false),
            ("%Orders_1%", true),
        ] {
            let matcher = Arc::new(CompiledMatcher::try_new(pattern, case_insensitive).unwrap());
            let udf = CompiledILikeUdf::new(pattern.to_owned(), case_insensitive, false, matcher);
            // The first call on a thread may clone a regex into the thread-local cache.
            drop(udf.eval_array(&array).unwrap());
            let ((), allocated) = parseable_test_util::measure(|| {
                drop(udf.eval_array(&array).unwrap());
            });
            assert!(
                allocated.peak <= result_bytes + 1024 && allocated.retained == 0,
                "{pattern} case_insensitive={case_insensitive}: {allocated:?}"
            );
        }
    }

    #[test]
    fn literal_chain_and_prefilter_scale_linearly_on_adversarial_input() {
        // Many near-misses of every fragment: work must stay proportional to the
        // haystack, not to haystack x needle.
        let elapsed = |n: usize| {
            let haystack = "ab".repeat(n);
            let pattern = format!("%{}c%{}c%", "ab".repeat(16), "ab".repeat(16));
            let chain = CompiledMatcher::try_new(&pattern, false).unwrap();
            let ci = CompiledMatcher::try_new(&format!("%{}_c%", "ab".repeat(40)), true).unwrap();
            let start = std::time::Instant::now();
            for _ in 0..20 {
                assert!(!chain.is_match(&haystack).unwrap());
                assert!(!ci.is_match(&haystack).unwrap());
            }
            start.elapsed()
        };
        let _warm = elapsed(1_000);
        let (small, large) = (elapsed(2_000), elapsed(40_000));
        // 20x the input: allow 60x before calling it quadratic (400x).
        assert!(
            large <= small * 60 + std::time::Duration::from_millis(20),
            "superlinear scaling: {small:?} -> {large:?}"
        );
    }

    #[tokio::test]
    async fn differential_case_sensitive_like_matches_native_datafusion() {
        let types = [
            DataType::Utf8,
            DataType::LargeUtf8,
            DataType::Utf8View,
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
        ];
        for dt in &types {
            let (schema, batches) = build_batches_for_type(dt);
            let native_ctx = make_session(false, 16);
            let opt_ctx = make_session(true, 16);
            for ctx in [&native_ctx, &opt_ctx] {
                ctx.register_table(
                    "t",
                    Arc::new(
                        MemTable::try_new(Arc::clone(&schema), vec![batches.clone()]).unwrap(),
                    ),
                )
                .unwrap();
            }
            for pattern in LIKE_PATTERNS {
                let sql_lit = pattern.replace('\'', "''");
                for op in ["LIKE", "NOT LIKE", "ILIKE", "NOT ILIKE"] {
                    for escape in ["", r" ESCAPE '\'"] {
                        let proj_sql = format!("SELECT id, s {op} '{sql_lit}'{escape} FROM t");
                        let native_df = native_ctx.sql(&proj_sql).await.unwrap();
                        let opt_df = opt_ctx.sql(&proj_sql).await.unwrap();
                        assert_eq!(
                            native_df.schema().fields(),
                            opt_df.schema().fields(),
                            "schema mismatch for {dt:?} / `{proj_sql}`"
                        );
                        assert_eq!(
                            collect_id_bool(&native_df.collect().await.unwrap()),
                            collect_id_bool(&opt_df.collect().await.unwrap()),
                            "projection mismatch for {dt:?} / `{proj_sql}`"
                        );

                        let where_sql =
                            format!("SELECT id FROM t WHERE s {op} '{sql_lit}'{escape}");
                        let native_ids = collect_ids(
                            &native_ctx
                                .sql(&where_sql)
                                .await
                                .unwrap()
                                .collect()
                                .await
                                .unwrap(),
                        );
                        let opt_ids = collect_ids(
                            &opt_ctx
                                .sql(&where_sql)
                                .await
                                .unwrap()
                                .collect()
                                .await
                                .unwrap(),
                        );
                        assert_eq!(
                            native_ids, opt_ids,
                            "filter mismatch for {dt:?} / `{where_sql}`"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn case_sensitive_rewrite_keeps_prunable_and_fast_shapes_on_the_stock_path() {
        let (schema, batches) = build_batches_for_type(&DataType::Utf8View);
        let ctx = make_session(true, 16);
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
        )
        .unwrap();
        let explain = |sql: String| {
            let ctx = ctx.clone();
            async move {
                datafusion::arrow::util::pretty::pretty_format_batches(
                    &ctx.sql(&format!("EXPLAIN {sql}"))
                        .await
                        .unwrap()
                        .collect()
                        .await
                        .unwrap(),
                )
                .unwrap()
                .to_string()
            }
        };

        for (pattern, udf) in [
            ("%needle_994821%", "compiled_like("),
            (r"%needle\_994821%", "compiled_like("),
            ("%connection%peer%", "compiled_like("),
            ("_rror", "compiled_like("),
        ] {
            let plan = explain(format!("SELECT id FROM t WHERE s LIKE '{pattern}'")).await;
            assert!(plan.contains(udf), "{pattern} should be rewritten:\n{plan}");
            let plan = explain(format!("SELECT id FROM t WHERE s NOT LIKE '{pattern}'")).await;
            assert!(
                plan.contains("compiled_not_like("),
                "NOT LIKE {pattern} should be rewritten:\n{plan}"
            );
        }
        for pattern in [
            "err%",
            "err%xyz",
            "err_r%",
            r"status\_ok%",
            "%error%",
            "%error",
        ] {
            let plan = explain(format!("SELECT id FROM t WHERE s LIKE '{pattern}'")).await;
            assert!(
                !plan.contains("compiled_"),
                "{pattern} must stay a stock LIKE:\n{plan}"
            );
        }
    }

    // ---------------------------------------------------------------------
    // `ESCAPE '<c>'` with a character other than the backslash.
    // ---------------------------------------------------------------------

    /// Independent reference for `haystack LIKE pattern ESCAPE escape`, on
    /// characters. `None` for a pattern ending in a dangling escape character.
    fn reference_like(
        pattern: &str,
        escape: char,
        haystack: &str,
        case_insensitive: bool,
    ) -> Option<bool> {
        #[derive(Clone, Copy)]
        enum Token {
            Literal(char),
            One,
            Many,
        }
        let fold = |c: char| {
            if case_insensitive {
                c.to_ascii_lowercase()
            } else {
                c
            }
        };
        let mut tokens = Vec::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            tokens.push(if c == escape {
                Token::Literal(chars.next()?)
            } else if c == '%' {
                Token::Many
            } else if c == '_' {
                Token::One
            } else {
                Token::Literal(c)
            });
        }
        let text: Vec<char> = haystack.chars().collect();
        // reachable[i]: the tokens consumed so far can match the first i characters.
        let mut reachable = vec![false; text.len() + 1];
        reachable[0] = true;
        for token in tokens {
            let mut next = vec![false; text.len() + 1];
            match token {
                Token::Many => {
                    let mut seen = false;
                    for i in 0..=text.len() {
                        seen |= reachable[i];
                        next[i] = seen;
                    }
                }
                Token::One => next[1..].copy_from_slice(&reachable[..text.len()]),
                Token::Literal(c) => {
                    for i in 0..text.len() {
                        next[i + 1] = reachable[i] && fold(text[i]) == fold(c);
                    }
                }
            }
            reachable = next;
        }
        Some(reachable[text.len()])
    }

    #[test]
    fn escape_char_patterns_translate_to_backslash_escapes() {
        for (pattern, escape, want) in [
            ("%50!%!_!! O'Reilly%", '!', Some(r"%50\%\_! O'Reilly%")),
            ("a!b", '!', Some("ab")),
            (r"C:\tmp!_x", '!', Some(r"C:\\tmp\_x")),
            (r"a!\b", '!', Some(r"a\\b")),
            (r"\%", '!', Some(r"\\%")),
            ("%a_b%", '!', Some("%a_b%")),
            ("", '!', Some("")),
            ("abc!", '!', None),
            ("!", '!', None),
            ("!!!", '!', None),
            ("%%x", '%', Some(r"\%x")),
            ("_%a", '_', Some(r"\%a")),
            ("x\u{00E9}%y_", '\u{00E9}', Some(r"x\%y_")),
            ("aab", 'a', Some("ab")),
        ] {
            assert_eq!(
                backslash_escaped_pattern(pattern, escape).as_deref(),
                want,
                "{pattern:?} ESCAPE {escape:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_backslash_escape_char_executes_with_literal_semantics() {
        let rows = [
            "50%_! O'Reilly",
            "x 50%_! o'reilly y, long enough to leave the inline view",
            "50x_! O'Reilly",
            "50%x! O'Reilly",
            r"C:\tmp\a_b.log",
            r"C:\tmpXa_b.log",
            r"C:\tmp\aXb.log",
            "100% sure",
            "100 percent",
            "a_b",
            "aXb",
            "a!b",
            "ab",
            "",
        ];
        // (pattern, escape, rows a case-sensitive LIKE must return)
        let cases: [(&str, char, &[usize]); 9] = [
            ("%50!%!_!! O'Reilly%", '!', &[0]),
            (r"%C:\tmp\a!_b%", '!', &[4]),
            ("100#%%", '#', &[7]),
            ("a!_b", '!', &[9]),
            ("a_b", '!', &[9, 10, 11]),
            ("a!!b", '!', &[11]),
            ("a$b", '$', &[12]),
            ("100%% sure", '%', &[7]),
            ("", '!', &[13]),
        ];
        for dt in [DataType::Utf8, DataType::Utf8View, DataType::LargeUtf8] {
            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int32, false),
                Field::new("s", dt.clone(), true),
            ]));
            let ids = Arc::new(Int32Array::from_iter_values(0..rows.len() as i32)) as ArrayRef;
            let values: ArrayRef = match dt {
                DataType::Utf8 => Arc::new(StringArray::from(rows.to_vec())),
                DataType::LargeUtf8 => Arc::new(LargeStringArray::from(rows.to_vec())),
                _ => Arc::new(StringViewArray::from(rows.to_vec())),
            };
            let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, values]).unwrap();
            let native_ctx = make_session(false, 16);
            let opt_ctx = make_session(true, 16);
            for ctx in [&native_ctx, &opt_ctx] {
                ctx.register_table(
                    "t",
                    Arc::new(
                        MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap(),
                    ),
                )
                .unwrap();
            }
            for (pattern, escape, want) in cases {
                let literal = pattern.replace('\'', "''");
                let sql = format!(
                    "SELECT id FROM t WHERE s LIKE '{literal}' ESCAPE '{escape}' ORDER BY id"
                );
                // Stock DataFusion cannot plan this (unless its simplifier already
                // turned a wildcard-free, escape-free pattern into `=`).
                if pattern.contains(['%', '_', escape]) {
                    let native = native_ctx.sql(&sql).await.unwrap().collect().await;
                    assert!(
                        native.unwrap_err().to_string().contains("escape_char"),
                        "{sql}"
                    );
                }
                let got = collect_ids(&opt_ctx.sql(&sql).await.unwrap().collect().await.unwrap());
                let want: Vec<i32> = want.iter().map(|i| *i as i32).collect();
                assert_eq!(got, want, "{dt:?} / `{sql}`");

                // Every polarity and case mode agrees with the reference matcher.
                for (op, case_insensitive, negated) in [
                    ("LIKE", false, false),
                    ("NOT LIKE", false, true),
                    ("ILIKE", true, false),
                    ("NOT ILIKE", true, true),
                ] {
                    let sql = format!(
                        "SELECT id FROM t WHERE s {op} '{literal}' ESCAPE '{escape}' ORDER BY id"
                    );
                    let got =
                        collect_ids(&opt_ctx.sql(&sql).await.unwrap().collect().await.unwrap());
                    let want: Vec<i32> = rows
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| {
                            reference_like(pattern, escape, row, case_insensitive).unwrap()
                                != negated
                        })
                        .map(|(i, _)| i as i32)
                        .collect();
                    assert_eq!(got, want, "{dt:?} / `{sql}`");
                }

                // The optimized plan keeps the column name of the unoptimized one.
                let proj = format!("SELECT s LIKE '{literal}' ESCAPE '{escape}' FROM t");
                let df = opt_ctx.sql(&proj).await.unwrap();
                let unoptimized = df.schema().fields().clone();
                let optimized = df.into_optimized_plan().unwrap();
                assert_eq!(optimized.schema().fields(), &unoptimized, "{proj}");
            }

            // The predicate older UI builds generated for a search runs again and
            // means the same as the current shape.
            for search in ["50%_! O'Reilly", r"C:\tmp\a_b", "a_b", "100%", "!"] {
                let old = search
                    .replace('!', "!!")
                    .replace('%', "!%")
                    .replace('_', "!_")
                    .replace('\'', "''");
                let new = search
                    .replace('\\', r"\\")
                    .replace('%', r"\%")
                    .replace('_', r"\_")
                    .replace('\'', "''");
                let old_sql = format!(
                    "SELECT id FROM t WHERE CAST(\"s\" AS VARCHAR) ILIKE '%{old}%' ESCAPE '!' ORDER BY id"
                );
                let new_sql = format!(
                    "SELECT id FROM t WHERE CAST(\"s\" AS VARCHAR) ILIKE '%{new}%' ESCAPE '\\' ORDER BY id"
                );
                let old_ids = collect_ids(
                    &opt_ctx
                        .sql(&old_sql)
                        .await
                        .unwrap()
                        .collect()
                        .await
                        .unwrap(),
                );
                let new_ids = collect_ids(
                    &opt_ctx
                        .sql(&new_sql)
                        .await
                        .unwrap()
                        .collect()
                        .await
                        .unwrap(),
                );
                assert_eq!(old_ids, new_ids, "{dt:?} / {search:?}");
                assert!(
                    !old_ids.is_empty(),
                    "{dt:?} / {search:?} should match a row"
                );
            }

            // What cannot be translated keeps DataFusion's own error.
            for sql in [
                "SELECT id FROM t WHERE s LIKE 'abc!' ESCAPE '!'",
                "SELECT id FROM t WHERE s ILIKE '!' ESCAPE '!'",
                "SELECT id FROM t WHERE s LIKE s ESCAPE '!'",
            ] {
                let err = opt_ctx.sql(sql).await.unwrap().collect().await.unwrap_err();
                assert!(err.to_string().contains("escape_char"), "{sql}: {err}");
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        /// A pattern written for any escape character, once translated, matches
        /// exactly the rows the reference matcher accepts — through Arrow's
        /// kernels and through the compiled matcher.
        #[test]
        fn translated_escape_patterns_agree_with_reference(
            escape in prop::sample::select(vec!['!', '#', '%', '_', 'a', '\u{00E9}', '\\']),
            atoms in prop::collection::vec(
                prop::sample::select(vec![
                    "a", "b", "A", "B", "k", "S", "%", "%", "_", "\\", "!", "!", "#", "1", " ",
                    "\u{00E9}", "\u{65E5}", "\n", ".", "*",
                ]),
                0..10,
            ),
            rows in prop::collection::vec(
                prop::collection::vec(
                    prop::sample::select(vec![
                        "a", "b", "A", "B", "k", "S", "%", "_", "\\", "!", "#", "1", " ",
                        "\u{00E9}", "\u{65E5}", "\n", ".", "*",
                    ]),
                    0..12,
                ),
                1..24,
            ),
        ) {
            let pattern = atoms.concat();
            let rows: Vec<String> = rows.iter().map(|row| row.concat()).collect();
            let translated = backslash_escaped_pattern(&pattern, escape);
            // A dangling escape character is exactly what cannot be translated.
            prop_assert_eq!(
                translated.is_some(),
                reference_like(&pattern, escape, "", false).is_some(),
                "{:?} ESCAPE {:?}", pattern, escape
            );
            let Some(translated) = translated else { return Ok(()); };
            let array = StringViewArray::from(rows.iter().map(String::as_str).collect::<Vec<_>>());
            for case_insensitive in [false, true] {
                let want: Vec<bool> = rows
                    .iter()
                    .map(|row| reference_like(&pattern, escape, row, case_insensitive).unwrap())
                    .collect();
                let arrow = arrow_like(&array, &translated, case_insensitive, false);
                let compiled = compiled_like(&array, &translated, case_insensitive, false);
                for (i, want) in want.iter().enumerate() {
                    prop_assert_eq!(
                        arrow.value(i), *want,
                        "arrow: {:?} ESCAPE {:?} -> {:?} on {:?} ci={}",
                        pattern, escape, translated, rows[i], case_insensitive
                    );
                    prop_assert_eq!(
                        compiled.value(i), *want,
                        "compiled: {:?} ESCAPE {:?} -> {:?} on {:?} ci={}",
                        pattern, escape, translated, rows[i], case_insensitive
                    );
                }
            }
        }
    }

    fn pattern_strategy() -> impl Strategy<Value = String> {
        let atom = prop_oneof![
            8 => prop::sample::select(vec![
                "a", "b", "A", "B", "k", "K", "s", "S", "e", "x", "1", "9", " ", "-", ".", "*",
                "(", "[", "^", "$", "|", "+", "?", "{", "}", "'",
            ])
            .prop_map(str::to_owned),
            5 => Just("%".to_owned()),
            3 => Just("_".to_owned()),
            1 => Just(r"\".to_owned()),
            1 => Just(r"\%".to_owned()),
            1 => Just(r"\_".to_owned()),
            1 => Just(r"\\".to_owned()),
            2 => prop::sample::select(vec![
                "\u{212A}", "\u{017F}", "\u{00E9}", "\u{00C9}", "\u{65E5}", "\n", "\u{00DF}",
                "\u{0130}", "\u{0131}", "\u{1F680}", "\u{0141}", "\u{2014}", "\0",
            ])
            .prop_map(str::to_owned),
        ];
        prop::collection::vec(atom, 0..10).prop_map(|atoms| atoms.concat())
    }

    fn haystack_strategy() -> impl Strategy<Value = Option<String>> {
        let atom = prop::sample::select(vec![
            "a",
            "b",
            "A",
            "B",
            "k",
            "K",
            "s",
            "S",
            "e",
            "x",
            "1",
            "9",
            " ",
            "-",
            ".",
            "*",
            "(",
            "[",
            "^",
            "$",
            "|",
            "+",
            "?",
            "{",
            "}",
            "'",
            "%",
            "_",
            "\\",
            "\u{212A}",
            "\u{017F}",
            "\u{00E9}",
            "\u{00C9}",
            "\u{65E5}",
            "\n",
            "\u{00DF}",
            "\u{0130}",
            "\u{0131}",
            "\u{1F680}",
            "\u{0141}",
            "\u{2014}",
            "\0",
        ]);
        prop_oneof![
            1 => Just(None),
            12 => prop::collection::vec(atom, 0..24).prop_map(|atoms| Some(atoms.concat())),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(600))]

        /// Random patterns over wildcards, escapes, regex metacharacters and the
        /// case-folding edge characters, against random haystacks.
        #[test]
        fn compiled_matcher_agrees_with_arrow_on_random_patterns(
            pattern in pattern_strategy(),
            rows in prop::collection::vec(haystack_strategy(), 1..40),
        ) {
            assert_matches_arrow(&rows, &pattern);
        }

        /// The pattern is cut out of a haystack (then partly replaced by
        /// wildcards), so matches are common, and rows repeat, so the memo and
        /// the prefilter bypass both engage.
        #[test]
        fn compiled_matcher_agrees_with_arrow_on_patterns_derived_from_rows(
            pool in prop::collection::vec(haystack_strategy(), 1..8),
            picks in prop::collection::vec(any::<prop::sample::Index>(), 1..400),
            cut in any::<(prop::sample::Index, prop::sample::Index)>(),
            edits in prop::collection::vec((any::<prop::sample::Index>(), 0..4u8), 0..4),
            lead in any::<bool>(),
            trail in any::<bool>(),
        ) {
            let rows: Vec<Option<String>> =
                picks.iter().map(|pick| pool[pick.index(pool.len())].clone()).collect();
            let source: Vec<char> = pool
                .iter()
                .flatten()
                .max_by_key(|row| row.len())
                .map(|row| row.chars().collect())
                .unwrap_or_default();
            let (from, to) = if source.is_empty() {
                (0, 0)
            } else {
                let (a, b) = (cut.0.index(source.len() + 1), cut.1.index(source.len() + 1));
                (a.min(b), a.max(b))
            };
            // Escape the slice so it is literal, then punch wildcards into it.
            let mut atoms: Vec<String> = source[from..to]
                .iter()
                .map(|c| match c {
                    '%' | '_' | '\\' => format!("\\{c}"),
                    c => c.to_string(),
                })
                .collect();
            for (at, edit) in &edits {
                if atoms.is_empty() {
                    break;
                }
                let at = at.index(atoms.len());
                match edit {
                    0 => atoms[at] = "_".to_owned(),
                    1 => atoms[at] = "%".to_owned(),
                    2 => atoms.insert(at, "%".to_owned()),
                    _ => atoms[at] = atoms[at].to_uppercase(),
                }
            }
            let pattern = format!(
                "{}{}{}",
                if lead { "%" } else { "" },
                atoms.concat(),
                if trail { "%" } else { "" }
            );
            assert_matches_arrow(&rows, &pattern);
        }
    }

    /// `(search, predicate)` pairs from `frontend/src/lib/__fixtures__/message-search.json`. The
    /// frontend test asserts that `messageSearchPredicate(search)` produces exactly `predicate`, so
    /// this test runs the SQL the log explorer's search box really sends.
    fn ui_search_fixture() -> Vec<(String, String)> {
        let raw = include_str!("../../../frontend/src/lib/__fixtures__/message-search.json");
        let entries: Vec<serde_json::Value> = serde_json::from_str(raw).unwrap();
        entries
            .iter()
            .map(|entry| {
                let field = |name: &str| entry[name].as_str().unwrap().to_owned();
                (field("search"), field("predicate"))
            })
            .collect()
    }

    #[tokio::test]
    async fn ui_search_predicate_executes_and_matches_typed_text_literally() {
        let messages: Vec<Option<&str>> = vec![
            Some("Paid 50%_! O'Reilly"),
            Some("paid 50%_! o'reilly twice"),
            Some("Paid 50 other"),
            Some("Paid 50xy! O'Reilly"),
            Some(r"open C:\tmp\a_b failed"),
            Some(r"open C:\tmp\axb failed"),
            Some(r"open C:/tmp/a_b failed"),
            Some("100% done"),
            Some("100 done"),
            Some("a_b"),
            Some("axb"),
            Some("it's fine"),
            Some("its fine"),
            Some(r"trailing backslash \"),
            Some(r"escaped percent \% here"),
            Some("multi\nline 50%_! O'REILLY\ntail"),
            Some("Café opened"),
            Some("CAFÉ closed"),
            Some("cafe without accent"),
            Some("emoji 😀 here"),
            Some("line a\nb end"),
            Some("line ab end"),
            Some("Kelvin scale"),
            Some("ÜNÏCODE_ß ok"),
            Some("ünïcodexß no"),
            Some(""),
            None,
        ];
        let searches = ui_search_fixture();
        assert!(searches.len() >= 17, "fixture lost entries");

        for dt in [DataType::Utf8, DataType::Utf8View] {
            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int32, false),
                Field::new("message", dt.clone(), true),
            ]));
            let ids = Arc::new(Int32Array::from_iter_values(0..messages.len() as i32)) as ArrayRef;
            let col: ArrayRef = match dt {
                DataType::Utf8 => Arc::new(StringArray::from(messages.clone())),
                _ => Arc::new(StringViewArray::from(messages.clone())),
            };
            let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, col]).unwrap();

            for with_rule in [false, true] {
                let ctx = make_session(with_rule, 4);
                ctx.register_table(
                    "logs",
                    Arc::new(
                        MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap(),
                    ),
                )
                .unwrap();

                for (search, predicate) in &searches {
                    // Lowercasing equals simple case folding for every character in this corpus
                    // and fixture (no ſ, ẞ or final sigma), so it is an exact oracle here.
                    let needle = search.to_lowercase();
                    let want: Vec<i32> = messages
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| m.is_some_and(|m| m.to_lowercase().contains(&needle)))
                        .map(|(i, _)| i as i32)
                        .collect();
                    let sql =
                        format!("SELECT id FROM logs WHERE {predicate} ORDER BY id LIMIT 1000");
                    let got = collect_ids(&ctx.sql(&sql).await.unwrap().collect().await.unwrap());
                    assert_eq!(got, want, "{dt:?} with_rule={with_rule} `{sql}`");
                }

                // The shape the UI generated before the fix (`ESCAPE '!'`) is rejected
                // by stock DataFusion, which accepts the backslash as the only LIKE
                // escape character; the rule normalizes it, so searches saved by
                // older UI builds keep working.
                let old_shape = r#"SELECT id FROM logs WHERE CAST("message" AS VARCHAR) ILIKE '%50!%!_%' ESCAPE '!' ORDER BY id"#;
                let old_result = match ctx.sql(old_shape).await {
                    Ok(df) => df.collect().await,
                    Err(e) => Err(e),
                };
                if with_rule {
                    let want: Vec<i32> = messages
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| m.is_some_and(|m| m.contains("50%_")))
                        .map(|(i, _)| i as i32)
                        .collect();
                    assert!(!want.is_empty());
                    assert_eq!(
                        collect_ids(&old_result.unwrap()),
                        want,
                        "{dt:?} old UI shape"
                    );
                } else {
                    let err = old_result
                        .expect_err("non-backslash ESCAPE must be rejected")
                        .to_string();
                    assert!(err.contains("escape_char"), "unexpected error: {err}");
                }
            }
        }
    }

    mod adversarial;
    mod escape_char;
}
