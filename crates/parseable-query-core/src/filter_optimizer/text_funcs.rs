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

//! Routes function forms of text matching onto the compiled matchers.
//!
//! Stock DataFusion 55 evaluates these shapes with per-row allocation or a
//! per-batch regex compile, and neither [`CompiledILikeRule`] nor
//! [`CompiledRegexRule`] recognises them:
//!
//! - `lower(x) [NOT] LIKE p` / `upper(x) [NOT] LIKE p`, and `= 'lit'` /
//!   `<> 'lit'` (what DataFusion makes of a wildcard-free `LIKE`): `lower` / `upper`
//!   copy the whole column, and any non-ASCII row in a batch turns that into
//!   one `String` allocation per row. They become [`CaseFoldLikeUdf`], which
//!   runs the compiled case-insensitive (`ILIKE`) matcher on the raw rows and
//!   decides the few rows where `ILIKE` and "convert, then `LIKE`" can differ
//!   exactly as stock does (convert the row, then match case-sensitively).
//! - `regexp_match(x, p[, flags]) IS [NOT] NULL`, `regexp_like(x, p[, flags])`,
//!   `regexp_count(x, p[, 1[, flags]]) > 0` and
//!   `regexp_instr(x, p[, 1[, 1[, flags[, 0]]]]) > 0` (and the `= 0` forms)
//!   become the regex operators `~` / `~*` / `!~`, which [`CompiledRegexRule`]
//!   then compiles once with its required-literal prefilter.
//!
//! # When `lower(x) LIKE p` equals `x ILIKE p`
//!
//! `ILIKE` (Arrow's kernel, and the fork's matcher that mirrors it) matches a
//! pattern character `c` against a row character `y` when `y` is in the simple
//! case-folding orbit of `c` (what `regex` builds for `(?i)c`). `lower()` is
//! `str::to_lowercase`: full lowercase mapping plus the Greek final-sigma rule.
//! They agree on a row when every character of the row lowercases to exactly
//! one character and, for every literal `c` of the pattern, a row character
//! `y` lowercases to `c` exactly when `y` is in the orbit of `c`.
//!
//! - Every scalar value except U+0130 (`İ` -> `i` + U+0307) lowercases to one
//!   character, and every `y` lies in the orbit of its own lowercase (checked
//!   for all scalar values in the tests), except where std's Unicode tables
//!   are newer than `regex`'s (U+A7CE -> U+A7CF and a few others). Patterns
//!   with such a lowercase as a literal are rejected; for all others "`y`
//!   lowercases to `c`" implies "`y` is in the orbit of `c`" for every row
//!   character but `İ`.
//! - The converse is checked per pattern at plan time: every member of the
//!   orbit of every literal must lowercase to that literal. That rejects
//!   uppercase literals (the orbit of `A` contains `A`, which lowercases to
//!   `a`), and Greek sigma (`ς` lowercases to itself, not `σ`). The one
//!   exception it tolerates is U+017F (`ſ`, in the orbit of `s` but its own
//!   lowercase).
//! - Rows containing a character where the two can differ (`İ` when the
//!   pattern has `_`, `i` or U+0307; `ſ` when it has `s`) are evaluated the
//!   stock way: `str::to_lowercase`, then the case-sensitive `LIKE` matcher.
//!   Their UTF-8 forms (`C4 B0`, `C5 BF`) are searched for directly.
//!
//! # When `upper(x) LIKE p` equals `x ILIKE p`
//!
//! Upper-casing has many one-to-many mappings (`ß` -> `SS`, ligatures, Greek
//! with ypogegrammeni) and several non-ASCII characters upper-case into ASCII
//! (`ı`, `ſ`, `ﬀ`, ...). The rewrite therefore only takes ASCII patterns
//! without lowercase letters, and every row with a non-ASCII byte is
//! evaluated the stock way. On ASCII rows `upper` maps each character to one
//! character, and `upper(y) = c` exactly when `y` is `c` or its lowercase,
//! which is the ASCII part of the orbit of `c`.
//!
//! Patterns whose case does not match the function (`lower(x) LIKE '%Error%'`
//! is false for every non-null row) are left alone.
//!
//! A cast around `lower(x)` / `upper(x)` is looked through only when it cannot
//! fail: to `LargeUtf8` or `Utf8View`, or to `Utf8` from `Utf8`. A narrowing
//! cast keeps stock's offset-overflow error. One residual difference is
//! accepted: stock fails when `lower` grows a batch past `i32::MAX` bytes (e.g.
//! U+023A, 2 bytes, lowercases to 3), while the rewrite never materialises
//! `lower(x)` and returns the correct rows.
//!
//! # Regex functions
//!
//! Each function builds its regex from the pattern and flags itself; the
//! rewrite builds the very same string, so the operator compiles the same
//! regex:
//!
//! - `regexp_match` and `regexp_like` (Arrow kernels): `(?<flags>)<pattern>`
//!   whenever flags are given, even empty ones;
//! - `regexp_count` and `regexp_instr`: `<pattern>` for absent or empty
//!   flags, `(?<flags>)<pattern>` otherwise.
//!
//! Flags `'i'` map to `~*`, which builds the same `(?i)<pattern>`. The rewrite
//! only happens when that string compiles with `Regex::new` (which is what
//! every one of these functions and the stock operator call) and the flags
//! contain no `g`, so invalid patterns and flags keep DataFusion's own error.
//!
//! NULL handling: `regexp_match` returns NULL both for a NULL row and for no
//! match, so `IS NOT NULL` becomes `(x ~ p) IS TRUE` (false for NULL rows)
//! and `IS NULL` becomes `(x ~ p) IS NOT TRUE`. `regexp_like`, `regexp_count`
//! and `regexp_instr` return NULL exactly for NULL rows, like the operator.
//! `regexp_count` is never negative and `regexp_instr` is 0 or a 1-based
//! position, so `> 0`, `>= 1` and `<> 0` mean "matches" and `= 0`, `< 1` and
//! `<= 0` mean "does not match". Only the default start (1), occurrence (1)
//! and sub-expression (0) are rewritten; everything else is left alone.
//!
//! Every rewrite gives the same value for every row, so it is applied in
//! projections as well as filters.
//!
//! [`CompiledILikeRule`]: super::CompiledILikeRule
//! [`CompiledRegexRule`]: crate::regex_optimizer::CompiledRegexRule

use std::fmt::{self, Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use datafusion::arrow::array::{
    Array, BooleanArray, GenericStringArray, OffsetSizeTrait, StringViewArray, cast::AsArray,
};
use datafusion::arrow::buffer::BooleanBuffer;
use datafusion::arrow::compute::take;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, DataFusionError, Result, ScalarValue, exec_err, internal_err};
use datafusion::logical_expr::expr::{BinaryExpr, Cast, Like, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use once_cell::sync::Lazy;
use regex::Regex;
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};

use super::like_kernels::{LikeToken, tokenize};
use super::{
    CompiledMatcher, MAX_REWRITE_PATTERN_LEN, extract_constant_pattern, get_or_compile_matcher,
    input_schema_for_plan, is_supported_string_type, normalize_escape_char, string_scalar_for_type,
    unwrap_dictionary_string_cast,
};

/// U+0130 LATIN CAPITAL LETTER I WITH DOT ABOVE: the only scalar value whose
/// lowercase is more than one character (`i` + U+0307).
const DOTTED_CAPITAL_I: char = '\u{0130}';
/// U+0307 COMBINING DOT ABOVE, the second character of `lower('İ')`.
const COMBINING_DOT_ABOVE: char = '\u{0307}';
/// U+017F LATIN SMALL LETTER LONG S: in the case-folding orbit of `s`, but
/// lowercases to itself.
const LONG_S: char = '\u{017F}';
/// Second UTF-8 byte of U+0130 (`C4 B0`) and of U+017F (`C5 BF`).
const DOTTED_CAPITAL_I_LEAD: u8 = 0xC4;
const DOTTED_CAPITAL_I_TAIL: u8 = 0xB0;
const LONG_S_LEAD: u8 = 0xC5;
const LONG_S_TAIL: u8 = 0xBF;
/// Longest value a `Utf8View` view stores inline (after its 4-byte length).
const MAX_INLINE_VIEW_LEN: usize = 12;

/// Logical optimizer rule; register it before
/// [`CompiledILikeRule`](super::CompiledILikeRule) and
/// [`CompiledRegexRule`](crate::regex_optimizer::CompiledRegexRule), which
/// then compile what it produces in the same optimizer pass, and before
/// DataFusion's common-subexpression elimination (see
/// [`with_text_func_rewrite_rule`]).
#[derive(Debug, Default)]
pub struct TextFuncRewriteRule;

/// Name of DataFusion's common-subexpression elimination rule.
const COMMON_SUBEXPR_ELIMINATE: &str = "common_sub_expression_eliminate";

/// `rules` (normally DataFusion's defaults, `Optimizer::new().rules`) with
/// [`TextFuncRewriteRule`] inserted just before common-subexpression
/// elimination, or appended if that rule is absent. CSE would otherwise hoist
/// a repeated `lower(x)` (`lower(x) LIKE 'a' OR lower(x) LIKE 'b'`) into a
/// projection the rule cannot see through. Register the compiled-matcher
/// rules after the returned list.
pub fn with_text_func_rewrite_rule(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    let at = rules
        .iter()
        .position(|rule| rule.name() == COMMON_SUBEXPR_ELIMINATE)
        .unwrap_or(rules.len());
    rules.insert(at, Arc::new(TextFuncRewriteRule));
    rules
}

impl OptimizerRule for TextFuncRewriteRule {
    fn name(&self) -> &str {
        "parseable_text_func_rewrite"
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
        if !plan_has_candidate(&plan) {
            return Ok(Transformed::no(plan));
        }

        let schema = input_schema_for_plan(&plan)?;
        // A filter's output schema is its input's, so only other nodes expose
        // the nullability of their expressions.
        let keep_nullability = !matches!(plan, LogicalPlan::Filter(_) | LogicalPlan::TableScan(_));
        let name_preserver = NamePreserver::new(&plan);
        let mut rewrite_expr = |expr: Expr| {
            let saved = name_preserver.save(&expr);
            let rewritten = rewrite_text_funcs_in_expr(expr, &schema, keep_nullability)?;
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

/// Read-only pre-check so plans without any candidate skip schema merging and
/// expression rebuilding.
fn plan_has_candidate(plan: &LogicalPlan) -> bool {
    let mut found = false;
    let _ = plan.apply_expressions(|expr| {
        let _ = expr.apply(|node| {
            let candidate = match node {
                Expr::Like(like) => case_function_arg(&like.expr).is_some(),
                Expr::BinaryExpr(binary) => {
                    matches!(binary.op, Operator::Eq | Operator::NotEq)
                        && (case_function_arg(&binary.left).is_some()
                            || case_function_arg(&binary.right).is_some())
                }
                Expr::ScalarFunction(f) => matches!(
                    f.func.name(),
                    "regexp_match" | "regexp_like" | "regexp_count" | "regexp_instr"
                ),
                _ => false,
            };
            if candidate {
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

/// Rewrites every candidate in `expr`. With `keep_nullability`, a rewrite that
/// would change the reported nullability is skipped (the regex operators are
/// nullable only if their input is, the functions always are), so projected
/// schemas stay exactly the same.
fn rewrite_text_funcs_in_expr(
    expr: Expr,
    schema: &DFSchema,
    keep_nullability: bool,
) -> Result<Transformed<Expr>> {
    expr.transform_up(|node| {
        let rewritten = match &node {
            Expr::Like(like) => rewrite_case_fold_like(like, schema),
            Expr::IsNotNull(inner) => rewrite_regexp_match_null_test(inner, false, schema),
            Expr::IsNull(inner) => rewrite_regexp_match_null_test(inner, true, schema),
            Expr::ScalarFunction(f) if f.func.name() == "regexp_like" => {
                regex_operator_expr(&f.args, RegexFn::Like, false, schema)
            }
            Expr::BinaryExpr(binary) => rewrite_regexp_position_test(binary, schema)
                .or_else(|| rewrite_case_fold_equality(binary, schema)),
            _ => None,
        };
        let rewritten = rewritten.filter(|new| {
            !keep_nullability
                || matches!(
                    (node.nullable(schema), new.nullable(schema)),
                    (Ok(old), Ok(new)) if old == new
                )
        });
        Ok(match rewritten {
            Some(expr) => Transformed::yes(expr),
            None => Transformed::no(node),
        })
    })
}

// ---------------------------------------------------------------------------
// lower(x) / upper(x) [NOT] LIKE p
// ---------------------------------------------------------------------------

/// Which case conversion the `LIKE` input applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CaseFn {
    Lower,
    Upper,
}

/// Rows the case-insensitive matcher cannot decide alone; they are evaluated
/// the stock way (convert the row, then match case-sensitively).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Fallback {
    /// `lower`: rows containing U+0130 (`dotted_capital_i`) or U+017F
    /// (`long_s`). Both false means no row needs the fallback.
    Chars {
        dotted_capital_i: bool,
        long_s: bool,
    },
    /// `upper`: rows with any non-ASCII byte.
    NonAscii,
}

impl Fallback {
    fn is_never(self) -> bool {
        self == Self::Chars {
            dotted_capital_i: false,
            long_s: false,
        }
    }

    /// True if a row with these bytes must take the stock path.
    #[inline]
    fn applies(self, bytes: &[u8]) -> bool {
        match self {
            Self::NonAscii => !bytes.is_ascii(),
            Self::Chars {
                dotted_capital_i,
                long_s,
            } => contains_fallback_char(bytes, dotted_capital_i, long_s),
        }
    }
}

/// True if `bytes` contains U+0130 (when `dotted_capital_i`) or U+017F (when
/// `long_s`), by their exact two-byte UTF-8 forms.
#[inline]
fn contains_fallback_char(bytes: &[u8], dotted_capital_i: bool, long_s: bool) -> bool {
    let tail_matches = |pos: usize, tail: u8| bytes.get(pos + 1) == Some(&tail);
    match (dotted_capital_i, long_s) {
        (false, false) => false,
        (true, false) => memchr::memchr_iter(DOTTED_CAPITAL_I_LEAD, bytes)
            .any(|pos| tail_matches(pos, DOTTED_CAPITAL_I_TAIL)),
        (false, true) => {
            memchr::memchr_iter(LONG_S_LEAD, bytes).any(|pos| tail_matches(pos, LONG_S_TAIL))
        }
        (true, true) => {
            memchr::memchr2_iter(DOTTED_CAPITAL_I_LEAD, LONG_S_LEAD, bytes).any(|pos| {
                if bytes[pos] == DOTTED_CAPITAL_I_LEAD {
                    tail_matches(pos, DOTTED_CAPITAL_I_TAIL)
                } else {
                    tail_matches(pos, LONG_S_TAIL)
                }
            })
        }
    }
}

/// `x` if `expr` may be `lower(x)` / `upper(x)`, possibly behind casts to a
/// string type (casts between string types never change a value). A cheap,
/// schema-free over-approximation for the pre-check; rewrites use
/// [`checked_case_function_arg`].
fn case_function_arg(expr: &Expr) -> Option<(CaseFn, &Expr)> {
    match expr {
        Expr::ScalarFunction(ScalarFunction { func, args }) if args.len() == 1 => {
            let case_fn = match func.name() {
                "lower" => CaseFn::Lower,
                "upper" => CaseFn::Upper,
                _ => return None,
            };
            Some((case_fn, &args[0]))
        }
        Expr::Cast(Cast { expr, field })
            if matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            ) =>
        {
            case_function_arg(expr)
        }
        _ => None,
    }
}

/// [`case_function_arg`], but looking through a cast only when it cannot fail:
/// to `LargeUtf8` or `Utf8View`, or to `Utf8` from `Utf8`. A narrowing cast to
/// `Utf8` fails (or panics, from `Utf8View`) once a batch exceeds `i32::MAX`
/// bytes, and skipping it would turn that error into an answer.
fn checked_case_function_arg<'a>(expr: &'a Expr, schema: &DFSchema) -> Option<(CaseFn, &'a Expr)> {
    match expr {
        Expr::Cast(Cast { expr: inner, field }) => {
            let infallible = match field.data_type() {
                DataType::LargeUtf8 | DataType::Utf8View => true,
                DataType::Utf8 => inner.get_type(schema).ok()? == DataType::Utf8,
                _ => false,
            };
            if !infallible {
                return None;
            }
            checked_case_function_arg(inner, schema)
        }
        _ => case_function_arg(expr),
    }
}

/// The simple case-folding orbit of `c`: every character `(?i)c` matches.
fn simple_fold_orbit(c: char) -> Option<Vec<char>> {
    let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    class.try_case_fold_simple().ok()?;
    Some(
        class
            .iter()
            .flat_map(|range| range.start()..=range.end())
            .collect(),
    )
}

/// Characters `l` that `char::to_lowercase` maps some other character `y` to
/// while `regex`'s case-folding tables do not put `y` in the orbit of `l`.
/// This happens for case pairs added in a Unicode version newer than the one
/// `regex-syntax` was built with (for example U+A7CE -> U+A7CF). Computed once
/// from the tables compiled into this binary; only the ~1 400 characters with
/// a different lowercase need a fold lookup.
static LOWERCASE_FOLD_SKEW: Lazy<Vec<char>> = Lazy::new(|| {
    let mut skew = Vec::new();
    for y in (0..=char::MAX as u32).filter_map(char::from_u32) {
        let mut lower = y.to_lowercase();
        let (Some(l), None) = (lower.next(), lower.next()) else {
            continue;
        };
        if l != y && !simple_fold_orbit(l).is_some_and(|orbit| orbit.contains(&y)) {
            skew.push(l);
        }
    }
    skew.sort_unstable();
    skew.dedup();
    skew
});

/// True if `y` lowercases (`char::to_lowercase`) to exactly `c`.
fn lowercases_to(y: char, c: char) -> bool {
    let mut lower = y.to_lowercase();
    lower.next() == Some(c) && lower.next().is_none()
}

/// Decides whether `<case_fn>(x) LIKE pattern` can run on the case-insensitive
/// matcher, and which rows then need the stock fallback. `None` when the
/// rewrite is not provably identical (see the module documentation).
fn case_fold_fallback(pattern: &str, case_fn: CaseFn) -> Option<Fallback> {
    let tokens = tokenize(pattern);
    match case_fn {
        CaseFn::Upper => tokens
            .iter()
            .all(|token| match token {
                LikeToken::Lit(c) => c.is_ascii() && !c.is_ascii_lowercase(),
                LikeToken::One | LikeToken::Many => true,
            })
            .then_some(Fallback::NonAscii),
        CaseFn::Lower => {
            let mut dotted_capital_i = false;
            let mut long_s = false;
            for token in &tokens {
                let c = match token {
                    LikeToken::Many => continue,
                    // `lower('İ')` is two characters.
                    LikeToken::One => {
                        dotted_capital_i = true;
                        continue;
                    }
                    LikeToken::Lit(c) => *c,
                };
                // `lower` never outputs a character that lowercases elsewhere
                // (uppercase, titlecase), so stock is always false there.
                if !lowercases_to(c, c) {
                    return None;
                }
                // A character only `str::to_lowercase` maps to `c` (newer
                // Unicode in std than in `regex`): stock matches it, ILIKE not.
                if !c.is_ascii() && LOWERCASE_FOLD_SKEW.binary_search(&c).is_ok() {
                    return None;
                }
                if c == 'i' || c == COMBINING_DOT_ABOVE {
                    dotted_capital_i = true;
                }
                for y in simple_fold_orbit(c)? {
                    match y {
                        DOTTED_CAPITAL_I => dotted_capital_i = true,
                        LONG_S => long_s = true,
                        y if lowercases_to(y, c) => {}
                        _ => return None,
                    }
                }
            }
            Some(Fallback::Chars {
                dotted_capital_i,
                long_s,
            })
        }
    }
}

fn rewrite_case_fold_like(like: &Like, schema: &DFSchema) -> Option<Expr> {
    if like.case_insensitive {
        return None;
    }
    let (case_fn, arg) = checked_case_function_arg(&like.expr, schema)?;
    // Same normalisation `CompiledILikeRule` applies: `ESCAPE '<c>'` becomes the
    // equivalent backslash-escaped pattern.
    let (like, _) = normalize_escape_char(like.clone(), schema);
    if like.escape_char.unwrap_or('\\') != '\\' {
        return None;
    }
    let pattern = extract_constant_pattern(&like.pattern)?;
    if like.pattern.nullable(schema).unwrap_or(true) {
        return None;
    }
    case_fold_udf(case_fn, arg, pattern, like.negated, schema)
}

/// `lower(x) = 'lit'` / `lower(x) <> 'lit'` (either side), which is also what
/// DataFusion's simplifier makes of a wildcard-free `LIKE`: the same as
/// `LIKE` with the literal's `%`, `_` and `\` escaped.
fn rewrite_case_fold_equality(binary: &BinaryExpr, schema: &DFSchema) -> Option<Expr> {
    let negated = match binary.op {
        Operator::Eq => false,
        Operator::NotEq => true,
        _ => return None,
    };
    let (call, literal) = if checked_case_function_arg(&binary.left, schema).is_some() {
        (binary.left.as_ref(), binary.right.as_ref())
    } else {
        (binary.right.as_ref(), binary.left.as_ref())
    };
    let (case_fn, arg) = checked_case_function_arg(call, schema)?;
    let value = extract_constant_pattern(literal)?;
    if literal.nullable(schema).unwrap_or(true) {
        return None;
    }
    let mut pattern = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    case_fold_udf(case_fn, arg, &pattern, negated, schema)
}

/// [`CaseFoldLikeUdf`] for `<case_fn>(arg) [NOT] LIKE pattern`, if the pattern
/// and input qualify.
fn case_fold_udf(
    case_fn: CaseFn,
    arg: &Expr,
    pattern: &str,
    negated: bool,
    schema: &DFSchema,
) -> Option<Expr> {
    // Below this length the stock regex always compiles, so the compiled
    // matchers never return rows where stock would fail.
    if pattern.len() > MAX_REWRITE_PATTERN_LEN {
        return None;
    }
    let arg_type = arg.get_type(schema).ok()?;
    if arg_type == DataType::Null || !is_supported_string_type(&arg_type) {
        return None;
    }
    let fallback = case_fold_fallback(pattern, case_fn)?;
    let folded = get_or_compile_matcher(pattern, true).ok()?;
    let exact = get_or_compile_matcher(pattern, false).ok()?;

    let input = unwrap_dictionary_string_cast(arg.clone(), schema);
    let udf = CaseFoldLikeUdf {
        pattern: pattern.to_owned(),
        case_fn,
        negated,
        fallback,
        folded,
        exact,
        signature: Signature::user_defined(Volatility::Immutable),
    };
    Some(Expr::ScalarFunction(ScalarFunction::new_udf(
        Arc::new(ScalarUDF::from(udf)),
        vec![input],
    )))
}

/// `<lower|upper>(x) [NOT] LIKE pattern`, evaluated on `x` itself.
pub(super) struct CaseFoldLikeUdf {
    pattern: String,
    case_fn: CaseFn,
    negated: bool,
    fallback: Fallback,
    /// `ILIKE pattern`, run on the raw rows.
    folded: Arc<CompiledMatcher>,
    /// `LIKE pattern`, run on converted fallback rows.
    exact: Arc<CompiledMatcher>,
    signature: Signature,
}

/// Writes `case_fn(s)` into `out`, exactly as DataFusion's `lower` / `upper`
/// (`str::to_lowercase` / `str::to_uppercase`), reusing `out`'s buffer.
fn convert_case_into(case_fn: CaseFn, s: &str, out: &mut String) {
    out.clear();
    // `str::to_lowercase` maps character by character except for the
    // final-sigma rule, which only concerns U+03A3.
    if case_fn == CaseFn::Lower && s.contains('\u{03A3}') {
        out.push_str(&s.to_lowercase());
        return;
    }
    let mut rest = s;
    while !rest.is_empty() {
        // ASCII runs are converted in place, like std's own ASCII prefix path.
        let ascii = rest
            .bytes()
            .position(|b| !b.is_ascii())
            .unwrap_or(rest.len());
        let start = out.len();
        out.push_str(&rest[..ascii]);
        match case_fn {
            CaseFn::Lower => out[start..].make_ascii_lowercase(),
            CaseFn::Upper => out[start..].make_ascii_uppercase(),
        }
        rest = &rest[ascii..];
        let mut chars = rest.chars();
        if let Some(c) = chars.next() {
            match case_fn {
                CaseFn::Lower => out.extend(c.to_lowercase()),
                CaseFn::Upper => out.extend(c.to_uppercase()),
            }
            rest = chars.as_str();
        }
    }
}

impl CaseFoldLikeUdf {
    /// The stock result for one non-null row: convert, then `LIKE`.
    fn stock_row(&self, s: &str, scratch: &mut String) -> Result<bool> {
        convert_case_into(self.case_fn, s, scratch);
        Ok(self.exact.is_match(scratch)? != self.negated)
    }

    fn eval_scalar(&self, scalar: &ScalarValue) -> Result<ScalarValue> {
        match scalar {
            ScalarValue::Utf8(opt) | ScalarValue::LargeUtf8(opt) | ScalarValue::Utf8View(opt) => {
                let value = match opt {
                    Some(s) => Some(self.stock_row(s, &mut String::new())?),
                    None => None,
                };
                Ok(ScalarValue::Boolean(value))
            }
            ScalarValue::Null => Ok(ScalarValue::Boolean(None)),
            ScalarValue::Dictionary(_, inner) => self.eval_scalar(inner),
            other => unsupported_scalar(self.name(), other),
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
            DataType::Utf8 => self.eval_generic_string(array.as_string::<i32>()),
            DataType::LargeUtf8 => self.eval_generic_string(array.as_string::<i64>()),
            DataType::Utf8View => {
                let array = array.as_string_view();
                let folded = self.folded.eval_string_view(array, self.negated)?;
                if self.fallback.is_never() || !self.view_array_may_need_fallback(array) {
                    return Ok(folded);
                }
                self.patch_fallback_rows(folded, |i| array.value(i))
            }
            other => unsupported_array(self.name(), other),
        }
    }

    fn eval_generic_string<O: OffsetSizeTrait>(
        &self,
        array: &GenericStringArray<O>,
    ) -> Result<BooleanArray> {
        let folded = self.folded.eval_generic_string(array, self.negated)?;
        // One scan over the array's contiguous bytes clears most batches.
        let offsets = array.value_offsets();
        let bytes = &array.value_data()[offsets[0].as_usize()..offsets[array.len()].as_usize()];
        if self.fallback.is_never() || !self.fallback.applies(bytes) {
            return Ok(folded);
        }
        self.patch_fallback_rows(folded, |i| array.value(i))
    }

    /// False only if no row of `array` needs the fallback, checked without a
    /// per-row search: one scan per data buffer (which holds every value
    /// longer than 12 bytes) plus the inline bytes of the short views. Bytes
    /// the views do not reference can only cause a needless per-row pass. If
    /// the buffers are much larger than the values they hold (a small slice
    /// of a large batch), the per-row pass is cheaper and is used instead.
    fn view_array_may_need_fallback(&self, array: &StringViewArray) -> bool {
        let mut long_bytes = 0usize;
        for &view in array.views().iter() {
            let len = view as u32 as usize;
            if len > MAX_INLINE_VIEW_LEN {
                long_bytes += len;
            } else if self.fallback.applies(&view.to_le_bytes()[4..4 + len]) {
                return true;
            }
        }
        let buffers = array.data_buffers();
        let buffer_bytes: usize = buffers.iter().map(|b| b.len()).sum();
        if buffer_bytes > long_bytes.saturating_mul(2).saturating_add(4096) {
            return true;
        }
        buffers.iter().any(|b| self.fallback.applies(b.as_slice()))
    }

    /// Replaces the verdict of every non-null fallback row by the stock one.
    fn patch_fallback_rows<'a>(
        &self,
        folded: BooleanArray,
        value: impl Fn(usize) -> &'a str,
    ) -> Result<BooleanArray> {
        let (values, nulls) = folded.into_parts();
        let mut scratch = String::new();
        let mut err: Option<DataFusionError> = None;
        let patched = BooleanBuffer::collect_bool(values.len(), |i| {
            if err.is_some() || nulls.as_ref().is_some_and(|n| n.is_null(i)) {
                return false;
            }
            let s = value(i);
            if !self.fallback.applies(s.as_bytes()) {
                return values.value(i);
            }
            self.stock_row(s, &mut scratch).unwrap_or_else(|e| {
                err = Some(e);
                false
            })
        });
        match err {
            Some(e) => Err(e),
            None => Ok(BooleanArray::new(patched, nulls)),
        }
    }
}

#[cold]
#[inline(never)]
fn unsupported_scalar(name: &str, scalar: &ScalarValue) -> Result<ScalarValue> {
    exec_err!("{name} does not support scalar type {}", scalar.data_type())
}

#[cold]
#[inline(never)]
fn unsupported_array(name: &str, data_type: &DataType) -> Result<BooleanArray> {
    exec_err!("{name} does not support array type {data_type}")
}

impl Debug for CaseFoldLikeUdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaseFoldLikeUdf")
            .field("pattern", &self.pattern)
            .field("case_fn", &self.case_fn)
            .field("negated", &self.negated)
            .field("fallback", &self.fallback)
            .finish()
    }
}

impl PartialEq for CaseFoldLikeUdf {
    fn eq(&self, other: &Self) -> bool {
        self.case_fn == other.case_fn
            && self.negated == other.negated
            && self.pattern == other.pattern
    }
}

impl Eq for CaseFoldLikeUdf {}

impl Hash for CaseFoldLikeUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.case_fn.hash(state);
        self.negated.hash(state);
        self.pattern.hash(state);
    }
}

impl ScalarUDFImpl for CaseFoldLikeUdf {
    fn name(&self) -> &str {
        match (self.case_fn, self.negated) {
            (CaseFn::Lower, false) => "compiled_lower_like",
            (CaseFn::Lower, true) => "compiled_lower_not_like",
            (CaseFn::Upper, false) => "compiled_upper_like",
            (CaseFn::Upper, true) => "compiled_upper_not_like",
        }
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let args = args
            .iter()
            .map(|arg| arg.schema_name().to_string())
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!("{}({args}, {:?})", self.name(), self.pattern))
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        match arg_types {
            [arg] if is_supported_string_type(arg) => Ok(arg_types.to_vec()),
            _ => datafusion::common::plan_err!(
                "{} expects one string argument, got {arg_types:?}",
                self.name()
            ),
        }
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, _args: ReturnFieldArgs) -> Result<FieldRef> {
        // `lower` / `upper` always report a nullable result, and so does
        // `LIKE` over it.
        Ok(Arc::new(Field::new(self.name(), DataType::Boolean, true)))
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

// ---------------------------------------------------------------------------
// regexp_match / regexp_like / regexp_count / regexp_instr
// ---------------------------------------------------------------------------

/// The regex functions, by how they build their regex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegexFn {
    Match,
    Like,
    Count,
    Instr,
}

impl RegexFn {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "regexp_match" => Self::Match,
            "regexp_like" => Self::Like,
            "regexp_count" => Self::Count,
            "regexp_instr" => Self::Instr,
            _ => return None,
        })
    }

    /// Argument index of the flags, and the arguments before it that must be
    /// the literal integer 1 (start, occurrence), for an `args`-long call.
    /// `None` for call shapes the rewrite leaves alone.
    fn flags_position(self, args: usize) -> Option<Option<usize>> {
        match (self, args) {
            (_, 2) => Some(None),
            (Self::Match | Self::Like, 3) => Some(Some(2)),
            // regexp_count(x, p, start[, flags])
            (Self::Count, 3) => Some(None),
            (Self::Count, 4) => Some(Some(3)),
            // regexp_instr(x, p, start[, n[, flags[, subexpr]]])
            (Self::Instr, 3 | 4) => Some(None),
            (Self::Instr, 5 | 6) => Some(Some(4)),
            _ => None,
        }
    }

    /// The regex the function compiles for `pattern` and `flags`.
    fn regex_text(self, pattern: &str, flags: Option<&str>) -> String {
        match (self, flags) {
            (Self::Count | Self::Instr, None | Some("")) | (Self::Match | Self::Like, None) => {
                pattern.to_owned()
            }
            (_, Some(flags)) => format!("(?{flags}){pattern}"),
        }
    }
}

/// `x ~ <regex>` (`!~` when `negated`) for the regex function call `args`, if
/// it is the shape the module documentation describes.
fn regex_operator_expr(
    args: &[Expr],
    regex_fn: RegexFn,
    negated: bool,
    schema: &DFSchema,
) -> Option<Expr> {
    let flags_index = regex_fn.flags_position(args.len())?;
    // start (index 2) and occurrence (index 3) must be 1, the sub-expression
    // (index 5) 0: the defaults, under which "> 0" means "matches".
    for (index, arg) in args.iter().enumerate().skip(2) {
        if Some(index) == flags_index {
            continue;
        }
        let expected = if index == 5 { 0 } else { 1 };
        if literal_int(arg)? != expected {
            return None;
        }
    }
    let pattern = extract_constant_pattern(&args[1])?;
    let flags = match flags_index {
        Some(index) => Some(extract_constant_pattern(&args[index])?),
        None => None,
    };
    if flags.is_some_and(|flags| flags.contains('g')) {
        return None;
    }

    let input = &args[0];
    let input_type = input.get_type(schema).ok()?;
    if !matches!(
        input_type,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        return None;
    }

    // `~*` builds `(?i)<pattern>`, the same text as the function with flags 'i'.
    let (op, regex) = match flags {
        Some("i") => (
            if negated {
                Operator::RegexNotIMatch
            } else {
                Operator::RegexIMatch
            },
            pattern.to_owned(),
        ),
        _ => (
            if negated {
                Operator::RegexNotMatch
            } else {
                Operator::RegexMatch
            },
            regex_fn.regex_text(pattern, flags),
        ),
    };
    let compiled = if matches!(op, Operator::RegexIMatch | Operator::RegexNotIMatch) {
        format!("(?i){regex}")
    } else {
        regex.clone()
    };
    // Only patterns that compile: the others keep the function's own error.
    Regex::new(&compiled).ok()?;

    let literal = string_scalar_for_type(&input_type, regex)?;
    Some(Expr::BinaryExpr(BinaryExpr::new(
        Box::new(input.clone()),
        op,
        Box::new(Expr::Literal(literal, None)),
    )))
}

/// A non-null integer literal.
fn literal_int(expr: &Expr) -> Option<i128> {
    let Expr::Literal(scalar, _) = expr else {
        return None;
    };
    Some(match scalar {
        ScalarValue::Int8(Some(v)) => i128::from(*v),
        ScalarValue::Int16(Some(v)) => i128::from(*v),
        ScalarValue::Int32(Some(v)) => i128::from(*v),
        ScalarValue::Int64(Some(v)) => i128::from(*v),
        ScalarValue::UInt8(Some(v)) => i128::from(*v),
        ScalarValue::UInt16(Some(v)) => i128::from(*v),
        ScalarValue::UInt32(Some(v)) => i128::from(*v),
        ScalarValue::UInt64(Some(v)) => i128::from(*v),
        _ => return None,
    })
}

/// The arguments of `expr` if it calls the regex function `regex_fn`.
fn regex_call(expr: &Expr) -> Option<(RegexFn, &[Expr])> {
    let Expr::ScalarFunction(ScalarFunction { func, args }) = expr else {
        return None;
    };
    Some((RegexFn::from_name(func.name())?, args))
}

/// `regexp_match(...) IS NOT NULL` -> `(x ~ p) IS TRUE`,
/// `regexp_match(...) IS NULL` -> `(x ~ p) IS NOT TRUE`.
fn rewrite_regexp_match_null_test(inner: &Expr, is_null: bool, schema: &DFSchema) -> Option<Expr> {
    let (RegexFn::Match, args) = regex_call(inner)? else {
        return None;
    };
    let matches = Box::new(regex_operator_expr(args, RegexFn::Match, false, schema)?);
    Some(if is_null {
        Expr::IsNotTrue(matches)
    } else {
        Expr::IsTrue(matches)
    })
}

/// `regexp_count(...)` / `regexp_instr(...)` compared with an integer literal,
/// when the comparison only asks whether there is a match.
fn rewrite_regexp_position_test(binary: &BinaryExpr, schema: &DFSchema) -> Option<Expr> {
    let (call, op, k) = if let Some(k) = literal_int(&binary.right) {
        (binary.left.as_ref(), binary.op, k)
    } else {
        (
            binary.right.as_ref(),
            binary.op.swap()?,
            literal_int(&binary.left)?,
        )
    };
    let (regex_fn @ (RegexFn::Count | RegexFn::Instr), args) = regex_call(call)? else {
        return None;
    };
    // `v` is never negative: `v OP k` is "v >= 1" or "v = 0" for these.
    let negated = match (op, k) {
        (Operator::Gt, 0) | (Operator::GtEq, 1) | (Operator::NotEq, 0) => false,
        (Operator::Eq, 0) | (Operator::Lt, 1) | (Operator::LtEq, 0) => true,
        _ => return None,
    };
    regex_operator_expr(args, regex_fn, negated, schema)
}

#[cfg(test)]
mod tests;
