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

//! The regex side of [`crate::text_and_fusion`]: what a `compiled_regex_*`
//! leg costs. Kept in its own file so the fusion rule needs no edits to the
//! regex code.

use datafusion::logical_expr::ScalarUDF;

use super::{CompiledRegexUdf, Matcher, Prefilter};
use crate::text_and_fusion::{LegCost, LegInfo};

/// Cost class and selectivity hint of a `compiled_regex_*` UDF, `None` for
/// any other function.
pub(crate) fn compiled_regex_leg_info(udf: &ScalarUDF) -> Option<LegInfo> {
    let regex = udf.inner().downcast_ref::<CompiledRegexUdf>()?;
    let (cost, literal_len) = match &regex.compiled.matcher {
        Matcher::MatchAll => (LegCost::Trivial, 0),
        Matcher::Regex {
            prefilter: Prefilter::None,
            ..
        } => (LegCost::Regex, 0),
        Matcher::Regex { prefilter, .. } => (LegCost::Prefiltered, prefilter.min_len()),
    };
    Some(LegInfo {
        cost,
        negated: regex.negated,
        literal_len,
    })
}
