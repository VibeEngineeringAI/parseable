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

//! The `[NOT] LIKE` / `[NOT] ILIKE` side of [`crate::text_and_fusion`]: which
//! expressions can be a leg of a fused conjunction, and what a leg costs.
//!
//! Kept in its own file so the fusion rule needs no edits to the matcher code.

use std::sync::Arc;

use datafusion::logical_expr::ScalarUDF;
use datafusion::logical_expr::expr::Like;

use super::like_kernels::LikeShape;
use super::{
    CompiledILikeUdf, MAX_REWRITE_PATTERN_LEN, MatcherKind, extract_constant_pattern,
    get_or_compile_matcher,
};
use crate::text_and_fusion::{LegCost, LegInfo};

/// Cost class and selectivity hint of a `compiled_*like` UDF, `None` for any
/// other function.
pub(crate) fn compiled_like_leg_info(udf: &ScalarUDF) -> Option<LegInfo> {
    let like = udf.inner().downcast_ref::<CompiledILikeUdf>()?;
    let cost = match &like.matcher.kind {
        MatcherKind::MatchAll => LegCost::Trivial,
        MatcherKind::AsciiExact(_)
        | MatcherKind::AsciiStartsWith(_)
        | MatcherKind::AsciiEndsWith(_) => LegCost::Anchored,
        MatcherKind::AsciiContains(_) | MatcherKind::LiteralChain(_) => LegCost::Literal,
        MatcherKind::Prefiltered { .. } => LegCost::Prefiltered,
        MatcherKind::Regex(_) => LegCost::Regex,
    };
    let literal_len = LikeShape::parse(&like.pattern)
        .longest_literal_run(false)
        .map_or(0, |run| run.len());
    Some(LegInfo {
        cost,
        negated: like.negated,
        literal_len,
    })
}

/// True when evaluating this stock `[NOT] LIKE` / `[NOT] ILIKE` can never
/// fail at execution time: a constant pattern under the default escape that
/// the stock kernel either runs without a regex or always compiles.
///
/// `ESCAPE` characters other than the backslash and over-long patterns may
/// fail, and so do non-constant patterns (per row), so they are not.
pub(crate) fn stock_like_is_infallible(like: &Like) -> bool {
    like.escape_char.unwrap_or('\\') == '\\'
        && extract_constant_pattern(&like.pattern)
            .is_some_and(|pattern| pattern.len() <= MAX_REWRITE_PATTERN_LEN)
}

/// Compiled equivalent of a stock case-sensitive `[NOT] LIKE` that
/// [`super::CompiledILikeRule`] leaves alone because Arrow already runs it
/// without a regex (`'%lit%'`, `'%lit'`). Only patterns that start with `%`
/// qualify: a constant prefix is what row-group pruning uses, so such
/// conjuncts stay stock and separate.
///
/// The caller has checked that the pattern is non-nullable and the input a
/// supported string type, exactly as `rewrite_like` does.
pub(crate) fn case_sensitive_like_leg(pattern: &str, negated: bool) -> Option<Arc<ScalarUDF>> {
    if !pattern.starts_with('%') || pattern.len() > MAX_REWRITE_PATTERN_LEN {
        return None;
    }
    let matcher = get_or_compile_matcher(pattern, false).ok()?;
    Some(Arc::new(ScalarUDF::from(CompiledILikeUdf::new(
        pattern.to_owned(),
        false,
        negated,
        matcher,
    ))))
}

/// True for the UDFs of the multi-literal OR rule (`compiled_any_of` /
/// `compiled_none_of`) and the text-function rewrite
/// (`compiled_{lower,upper}_[not_]like`). Like the compiled LIKE legs, they
/// return an error only for a non-string argument or a wrong argument count:
/// matching itself cannot fail (literal kernels, a compiled LIKE matcher, or
/// a regex built at plan time). The caller checks the argument.
pub(crate) fn is_infallible_text_udf(udf: &ScalarUDF) -> bool {
    let inner = udf.inner();
    inner
        .downcast_ref::<super::multi_literal::CompiledAnyOfUdf>()
        .is_some()
        || inner
            .downcast_ref::<super::text_funcs::CaseFoldLikeUdf>()
            .is_some()
}
