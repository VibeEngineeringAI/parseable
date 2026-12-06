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

//! Fuses AND-ed text predicates on the same column into one predicate.
//!
//! With Parquet filter pushdown, DataFusion turns every conjunct of a filter
//! into its own row filter, and each row filter decodes the columns it reads.
//! Parquet's predicate cache only keeps a decoded column for later row filters
//! when the query also returns that column. So in
//! `SELECT count(*) ... WHERE message ILIKE '%a%' AND message ILIKE '%b%'`
//! (counts, histograms, alerts) the second conjunct decompresses and decodes
//! `message` a second time.
//!
//! [`FusedTextAndRule`] runs after [`crate::filter_optimizer::CompiledILikeRule`]
//! and [`crate::regex_optimizer::CompiledRegexRule`]. In every AND chain (and
//! across the filters of a `TableScan`) it groups the text conjuncts by their
//! input expression and replaces each group of two or more with one
//! `fused_text_and(input)` call. Legs of a group are:
//!
//! - the compiled `[NOT] LIKE` / `[NOT] ILIKE` and regex UDFs those rules
//!   produce,
//! - stock case-sensitive `[NOT] LIKE '%...'`, which Arrow already runs without
//!   a regex and the LIKE rule therefore leaves alone (alerts emit this shape).
//!   They get the same compiled matcher the LIKE rule uses for `'%a%b%'`.
//!   Patterns with a constant prefix stay separate: row-group pruning reads them.
//!
//! The fused UDF evaluates its legs in a fixed order, cheapest and most
//! selective first, and each leg only looks at the rows every earlier leg
//! accepted (the rows already decided are handed to it as NULL, which every
//! leg skips). Conjuncts on other columns, such as the time range, stay
//! separate conjuncts, so pruning on them is unchanged, and the fused call is
//! one pushable row filter that reads one column.
//!
//! # Semantics
//!
//! Every leg is NULL exactly when its input is NULL and otherwise TRUE or
//! FALSE. All legs of a group share the input, so under SQL three-valued logic
//! their AND is NULL exactly when the input is NULL and otherwise the boolean
//! AND. The fused result has those values, in filters and projections alike.
//!
//! Errors are preserved by only fusing what cannot fail and never moving
//! anything past what can:
//!
//! - The input must be a column, or a cast between string types of one.
//! - A chain is only regrouped when every conjunct in it is known not to fail
//!   (column/literal comparisons, `IS [NOT] NULL`, `IN` lists, the text legs,
//!   constant-pattern `LIKE`). A stock regex operator (for example an invalid
//!   pattern the regex rule left alone), a cast or any other function blocks
//!   the regrouping of that chain. A parenthesised sub-chain, which is
//!   evaluated as a unit, can still be fused on its own.
//! - Different input expressions, OR branches, and `TableScan` filters a
//!   provider handles exactly are never merged.

use std::cmp::Reverse;
use std::fmt::{self, Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, AsArray, BooleanArray};
use datafusion::arrow::buffer::BooleanBuffer;
use datafusion::arrow::compute::{nullif, take};
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchema, Result, ScalarValue, exec_err, internal_err, plan_err};
use datafusion::logical_expr::expr::{Cast, Like, ScalarFunction, TryCast};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::utils::{conjunction, split_conjunction};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, LogicalPlan, Operator, ReturnFieldArgs, ScalarFunctionArgs,
    ScalarUDF, ScalarUDFImpl, Signature, TableProviderFilterPushDown, TableScan, Volatility,
};
use datafusion::optimizer::{ApplyOrder, OptimizerConfig, OptimizerRule};

use crate::filter_optimizer::fusion::{
    case_sensitive_like_leg, compiled_like_leg_info, is_infallible_text_udf,
    stock_like_is_infallible,
};
use crate::filter_optimizer::{
    extract_constant_pattern, input_schema_for_plan, is_supported_string_type,
    unwrap_dictionary_string_cast,
};
use crate::regex_optimizer::fusion::compiled_regex_leg_info;

const FUSED_NAME: &str = "fused_text_and";

/// Rough per-row cost class of a leg, cheapest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LegCost {
    /// Decided without looking at the row (`LIKE '%'`, an empty regex).
    Trivial,
    /// Compares a fixed-length prefix, suffix, or the whole row.
    Anchored,
    /// One substring search (or an ordered chain of them).
    Literal,
    /// A regex behind a required-literal prefilter.
    Prefiltered,
    /// A regex on every row.
    Regex,
}

/// What the fusion rule needs to know to order a leg.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LegInfo {
    pub(crate) cost: LegCost,
    pub(crate) negated: bool,
    /// Length of the longest literal the leg searches for. Longer literals
    /// are rarer, so they go first among legs of the same class.
    pub(crate) literal_len: usize,
}

impl LegInfo {
    /// Sort key: by cost class, positive legs before negated ones of the same
    /// class (a negated search mostly passes), longest literal first.
    fn order_key(self) -> (u8, Reverse<usize>) {
        (
            (self.cost as u8) * 2 + u8::from(self.negated),
            Reverse(self.literal_len),
        )
    }
}

fn leg_info(udf: &ScalarUDF) -> Option<LegInfo> {
    compiled_like_leg_info(udf).or_else(|| compiled_regex_leg_info(udf))
}

/// Logical optimizer rule that fuses same-input text conjuncts into one
/// [`FusedTextAndUdf`] call. Register it after the LIKE and regex rules.
#[derive(Debug, Default)]
pub struct FusedTextAndRule;

impl OptimizerRule for FusedTextAndRule {
    fn name(&self) -> &str {
        "parseable_fused_text_and"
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
        if !plan_may_have_text_pair(&plan) {
            return Ok(Transformed::no(plan));
        }
        let schema = input_schema_for_plan(&plan)?;
        if let LogicalPlan::TableScan(scan) = plan {
            return fuse_scan_filters(scan, &schema);
        }

        let name_preserver = NamePreserver::new(&plan);
        let mut rewrite_expr = |expr: Expr| {
            let saved = name_preserver.save(&expr);
            let rewritten = fuse_in_expr(expr, &schema)?;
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

/// Cheap read-only check: at least two expressions anywhere in the node that
/// could be legs. Most plans stop here.
fn plan_may_have_text_pair(plan: &LogicalPlan) -> bool {
    let mut count = 0usize;
    let _ = plan.apply_expressions(|expr| {
        let _ = expr.apply(|node| {
            let candidate = match node {
                Expr::ScalarFunction(function) => {
                    let udf = function.func.as_ref();
                    udf.inner().downcast_ref::<FusedTextAndUdf>().is_some()
                        || leg_info(udf).is_some()
                }
                Expr::Like(like) => !like.case_insensitive,
                _ => false,
            };
            count += usize::from(candidate);
            Ok(if count >= 2 {
                TreeNodeRecursion::Stop
            } else {
                TreeNodeRecursion::Continue
            })
        });
        Ok(if count >= 2 {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    });
    count >= 2
}

/// Fuses the filters of a scan as one conjunction. Only filters the provider
/// reports as `Inexact` take part: the `Filter` above the scan holds the same
/// conjuncts and is fused the same way, while an `Exact` filter must stay in
/// the form the provider recognised.
fn fuse_scan_filters(mut scan: TableScan, schema: &DFSchema) -> Result<Transformed<LogicalPlan>> {
    let inexact = |expr: &Expr| {
        scan.source
            .supports_filters_pushdown(&[expr])
            .is_ok_and(|kinds| matches!(kinds.as_slice(), [TableProviderFilterPushDown::Inexact]))
    };

    let mut transformed = false;
    let mut filters = Vec::with_capacity(scan.filters.len());
    for filter in std::mem::take(&mut scan.filters) {
        if inexact(&filter) {
            let rewritten = fuse_in_expr(filter, schema)?;
            transformed |= rewritten.transformed;
            filters.push(rewritten.data);
        } else {
            filters.push(filter);
        }
    }

    let regrouped = {
        let conjuncts: Vec<&Expr> = filters.iter().flat_map(split_conjunction).collect();
        fuse_conjuncts(&conjuncts, schema, &inexact)
    };
    if let Some(regrouped) = regrouped {
        filters = regrouped;
        transformed = true;
    }
    scan.filters = filters;
    Ok(Transformed::new_transformed(
        LogicalPlan::TableScan(scan),
        transformed,
    ))
}

/// Fuses every AND chain in `expr`, outermost chain first.
fn fuse_in_expr(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_down(|node| {
        if !matches!(&node, Expr::BinaryExpr(binary) if binary.op == Operator::And) {
            return Ok(Transformed::no(node));
        }
        let Some(regrouped) = fuse_conjuncts(&split_conjunction(&node), schema, &|_| true) else {
            // Nothing to fuse at this level (or a conjunct that may fail blocks
            // the regrouping): look at the sub-chains and other children.
            return Ok(Transformed::no(node));
        };
        let mut conjuncts = Vec::with_capacity(regrouped.len());
        for conjunct in regrouped {
            // AND chains nested deeper, e.g. inside OR branches.
            conjuncts.push(fuse_in_expr(conjunct, schema)?.data);
        }
        let Some(rebuilt) = conjunction(conjuncts) else {
            return internal_err!("fused conjunction cannot be empty");
        };
        Ok(Transformed::new(rebuilt, true, TreeNodeRecursion::Jump))
    })
}

/// How one conjunct takes part in fusion.
enum Conjunct {
    /// Text legs on `input`.
    Legs { input: Box<Expr>, source: LegSource },
    /// Cannot fail, may be evaluated in any order relative to the legs.
    Infallible,
    /// May fail at execution: nothing is moved across it.
    MayFail,
}

enum LegSource {
    /// Compiled legs: one UDF, or all legs of an already fused call.
    Compiled(Vec<Arc<ScalarUDF>>),
    /// A stock case-sensitive `[NOT] LIKE '%...'`, compiled once its group
    /// turns out to have a partner.
    StockLike { pattern: String, negated: bool },
}

struct Group {
    input: Expr,
    /// Conjunct indexes, in conjunction order.
    members: Vec<usize>,
}

/// Regroups `conjuncts`. Returns the new conjunct list (fused calls at the
/// position of their group's first member, everything else in order), or
/// `None` when nothing fuses. `allow` filters which conjuncts may take part.
fn fuse_conjuncts(
    conjuncts: &[&Expr],
    schema: &DFSchema,
    allow: &dyn Fn(&Expr) -> bool,
) -> Option<Vec<Expr>> {
    if conjuncts.len() < 2 {
        return None;
    }
    let mut classified = Vec::with_capacity(conjuncts.len());
    for conjunct in conjuncts {
        let class = classify(conjunct, schema);
        if matches!(class, Conjunct::MayFail) {
            return None;
        }
        classified.push(class);
    }

    let mut groups: Vec<Group> = Vec::new();
    for (index, class) in classified.iter().enumerate() {
        let Conjunct::Legs { input, .. } = class else {
            continue;
        };
        if !allow(conjuncts[index]) {
            continue;
        }
        match groups.iter_mut().find(|group| group.input == **input) {
            Some(group) => group.members.push(index),
            None => groups.push(Group {
                input: Expr::clone(input),
                members: vec![index],
            }),
        }
    }

    // conjunct index -> Some(group) for members of a group that fuses.
    let mut owner: Vec<Option<usize>> = vec![None; conjuncts.len()];
    let mut fused: Vec<Option<Expr>> = Vec::new();
    for group in groups.into_iter().filter(|group| group.members.len() >= 2) {
        // PERF-ALLOW(hot-loop-alloc): planning time, once per fusable group, never per row.
        let mut legs: Vec<Arc<ScalarUDF>> = Vec::new();
        let mut members = Vec::with_capacity(group.members.len());
        for &index in &group.members {
            let Conjunct::Legs { source, .. } = &classified[index] else {
                continue;
            };
            let before = legs.len();
            match source {
                LegSource::Compiled(udfs) => legs.extend(udfs.iter().cloned()),
                LegSource::StockLike { pattern, negated } => {
                    legs.extend(case_sensitive_like_leg(pattern, *negated));
                }
            }
            if legs.len() > before {
                members.push(index);
            }
        }
        if members.len() < 2 {
            continue;
        }
        let Some(udf) = FusedTextAndUdf::try_new(legs, &group.input) else {
            continue;
        };
        let slot = fused.len();
        for &index in &members {
            owner[index] = Some(slot);
        }
        fused.push(Some(Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(ScalarUDF::from(udf)),
            vec![group.input],
        ))));
    }
    if fused.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(conjuncts.len());
    for (index, conjunct) in conjuncts.iter().enumerate() {
        match owner[index] {
            // The first member emits the fused call, the others nothing.
            Some(slot) => out.extend(fused[slot].take()),
            None => out.push((*conjunct).clone()),
        }
    }
    Some(out)
}

fn classify(expr: &Expr, schema: &DFSchema) -> Conjunct {
    match expr {
        Expr::ScalarFunction(function) if function.args.len() == 1 => {
            let input = &function.args[0];
            let udf = function.func.as_ref();
            let legs = if let Some(fused) = udf.inner().downcast_ref::<FusedTextAndUdf>() {
                fused.legs.clone()
            } else if leg_info(udf).is_some() {
                vec![Arc::clone(&function.func)]
            } else {
                return infallibility(expr, schema);
            };
            if is_infallible_input(input, schema) {
                Conjunct::Legs {
                    input: Box::new(input.clone()),
                    source: LegSource::Compiled(legs),
                }
            } else {
                Conjunct::MayFail
            }
        }
        Expr::Like(like) => classify_stock_like(like, schema),
        _ => infallibility(expr, schema),
    }
}

fn classify_stock_like(like: &Like, schema: &DFSchema) -> Conjunct {
    if !stock_like_is_infallible(like) || !is_infallible_input(&like.expr, schema) {
        return Conjunct::MayFail;
    }
    // Stock `ILIKE` here is one the LIKE rule chose not to take over; a
    // pattern with a constant prefix is what pruning reads.
    let Some(pattern) = extract_constant_pattern(&like.pattern) else {
        return Conjunct::MayFail;
    };
    if like.case_insensitive
        || !pattern.starts_with('%')
        || like.pattern.nullable(schema).unwrap_or(true)
    {
        return Conjunct::Infallible;
    }
    let Ok(input_type) = like.expr.get_type(schema) else {
        return Conjunct::Infallible;
    };
    if input_type == DataType::Null || !is_supported_string_type(&input_type) {
        return Conjunct::Infallible;
    }
    // Same input key as the compiled legs: DataFusion's coercion wraps
    // dictionary input in a cast the LIKE rule removes.
    let input = unwrap_dictionary_string_cast((*like.expr).clone(), schema);
    Conjunct::Legs {
        input: Box::new(input),
        source: LegSource::StockLike {
            pattern: pattern.to_owned(),
            negated: like.negated,
        },
    }
}

fn infallibility(expr: &Expr, schema: &DFSchema) -> Conjunct {
    if is_infallible(expr, schema) {
        Conjunct::Infallible
    } else {
        Conjunct::MayFail
    }
}

/// Conservative: true only for shapes that cannot return an error at
/// execution time.
fn is_infallible(expr: &Expr, schema: &DFSchema) -> bool {
    match expr {
        Expr::Column(_) | Expr::Literal(..) => true,
        Expr::Alias(alias) => is_infallible(&alias.expr, schema),
        Expr::Not(inner)
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsUnknown(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsNotFalse(inner)
        | Expr::IsNotUnknown(inner) => is_infallible(inner, schema),
        Expr::BinaryExpr(binary) => {
            matches!(
                binary.op,
                Operator::Eq
                    | Operator::NotEq
                    | Operator::Lt
                    | Operator::LtEq
                    | Operator::Gt
                    | Operator::GtEq
                    | Operator::IsDistinctFrom
                    | Operator::IsNotDistinctFrom
                    | Operator::And
                    | Operator::Or
            ) && is_infallible(&binary.left, schema)
                && is_infallible(&binary.right, schema)
        }
        Expr::Between(between) => {
            is_infallible(&between.expr, schema)
                && is_infallible(&between.low, schema)
                && is_infallible(&between.high, schema)
        }
        Expr::InList(in_list) => {
            is_infallible(&in_list.expr, schema)
                && in_list.list.iter().all(|item| is_infallible(item, schema))
        }
        Expr::Cast(_) | Expr::TryCast(_) => is_infallible_input(expr, schema),
        Expr::Like(like) => {
            stock_like_is_infallible(like) && is_infallible_input(&like.expr, schema)
        }
        Expr::ScalarFunction(function) if function.args.len() == 1 => {
            let udf = function.func.as_ref();
            let input = &function.args[0];
            ((udf.inner().downcast_ref::<FusedTextAndUdf>().is_some() || leg_info(udf).is_some())
                && is_infallible_input(input, schema))
                // The OR and text-function UDFs fail only on a non-string
                // argument, so require one.
                || (is_infallible_text_udf(udf)
                    && is_infallible_input(input, schema)
                    && input
                        .get_type(schema)
                        .is_ok_and(|t| is_supported_string_type(&t)))
        }
        _ => false,
    }
}

/// A leg input that evaluates without error: a column, or a cast between
/// string types (including dictionary-encoded strings) of one.
fn is_infallible_input(expr: &Expr, schema: &DFSchema) -> bool {
    match expr {
        Expr::Column(_) => true,
        Expr::TryCast(TryCast { expr: inner, .. }) => is_infallible_input(inner, schema),
        Expr::Cast(Cast { expr: inner, field }) => {
            is_supported_string_type(field.data_type())
                && field.data_type() != &DataType::Null
                && inner
                    .get_type(schema)
                    .is_ok_and(|from| is_supported_string_type(&from))
                && is_infallible_input(inner, schema)
        }
        _ => false,
    }
}

/// `leg_1(x) AND leg_2(x) AND ...` for text legs that share the input `x`,
/// evaluated leg by leg on the rows still undecided.
pub(crate) struct FusedTextAndUdf {
    /// Evaluation order.
    legs: Vec<Arc<ScalarUDF>>,
    leg_return_field: FieldRef,
    signature: Signature,
}

impl FusedTextAndUdf {
    /// Orders and deduplicates `legs`. `None` if fewer than two distinct legs
    /// remain or one of them is not a known text leg.
    fn try_new(legs: Vec<Arc<ScalarUDF>>, input: &Expr) -> Option<Self> {
        let args = std::slice::from_ref(input);
        let mut keyed = Vec::with_capacity(legs.len());
        for leg in legs {
            let info = leg_info(&leg)?;
            if keyed.iter().any(|(_, _, existing)| *existing == leg) {
                continue;
            }
            // The leg's schema name spells out its pattern and flags, so the
            // order (and with it the fused expression) does not depend on the
            // order the conjuncts were written in.
            let name = leg.schema_name(args).ok()?;
            keyed.push((info.order_key(), name, leg));
        }
        if keyed.len() < 2 {
            return None;
        }
        keyed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Some(Self {
            legs: keyed.into_iter().map(|(_, _, leg)| leg).collect(),
            leg_return_field: Arc::new(Field::new(FUSED_NAME, DataType::Boolean, true)),
            signature: Signature::user_defined(Volatility::Immutable),
        })
    }

    #[cfg(test)]
    pub(crate) fn leg_names(&self) -> Vec<String> {
        self.legs.iter().map(|leg| leg.name().to_owned()).collect()
    }

    fn invoke_leg(
        &self,
        leg: &ScalarUDF,
        arg: ColumnarValue,
        arg_field: &FieldRef,
        number_rows: usize,
        config_options: &Arc<ConfigOptions>,
    ) -> Result<ColumnarValue> {
        leg.invoke_with_args(ScalarFunctionArgs {
            args: vec![arg],
            arg_fields: vec![Arc::clone(arg_field)],
            number_rows,
            return_field: Arc::clone(&self.leg_return_field),
            config_options: Arc::clone(config_options),
        })
    }

    /// Kleene AND of the legs on one value; stops at the first FALSE.
    fn eval_scalar(
        &self,
        scalar: &ScalarValue,
        arg_field: &FieldRef,
        number_rows: usize,
        config_options: &Arc<ConfigOptions>,
    ) -> Result<ScalarValue> {
        let mut unknown = false;
        for leg in &self.legs {
            let arg = ColumnarValue::Scalar(scalar.clone());
            match self.invoke_leg(leg, arg, arg_field, number_rows, config_options)? {
                ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => {}
                ColumnarValue::Scalar(ScalarValue::Boolean(Some(false))) => {
                    return Ok(ScalarValue::Boolean(Some(false)));
                }
                ColumnarValue::Scalar(ScalarValue::Boolean(None)) => unknown = true,
                other => {
                    return internal_err!(
                        "{FUSED_NAME}: leg {} returned {:?} for a scalar",
                        leg.name(),
                        other.data_type()
                    );
                }
            }
        }
        Ok(ScalarValue::Boolean((!unknown).then_some(true)))
    }

    fn eval_array(
        &self,
        array: &ArrayRef,
        config_options: &Arc<ConfigOptions>,
    ) -> Result<BooleanArray> {
        let len = array.len();
        if len == 0 {
            return Ok(BooleanArray::new(BooleanBuffer::new_unset(0), None));
        }
        if array.data_type() == &DataType::Null || array.logical_null_count() == len {
            return Ok(BooleanArray::new_null(len));
        }
        // Evaluate once per distinct value, then expand by key (as the legs do).
        if let Some(dict) = array.as_any_dictionary_opt() {
            let values = self.eval_array(dict.values(), config_options)?;
            let taken = take(&values, dict.keys(), None)?;
            return Ok(taken.as_boolean().clone());
        }

        let arg_field: FieldRef = Arc::new(Field::new("input", array.data_type().clone(), true));
        let mut input = Arc::clone(array);
        // Rows every leg so far accepted. NULL input rows are never set.
        let mut passing = BooleanBuffer::new_unset(len);
        for (position, leg) in self.legs.iter().enumerate() {
            if position > 0 {
                if passing.count_set_bits() == 0 {
                    break;
                }
                // Rows already decided become NULL, which every leg skips
                // without looking at the string.
                input = nullif(array.as_ref(), &BooleanArray::new(!&passing, None))?;
            }
            let arg = ColumnarValue::Array(Arc::clone(&input));
            let out = self
                .invoke_leg(leg, arg, &arg_field, len, config_options)?
                .into_array(len)?;
            let Some(out) = out.as_boolean_opt() else {
                return internal_err!(
                    "{FUSED_NAME}: leg {} returned {}",
                    leg.name(),
                    out.data_type()
                );
            };
            // A leg is NULL exactly where its input is NULL; keep only the
            // rows it accepted.
            debug_assert_eq!(out.null_count(), input.logical_null_count());
            passing = match out.nulls() {
                Some(nulls) => out.values() & nulls.inner(),
                None => out.values().clone(),
            };
        }
        Ok(BooleanArray::new(passing, array.logical_nulls()))
    }
}

impl Debug for FusedTextAndUdf {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedTextAndUdf")
            .field("legs", &self.legs)
            .finish()
    }
}

impl PartialEq for FusedTextAndUdf {
    fn eq(&self, other: &Self) -> bool {
        self.legs == other.legs
    }
}

impl Eq for FusedTextAndUdf {}

impl Hash for FusedTextAndUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.legs.len().hash(state);
        for leg in &self.legs {
            leg.hash(state);
        }
    }
}

impl ScalarUDFImpl for FusedTextAndUdf {
    fn name(&self) -> &str {
        FUSED_NAME
    }

    fn schema_name(&self, args: &[Expr]) -> Result<String> {
        let mut name = String::from(FUSED_NAME);
        name.push('(');
        for (position, leg) in self.legs.iter().enumerate() {
            if position > 0 {
                name.push_str(" AND ");
            }
            name.push_str(&leg.schema_name(args)?);
        }
        name.push(')');
        Ok(name)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        if arg_types.len() != 1 {
            return plan_err!("{FUSED_NAME} expects 1 argument, got {}", arg_types.len());
        }
        if !is_supported_string_type(&arg_types[0]) {
            return plan_err!(
                "{FUSED_NAME} does not support argument type {}",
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
            FUSED_NAME,
            DataType::Boolean,
            nullable,
        )))
    }

    fn is_strict(&self) -> bool {
        true
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ([arg], [arg_field]) = (args.args.as_slice(), args.arg_fields.as_slice()) else {
            return exec_err!(
                "{FUSED_NAME} expects exactly 1 argument, got {}",
                args.args.len()
            );
        };
        match arg {
            ColumnarValue::Scalar(scalar) => Ok(ColumnarValue::Scalar(self.eval_scalar(
                scalar,
                arg_field,
                args.number_rows,
                &args.config_options,
            )?)),
            ColumnarValue::Array(array) => Ok(ColumnarValue::Array(Arc::new(
                self.eval_array(array, &args.config_options)?,
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
