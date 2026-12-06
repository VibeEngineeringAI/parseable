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

//! One-pass evaluation of OR-ed literal text predicates on one column.
//!
//! `x LIKE '%a%' OR x LIKE '%b%' OR ...` is evaluated by DataFusion one leg at
//! a time, each leg over the whole batch, so a k-leg search reads every row k
//! times. Regex alternations of literals (`x ~ '(a|b)'`, `x ~* 'a|b|c|d|e'`)
//! run through the regex engine, which is slow for case-insensitive
//! alternations and pays its per-call entry cost on every row.
//!
//! [`MultiLiteralOrRule`] rewrites both shapes into one [`CompiledAnyOfUdf`]
//! call that tests every row once for any of a set of literal needles:
//!
//! - Case-sensitive needles run through Aho-Corasick's packed (Teddy SIMD)
//!   searcher, or `memmem` for a single needle.
//! - ASCII case-insensitive needles run through the fork's ASCII-CI kernel,
//!   one needle after the other on the same row, or for many needles through
//!   Teddy over an ASCII-lowercased copy of the row. Under Unicode simple case
//!   folding only U+212A (Kelvin sign, folds to `k`) and U+017F (long s, folds
//!   to `s`) fold onto ASCII letters from outside ASCII; when a needle contains
//!   `k` or `s`, a row that contains either character and has no ASCII hit is
//!   decided by a regex over the case-insensitive needles.
//!
//! Which OR legs take part:
//!
//! - `[I]LIKE '%lit%'` (one or more `%` on each side, no `_`, no inner `%`,
//!   escapes resolved, `ILIKE` only for ASCII `lit`). Anchored patterns are
//!   left alone so DataFusion keeps pruning row groups with their prefix.
//! - `~` / `~*` whose pattern matches exactly a finite set of literals: `a|b`,
//!   `(a|b)`, `err(or|no)`, `[0-9]` (no anchors, look-arounds or repetitions).
//!
//! Only an OR subtree whose every leaf takes part, on the same input
//! expression, is fused; the rest of the expression keeps its shape, so the
//! evaluation order of every other predicate (and therefore which errors can
//! surface) is unchanged. A single `[I]LIKE` is never touched.
//!
//! A single `~` / `~*` / `!~` / `!~*` whose pattern contains `|` is rewritten
//! too: exactly when it matches a finite set of literals, and otherwise, when
//! every match has to contain one of a set of literals and the compiled regex
//! rule would have no literal prefilter for it, as "any literal, then the
//! regex".
//!
//! Semantics: every fused leg has the same strict input and a constant non-null
//! pattern, so a NULL input row is NULL in every leg (and NULL out of the OR),
//! and a non-null row is the OR of non-null booleans. This holds in filters and
//! projections alike. The number and total size of the needles are bounded;
//! anything larger keeps its stock plan.

use std::fmt::{self, Debug, Formatter, Write as _};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use aho_corasick::{AhoCorasick, MatchKind, packed};
use dashmap::DashMap;
use datafusion::arrow::array::{Array, BooleanArray, StringViewArray, cast::AsArray};
use datafusion::arrow::buffer::{BooleanBuffer, NullBuffer};
use datafusion::arrow::compute::take;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, Result, ScalarValue, exec_err, internal_err, plan_err};
use datafusion::logical_expr::expr::{BinaryExpr, ScalarFunction};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};
use memchr::memmem::Finder;
use once_cell::sync::Lazy;
use regex::{Regex, RegexBuilder};
use regex_syntax::hir::{Class, Hir, HirKind, Look};

use super::like_kernels::{SharedRegex, ViewMemo, has_unicode_ascii_fold_partner};
use super::{
    AsciiNeedle, eval_null_aware, extract_constant_pattern, input_schema_for_plan,
    is_supported_string_type, unwrap_dictionary_string_cast,
};
use crate::regex_optimizer::CompiledRegex;

/// Most needles one fused predicate holds (Teddy handles up to 64).
const MAX_NEEDLES: usize = 32;
/// Longest needle, in bytes. Bounds the per-candidate verification cost of
/// the searchers (and the ASCII-CI kernel's worst case) to this factor.
const MAX_NEEDLE_LEN: usize = 64;
/// Bound on the summed needle bytes of one fused predicate.
const MAX_TOTAL_NEEDLE_BYTES: usize = 1024;
/// Regex patterns longer than this are left to the compiled regex rule.
const MAX_REGEX_PATTERN_LEN: usize = 4096;
/// Distinct code points a regex class may have to be expanded into needles.
const MAX_CLASS_MEMBERS: usize = 16;
/// Shortest required literal worth a prefilter in front of a regex.
const MIN_PREFILTER_LEN: usize = 3;
/// Rows evaluated through the prefilter before its pass rate is judged.
const PREFILTER_PROBE_ROWS: u32 = 1024;
/// With at least this many case-insensitive needles, rows are lowercased once
/// and searched with Teddy instead of running the ASCII-CI kernel per needle.
const MIN_LOWERED_CI_NEEDLES: usize = 5;
/// With at least this many case-sensitive needles they are searched with
/// Teddy; fewer run `memmem` one after the other on the same row.
const MIN_TEDDY_NEEDLES: usize = 2;
/// Bound on each process-wide cache below.
const MAX_CACHED: usize = 256;

/// U+212A KELVIN SIGN and U+017F LATIN SMALL LETTER LONG S: the only
/// non-ASCII code points that fold onto ASCII letters (`k` and `s`).
const KELVIN_SIGN: u32 = 0x212A;
const LONG_S: u32 = 0x017F;

/// Analysed regex patterns keyed by `(case_insensitive, pattern)`; `None`
/// records a pattern this rule does not take.
static REGEX_ANALYSIS: Lazy<DashMap<RegexKey, Option<Arc<RegexAnalysis>>>> =
    Lazy::new(DashMap::new);
/// `(case_insensitive, pattern)`.
type RegexKey = (bool, String);
/// Compiled matchers keyed by [`MatcherSpec::key`].
static MATCHERS: Lazy<DashMap<String, Arc<AnyOfMatcher>>> = Lazy::new(DashMap::new);

/// Logical optimizer rule that fuses OR-ed literal text predicates on one
/// column into one [`CompiledAnyOfUdf`]. Register it before the compiled
/// `LIKE` and regex rules, which would otherwise rewrite the legs one by one.
#[derive(Debug, Default)]
pub struct MultiLiteralOrRule;

impl OptimizerRule for MultiLiteralOrRule {
    fn name(&self) -> &str {
        "parseable_multi_literal_or"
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
        if !plan_has_candidates(&plan) {
            return Ok(Transformed::no(plan));
        }

        let schema = input_schema_for_plan(&plan)?;
        let name_preserver = NamePreserver::new(&plan);
        let mut rewrite_expr = |expr: Expr| {
            let saved = name_preserver.save(&expr);
            let rewritten = rewrite_expr(expr, &schema)?;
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

/// `(case_insensitive, negated)` of a regex operator.
fn regex_mode(op: Operator) -> Option<(bool, bool)> {
    match op {
        Operator::RegexMatch => Some((false, false)),
        Operator::RegexIMatch => Some((true, false)),
        Operator::RegexNotMatch => Some((false, true)),
        Operator::RegexNotIMatch => Some((true, true)),
        _ => None,
    }
}

/// Cheap read-only check: an `OR`, or a regex operator with a `|` in its
/// constant pattern.
fn plan_has_candidates(plan: &LogicalPlan) -> bool {
    let mut found = false;
    let _ = plan.apply_expressions(|expr| {
        let _ = expr.apply(|node| {
            if let Expr::BinaryExpr(binary) = node
                && (binary.op == Operator::Or
                    || (regex_mode(binary.op).is_some()
                        && extract_constant_pattern(&binary.right)
                            .is_some_and(|p| p.contains('|'))))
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

fn rewrite_expr(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_down(|node| {
        let replacement = match &node {
            Expr::BinaryExpr(binary) if binary.op == Operator::Or => fuse_or(&node, schema),
            Expr::BinaryExpr(binary) if regex_mode(binary.op).is_some() => {
                single_regex(binary, schema)
            }
            _ => None,
        };
        Ok(match replacement {
            // The replacement holds the whole subtree: do not descend into it.
            Some(expr) => Transformed::new(expr, true, TreeNodeRecursion::Jump),
            None => Transformed::no(node),
        })
    })
}

/// One literal every row is searched for.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Needle {
    /// ASCII letters match in either case (and `k` / `s` also U+212A /
    /// U+017F): Unicode simple case folding. `bytes` is lowercase ASCII.
    case_insensitive: bool,
    bytes: Box<[u8]>,
}

impl Needle {
    fn exact(bytes: &[u8]) -> Self {
        Self {
            case_insensitive: false,
            bytes: bytes.into(),
        }
    }

    fn folded(ascii: &[u8]) -> Self {
        debug_assert!(ascii.is_ascii());
        Self {
            case_insensitive: true,
            bytes: ascii.to_ascii_lowercase().into(),
        }
    }

    /// True if every haystack containing `other` also contains `self`.
    fn is_implied_by(&self, other: &Needle) -> bool {
        match (self.case_insensitive, other.case_insensitive) {
            (false, false) | (true, true) => contains_bytes(&other.bytes, &self.bytes),
            // An exact occurrence of `other` is an ASCII-CI occurrence of its
            // lowercase form.
            (true, false) => contains_bytes(&other.bytes.to_ascii_lowercase(), &self.bytes),
            (false, true) => false,
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

/// A fusible leg: its input expression and the needles any of which makes it true.
struct Leg<'a> {
    input: &'a Expr,
    needles: Arc<[Needle]>,
}

/// Returns the single input expression if it is a string column type this
/// rule evaluates, and is deterministic.
fn fusible_input(input: &Expr, schema: &DFSchema) -> bool {
    !input.is_volatile()
        && input
            .get_type(schema)
            .is_ok_and(|dt| dt != DataType::Null && is_supported_string_type(&dt))
}

fn analyze_leg<'a>(expr: &'a Expr, schema: &DFSchema) -> Option<Leg<'a>> {
    match expr {
        Expr::Like(like) if !like.negated => {
            let pattern = extract_constant_pattern(&like.pattern)?;
            if like.pattern.nullable(schema).unwrap_or(true) || !fusible_input(&like.expr, schema) {
                return None;
            }
            let needle = like_contains_needle(
                pattern,
                like.escape_char.unwrap_or('\\'),
                like.case_insensitive,
            )?;
            Some(Leg {
                input: &like.expr,
                needles: Arc::from([needle]),
            })
        }
        Expr::BinaryExpr(binary) => {
            let (case_insensitive, false) = regex_mode(binary.op)? else {
                return None;
            };
            let pattern = extract_constant_pattern(&binary.right)?;
            if binary.right.nullable(schema).unwrap_or(true) || !fusible_input(&binary.left, schema)
            {
                return None;
            }
            match analyze_regex(pattern, case_insensitive)?.as_ref() {
                RegexAnalysis::Exact(needles) => Some(Leg {
                    input: &binary.left,
                    needles: Arc::clone(needles),
                }),
                RegexAnalysis::Prefiltered { .. } => None,
            }
        }
        _ => None,
    }
}

/// The literal of a `LIKE` pattern of the form `%+ lit %+` (`lit` without
/// unescaped wildcards), as a needle. `escape` is the pattern's escape
/// character: `<escape><c>` is the literal `c`; with the backslash, a trailing
/// lone backslash is a literal backslash (`arrow_string`'s reading), any other
/// dangling escape character makes the pattern invalid.
fn like_contains_needle(pattern: &str, escape: char, case_insensitive: bool) -> Option<Needle> {
    if escape == '%' || escape == '_' {
        return None;
    }
    let rest = pattern.trim_start_matches('%');
    if rest.len() == pattern.len() {
        return None;
    }
    let mut literal = String::with_capacity(rest.len());
    let mut trailing_wildcard = false;
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if trailing_wildcard {
            if c == '%' {
                continue;
            }
            // A literal after an inner `%`.
            return None;
        }
        if c == escape {
            match chars.next() {
                Some(escaped) => literal.push(escaped),
                None if escape == '\\' => literal.push('\\'),
                None => return None,
            }
        } else if c == '%' {
            trailing_wildcard = true;
        } else if c == '_' {
            return None;
        } else {
            literal.push(c);
        }
    }
    // A pattern of `%` only matches every string: the empty needle. Otherwise
    // the literal must be followed by a `%`.
    if !trailing_wildcard && !literal.is_empty() {
        return None;
    }
    if literal.len() > MAX_NEEDLE_LEN {
        return None;
    }
    if case_insensitive {
        literal
            .is_ascii()
            .then(|| Needle::folded(literal.as_bytes()))
    } else {
        Some(Needle::exact(literal.as_bytes()))
    }
}

/// How a regex pattern can be evaluated with needles.
enum RegexAnalysis {
    /// The pattern matches a haystack exactly when it contains one of these.
    Exact(Arc<[Needle]>),
    /// Every match contains one of these; the regex decides.
    Prefiltered {
        needles: Arc<[Needle]>,
        /// The complete pattern (with the `(?i)` prefix for `~*`).
        complete: String,
    },
}

fn analyze_regex(pattern: &str, case_insensitive: bool) -> Option<Arc<RegexAnalysis>> {
    if pattern.len() > MAX_REGEX_PATTERN_LEN {
        return None;
    }
    let key = (case_insensitive, pattern.to_owned());
    if let Some(cached) = REGEX_ANALYSIS.get(&key) {
        return cached.value().clone();
    }
    let analysis = analyze_regex_uncached(pattern, case_insensitive).map(Arc::new);
    if REGEX_ANALYSIS.len() >= MAX_CACHED {
        REGEX_ANALYSIS.clear();
    }
    REGEX_ANALYSIS.insert(key, analysis.clone());
    analysis
}

fn analyze_regex_uncached(pattern: &str, case_insensitive: bool) -> Option<RegexAnalysis> {
    // Same pattern text as the stock kernel and `CompiledRegex`.
    let complete = if case_insensitive {
        format!("(?i){pattern}")
    } else {
        pattern.to_owned()
    };
    if complete.is_empty() {
        return None;
    }
    // Same syntax configuration as `regex::Regex::new`.
    let hir = regex_syntax::ParserBuilder::new()
        .utf8(true)
        .build()
        .parse(&complete)
        .ok()?;
    // Whatever stock DataFusion cannot compile stays on the stock path, so it
    // keeps reporting its own error.
    Regex::new(&complete).ok()?;

    if let Some(needles) = expand(&hir).and_then(|seqs| needles_exact(&seqs)) {
        return Some(RegexAnalysis::Exact(needles.into()));
    }
    // An anchored regex only looks at one end of the row; scanning the whole
    // row for needles first would be slower.
    let props = hir.properties();
    if props.look_set_prefix().contains(Look::Start) || props.look_set_suffix().contains(Look::End)
    {
        return None;
    }
    let required = required_any(&hir)?;
    let needles = needles_prefilter(&required)?;
    if needles.len() < 2 || needles.iter().any(|n| n.bytes.len() < MIN_PREFILTER_LEN) {
        return None;
    }
    // Only where the compiled regex rule has no literal prefilter of its own,
    // and with a program small enough for it to be kept per thread.
    let compiled = CompiledRegex::try_new(pattern, case_insensitive).ok()?;
    if compiled.prefilter_description() != "none" || !compiled.is_retainable() {
        return None;
    }
    Some(RegexAnalysis::Prefiltered {
        needles: needles.into(),
        complete,
    })
}

/// One character of a needle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ch {
    byte: u8,
    /// `byte` is a lowercase ASCII letter that matches in either case (and,
    /// for `k` / `s`, also U+212A / U+017F).
    folded: bool,
}

type Seq = Vec<Ch>;

/// The finite set of strings `hir` matches, or `None` if it is not a small
/// finite set of literals (anchors, look-arounds, repetitions, large classes).
fn expand(hir: &Hir) -> Option<Vec<Seq>> {
    match hir.kind() {
        HirKind::Empty => Some(vec![Vec::new()]),
        HirKind::Literal(literal) => {
            if literal.0.len() > MAX_NEEDLE_LEN {
                return None;
            }
            Some(vec![
                literal
                    .0
                    .iter()
                    .map(|&byte| Ch {
                        byte,
                        folded: false,
                    })
                    .collect(),
            ])
        }
        HirKind::Class(class) => class_alternatives(class),
        HirKind::Capture(capture) => expand(&capture.sub),
        HirKind::Concat(subs) => {
            let mut product: Vec<Seq> = vec![Vec::new()];
            for sub in subs {
                product = concat_product(&product, &expand(sub)?)?;
            }
            Some(product)
        }
        HirKind::Alternation(subs) => {
            let mut union = Vec::new();
            for sub in subs {
                union.extend(expand(sub)?);
                if union.len() > MAX_NEEDLES {
                    return None;
                }
            }
            Some(union)
        }
        HirKind::Look(_) | HirKind::Repetition(_) => None,
    }
}

/// Every concatenation of a sequence of `left` with one of `right`, within bounds.
fn concat_product(left: &[Seq], right: &[Seq]) -> Option<Vec<Seq>> {
    if left.len().saturating_mul(right.len()) > MAX_NEEDLES {
        return None;
    }
    let mut out = Vec::with_capacity(left.len() * right.len());
    for l in left {
        for r in right {
            if l.len() + r.len() > MAX_NEEDLE_LEN {
                return None;
            }
            let mut seq = Vec::with_capacity(l.len() + r.len());
            seq.extend_from_slice(l);
            seq.extend_from_slice(r);
            out.push(seq);
        }
    }
    Some(out)
}

/// A class as alternatives: one folded character for `[Xx]` (with the
/// Unicode partner for `k` / `s`, which `(?i)` always adds), otherwise one
/// literal per member.
fn class_alternatives(class: &Class) -> Option<Vec<Seq>> {
    let mut members: Vec<char> = Vec::new();
    match class {
        Class::Unicode(class) => {
            for range in class.ranges() {
                for c in range.start()..=range.end() {
                    if members.len() == MAX_CLASS_MEMBERS {
                        return None;
                    }
                    members.push(c);
                }
            }
        }
        Class::Bytes(class) => {
            for range in class.ranges() {
                for b in range.start()..=range.end() {
                    // A non-ASCII byte is not a character of a `&str`.
                    if !b.is_ascii() || members.len() == MAX_CLASS_MEMBERS {
                        return None;
                    }
                    members.push(char::from(b));
                }
            }
        }
    }
    if let Some(lower) = folded_letter(&members) {
        return Some(vec![vec![Ch {
            byte: lower,
            folded: true,
        }]]);
    }
    Some(
        members
            .iter()
            .map(|c| {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf)
                    .bytes()
                    .map(|byte| Ch {
                        byte,
                        folded: false,
                    })
                    .collect()
            })
            .collect(),
    )
}

/// `Some(lowercase)` when the sorted `members` are exactly one ASCII letter in
/// both cases plus, for `k` and `s` only, its non-ASCII fold partner: the set
/// `(?i)` produces, and what a folded needle character means.
fn folded_letter(members: &[char]) -> Option<u8> {
    let (&[upper, lower], extra) = members.split_first_chunk::<2>()?;
    if !upper.is_ascii_uppercase() || lower != upper.to_ascii_lowercase() {
        return None;
    }
    let partner = match lower {
        'k' => Some(KELVIN_SIGN),
        's' => Some(LONG_S),
        _ => None,
    };
    let extra: Vec<u32> = extra.iter().map(|&c| c as u32).collect();
    (extra == partner.into_iter().collect::<Vec<_>>()).then_some(lower as u8)
}

/// Needles for an exact match: each sequence must be wholly exact, or
/// wholly ASCII with every letter folded.
fn needles_exact(seqs: &[Seq]) -> Option<Vec<Needle>> {
    seqs.iter()
        .map(|seq| {
            let bytes: Vec<u8> = seq.iter().map(|ch| ch.byte).collect();
            if seq.iter().all(|ch| !ch.folded) {
                Some(Needle::exact(&bytes))
            } else if seq
                .iter()
                .all(|ch| ch.folded || (ch.byte.is_ascii() && !ch.byte.is_ascii_alphabetic()))
            {
                Some(Needle::folded(&bytes))
            } else {
                None
            }
        })
        .collect()
}

/// Needles for a prefilter: a necessary condition only, so a sequence with
/// some folded letters is searched with all its letters folded.
fn needles_prefilter(seqs: &[Seq]) -> Option<Vec<Needle>> {
    seqs.iter()
        .map(|seq| {
            let bytes: Vec<u8> = seq.iter().map(|ch| ch.byte).collect();
            if seq.iter().all(|ch| !ch.folded) {
                Some(Needle::exact(&bytes))
            } else {
                bytes.is_ascii().then(|| Needle::folded(&bytes))
            }
        })
        .collect()
}

/// A set of literal sequences at least one of which every match of `hir`
/// contains, or `None` if none is known.
fn required_any(hir: &Hir) -> Option<Vec<Seq>> {
    if let Some(exact) = expand(hir) {
        return Some(exact);
    }
    match hir.kind() {
        HirKind::Capture(capture) => required_any(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min >= 1 => required_any(&repetition.sub),
        HirKind::Alternation(subs) => {
            let mut union = Vec::new();
            for sub in subs {
                union.extend(required_any(sub)?);
                if union.len() > MAX_NEEDLES {
                    return None;
                }
            }
            Some(union)
        }
        HirKind::Concat(subs) => {
            // Candidates: each window of consecutive finite parts (their
            // concatenations are contiguous in every match), and the required
            // set of each other part. Keep the one whose shortest needle is
            // longest.
            let mut best: Option<Vec<Seq>> = None;
            let mut consider = |candidate: Vec<Seq>| {
                if candidate.is_empty() {
                    return;
                }
                if best
                    .as_ref()
                    .is_none_or(|b| prefilter_score(&candidate) > prefilter_score(b))
                {
                    best = Some(candidate);
                }
            };
            let mut window: Vec<Seq> = vec![Vec::new()];
            for sub in subs {
                match expand(sub) {
                    Some(alts) => match concat_product(&window, &alts) {
                        Some(next) => window = next,
                        None => {
                            // The window is full: start a new one at this part
                            // (`expand` already bounds `alts`).
                            consider(std::mem::replace(&mut window, alts));
                        }
                    },
                    None => {
                        // PERF-ALLOW(hot-loop-alloc): plan-time regex analysis, bounded by MAX_NEEDLES
                        consider(std::mem::replace(&mut window, vec![Vec::new()]));
                        if let Some(required) = required_any(sub) {
                            consider(required);
                        }
                    }
                }
            }
            consider(window);
            best
        }
        _ => None,
    }
}

/// Higher is more selective: the length of the shortest needle, then fewer needles.
fn prefilter_score(seqs: &[Seq]) -> (usize, std::cmp::Reverse<usize>) {
    let shortest = seqs.iter().map(Vec::len).min().unwrap_or(0);
    (shortest, std::cmp::Reverse(seqs.len()))
}

/// Fuses an OR subtree whose leaves are all fusible legs on one input.
fn fuse_or(expr: &Expr, schema: &DFSchema) -> Option<Expr> {
    let mut legs: Vec<Leg<'_>> = Vec::new();
    // Explicit stack, left before right; the visit budget keeps a long chain
    // that fails at its bottom from being rescanned at every level.
    let mut stack = vec![expr];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > 2 * MAX_NEEDLES {
            return None;
        }
        if let Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Or,
            right,
        }) = node
        {
            stack.push(right);
            stack.push(left);
            continue;
        }
        let leg = analyze_leg(node, schema)?;
        if legs.first().is_some_and(|first| first.input != leg.input) {
            return None;
        }
        legs.push(leg);
    }
    if legs.len() < 2 {
        return None;
    }
    let needles: Vec<Needle> = legs
        .iter()
        .flat_map(|leg| leg.needles.iter().cloned())
        .collect();
    let spec = MatcherSpec::new(needles, None)?;
    let input = legs[0].input.clone();
    build_udf(spec, false, input, schema)
}

/// A single regex operator whose pattern has an alternation.
fn single_regex(binary: &BinaryExpr, schema: &DFSchema) -> Option<Expr> {
    let (case_insensitive, negated) = regex_mode(binary.op)?;
    let pattern = extract_constant_pattern(&binary.right)?;
    if !pattern.contains('|')
        || binary.right.nullable(schema).unwrap_or(true)
        || !fusible_input(&binary.left, schema)
    {
        return None;
    }
    let spec = match analyze_regex(pattern, case_insensitive)?.as_ref() {
        RegexAnalysis::Exact(needles) => {
            if needles.len() < 2 {
                return None;
            }
            MatcherSpec::new(needles.to_vec(), None)?
        }
        RegexAnalysis::Prefiltered { needles, complete } => {
            MatcherSpec::new(needles.to_vec(), Some(complete.clone()))?
        }
    };
    build_udf(spec, negated, (*binary.left).clone(), schema)
}

fn build_udf(spec: MatcherSpec, negated: bool, input: Expr, schema: &DFSchema) -> Option<Expr> {
    let matcher = get_or_build_matcher(spec)?;
    // Evaluate dictionary columns on their values (see the LIKE rule).
    let input = unwrap_dictionary_string_cast(input, schema);
    let udf = Arc::new(ScalarUDF::from(CompiledAnyOfUdf::new(matcher, negated)));
    Some(Expr::ScalarFunction(ScalarFunction::new_udf(
        udf,
        vec![input],
    )))
}

/// The normalised needle set (and verifying regex) a matcher is built from.
struct MatcherSpec {
    /// Empty when some needle is empty (every string matches).
    needles: Vec<Needle>,
    match_all: bool,
    verify: Option<String>,
}

impl MatcherSpec {
    /// `None` when the needles exceed the bounds.
    fn new(mut needles: Vec<Needle>, verify: Option<String>) -> Option<Self> {
        if needles.len() > MAX_NEEDLES
            || needles.iter().map(|n| n.bytes.len()).sum::<usize>() > MAX_TOTAL_NEEDLE_BYTES
            || needles.iter().any(|n| n.bytes.len() > MAX_NEEDLE_LEN)
        {
            return None;
        }
        needles.sort();
        needles.dedup();
        if needles.iter().any(|n| n.bytes.is_empty()) {
            // Every string contains the empty needle. A prefilter that passes
            // everything is useless, so only an exact matcher takes it.
            return verify.is_none().then(|| Self {
                needles: Vec::new(),
                match_all: true,
                verify: None,
            });
        }
        // Drop needles implied by another one (`abc` when `ab` is present).
        let keep: Vec<bool> = (0..needles.len())
            .map(|i| {
                !(0..needles.len()).any(|j| {
                    j != i
                        && needles[j].is_implied_by(&needles[i])
                        // Of two needles implying each other keep the first.
                        && !(needles[i].is_implied_by(&needles[j]) && i < j)
                })
            })
            .collect();
        let needles = needles
            .into_iter()
            .zip(keep)
            .filter_map(|(n, k)| k.then_some(n))
            .collect();
        Some(Self {
            needles,
            match_all: false,
            verify,
        })
    }

    fn key(&self) -> String {
        let mut key = String::new();
        if self.match_all {
            key.push_str("match_all");
        }
        for needle in &self.needles {
            let kind = if needle.case_insensitive { "ci" } else { "cs" };
            let _ = write!(key, "{kind}:{:?};", String::from_utf8_lossy(&needle.bytes));
        }
        if let Some(verify) = &self.verify {
            let _ = write!(key, "verify:{verify:?}");
        }
        key
    }
}

fn get_or_build_matcher(spec: MatcherSpec) -> Option<Arc<AnyOfMatcher>> {
    let key = spec.key();
    if let Some(cached) = MATCHERS.get(&key) {
        return Some(Arc::clone(cached.value()));
    }
    let matcher = Arc::new(AnyOfMatcher::new(&spec, key.clone())?);
    if MATCHERS.len() >= MAX_CACHED {
        MATCHERS.clear();
    }
    MATCHERS.insert(key, Arc::clone(&matcher));
    Some(matcher)
}

/// Searches for any of several exact byte strings.
enum ByteSet {
    /// `memmem` per needle on the same row.
    Finders(Box<[Finder<'static>]>),
    Teddy(Box<packed::Searcher>),
    Automaton(Box<AhoCorasick>),
}

impl ByteSet {
    fn new(needles: &[&[u8]], teddy: Option<bool>) -> Option<Self> {
        if needles.is_empty() {
            return None;
        }
        if !teddy.unwrap_or(needles.len() >= MIN_TEDDY_NEEDLES) {
            return Some(Self::Finders(
                needles
                    .iter()
                    .map(|n| Finder::new(n).into_owned())
                    .collect(),
            ));
        }
        packed::Config::new()
            .builder()
            .extend(needles)
            .build()
            .map(|s| Self::Teddy(Box::new(s)))
            .or_else(|| {
                AhoCorasick::builder()
                    .match_kind(MatchKind::LeftmostFirst)
                    .build(needles)
                    .ok()
                    .map(|a| Self::Automaton(Box::new(a)))
            })
    }

    #[inline]
    fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::Finders(finders) => finders.iter().any(|f| f.find(haystack).is_some()),
            Self::Teddy(searcher) => searcher.find(haystack).is_some(),
            Self::Automaton(automaton) => automaton.is_match(haystack),
        }
    }
}

/// Searches for any of several ASCII needles, ASCII case-insensitively.
enum FoldedSet {
    /// The SIMD ASCII-CI kernel, needle after needle on the same row.
    PerNeedle(Box<[AsciiNeedle]>),
    /// An ASCII-lowercased copy of the row, searched for the lowercase needles.
    Lowered(Box<ByteSet>),
}

impl FoldedSet {
    fn new(needles: &[&[u8]], lowered: bool) -> Option<Self> {
        if needles.is_empty() {
            return None;
        }
        if lowered {
            return ByteSet::new(needles, None).map(|set| Self::Lowered(Box::new(set)));
        }
        Some(Self::PerNeedle(
            needles
                .iter()
                .map(|n| {
                    // Lowercase ASCII by construction.
                    let text = std::str::from_utf8(n).unwrap_or_default();
                    AsciiNeedle::new(text, "")
                })
                .collect(),
        ))
    }

    #[inline]
    fn is_match(&self, haystack: &[u8], scratch: &mut Vec<u8>) -> bool {
        match self {
            Self::PerNeedle(needles) => needles.iter().any(|n| n.contains_ascii_ci(haystack)),
            Self::Lowered(set) => {
                ascii_lowercase_into(haystack, scratch);
                set.is_match(scratch)
            }
        }
    }
}

/// Writes `src` with ASCII `A-Z` lowercased into `dst` (other bytes, and so
/// every byte of a multi-byte UTF-8 sequence, unchanged).
#[inline]
fn ascii_lowercase_into(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.extend_from_slice(src);
    // Branch-free so the loop vectorizes.
    for b in dst.iter_mut() {
        *b |= u8::from(b.wrapping_sub(b'A') < 26) << 5;
    }
}

/// Pre-compiled "any of these needles" matcher.
// PERF-ALLOW(layout-niche-or-repr-c): built once per pattern set and only read per batch; never stored per row
pub(super) struct AnyOfMatcher {
    key: String,
    /// Every non-null row matches.
    match_all: bool,
    /// No needle is shorter, in bytes; neither is any match (every character
    /// takes at least one byte).
    min_len: usize,
    exact: Option<ByteSet>,
    folded: Option<FoldedSet>,
    /// Exact mode: a `(?i)` regex over the case-insensitive needles, for rows
    /// that contain U+212A / U+017F when some needle has a `k` / `s`.
    /// Prefilter mode: the regex that decides every row passing the needles.
    regex: Option<SharedRegex>,
    /// Exact mode only: `regex` is the fold-partner fallback.
    partner_fallback: bool,
    /// Prefilter mode: the needles are a necessary condition and `regex`
    /// decides; rows with a fold partner always pass when a folded needle has
    /// `k` / `s`.
    prefilter: bool,
    /// Prefilter mode: rows containing U+212A / U+017F pass the needles.
    prefilter_partners: bool,
}

impl Debug for AnyOfMatcher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnyOfMatcher")
            .field("key", &self.key)
            .finish()
    }
}

impl AnyOfMatcher {
    fn new(spec: &MatcherSpec, key: String) -> Option<Self> {
        Self::with_strategy(spec, key, None, None)
    }

    /// `lowered` / `teddy` force the case-insensitive and case-sensitive
    /// search strategies (benchmarks and tests); `None` picks by needle count.
    fn with_strategy(
        spec: &MatcherSpec,
        key: String,
        lowered: Option<bool>,
        teddy: Option<bool>,
    ) -> Option<Self> {
        let exact_needles: Vec<&[u8]> = spec
            .needles
            .iter()
            .filter(|n| !n.case_insensitive)
            .map(|n| &*n.bytes)
            .collect();
        let folded_needles: Vec<&[u8]> = spec
            .needles
            .iter()
            .filter(|n| n.case_insensitive)
            .map(|n| &*n.bytes)
            .collect();
        let has_partner_letter = folded_needles
            .iter()
            .any(|n| n.iter().any(|&b| b == b'k' || b == b's'));
        let lowered = lowered.unwrap_or(folded_needles.len() >= MIN_LOWERED_CI_NEEDLES);

        let (regex, partner_fallback, prefilter) = match &spec.verify {
            Some(complete) => (
                Some(SharedRegex::new(Regex::new(complete).ok()?)),
                false,
                true,
            ),
            None if has_partner_letter && !spec.match_all => {
                let alternation = folded_needles
                    .iter()
                    .map(|n| regex::escape(std::str::from_utf8(n).unwrap_or_default()))
                    .collect::<Vec<_>>()
                    .join("|");
                let regex = RegexBuilder::new(&format!("(?:{alternation})"))
                    .case_insensitive(true)
                    .build()
                    .ok()?;
                (Some(SharedRegex::new(regex)), true, false)
            }
            None => (None, false, false),
        };

        Some(Self {
            key,
            match_all: spec.match_all,
            min_len: spec
                .needles
                .iter()
                .map(|n| n.bytes.len())
                .min()
                .unwrap_or(0),
            exact: ByteSet::new(&exact_needles, teddy),
            folded: FoldedSet::new(&folded_needles, lowered),
            regex,
            partner_fallback,
            prefilter,
            prefilter_partners: prefilter && has_partner_letter,
        })
    }

    /// Whether some needle occurs in `haystack`.
    #[inline]
    fn any_needle(&self, haystack: &[u8], scratch: &mut Vec<u8>) -> bool {
        haystack.len() >= self.min_len
            && (self.exact.as_ref().is_some_and(|s| s.is_match(haystack))
                || self
                    .folded
                    .as_ref()
                    .is_some_and(|s| s.is_match(haystack, scratch)))
    }

    /// Exact-mode verdict for one row; `regex` is this thread's fallback.
    #[inline]
    fn exact_match(&self, haystack: &str, scratch: &mut Vec<u8>, regex: Option<&Regex>) -> bool {
        let bytes = haystack.as_bytes();
        if self.any_needle(bytes, scratch) {
            return true;
        }
        match regex {
            Some(regex) if self.partner_fallback && has_unicode_ascii_fold_partner(bytes) => {
                regex.is_match(haystack)
            }
            _ => false,
        }
    }

    /// Prefilter-mode necessary condition for one row.
    #[inline]
    fn may_match(&self, haystack: &str, scratch: &mut Vec<u8>) -> bool {
        let bytes = haystack.as_bytes();
        self.any_needle(bytes, scratch)
            || (self.prefilter_partners && has_unicode_ascii_fold_partner(bytes))
    }

    fn eval_scalar(&self, haystack: &str) -> bool {
        let mut scratch = Vec::new();
        if self.match_all {
            return true;
        }
        let regex = self.regex.as_ref().map(SharedRegex::shared);
        if self.prefilter {
            return self.may_match(haystack, &mut scratch)
                && regex.is_some_and(|r| r.is_match(haystack));
        }
        self.exact_match(haystack, &mut scratch, regex)
    }

    /// Evaluates a string array; NULL rows keep a false value bit.
    fn eval_array(&self, array: &dyn Array, negated: bool) -> Result<BooleanArray> {
        if array.is_empty() {
            return Ok(BooleanArray::new(BooleanBuffer::new_unset(0), None));
        }
        if array.data_type() == &DataType::Null || array.null_count() == array.len() {
            return Ok(BooleanArray::new_null(array.len()));
        }
        if let Some(dict) = array.as_any_dictionary_opt() {
            let values = self.eval_array(dict.values().as_ref(), negated)?;
            let taken = take(&values, dict.keys(), None)?;
            return Ok(taken.as_boolean().clone());
        }
        let nulls = array.logical_nulls();
        let len = array.len();
        if self.match_all {
            let values = if negated {
                BooleanBuffer::new_unset(len)
            } else {
                BooleanBuffer::new_set(len)
            };
            return Ok(BooleanArray::new(values, nulls));
        }
        let values = match array.data_type() {
            DataType::Utf8 => {
                let array = array.as_string::<i32>();
                self.eval_rows(len, nulls.as_ref(), negated, None, |i| array.value(i))
            }
            DataType::LargeUtf8 => {
                let array = array.as_string::<i64>();
                self.eval_rows(len, nulls.as_ref(), negated, None, |i| array.value(i))
            }
            DataType::Utf8View => {
                let array = array.as_string_view();
                self.eval_rows(len, nulls.as_ref(), negated, Some(array), |i| {
                    array.value(i)
                })
            }
            other => return exec_err!("compiled_any_of does not support array type {other}"),
        };
        Ok(BooleanArray::new(values, nulls))
    }

    /// Runs the row verdict over every non-null row. With `views`, repeated
    /// views reuse the verdict of an earlier row and short rows are rejected
    /// from the view's length alone.
    fn eval_rows<'a>(
        &self,
        len: usize,
        nulls: Option<&NullBuffer>,
        negated: bool,
        views: Option<&StringViewArray>,
        value: impl Fn(usize) -> &'a str,
    ) -> BooleanBuffer {
        let mut scratch = Vec::new();
        let run = |regex: Option<&Regex>, scratch: &mut Vec<u8>| {
            let mut probe = Probe::new(self.prefilter);
            let mut row = |i: usize| -> bool {
                if let Some(views) = views
                    && ((views.views()[i] as u32) as usize) < self.min_len
                {
                    return false;
                }
                let haystack = value(i);
                if !self.prefilter {
                    return self.exact_match(haystack, scratch, regex);
                }
                let Some(regex) = regex else {
                    return false;
                };
                match probe.mode {
                    ProbeMode::Off => regex.is_match(haystack),
                    ProbeMode::On => self.may_match(haystack, scratch) && regex.is_match(haystack),
                    ProbeMode::Probing => {
                        let pass = self.may_match(haystack, scratch);
                        probe.record(pass);
                        pass && regex.is_match(haystack)
                    }
                }
            };
            let view_slice: Option<&[u128]> = views.map(|v| &v.views()[..]);
            match view_slice.and_then(|v| ViewMemo::for_views(v).map(|memo| (v, memo))) {
                Some((views, mut memo)) => {
                    eval_null_aware(len, nulls, |i| memo.eval(views[i], || row(i)) != negated)
                }
                None => eval_null_aware(len, nulls, |i| row(i) != negated),
            }
        };
        match &self.regex {
            Some(regex) => regex.with_local(|local| run(Some(local), &mut scratch)),
            None => run(None, &mut scratch),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    /// The needles pass most rows of this batch: the regex alone decides.
    Off,
    /// Counting how often the needles pass.
    Probing,
    /// Selective on this batch: keep using them.
    On,
}

/// Per-batch decision whether a prefilter pays.
struct Probe {
    mode: ProbeMode,
    probed: u32,
    passed: u32,
}

impl Probe {
    fn new(prefilter: bool) -> Self {
        Self {
            mode: if prefilter {
                ProbeMode::Probing
            } else {
                ProbeMode::Off
            },
            probed: 0,
            passed: 0,
        }
    }

    #[inline]
    fn record(&mut self, pass: bool) {
        self.probed += 1;
        self.passed += u32::from(pass);
        if self.probed == PREFILTER_PROBE_ROWS {
            self.mode = if self.passed * 2 > PREFILTER_PROBE_ROWS {
                ProbeMode::Off
            } else {
                ProbeMode::On
            };
        }
    }
}

/// Scalar UDF: true for a non-null input that contains any of the matcher's
/// needles (and, in prefilter mode, matches its regex); NULL for NULL.
pub(super) struct CompiledAnyOfUdf {
    matcher: Arc<AnyOfMatcher>,
    negated: bool,
    signature: Signature,
}

impl CompiledAnyOfUdf {
    fn new(matcher: Arc<AnyOfMatcher>, negated: bool) -> Self {
        Self {
            matcher,
            negated,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }

    fn eval_scalar(&self, scalar: &ScalarValue) -> Result<ScalarValue> {
        match scalar {
            ScalarValue::Utf8(opt) | ScalarValue::LargeUtf8(opt) | ScalarValue::Utf8View(opt) => {
                Ok(ScalarValue::Boolean(
                    opt.as_deref()
                        .map(|s| self.matcher.eval_scalar(s) != self.negated),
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

impl Debug for CompiledAnyOfUdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledAnyOfUdf")
            .field("needles", &self.matcher.key)
            .field("negated", &self.negated)
            .finish()
    }
}

impl PartialEq for CompiledAnyOfUdf {
    fn eq(&self, other: &Self) -> bool {
        self.negated == other.negated && self.matcher.key == other.matcher.key
    }
}

impl Eq for CompiledAnyOfUdf {}

impl Hash for CompiledAnyOfUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.negated.hash(state);
        self.matcher.key.hash(state);
    }
}

impl ScalarUDFImpl for CompiledAnyOfUdf {
    fn name(&self) -> &str {
        if self.negated {
            "compiled_none_of"
        } else {
            "compiled_any_of"
        }
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = format!("{}(", self.name());
        for arg in args {
            let _ = write!(name, "{}, ", arg.schema_name());
        }
        let _ = write!(name, "{:?})", self.matcher.key);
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
                self.matcher.eval_array(array.as_ref(), self.negated)?,
            ))),
        }
    }
}

/// Kernel-benchmark hooks (not a stable API).
#[doc(hidden)]
pub mod bench {
    use super::*;

    /// An any-of matcher over `exact` (case-sensitive) and `folded` (ASCII
    /// case-insensitive) needles. `lowered` / `teddy` force the search
    /// strategies; `None` picks them as the rule does.
    pub struct BenchMatcher(AnyOfMatcher);

    pub fn matcher(
        exact: &[&str],
        folded: &[&str],
        lowered: Option<bool>,
        teddy: Option<bool>,
    ) -> BenchMatcher {
        let needles = exact
            .iter()
            .map(|n| Needle::exact(n.as_bytes()))
            .chain(folded.iter().map(|n| Needle::folded(n.as_bytes())))
            .collect();
        let spec = MatcherSpec::new(needles, None).expect("needles within bounds");
        let key = spec.key();
        BenchMatcher(AnyOfMatcher::with_strategy(&spec, key, lowered, teddy).expect("matcher"))
    }

    impl BenchMatcher {
        pub fn evaluate(&self, array: &dyn Array) -> Result<BooleanArray> {
            self.0.eval_array(array, false)
        }
    }
}

#[cfg(test)]
mod tests;
