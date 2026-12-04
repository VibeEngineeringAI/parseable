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

//! Dictionary-native filtered `COUNT(*)` over local Parquet files.
//!
//! Observability dashboards run many queries of the shape
//!
//! ```sql
//! SELECT app, count(*) FROM s WHERE level = 'error' GROUP BY app
//! SELECT count(*) FROM s WHERE app = 'a1' AND level = 'error'
//! ```
//!
//! Stock DataFusion decodes every matching string into an Arrow array, filters
//! it, and hashes the surviving strings. Parquet already stores such
//! low-cardinality columns as a per-row-group dictionary plus bit-packed
//! indices, so [`ParquetDictAggRule`] replaces the aggregate's scan with
//! [`ParquetDictAggExec`], which evaluates every predicate once per dictionary
//! entry and then counts rows straight from the indices.
//!
//! # Matched plans
//!
//! An `AggregateExec` in `Partial` or `Single` mode whose aggregates are all
//! `COUNT(<non-null literal>)` (`COUNT(*)`, `COUNT(1)`), with no `DISTINCT`,
//! `FILTER`, `ORDER BY` or TopK limit, grouped by at most one string column,
//! over either
//!
//! * a local (`file:///`) Parquet `DataSourceExec`, optionally under
//!   `FilterExec`, `ProjectionExec`, `CooperativeExec`, `RepartitionExec` or
//!   `CoalescePartitionsExec` (the plan after staging drains), or
//! * a `UnionExec` of such branches and anything else (the live plan with
//!   staging). The `Partial` aggregate is pushed into every union branch:
//!   eligible Parquet branches become [`ParquetDictAggExec`], every other branch
//!   gets its own copy of the original `Partial` aggregate. Both emit the same
//!   partial state (`[group?, count: Int64]`), so the `Final` aggregate above
//!   merges them unchanged.
//!
//! The predicate (the source's pushed-down predicate plus every `FilterExec`
//! on the path) must be a conjunction of `col = lit`, `col != lit`,
//! `col IN (lits)`, `col IS [NOT] NULL` and, for `Int64` and millisecond
//! timestamp columns, `<`, `<=`, `>`, `>=`. Anything else leaves the plan
//! unchanged.
//!
//! # Exactness
//!
//! * Every `PartitionedFile` is honoured as DataFusion's Parquet opener does:
//!   a row group belongs to a byte range iff the offset of its first column's
//!   first page lies in that range (`RowGroupAccessPlanFilter::prune_by_range`),
//!   so byte-range splits of one file count every row group exactly once.
//! * Columns are resolved by name in each file; a missing column is all NULL,
//!   as DataFusion's schema adapter makes it. SQL three-valued logic applies:
//!   comparisons with NULL never pass.
//! * Row groups whose needed string columns are not entirely
//!   dictionary-encoded (no dictionary page, or a fallback `PLAIN` page after
//!   the dictionary overflowed) are decoded with the Arrow Parquet reader and
//!   evaluated row by row.
//! * Anything unexpected at run time (a store other than the plain local file
//!   system, a size mismatch, a column type DataFusion would cast, invalid
//!   UTF-8, a decode error) abandons the fast path before any output and runs
//!   the original aggregate instead, so errors and edge cases surface exactly
//!   as they would without this rule.
//!
//! # Execution
//!
//! One output partition. `min(cores, target_partitions)` blocking workers
//! first read the footers (one per file, in parallel), then claim
//! `(file, row group)` units from a shared atomic cursor. Pages are read with
//! positional reads and released as soon as they are decoded, so memory is a
//! few pages per worker plus per-row-group dictionaries.

use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

use bytes::Bytes;
use datafusion::arrow::array::{
    Array, ArrayRef, AsArray, Int64Array, LargeStringArray, StringArray, StringViewArray,
};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Int64Type, SchemaRef, TimeUnit};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::common::{DataFusionError, Result, ScalarValue};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource, ParquetSource};
use datafusion::datasource::source::DataSourceExec;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use datafusion::functions_aggregate::count::Count as BuiltinCountUdaf;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{
    BinaryExpr, Column, InListExpr, IsNotNullExpr, IsNullExpr, Literal,
};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr, split_conjunction};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::coop::CooperativeExec;
use datafusion::physical_plan::execution_plan::{Boundedness, CardinalityEffect, EmissionType};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::union::UnionExec;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, Distribution, ExecutionPlan, ExecutionPlanProperties,
    Partitioning, PlanProperties, SendableRecordBatchStream, replace_children_if_necessary,
};
use futures::TryStreamExt;
use object_store::local::LocalFileSystem;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::arrow::parquet_to_arrow_schema;
use parquet::basic::{Encoding, Type as PhysicalType};
use parquet::column::page::{Page, PageReader};
use parquet::column::reader::{get_column_reader, get_typed_column_reader};
use parquet::data_type::Int64Type as ParquetInt64;
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData, ParquetMetaDataReader};
use parquet::file::reader::{ChunkReader, Length};
use parquet::file::serialized_reader::SerializedPageReader;
use parquet::file::statistics::Statistics as ParquetStatistics;
use rustc_hash::FxHashMap;

/// Rows decoded per kernel step. Masks and index buffers of this size stay in
/// L1 cache.
const CHUNK_ROWS: usize = 4096;

/// Columns after the first are decoded only at surviving rows when fewer
/// than `1 / GATHER_RATIO` of a chunk's rows survive.
const GATHER_RATIO: usize = 4;

/// Rows per batch read by the Arrow fallback for one row group.
const FALLBACK_BATCH_ROWS: usize = 8192;

/// Read-ahead for Parquet page headers (headers are a few dozen bytes).
const HEADER_READ_AHEAD: usize = 1024;

/// Upper bound on distinct string groups retained per worker before falling
/// back cleanly to stock DataFusion (which has full spill-to-disk support).
const MAX_DICT_AGG_GROUPS: usize = 262_144;

/// Upper bound on power-of-two histogram table entries per row group
/// (`4 * 1M * 8 B = 32 MiB` max, additionally reserved in the query memory pool).
const MAX_DICT_AGG_HISTOGRAM_ENTRIES: usize = 1 << 20;

/// Replaces filtered `COUNT(*)` aggregates over local Parquet scans with
/// [`ParquetDictAggExec`]. See the module documentation.
#[derive(Debug, Default)]
pub struct ParquetDictAggRule;

/// Counts how many distinct `DataSourceExec` Parquet scan nodes in `plan`
/// reference each file location (deduping byte-range splits within one scan).
fn count_parquet_scan_locations(
    plan: &Arc<dyn ExecutionPlan>,
    counts: &mut FxHashMap<String, usize>,
) {
    if let Some(exec) = plan.downcast_ref::<DataSourceExec>()
        && let Some(config) = exec.data_source().downcast_ref::<FileScanConfig>()
        && config
            .file_source()
            .downcast_ref::<ParquetSource>()
            .is_some()
    {
        let mut seen = rustc_hash::FxHashSet::default();
        for file in config.file_groups.iter().flat_map(|g| g.iter()) {
            let loc = file.object_meta.location.to_string();
            if seen.insert(loc.clone()) {
                *counts.entry(loc).or_insert(0) += 1;
            }
        }
        return;
    }
    for child in plan.children() {
        count_parquet_scan_locations(child, counts);
    }
}

/// Checks whether a `ParquetSource`'s configured reader factory is compatible
/// with direct local positional reads (`None`, DataFusion's standard local
/// factories, or Parseable's `SmallFileReaderFactory` when no sibling scan in
/// the query shares the same file).
fn reader_factory_compatible(
    source: &ParquetSource,
    config: &FileScanConfig,
    scan_loc_counts: &FxHashMap<String, usize>,
) -> bool {
    let Some(factory) = source.parquet_file_reader_factory() else {
        return true;
    };
    let name = format!("{factory:?}");
    if name.starts_with("DefaultParquetFileReaderFactory")
        || name.starts_with("CachedParquetFileReaderFactory")
    {
        return true;
    }
    if name.starts_with("SmallFileReaderFactory") {
        // Decline if another scan in the same query also references any of
        // these files, so `SmallFileReaderFactory`'s per-request pin remains
        // the single source of truth across sibling branches (e.g. self-joins).
        return config
            .file_groups
            .iter()
            .flat_map(|g| g.iter())
            .all(|file| {
                scan_loc_counts
                    .get(file.object_meta.location.as_ref())
                    .copied()
                    .unwrap_or(0)
                    <= 1
            });
    }
    false
}

impl PhysicalOptimizerRule for ParquetDictAggRule {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let max_workers = config.execution.target_partitions.max(1);
        let mut scan_loc_counts = FxHashMap::default();
        count_parquet_scan_locations(&plan, &mut scan_loc_counts);
        let plan = rewrite_children(plan, max_workers, &scan_loc_counts)?;
        // A root aggregate keeps its partition count.
        Ok(
            match try_rewrite_aggregate(&plan, max_workers, &scan_loc_counts)? {
                Some(rewritten) => keep_single_partition(&plan, rewritten),
                None => plan,
            },
        )
    }

    fn name(&self) -> &str {
        "parquet_dict_agg"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

/// Wraps `rewritten` in `CoalescePartitionsExec` when `original` had exactly
/// one output partition and `rewritten` has more.
fn keep_single_partition(
    original: &Arc<dyn ExecutionPlan>,
    rewritten: Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    if original.output_partitioning().partition_count() == 1
        && rewritten.output_partitioning().partition_count() != 1
    {
        Arc::new(CoalescePartitionsExec::new(rewritten))
    } else {
        rewritten
    }
}

/// Rewrites eligible aggregates below `plan`, honouring each parent's input
/// distribution and ordering requirements.
fn rewrite_children(
    plan: Arc<dyn ExecutionPlan>,
    max_workers: usize,
    scan_loc_counts: &FxHashMap<String, usize>,
) -> Result<Arc<dyn ExecutionPlan>> {
    let children = plan.children();
    if children.is_empty() {
        return Ok(plan);
    }
    let requirements = plan.input_distribution_requirements();
    let orderings = plan.required_input_ordering();
    let mut changed = false;
    let mut new_children = Vec::with_capacity(children.len());
    for (index, child) in children.into_iter().enumerate() {
        let mut new_child = rewrite_children(Arc::clone(child), max_workers, scan_loc_counts)?;
        let requires_order = orderings.get(index).is_some_and(|o| o.is_some());
        if !requires_order
            && let Some(rewritten) =
                try_rewrite_aggregate(&new_child, max_workers, scan_loc_counts)?
        {
            match requirements.child_distribution(index) {
                Some(Distribution::UnspecifiedDistribution) | None => new_child = rewritten,
                Some(Distribution::SinglePartition) => {
                    new_child = if rewritten.output_partitioning().partition_count() == 1 {
                        rewritten
                    } else {
                        Arc::new(CoalescePartitionsExec::new(rewritten))
                    };
                }
                // Key-partitioned parents need the original partitioning.
                Some(_) => {}
            }
        }
        changed |= !Arc::ptr_eq(&new_child, child);
        new_children.push(new_child);
    }
    if changed {
        replace_children_if_necessary(plan, new_children)
    } else {
        Ok(plan)
    }
}

/// Returns the replacement for `node` when it is an eligible aggregate.
fn try_rewrite_aggregate(
    node: &Arc<dyn ExecutionPlan>,
    max_workers: usize,
    scan_loc_counts: &FxHashMap<String, usize>,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    let Some(agg) = node.downcast_ref::<AggregateExec>() else {
        return Ok(None);
    };
    let Some(shape) = AggShape::try_new(agg) else {
        return Ok(None);
    };
    let input = agg.input();
    // Post-drain plan: one Parquet scan.
    if let Some(spec) = trace_scan(input, &shape, scan_loc_counts) {
        return Ok(Some(Arc::new(ParquetDictAggExec::new(
            spec,
            agg.schema(),
            Arc::clone(node),
            max_workers,
        ))));
    }
    // Live plan: push the partial aggregate into the union's branches.
    if *agg.mode() != AggregateMode::Partial {
        return Ok(None);
    }
    let Some(union) = strip_wrappers(input).downcast_ref::<UnionExec>() else {
        return Ok(None);
    };
    let mut branches = Vec::new();
    flatten_union(union, &mut branches);
    let mut rewritten_any = false;
    let mut new_branches = Vec::with_capacity(branches.len());
    for branch in branches {
        if branch.schema().fields().len() != agg.input_schema().fields().len() {
            return Ok(None);
        }
        let partial: Arc<dyn ExecutionPlan> = Arc::new(AggregateExec::try_new(
            AggregateMode::Partial,
            agg.group_expr().clone(),
            agg.aggr_expr().to_vec(),
            agg.filter_expr().to_vec(),
            Arc::clone(&branch),
            branch.schema(),
        )?);
        if !same_types(&partial.schema(), &agg.schema()) {
            return Ok(None);
        }
        match trace_scan(&branch, &shape, scan_loc_counts) {
            Some(spec) => {
                rewritten_any = true;
                new_branches.push(Arc::new(ParquetDictAggExec::new(
                    spec,
                    agg.schema(),
                    partial,
                    max_workers,
                )) as Arc<dyn ExecutionPlan>);
            }
            None => new_branches.push(partial),
        }
    }
    if !rewritten_any {
        return Ok(None);
    }
    let union = UnionExec::try_new(new_branches)?;
    if !same_types(&union.schema(), &agg.schema()) {
        return Ok(None);
    }
    Ok(Some(union))
}

fn same_types(a: &SchemaRef, b: &SchemaRef) -> bool {
    a.fields().len() == b.fields().len()
        && a.fields()
            .iter()
            .zip(b.fields())
            .all(|(x, y)| x.data_type() == y.data_type())
}

/// Skips row-preserving nodes that only move rows between partitions.
fn strip_wrappers(mut plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
    loop {
        let next = if let Some(coop) = plan.downcast_ref::<CooperativeExec>() {
            coop.input()
        } else if let Some(repartition) = plan.downcast_ref::<RepartitionExec>() {
            repartition.input()
        } else if let Some(coalesce) = plan.downcast_ref::<CoalescePartitionsExec>() {
            if coalesce.fetch().is_some() {
                return plan;
            }
            coalesce.input()
        } else {
            return plan;
        };
        plan = next;
    }
}

fn flatten_union(union: &UnionExec, out: &mut Vec<Arc<dyn ExecutionPlan>>) {
    for child in union.inputs() {
        match child.downcast_ref::<UnionExec>() {
            Some(nested) => flatten_union(nested, out),
            None => out.push(Arc::clone(child)),
        }
    }
}

/// The supported aggregate shape: `COUNT(*)`-like aggregates, at most one
/// plain string group column (an index into the aggregate's input).
struct AggShape {
    group: Option<usize>,
}

impl AggShape {
    fn try_new(agg: &AggregateExec) -> Option<Self> {
        if !matches!(agg.mode(), AggregateMode::Partial | AggregateMode::Single)
            || agg.limit_options().is_some()
            || !agg.dynamic_expressions_produced().is_empty()
            || agg.aggr_expr().is_empty()
            || agg.filter_expr().iter().any(Option::is_some)
            || agg.properties().output_ordering().is_some()
        {
            return None;
        }
        for aggr in agg.aggr_expr() {
            if !(aggr.fun().inner().as_ref() as &dyn std::any::Any).is::<BuiltinCountUdaf>()
                || aggr.is_distinct()
                || !aggr.order_bys().is_empty()
            {
                return None;
            }
            let args = aggr.expressions();
            if args.len() != 1 {
                return None;
            }
            let literal = args[0].downcast_ref::<Literal>()?;
            if literal.value().is_null() {
                return None;
            }
        }
        let group_by = agg.group_expr();
        if group_by.has_grouping_set() || !group_by.null_expr().is_empty() {
            return None;
        }
        let input_schema = agg.input_schema();
        let group = match group_by.expr() {
            [] => None,
            [(expr, _)] => {
                let column = expr.downcast_ref::<Column>()?;
                let field = input_schema.fields().get(column.index())?;
                if field.name() != column.name() || !is_string_type(field.data_type()) {
                    return None;
                }
                Some(column.index())
            }
            _ => return None,
        };
        // Output layout: [group?, count...] with Int64 counts.
        let schema = agg.schema();
        let groups = usize::from(group.is_some());
        if schema.fields().len() != groups + agg.aggr_expr().len() {
            return None;
        }
        if let Some(index) = group
            && schema.field(0).data_type() != input_schema.field(index).data_type()
        {
            return None;
        }
        if schema.fields()[groups..]
            .iter()
            .any(|f| f.data_type() != &DataType::Int64)
        {
            return None;
        }
        Some(Self { group })
    }
}

fn is_string_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8
    )
}

/// How a needed column is compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColKind {
    /// `Utf8`, `Utf8View` or `LargeUtf8`; compared as bytes.
    Str,
    /// `Int64` or `Timestamp(Millisecond, _)`; compared as `i64`.
    Int,
}

fn col_kind(data_type: &DataType) -> Option<ColKind> {
    match data_type {
        DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 => Some(ColKind::Str),
        DataType::Int64 | DataType::Timestamp(TimeUnit::Millisecond, _) => Some(ColKind::Int),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Lit {
    Str(Vec<u8>),
    Int(i64),
}

impl fmt::Display for Lit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lit::Str(s) => write!(f, "'{}'", String::from_utf8_lossy(s)),
            Lit::Int(v) => write!(f, "{v}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmpOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl CmpOp {
    fn from_operator(op: &Operator) -> Option<Self> {
        Some(match op {
            Operator::Eq => Self::Eq,
            Operator::NotEq => Self::NotEq,
            Operator::Lt => Self::Lt,
            Operator::LtEq => Self::LtEq,
            Operator::Gt => Self::Gt,
            Operator::GtEq => Self::GtEq,
            _ => return None,
        })
    }

    /// The operator with its operands swapped (`lit < col` is `col > lit`).
    fn flip(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::LtEq => Self::GtEq,
            Self::Gt => Self::Lt,
            Self::GtEq => Self::LtEq,
            other => other,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
        }
    }

    fn holds(self, ordering: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::*;
        match self {
            Self::Eq => ordering == Equal,
            Self::NotEq => ordering != Equal,
            Self::Lt => ordering == Less,
            Self::LtEq => ordering != Greater,
            Self::Gt => ordering == Greater,
            Self::GtEq => ordering != Less,
        }
    }
}

/// One supported conjunct on a single column.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pred {
    Cmp(CmpOp, Lit),
    /// `IN` / `NOT IN`; `has_null` records a NULL in the list.
    In {
        lits: Vec<Lit>,
        negated: bool,
        has_null: bool,
    },
    IsNull,
    IsNotNull,
}

impl Pred {
    fn eval_str(&self, value: Option<&[u8]>) -> bool {
        match self {
            Pred::IsNull => value.is_none(),
            Pred::IsNotNull => value.is_some(),
            Pred::Cmp(op, Lit::Str(lit)) => value.is_some_and(|v| op.holds(v.cmp(lit.as_slice()))),
            Pred::In {
                lits,
                negated,
                has_null,
            } => value.is_some_and(|v| {
                let found = lits
                    .iter()
                    .any(|lit| matches!(lit, Lit::Str(s) if s.as_slice() == v));
                if *negated {
                    // `v NOT IN (.., NULL)` is NULL or false, never true.
                    !found && !has_null
                } else {
                    found
                }
            }),
            Pred::Cmp(_, Lit::Int(_)) => false,
        }
    }

    fn eval_int(&self, value: Option<i64>) -> bool {
        match self {
            Pred::IsNull => value.is_none(),
            Pred::IsNotNull => value.is_some(),
            Pred::Cmp(op, Lit::Int(lit)) => value.is_some_and(|v| op.holds(v.cmp(lit))),
            Pred::In {
                lits,
                negated,
                has_null,
            } => value.is_some_and(|v| {
                let found = lits.iter().any(|lit| matches!(lit, Lit::Int(x) if *x == v));
                if *negated { !found && !has_null } else { found }
            }),
            Pred::Cmp(_, Lit::Str(_)) => false,
        }
    }

    /// Whether every non-null value in `[min, max]` satisfies the predicate
    /// (`Some(true)`), none does (`Some(false)`), or it depends (`None`).
    fn int_range_verdict(&self, min: i64, max: i64) -> Option<bool> {
        match self {
            Pred::Cmp(op, Lit::Int(lit)) => {
                let lit = *lit;
                match op {
                    CmpOp::Eq => {
                        if lit < min || lit > max {
                            Some(false)
                        } else if min == max {
                            Some(true)
                        } else {
                            None
                        }
                    }
                    CmpOp::NotEq => {
                        if lit < min || lit > max {
                            Some(true)
                        } else if min == max {
                            Some(false)
                        } else {
                            None
                        }
                    }
                    CmpOp::Lt => verdict(max < lit, min >= lit),
                    CmpOp::LtEq => verdict(max <= lit, min > lit),
                    CmpOp::Gt => verdict(min > lit, max <= lit),
                    CmpOp::GtEq => verdict(min >= lit, max < lit),
                }
            }
            Pred::IsNotNull => Some(true),
            Pred::IsNull => Some(false),
            _ => None,
        }
    }
}

fn verdict(all: bool, none: bool) -> Option<bool> {
    if all {
        Some(true)
    } else if none {
        Some(false)
    } else {
        None
    }
}

impl fmt::Display for Pred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Pred::Cmp(op, lit) => write!(f, "{} {lit}", op.symbol()),
            Pred::In { lits, negated, .. } => {
                let lits = lits.iter().map(ToString::to_string).collect::<Vec<_>>();
                write!(
                    f,
                    "{}IN ({})",
                    if *negated { "NOT " } else { "" },
                    lits.join(", ")
                )
            }
            Pred::IsNull => write!(f, "IS NULL"),
            Pred::IsNotNull => write!(f, "IS NOT NULL"),
        }
    }
}

/// A column the kernel reads, with every conjunct on it.
#[derive(Clone, Debug)]
struct NeededCol {
    name: String,
    kind: ColKind,
    target_type: DataType,
    nullable: bool,
    preds: Vec<Pred>,
}

impl NeededCol {
    fn pass_str(&self, value: Option<&[u8]>) -> bool {
        self.preds.iter().all(|p| p.eval_str(value))
    }

    fn pass_int(&self, value: Option<i64>) -> bool {
        self.preds.iter().all(|p| p.eval_int(value))
    }

    fn pass_null(&self) -> bool {
        match self.kind {
            ColKind::Str => self.pass_str(None),
            ColKind::Int => self.pass_int(None),
        }
    }
}

/// Everything [`ParquetDictAggExec`] needs: files, columns and predicates.
#[derive(Debug)]
struct ScanSpec {
    files: Vec<PartitionedFile>,
    cols: Vec<NeededCol>,
    /// Index into `cols` of the group column.
    group: Option<usize>,
    /// Number of `COUNT` outputs (all equal).
    counts: usize,
}

/// A conjunct resolved to a table column name.
type NamedPred = (String, Pred);

/// The result of walking from an aggregate's input down to its scan.
struct Traced<'a> {
    config: &'a FileScanConfig,
    source: &'a ParquetSource,
    /// Output column index of the current node -> table column name.
    names: Vec<Option<String>>,
    source_preds: Vec<NamedPred>,
    filter_preds: Vec<NamedPred>,
}

/// Walks `plan` down to a local Parquet scan and builds the [`ScanSpec`].
fn trace_scan(
    plan: &Arc<dyn ExecutionPlan>,
    shape: &AggShape,
    scan_loc_counts: &FxHashMap<String, usize>,
) -> Option<ScanSpec> {
    let traced = trace(plan, scan_loc_counts)?;
    let file_schema = traced.config.file_schema();
    let group_name = match shape.group {
        Some(index) => Some(traced.names.get(index)?.clone()?),
        None => None,
    };

    let pushdown = traced
        .source
        .table_parquet_options()
        .global
        .pushdown_filters;
    let mut preds = traced.filter_preds;
    if pushdown {
        preds.extend(traced.source_preds);
    } else if !traced.source_preds.iter().all(|p| preds.contains(p)) {
        // Without pushdown the source predicate only prunes; its rows are
        // exact only when a retained filter enforces the same conjuncts.
        return None;
    }

    let mut cols: Vec<NeededCol> = Vec::new();
    let col_index = |name: &str, cols: &mut Vec<NeededCol>| -> Option<usize> {
        if let Some(index) = cols.iter().position(|c| c.name == name) {
            return Some(index);
        }
        let field = file_schema.field_with_name(name).ok()?;
        let kind = col_kind(field.data_type())?;
        cols.push(NeededCol {
            name: name.to_string(),
            kind,
            target_type: field.data_type().clone(),
            nullable: field.is_nullable(),
            preds: Vec::new(),
        });
        Some(cols.len() - 1)
    };
    let group = match &group_name {
        Some(name) => {
            let index = col_index(name, &mut cols)?;
            if cols[index].kind != ColKind::Str {
                return None;
            }
            Some(index)
        }
        None => None,
    };
    for (name, pred) in preds {
        let index = col_index(&name, &mut cols)?;
        let col = &mut cols[index];
        if !pred_fits(&pred, col.kind) {
            return None;
        }
        if !col.preds.contains(&pred) {
            col.preds.push(pred);
        }
    }

    let mut files = Vec::new();
    for group in &traced.config.file_groups {
        for file in group.iter() {
            if !file.partition_values.is_empty()
                || !file.extensions.is_empty()
                || file.arrow_schema.is_some()
            {
                return None;
            }
            files.push(file.clone());
        }
    }
    Some(ScanSpec {
        files,
        cols,
        group,
        counts: 0,
    })
}

fn pred_fits(pred: &Pred, kind: ColKind) -> bool {
    match (pred, kind) {
        (Pred::IsNull | Pred::IsNotNull, _) => true,
        (Pred::Cmp(op, Lit::Str(_)), ColKind::Str) => matches!(op, CmpOp::Eq | CmpOp::NotEq),
        (Pred::Cmp(_, Lit::Int(_)), ColKind::Int) => true,
        (Pred::In { lits, .. }, ColKind::Str) => lits.iter().all(|l| matches!(l, Lit::Str(_))),
        (Pred::In { lits, .. }, ColKind::Int) => lits.iter().all(|l| matches!(l, Lit::Int(_))),
        _ => false,
    }
}

fn trace<'a>(
    plan: &'a Arc<dyn ExecutionPlan>,
    scan_loc_counts: &FxHashMap<String, usize>,
) -> Option<Traced<'a>> {
    if let Some(exec) = plan.downcast_ref::<DataSourceExec>() {
        let config = exec.data_source().downcast_ref::<FileScanConfig>()?;
        let source = config.file_source().downcast_ref::<ParquetSource>()?;
        if config.object_store_url.as_str() != "file:///"
            || config.limit.is_some()
            || !config.table_partition_cols().is_empty()
            || config.expr_adapter_factory.is_some()
            || !reader_factory_compatible(source, config, scan_loc_counts)
            || source
                .table_parquet_options()
                .crypto
                .file_decryption
                .is_some()
        {
            return None;
        }
        let file_schema = config.file_schema();
        let projection = config.file_source().projection()?;
        let names = projection
            .iter()
            .map(|p| {
                p.expr
                    .downcast_ref::<Column>()
                    .filter(|c| file_schema.field_with_name(c.name()).is_ok())
                    .map(|c| c.name().to_string())
            })
            .collect::<Vec<_>>();
        if names.len() != plan.schema().fields().len() {
            return None;
        }
        let source_preds = match source.filter() {
            Some(predicate) => parse_conjuncts(&predicate, |column| {
                file_schema
                    .field_with_name(column.name())
                    .ok()
                    .map(|_| column.name().to_string())
            })?,
            None => Vec::new(),
        };
        return Some(Traced {
            config,
            source,
            names,
            source_preds,
            filter_preds: Vec::new(),
        });
    }
    if let Some(filter) = plan.downcast_ref::<FilterExec>() {
        if filter.fetch().is_some() {
            return None;
        }
        let mut traced = trace(filter.input(), scan_loc_counts)?;
        let names = &traced.names;
        let preds = parse_conjuncts(filter.predicate(), |column| {
            names.get(column.index())?.clone()
        })?;
        traced.filter_preds.extend(preds);
        if let Some(projection) = filter.projection() {
            traced.names = projection
                .iter()
                .map(|&i| traced.names.get(i).cloned().flatten())
                .collect();
        }
        return Some(traced);
    }
    if let Some(projection) = plan.downcast_ref::<ProjectionExec>() {
        let mut traced = trace(projection.input(), scan_loc_counts)?;
        traced.names = projection
            .expr()
            .iter()
            .map(|p| {
                p.expr
                    .downcast_ref::<Column>()
                    .and_then(|c| traced.names.get(c.index()).cloned().flatten())
            })
            .collect();
        return Some(traced);
    }
    let stripped = strip_wrappers(plan);
    if Arc::ptr_eq(stripped, plan) {
        return None;
    }
    trace(stripped, scan_loc_counts)
}

/// Parses a conjunction of supported conjuncts; `None` if any is unsupported.
fn parse_conjuncts(
    predicate: &Arc<dyn PhysicalExpr>,
    resolve: impl Fn(&Column) -> Option<String>,
) -> Option<Vec<NamedPred>> {
    let mut out = Vec::new();
    for conjunct in split_conjunction(predicate) {
        if let Some(literal) = conjunct.downcast_ref::<Literal>() {
            if literal.value() == &ScalarValue::Boolean(Some(true)) {
                continue;
            }
            return None;
        }
        if let Some(binary) = conjunct.downcast_ref::<BinaryExpr>()
            && *binary.op() == Operator::Or
        {
            out.push(parse_or_equalities(binary, &resolve)?);
            continue;
        }
        if let Some(binary) = conjunct.downcast_ref::<BinaryExpr>() {
            let op = CmpOp::from_operator(binary.op())?;
            let (column, literal, op) = match (
                binary.left().downcast_ref::<Column>(),
                binary.right().downcast_ref::<Literal>(),
                binary.left().downcast_ref::<Literal>(),
                binary.right().downcast_ref::<Column>(),
            ) {
                (Some(column), Some(literal), _, _) => (column, literal, op),
                (_, _, Some(literal), Some(column)) => (column, literal, op.flip()),
                _ => return None,
            };
            out.push((resolve(column)?, Pred::Cmp(op, to_lit(literal.value())?)));
            continue;
        }
        if let Some(is_null) = conjunct.downcast_ref::<IsNullExpr>() {
            let column = is_null.arg().downcast_ref::<Column>()?;
            out.push((resolve(column)?, Pred::IsNull));
            continue;
        }
        if let Some(is_not_null) = conjunct.downcast_ref::<IsNotNullExpr>() {
            let column = is_not_null.arg().downcast_ref::<Column>()?;
            out.push((resolve(column)?, Pred::IsNotNull));
            continue;
        }
        if let Some(in_list) = conjunct.downcast_ref::<InListExpr>() {
            let column = in_list.expr().downcast_ref::<Column>()?;
            let mut lits = Vec::new();
            let mut has_null = false;
            for item in in_list.list() {
                let value = item.downcast_ref::<Literal>()?.value();
                if value.is_null() {
                    has_null = true;
                } else {
                    lits.push(to_lit(value)?);
                }
            }
            out.push((
                resolve(column)?,
                Pred::In {
                    lits,
                    negated: in_list.negated(),
                    has_null,
                },
            ));
            continue;
        }
        return None;
    }
    Some(out)
}

/// `c = l1 OR c = l2 OR ...` (DataFusion's form of a short `IN` list) as
/// `c IN (l1, l2, ...)`.
fn parse_or_equalities(
    or: &BinaryExpr,
    resolve: &impl Fn(&Column) -> Option<String>,
) -> Option<NamedPred> {
    fn collect<'a>(expr: &'a Arc<dyn PhysicalExpr>, out: &mut Vec<&'a BinaryExpr>) -> Option<()> {
        let binary = expr.downcast_ref::<BinaryExpr>()?;
        if *binary.op() == Operator::Or {
            collect(binary.left(), out)?;
            collect(binary.right(), out)
        } else {
            out.push(binary);
            Some(())
        }
    }
    let mut disjuncts = Vec::new();
    collect(or.left(), &mut disjuncts)?;
    collect(or.right(), &mut disjuncts)?;
    let mut name: Option<String> = None;
    let mut lits = Vec::with_capacity(disjuncts.len());
    for disjunct in disjuncts {
        if *disjunct.op() != Operator::Eq {
            return None;
        }
        let (column, literal) = match (
            disjunct.left().downcast_ref::<Column>(),
            disjunct.right().downcast_ref::<Literal>(),
            disjunct.left().downcast_ref::<Literal>(),
            disjunct.right().downcast_ref::<Column>(),
        ) {
            (Some(column), Some(literal), _, _) | (_, _, Some(literal), Some(column)) => {
                (column, literal)
            }
            _ => return None,
        };
        let resolved = resolve(column)?;
        if name.as_ref().is_some_and(|n| *n != resolved) {
            return None;
        }
        name = Some(resolved);
        lits.push(to_lit(literal.value())?);
    }
    Some((
        name?,
        Pred::In {
            lits,
            negated: false,
            has_null: false,
        },
    ))
}

/// A non-null string, `Int64` or millisecond timestamp literal.
fn to_lit(value: &ScalarValue) -> Option<Lit> {
    match value {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::Utf8View(Some(s))
        | ScalarValue::LargeUtf8(Some(s)) => Some(Lit::Str(s.as_bytes().to_vec())),
        ScalarValue::Int64(Some(v)) | ScalarValue::TimestampMillisecond(Some(v), _) => {
            Some(Lit::Int(*v))
        }
        _ => None,
    }
}

/// Computes a filtered `COUNT(*)` (optionally grouped by one string column)
/// over local Parquet files from dictionary indices. Produces the replaced
/// aggregate's exact output (one partition); see the module documentation.
pub struct ParquetDictAggExec {
    spec: Arc<ScanSpec>,
    schema: SchemaRef,
    /// The original aggregate over the same input; runs when the fast path
    /// cannot guarantee stock semantics at execution time.
    fallback: Arc<dyn ExecutionPlan>,
    max_workers: usize,
    cache: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
}

impl fmt::Debug for ParquetDictAggExec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParquetDictAggExec")
            .field("files", &self.spec.files.len())
            .field("cols", &self.spec.cols)
            .field("group", &self.spec.group)
            .finish()
    }
}

impl ParquetDictAggExec {
    fn new(
        mut spec: ScanSpec,
        schema: SchemaRef,
        fallback: Arc<dyn ExecutionPlan>,
        max_workers: usize,
    ) -> Self {
        spec.counts = schema.fields().len() - usize::from(spec.group.is_some());
        let cache = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(spec),
            schema,
            fallback,
            max_workers,
            cache,
            metrics: ExecutionPlanMetricsSet::new(),
        }
    }

    fn describe(&self) -> (String, String) {
        let group = self
            .spec
            .group
            .map(|g| self.spec.cols[g].name.clone())
            .unwrap_or_default();
        let predicate = self
            .spec
            .cols
            .iter()
            .flat_map(|c| c.preds.iter().map(move |p| format!("{} {p}", c.name)))
            .collect::<Vec<_>>()
            .join(" AND ");
        (group, predicate)
    }
}

impl DisplayAs for ParquetDictAggExec {
    fn fmt_as(&self, t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        let (group, predicate) = self.describe();
        match t {
            DisplayFormatType::Default | DisplayFormatType::Verbose => write!(
                f,
                "ParquetDictAggExec: files={}, group=[{group}], predicate=[{predicate}]",
                self.spec.files.len()
            ),
            DisplayFormatType::TreeRender => {
                writeln!(f, "files={}", self.spec.files.len())?;
                writeln!(f, "group=[{group}]")?;
                write!(f, "predicate=[{predicate}]")
            }
        }
    }
}

impl ExecutionPlan for ParquetDictAggExec {
    fn name(&self) -> &str {
        "ParquetDictAggExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.cache
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Internal(
                "ParquetDictAggExec does not accept children".to_string(),
            ))
        }
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        if partition != 0 {
            return Err(DataFusionError::Internal(format!(
                "ParquetDictAggExec has a single partition, got {partition}"
            )));
        }
        let run = Run {
            spec: Arc::clone(&self.spec),
            schema: Arc::clone(&self.schema),
            fallback: Arc::clone(&self.fallback),
            workers: self
                .max_workers
                .min(context.session_config().target_partitions().max(1))
                .min(num_cpus::get().max(1)),
            counters: Counters::new(&self.metrics),
        };
        let batch_size = context.session_config().batch_size().max(1);
        let stream = futures::stream::once(run.run(context)).try_flatten();
        let schema = Arc::clone(&self.schema);
        let stream = stream.map_ok(move |batch| {
            // An empty grouped result emits no batch at all, like stock.
            let chunks = (0..batch.num_rows())
                .step_by(batch_size)
                .map(|offset| Ok(batch.slice(offset, batch_size.min(batch.num_rows() - offset))))
                .collect::<Vec<_>>();
            futures::stream::iter(chunks)
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream.try_flatten(),
        )))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn cardinality_effect(&self) -> CardinalityEffect {
        CardinalityEffect::LowerEqual
    }
}

#[derive(Clone)]
struct Counters {
    dict_row_groups: Count,
    fallback_row_groups: Count,
    pruned_row_groups: Count,
    stock_fallbacks: Count,
}

impl Counters {
    fn new(metrics: &ExecutionPlanMetricsSet) -> Self {
        Self {
            dict_row_groups: MetricBuilder::new(metrics).counter("row_groups_dict", 0),
            fallback_row_groups: MetricBuilder::new(metrics).counter("row_groups_arrow", 0),
            pruned_row_groups: MetricBuilder::new(metrics).counter("row_groups_pruned", 0),
            stock_fallbacks: MetricBuilder::new(metrics).counter("stock_fallbacks", 0),
        }
    }
}

/// Why the fast path gave up.
#[derive(Debug)]
enum Abort {
    /// This row group needs the Arrow reader.
    RowGroup,
    /// The whole execution must run the original aggregate.
    Stock(String),
}

type KResult<T> = std::result::Result<T, Abort>;

impl From<parquet::errors::ParquetError> for Abort {
    fn from(error: parquet::errors::ParquetError) -> Self {
        Abort::Stock(error.to_string())
    }
}

impl From<std::io::Error> for Abort {
    fn from(error: std::io::Error) -> Self {
        Abort::Stock(error.to_string())
    }
}

/// Sets `cancelled` when the execution's stream is dropped.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, AtomicOrdering::Relaxed);
    }
}

struct Run {
    spec: Arc<ScanSpec>,
    schema: SchemaRef,
    fallback: Arc<dyn ExecutionPlan>,
    workers: usize,
    counters: Counters,
}

impl Run {
    async fn run(self, context: Arc<TaskContext>) -> Result<SendableRecordBatchStream> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(Arc::clone(&cancelled));
        let outcome = self.compute(&context, &cancelled).await;
        let batch = match outcome {
            Ok(acc) => match self.output(acc) {
                Ok(batch) => Some(batch),
                Err(reason) => {
                    tracing::debug!(%reason, "parquet dict agg output fell back to stock");
                    None
                }
            },
            Err(error) => {
                tracing::debug!(%error, "parquet dict agg fell back to stock aggregation");
                None
            }
        };
        match batch {
            Some(batch) => {
                let schema = Arc::clone(&self.schema);
                Ok(Box::pin(RecordBatchStreamAdapter::new(
                    schema,
                    futures::stream::iter([Ok(batch)]),
                )))
            }
            None => {
                self.counters.stock_fallbacks.add(1);
                let plan = if self.fallback.output_partitioning().partition_count() == 1 {
                    Arc::clone(&self.fallback)
                } else {
                    Arc::new(CoalescePartitionsExec::new(Arc::clone(&self.fallback)))
                };
                plan.execute(0, context)
            }
        }
    }

    /// Runs both phases on blocking workers. Any `Err` means "run stock".
    async fn compute(
        &self,
        context: &Arc<TaskContext>,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Acc> {
        let url = datafusion::execution::object_store::ObjectStoreUrl::local_filesystem();
        let store = context.runtime_env().object_store(&url)?;
        if store.to_string() != "LocalFileSystem(file:///)" {
            return Err(DataFusionError::Plan(format!(
                "file:/// is served by {store}, not the local file system"
            )));
        }

        // Phase 1: open each distinct file once and read its footer.
        let mut distinct: Vec<(PathBuf, u64)> = Vec::new();
        let mut seen: FxHashMap<(PathBuf, u64), usize> = FxHashMap::default();
        let mut file_of = Vec::with_capacity(self.spec.files.len());
        let local = LocalFileSystem::new();
        for file in &self.spec.files {
            let path = local
                .path_to_filesystem(&file.object_meta.location)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let key = (path, file.object_meta.size);
            let index = *seen.entry(key.clone()).or_insert_with(|| {
                distinct.push(key);
                distinct.len() - 1
            });
            file_of.push(index);
        }
        let distinct = Arc::new(distinct);
        let spec = Arc::clone(&self.spec);
        let opened: Vec<Option<KResult<FileCtx>>> =
            run_workers(self.workers, distinct.len(), Arc::clone(cancelled), {
                let distinct = Arc::clone(&distinct);
                let spec = Arc::clone(&spec);
                move |index| {
                    let (path, size) = &distinct[index];
                    FileCtx::open(path, *size, &spec)
                }
            })
            .await?;
        let mut files = Vec::with_capacity(opened.len());
        for file in opened {
            match file {
                Some(Ok(file)) => files.push(file),
                Some(Err(Abort::Stock(reason))) => return Err(DataFusionError::Plan(reason)),
                Some(Err(Abort::RowGroup)) | None => {
                    return Err(DataFusionError::Plan("file not opened".to_string()));
                }
            }
        }
        let files = Arc::new(files);

        // Row groups of every `PartitionedFile`, honouring byte ranges.
        let mut units = Vec::new();
        for (file, &index) in self.spec.files.iter().zip(&file_of) {
            let metadata = &files[index].metadata;
            for (rg, rg_meta) in metadata.row_groups().iter().enumerate() {
                if let Some(range) = &file.range {
                    if rg_meta.num_columns() == 0 {
                        return Err(DataFusionError::Plan("row group without columns".into()));
                    }
                    let col = rg_meta.column(0);
                    let offset = col
                        .dictionary_page_offset()
                        .unwrap_or_else(|| col.data_page_offset());
                    if !range.contains(offset) {
                        continue;
                    }
                }
                units.push((index, rg));
            }
        }
        let units = Arc::new(units);

        // Phase 2: work-stealing over row groups, one accumulator and at most
        // one cached open FD per worker (bounding open FDs to <= workers),
        // with every worker reserving group-map and histogram memory against
        // DataFusion's memory pool.
        let counters = self.counters.clone();
        let memory_pool = Arc::clone(context.memory_pool());
        let results = run_worker_loops(self.workers, units.len(), Arc::clone(cancelled), {
            let units = Arc::clone(&units);
            let files = Arc::clone(&files);
            move |cursor: &AtomicUsize, cancelled: &AtomicBool| -> KResult<Acc> {
                let mut reservation =
                    MemoryConsumer::new("ParquetDictAggExec").register(&memory_pool);
                let mut acc = Acc::default();
                let mut scratch = Scratch::default();
                let mut cached_reader: Option<(usize, PreadFile)> = None;
                loop {
                    if cancelled.load(AtomicOrdering::Relaxed) {
                        return Err(Abort::Stock("cancelled".to_string()));
                    }
                    let next = cursor.fetch_add(1, AtomicOrdering::Relaxed);
                    let Some(&(file_idx, rg)) = units.get(next) else {
                        return Ok(acc);
                    };
                    let file = &files[file_idx];
                    let reader = match &cached_reader {
                        Some((idx, reader)) if *idx == file_idx => reader.clone(),
                        _ => {
                            let opened = file.open_reader()?;
                            cached_reader = Some((file_idx, opened.clone()));
                            opened
                        }
                    };
                    let outcome = match process_row_group(
                        file,
                        &reader,
                        rg,
                        &spec,
                        &mut acc,
                        &mut scratch,
                        &mut reservation,
                    ) {
                        Ok(RgOutcome::Pruned) => {
                            counters.pruned_row_groups.add(1);
                            Ok(())
                        }
                        Ok(RgOutcome::Dict) => {
                            counters.dict_row_groups.add(1);
                            Ok(())
                        }
                        Err(Abort::RowGroup) => {
                            counters.fallback_row_groups.add(1);
                            arrow_row_group(file, &reader, rg, &spec, &mut acc, &mut reservation)
                        }
                        Err(stock) => Err(stock),
                    };
                    if let Err(stock) = outcome {
                        // The whole execution runs stock: stop the other workers.
                        cancelled.store(true, AtomicOrdering::Relaxed);
                        return Err(stock);
                    }
                }
            }
        })
        .await?;
        let mut total_reservation =
            MemoryConsumer::new("ParquetDictAggExec::merge").register(context.memory_pool());
        let mut total = Acc::default();
        for result in results {
            match result {
                Ok(acc) => {
                    total
                        .merge(acc, &mut total_reservation)
                        .map_err(|e| match e {
                            Abort::Stock(reason) => DataFusionError::Plan(reason),
                            Abort::RowGroup => DataFusionError::Plan("row group".into()),
                        })?;
                }
                Err(Abort::Stock(reason)) => return Err(DataFusionError::Plan(reason)),
                Err(Abort::RowGroup) => return Err(DataFusionError::Plan("row group".into())),
            }
        }
        Ok(total)
    }

    /// Builds the aggregate's output batch. `Err` means "run stock".
    fn output(&self, acc: Acc) -> std::result::Result<RecordBatch, String> {
        let counts = self.spec.counts;
        let make_counts = |values: Vec<i64>| -> Vec<ArrayRef> {
            let array: ArrayRef = Arc::new(Int64Array::from(values));
            vec![array; counts]
        };
        let columns = match self.spec.group {
            None => make_counts(vec![acc.total]),
            Some(_) => {
                let field = self.schema.field(0);
                if acc.null_group > 0 && !field.is_nullable() {
                    return Err("NULL group key in a non-nullable field".to_string());
                }
                let mut keys: Vec<Option<String>> = Vec::with_capacity(acc.groups.len() + 1);
                let mut values = Vec::with_capacity(acc.groups.len() + 1);
                for (key, count) in acc.groups {
                    keys.push(Some(key));
                    values.push(count);
                }
                if acc.null_group > 0 {
                    keys.push(None);
                    values.push(acc.null_group);
                }
                let keys: ArrayRef = match field.data_type() {
                    DataType::Utf8 => Arc::new(StringArray::from(keys)),
                    DataType::LargeUtf8 => Arc::new(LargeStringArray::from(keys)),
                    DataType::Utf8View => Arc::new(StringViewArray::from(keys)),
                    other => return Err(format!("unsupported group type {other}")),
                };
                let mut columns = vec![keys];
                columns.extend(make_counts(values));
                columns
            }
        };
        RecordBatch::try_new(Arc::clone(&self.schema), columns).map_err(|e| e.to_string())
    }
}

/// Runs `f(index)` for every index in `0..len` on up to `workers` blocking
/// threads. Returns `None` for indices skipped after cancellation.
async fn run_workers<T, F>(
    workers: usize,
    len: usize,
    cancelled: Arc<AtomicBool>,
    f: F,
) -> Result<Vec<Option<T>>>
where
    T: Send + 'static,
    F: Fn(usize) -> T + Send + Sync + 'static,
{
    let f = Arc::new(f);
    let results = run_worker_loops(workers, len, cancelled, move |cursor, cancelled| {
        let mut out = Vec::new();
        loop {
            if cancelled.load(AtomicOrdering::Relaxed) {
                return out;
            }
            let index = cursor.fetch_add(1, AtomicOrdering::Relaxed);
            if index >= len {
                return out;
            }
            out.push((index, f(index)));
        }
    })
    .await?;
    let mut slots: Vec<Option<T>> = (0..len).map(|_| None).collect();
    for (index, value) in results.into_iter().flatten() {
        slots[index] = Some(value);
    }
    Ok(slots)
}

/// Spawns `min(workers, len)` (at least one) blocking loops sharing a cursor.
async fn run_worker_loops<T, F>(
    workers: usize,
    len: usize,
    cancelled: Arc<AtomicBool>,
    f: F,
) -> Result<Vec<T>>
where
    T: Send + 'static,
    F: Fn(&AtomicUsize, &AtomicBool) -> T + Send + Sync + 'static,
{
    let workers = workers.min(len).max(1);
    let cursor = Arc::new(AtomicUsize::new(0));
    let f = Arc::new(f);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let cursor = Arc::clone(&cursor);
        let cancelled = Arc::clone(&cancelled);
        let f = Arc::clone(&f);
        handles.push(tokio::task::spawn_blocking(move || f(&cursor, &cancelled)));
    }
    let mut out = Vec::with_capacity(workers);
    for handle in handles {
        out.push(
            handle
                .await
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        );
    }
    Ok(out)
}

/// Per-worker (then merged) aggregation state.
#[derive(Default)]
struct Acc {
    total: i64,
    groups: FxHashMap<String, i64>,
    null_group: i64,
}

impl Acc {
    fn add_group(
        &mut self,
        key: &str,
        count: i64,
        reservation: &mut MemoryReservation,
    ) -> KResult<()> {
        match self.groups.get_mut(key) {
            Some(value) => {
                *value += count;
                Ok(())
            }
            None => {
                if self.groups.len() >= MAX_DICT_AGG_GROUPS {
                    return Err(Abort::Stock("grouped count exceeds dict_agg cap".into()));
                }
                let charge = key.len().saturating_add(64);
                reservation
                    .try_grow(charge)
                    .map_err(|e| Abort::Stock(format!("memory budget exceeded: {e}")))?;
                self.groups.insert(key.to_string(), count);
                Ok(())
            }
        }
    }

    /// Merges a row-group local accumulator into the same worker's accumulator
    /// whose distinct keys were already reserved against the same memory pool.
    fn merge_local(&mut self, other: Acc) -> KResult<()> {
        self.total += other.total;
        self.null_group += other.null_group;
        if self.groups.is_empty() {
            self.groups = other.groups;
        } else {
            for (key, count) in other.groups {
                if let Some(value) = self.groups.get_mut(&key) {
                    *value += count;
                } else {
                    if self.groups.len() >= MAX_DICT_AGG_GROUPS {
                        return Err(Abort::Stock("grouped count exceeds dict_agg cap".into()));
                    }
                    self.groups.insert(key, count);
                }
            }
        }
        Ok(())
    }

    fn merge(&mut self, other: Acc, reservation: &mut MemoryReservation) -> KResult<()> {
        self.total += other.total;
        self.null_group += other.null_group;
        if self.groups.is_empty() {
            if other.groups.len() > MAX_DICT_AGG_GROUPS {
                return Err(Abort::Stock("grouped count exceeds dict_agg cap".into()));
            }
            let charge: usize = other
                .groups
                .keys()
                .map(|k| k.len().saturating_add(64))
                .sum();
            reservation
                .try_grow(charge)
                .map_err(|e| Abort::Stock(format!("memory budget exceeded: {e}")))?;
            self.groups = other.groups;
        } else {
            for (key, count) in other.groups {
                if let Some(value) = self.groups.get_mut(&key) {
                    *value += count;
                } else {
                    if self.groups.len() >= MAX_DICT_AGG_GROUPS {
                        return Err(Abort::Stock("grouped count exceeds dict_agg cap".into()));
                    }
                    let charge = key.len().saturating_add(64);
                    reservation
                        .try_grow(charge)
                        .map_err(|e| Abort::Stock(format!("memory budget exceeded: {e}")))?;
                    self.groups.insert(key, count);
                }
            }
        }
        Ok(())
    }
}

/// Positional read that never moves a shared file cursor on Unix.
#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

/// Positional read; Windows moves the handle's cursor, which these readers
/// never use.
#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        match read_at(file, buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A positional-read view of a local file: concurrent readers never share a
/// file offset.
#[derive(Clone)]
struct PreadFile {
    file: Arc<File>,
    len: u64,
}

impl Length for PreadFile {
    fn len(&self) -> u64 {
        self.len
    }
}

struct PreadRead {
    file: Arc<File>,
    pos: u64,
    end: u64,
}

impl Read for PreadRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.end.saturating_sub(self.pos) as usize;
        let want = buf.len().min(left);
        if want == 0 {
            return Ok(0);
        }
        let n = read_at(&self.file, &mut buf[..want], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl ChunkReader for PreadFile {
    type T = BufReader<PreadRead>;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(BufReader::with_capacity(
            HEADER_READ_AHEAD,
            PreadRead {
                file: Arc::clone(&self.file),
                pos: start,
                end: self.len,
            },
        ))
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        if start
            .checked_add(length as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(parquet::errors::ParquetError::EOF(format!(
                "range {start}+{length} beyond file length {}",
                self.len
            )));
        }
        let mut buf = vec![0u8; length];
        read_exact_at(&self.file, &mut buf, start)
            .map_err(|e| parquet::errors::ParquetError::External(Box::new(e)))?;
        Ok(Bytes::from(buf))
    }
}

/// Where a needed column lives in one file.
#[derive(Clone, Copy, Debug)]
enum ColLoc {
    /// Absent from the file: every value is NULL.
    Missing,
    Leaf {
        index: usize,
        max_def: i16,
    },
}

#[cfg(unix)]
type FileFingerprint = (u64, u64, u64, i64, i64);

#[cfg(unix)]
fn file_fingerprint(meta: &std::fs::Metadata) -> FileFingerprint {
    use std::os::unix::fs::MetadataExt;
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    )
}

/// Metadata for one opened file; the OS file handle is closed after footer
/// parsing so phase 1 never holds an unbounded number of open FDs across
/// large file lists. Phase 2 workers reopen at most one FD per worker and
/// verify inode/mtime identity against `fp`.
struct FileCtx {
    path: PathBuf,
    len: u64,
    #[cfg(unix)]
    fp: FileFingerprint,
    metadata: Arc<ParquetMetaData>,
    cols: Vec<ColLoc>,
}

impl FileCtx {
    fn open(path: &PathBuf, size: u64, spec: &ScanSpec) -> KResult<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len();
        if len != size {
            return Err(Abort::Stock(format!(
                "{} is {len} bytes, planned as {size}",
                path.display()
            )));
        }
        #[cfg(unix)]
        let fp = file_fingerprint(&meta);
        let reader = PreadFile {
            file: Arc::new(file),
            len,
        };
        let metadata = ParquetMetaDataReader::new()
            .with_page_index_policy(PageIndexPolicy::Skip)
            .parse_and_finish(&reader)?;
        drop(reader);
        let file_meta = metadata.file_metadata();
        let descr = file_meta.schema_descr();
        // The Arrow types DataFusion's opener reads these columns as.
        let arrow_schema = parquet_to_arrow_schema(descr, file_meta.key_value_metadata())?;
        let mut cols = Vec::with_capacity(spec.cols.len());
        for col in &spec.cols {
            let roots = descr
                .root_schema()
                .get_fields()
                .iter()
                .filter(|f| f.name() == col.name)
                .count();
            if roots == 0 {
                if !col.nullable {
                    return Err(Abort::Stock(format!(
                        "required column {} missing from {}",
                        col.name,
                        path.display()
                    )));
                }
                cols.push(ColLoc::Missing);
                continue;
            }
            let unsupported = || Abort::Stock(format!("unsupported column {}", col.name));
            if roots > 1 {
                return Err(unsupported());
            }
            let leaves = descr
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.path().parts().len() == 1 && c.path().parts()[0] == col.name)
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            let [index] = leaves[..] else {
                return Err(unsupported());
            };
            let leaf = descr.column(index);
            let field = arrow_schema
                .field_with_name(&col.name)
                .map_err(|_| unsupported())?;
            let supported = leaf.max_rep_level() == 0
                && leaf.max_def_level() <= 1
                && match col.kind {
                    ColKind::Str => {
                        leaf.physical_type() == PhysicalType::BYTE_ARRAY
                            && is_string_type(field.data_type())
                    }
                    ColKind::Int => {
                        leaf.physical_type() == PhysicalType::INT64
                            && field.data_type() == &col.target_type
                    }
                };
            if !supported {
                return Err(unsupported());
            }
            cols.push(ColLoc::Leaf {
                index,
                max_def: leaf.max_def_level(),
            });
        }
        Ok(Self {
            path: path.clone(),
            len,
            #[cfg(unix)]
            fp,
            metadata: Arc::new(metadata),
            cols,
        })
    }

    fn open_reader(&self) -> KResult<PreadFile> {
        let file = File::open(&self.path)?;
        let meta = file.metadata()?;
        if meta.len() != self.len {
            return Err(Abort::Stock(format!(
                "{} changed length during scan",
                self.path.display()
            )));
        }
        #[cfg(unix)]
        if file_fingerprint(&meta) != self.fp {
            return Err(Abort::Stock(format!(
                "{} changed identity during scan",
                self.path.display()
            )));
        }
        Ok(PreadFile {
            file: Arc::new(file),
            len: self.len,
        })
    }

    fn page_reader(
        &self,
        reader: &PreadFile,
        rg: usize,
        leaf: usize,
    ) -> KResult<SerializedPageReader<PreadFile>> {
        let rg_meta = self.metadata.row_group(rg);
        Ok(SerializedPageReader::new(
            Arc::new(reader.clone()),
            rg_meta.column(leaf),
            rg_meta.num_rows() as usize,
            None,
        )?)
    }
}

/// Reusable per-worker buffers.
#[derive(Default)]
struct Scratch {
    mask: Vec<u8>,
    codes: Vec<u32>,
    defs: Vec<u32>,
    values: Vec<u32>,
    int_values: Vec<i64>,
    int_defs: Vec<i16>,
    group_counts: Vec<u64>,
    /// Chunk rows still selected by the mask, for late materialization.
    sel: Vec<u32>,
    /// Per-row index into a page's non-null values.
    vpos: Vec<u32>,
}

enum RgOutcome {
    /// Provably contributes nothing.
    Pruned,
    /// Counted from dictionary indices (or statistics).
    Dict,
}

/// A string column streamed as dictionary codes; `NULL` is `dict_len`.
struct DictColumn {
    pages: SerializedPageReader<PreadFile>,
    max_def: i16,
    dict_len: u32,
    page: Option<DictPage>,
}

struct DictPage {
    left: usize,
    defs: Option<Rle>,
    indices: Rle,
}

/// The dictionary of one column chunk: value byte ranges within `buf`.
struct Dictionary {
    buf: Bytes,
    ranges: Vec<(usize, usize)>,
}

impl Dictionary {
    fn get(&self, index: usize) -> &[u8] {
        let (start, end) = self.ranges[index];
        &self.buf[start..end]
    }

    /// `pass[code]` for every dictionary code and NULL (code `len()`),
    /// zero-padded to a power of two so lookups can mask instead of
    /// bounds-check (codes are validated against the dictionary).
    fn pass_table(&self, col: &NeededCol) -> Vec<u8> {
        let len = self.ranges.len();
        let mut table = vec![0u8; table_len(len)];
        for (index, slot) in table[..len].iter_mut().enumerate() {
            *slot = u8::from(col.pass_str(Some(self.get(index))));
        }
        table[len] = u8::from(col.pass_str(None));
        table
    }
}

impl DictColumn {
    /// Opens a column chunk whose first page must be a dictionary page.
    fn open(
        file: &FileCtx,
        reader: &PreadFile,
        rg: usize,
        leaf: usize,
        max_def: i16,
    ) -> KResult<(Self, Dictionary)> {
        let mut pages = file.page_reader(reader, rg, leaf)?;
        let Some(page) = pages.get_next_page()? else {
            return Err(Abort::RowGroup);
        };
        let Page::DictionaryPage {
            buf,
            num_values,
            encoding,
            ..
        } = page
        else {
            return Err(Abort::RowGroup);
        };
        if !matches!(encoding, Encoding::PLAIN | Encoding::PLAIN_DICTIONARY) {
            return Err(Abort::RowGroup);
        }
        let num_values = usize::try_from(num_values)
            .map_err(|_| Abort::Stock("invalid dictionary count".to_string()))?;
        // Each BYTE_ARRAY entry requires at least a 4-byte length prefix; validate
        // before reserving so a malformed header cannot trigger a huge allocation.
        if num_values.saturating_mul(4) > buf.len() {
            return Err(Abort::Stock("truncated dictionary".to_string()));
        }
        let mut ranges = Vec::with_capacity(num_values);
        let mut pos = 0usize;
        for _ in 0..num_values {
            let header = buf
                .get(pos..pos + 4)
                .ok_or_else(|| Abort::Stock("truncated dictionary".to_string()))?;
            let len = u32::from_le_bytes(header.try_into().expect("4 bytes")) as usize;
            let start = pos + 4;
            let end = start
                .checked_add(len)
                .filter(|&end| end <= buf.len())
                .ok_or_else(|| Abort::Stock("truncated dictionary".to_string()))?;
            // DataFusion validates UTF-8 when it decodes a dictionary.
            std::str::from_utf8(&buf[start..end])
                .map_err(|_| Abort::Stock("invalid UTF-8 in dictionary".to_string()))?;
            ranges.push((start, end));
            pos = end;
        }
        let dict_len = u32::try_from(ranges.len())
            .map_err(|_| Abort::Stock("dictionary too large".to_string()))?;
        Ok((
            Self {
                pages,
                max_def,
                dict_len,
                page: None,
            },
            Dictionary { buf, ranges },
        ))
    }

    fn next_page(&mut self) -> KResult<DictPage> {
        let Some(page) = self.pages.get_next_page()? else {
            return Err(Abort::RowGroup);
        };
        let (buf, num_values, encoding, levels, values_start) = match page {
            Page::DataPage {
                buf,
                num_values,
                encoding,
                def_level_encoding,
                ..
            } => {
                if self.max_def == 0 {
                    (buf, num_values, encoding, None, 0)
                } else {
                    if def_level_encoding != Encoding::RLE {
                        return Err(Abort::RowGroup);
                    }
                    let len = buf
                        .get(..4)
                        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
                        .ok_or(Abort::RowGroup)?;
                    if 4 + len > buf.len() {
                        return Err(Abort::RowGroup);
                    }
                    let levels = buf.slice(4..4 + len);
                    (buf, num_values, encoding, Some(levels), 4 + len)
                }
            }
            Page::DataPageV2 {
                buf,
                num_values,
                encoding,
                def_levels_byte_len,
                rep_levels_byte_len,
                ..
            } => {
                if rep_levels_byte_len != 0 {
                    return Err(Abort::RowGroup);
                }
                let def_len = def_levels_byte_len as usize;
                if def_len > buf.len() || (self.max_def == 0 && def_len != 0) {
                    return Err(Abort::RowGroup);
                }
                let levels = (self.max_def > 0).then(|| buf.slice(..def_len));
                (buf, num_values, encoding, levels, def_len)
            }
            Page::DictionaryPage { .. } => return Err(Abort::RowGroup),
        };
        if !matches!(
            encoding,
            Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY
        ) {
            return Err(Abort::RowGroup);
        }
        let values = buf.slice(values_start..);
        let indices = if num_values == 0 || values.is_empty() {
            // A page of only NULLs may omit the index stream.
            Rle::new(Bytes::new(), 0)
        } else {
            let bit_width = u32::from(values[0]);
            if bit_width > 32 {
                return Err(Abort::RowGroup);
            }
            Rle::new(values.slice(1..), bit_width)
        };
        let defs = match levels {
            Some(levels) => {
                // A page whose levels open with one run of `max_def` covering
                // every value has no NULLs: skip the levels entirely.
                let width = bit_width_for(self.max_def);
                let mut probe = Rle::new(levels.clone(), width);
                let all_present = probe.next_run()?
                    && probe.rle_left >= num_values as usize
                    && probe.rle_value == self.max_def as u32;
                (!all_present).then(|| Rle::new(levels, width))
            }
            None => None,
        };
        Ok(DictPage {
            left: num_values as usize,
            defs,
            indices,
        })
    }

    /// Advances `n` rows, calling `f(row, code)` only for the rows in `sel`
    /// (sorted, `< n`); other values are skipped without decoding.
    fn gather(
        &mut self,
        n: usize,
        sel: &[u32],
        defs: &mut Vec<u32>,
        vpos: &mut Vec<u32>,
        mut f: impl FnMut(usize, u32),
    ) -> KResult<()> {
        let null_code = self.dict_len;
        let max_def = self.max_def as u32;
        let mut row = 0;
        let mut next_sel = 0;
        while row < n {
            let page = match &mut self.page {
                Some(page) if page.left > 0 => page,
                _ => {
                    self.page = Some(self.next_page()?);
                    continue;
                }
            };
            let take = page.left.min(n - row);
            let end = sel[next_sel..].partition_point(|&r| (r as usize) < row + take) + next_sel;
            let selected = &sel[next_sel..end];
            match &mut page.defs {
                None => {
                    let mut consumed = 0;
                    for &r in selected {
                        let at = r as usize - row;
                        page.indices.skip(at - consumed)?;
                        let code = page.indices.next_value()?;
                        if code >= null_code {
                            return Err(Abort::RowGroup);
                        }
                        f(r as usize, code);
                        consumed = at + 1;
                    }
                    page.indices.skip(take - consumed)?;
                }
                Some(def_decoder) => {
                    defs.resize(take, 0);
                    def_decoder.get_batch(defs)?;
                    vpos.resize(take, 0);
                    let mut present = 0u32;
                    for (slot, &def) in vpos.iter_mut().zip(defs.iter()) {
                        *slot = present;
                        present += u32::from(def == max_def);
                    }
                    let mut consumed = 0u32;
                    for &r in selected {
                        let at = r as usize - row;
                        if defs[at] != max_def {
                            f(r as usize, null_code);
                            continue;
                        }
                        let value = vpos[at];
                        page.indices.skip((value - consumed) as usize)?;
                        let code = page.indices.next_value()?;
                        if code >= null_code {
                            return Err(Abort::RowGroup);
                        }
                        f(r as usize, code);
                        consumed = value + 1;
                    }
                    page.indices.skip((present - consumed) as usize)?;
                }
            }
            next_sel = end;
            page.left -= take;
            row += take;
        }
        Ok(())
    }

    /// Fills `out` with the next `out.len()` codes (`dict_len` for NULL).
    fn fill(&mut self, out: &mut [u32], defs: &mut Vec<u32>, values: &mut Vec<u32>) -> KResult<()> {
        let null_code = self.dict_len;
        let mut filled = 0;
        while filled < out.len() {
            let page = match &mut self.page {
                Some(page) if page.left > 0 => page,
                _ => {
                    self.page = Some(self.next_page()?);
                    continue;
                }
            };
            let take = page.left.min(out.len() - filled);
            let dst = &mut out[filled..filled + take];
            match &mut page.defs {
                None => {
                    page.indices.get_batch(dst)?;
                    if dst.iter().copied().max().unwrap_or(0) >= null_code {
                        return Err(Abort::RowGroup);
                    }
                }
                Some(def_decoder) => {
                    defs.resize(take, 0);
                    def_decoder.get_batch(defs)?;
                    let max_def = self.max_def as u32;
                    let present = defs.iter().filter(|&&d| d == max_def).count();
                    values.resize(present, 0);
                    if present > 0 {
                        page.indices.get_batch(values)?;
                        if values.iter().copied().max().unwrap_or(0) >= null_code {
                            return Err(Abort::RowGroup);
                        }
                    }
                    if present == take {
                        dst.copy_from_slice(values);
                    } else {
                        // Branchless scatter; the sentinel keeps `next` in bounds.
                        values.push(null_code);
                        let mut next = 0;
                        for (slot, &def) in dst.iter_mut().zip(defs.iter()) {
                            let is_present = usize::from(def == max_def);
                            let value = values[next];
                            *slot = if is_present == 1 { value } else { null_code };
                            next += is_present;
                        }
                    }
                }
            }
            page.left -= take;
            filled += take;
        }
        Ok(())
    }
}

fn bit_width_for(max: i16) -> u32 {
    16 - (max as u16).leading_zeros()
}

/// Decoder for Parquet's RLE / bit-packing hybrid encoding.
struct Rle {
    data: Bytes,
    pos: usize,
    bit_width: u32,
    rle_left: usize,
    rle_value: u32,
    packed_left: usize,
    packed_bit: usize,
}

impl Rle {
    fn new(data: Bytes, bit_width: u32) -> Self {
        Self {
            data,
            pos: 0,
            bit_width,
            rle_left: 0,
            rle_value: 0,
            packed_left: 0,
            packed_bit: 0,
        }
    }

    /// Reads the next run header; `false` at the end of the data.
    fn next_run(&mut self) -> KResult<bool> {
        if self.pos >= self.data.len() {
            return Ok(false);
        }
        let mut header: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = *self.data.get(self.pos).ok_or(Abort::RowGroup)?;
            self.pos += 1;
            header |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 63 {
                return Err(Abort::RowGroup);
            }
        }
        let width = self.bit_width as usize;
        if header & 1 == 1 {
            let groups = usize::try_from(header >> 1).map_err(|_| Abort::RowGroup)?;
            let bytes = groups.checked_mul(width).ok_or(Abort::RowGroup)?;
            let available = self.data.len() - self.pos;
            let mut values = groups.checked_mul(8).ok_or(Abort::RowGroup)?;
            if width > 0 && bytes > available {
                // Writers may truncate the last group's padding.
                values = values.min(available * 8 / width);
            }
            self.packed_left = values;
            self.packed_bit = self.pos * 8;
            self.pos += bytes.min(available);
        } else {
            self.rle_left = usize::try_from(header >> 1).map_err(|_| Abort::RowGroup)?;
            let bytes = width.div_ceil(8);
            let raw = self
                .data
                .get(self.pos..self.pos + bytes)
                .ok_or(Abort::RowGroup)?;
            let mut value = [0u8; 4];
            value[..bytes].copy_from_slice(raw);
            self.rle_value = u32::from_le_bytes(value);
            self.pos += bytes;
        }
        Ok(true)
    }

    /// Skips `k` values without decoding them.
    fn skip(&mut self, mut k: usize) -> KResult<()> {
        while k > 0 {
            if self.rle_left > 0 {
                let n = self.rle_left.min(k);
                self.rle_left -= n;
                k -= n;
            } else if self.packed_left > 0 {
                let n = self.packed_left.min(k);
                self.packed_bit += n * self.bit_width as usize;
                self.packed_left -= n;
                k -= n;
            } else if !self.next_run()? {
                return Err(Abort::RowGroup);
            }
        }
        Ok(())
    }

    /// Decodes one value.
    fn next_value(&mut self) -> KResult<u32> {
        loop {
            if self.rle_left > 0 {
                self.rle_left -= 1;
                return Ok(self.rle_value);
            }
            if self.packed_left > 0 {
                let width = self.bit_width as usize;
                let value = if width == 0 {
                    0
                } else {
                    let byte = self.packed_bit >> 3;
                    let word = match self.data.get(byte..byte + 8) {
                        Some(raw) => u64::from_le_bytes(raw.try_into().expect("8 bytes")),
                        None => {
                            let mut padded = [0u8; 8];
                            let tail = &self.data[byte.min(self.data.len())..];
                            padded[..tail.len()].copy_from_slice(tail);
                            u64::from_le_bytes(padded)
                        }
                    };
                    ((word >> (self.packed_bit & 7)) & ((1u64 << width) - 1)) as u32
                };
                self.packed_bit += width;
                self.packed_left -= 1;
                return Ok(value);
            }
            if !self.next_run()? {
                return Err(Abort::RowGroup);
            }
        }
    }

    fn get_batch(&mut self, out: &mut [u32]) -> KResult<()> {
        let mut i = 0;
        let width = self.bit_width as usize;
        let mask: u64 = if width == 0 { 0 } else { (1u64 << width) - 1 };
        while i < out.len() {
            if self.rle_left > 0 {
                let n = self.rle_left.min(out.len() - i);
                out[i..i + n].fill(self.rle_value);
                self.rle_left -= n;
                i += n;
            } else if self.packed_left > 0 {
                let n = self.packed_left.min(out.len() - i);
                if width == 0 {
                    out[i..i + n].fill(0);
                } else {
                    let data = &self.data[..];
                    let mut bit = self.packed_bit;
                    let mut slots = &mut out[i..i + n];
                    // Whole groups of 8 values from one 64-bit load (width <= 8),
                    // with the width as a constant so shifts unroll.
                    if width <= 8 && bit & 7 == 0 {
                        let groups = (slots.len() / 8).min(
                            data.len().saturating_sub(bit >> 3).saturating_sub(8) / width.max(1),
                        );
                        let (whole, rest) = slots.split_at_mut(groups * 8);
                        let start = bit >> 3;
                        match width {
                            1 => unpack_groups::<1>(data, start, whole),
                            2 => unpack_groups::<2>(data, start, whole),
                            3 => unpack_groups::<3>(data, start, whole),
                            4 => unpack_groups::<4>(data, start, whole),
                            5 => unpack_groups::<5>(data, start, whole),
                            6 => unpack_groups::<6>(data, start, whole),
                            7 => unpack_groups::<7>(data, start, whole),
                            _ => unpack_groups::<8>(data, start, whole),
                        }
                        bit += groups * 8 * width;
                        slots = rest;
                    }
                    for slot in slots {
                        let byte = bit >> 3;
                        let word = if byte + 8 <= data.len() {
                            u64::from_le_bytes(data[byte..byte + 8].try_into().expect("8 bytes"))
                        } else {
                            let mut padded = [0u8; 8];
                            let tail = &data[byte.min(data.len())..];
                            padded[..tail.len()].copy_from_slice(tail);
                            u64::from_le_bytes(padded)
                        };
                        *slot = ((word >> (bit & 7)) & mask) as u32;
                        bit += width;
                    }
                    self.packed_bit = bit;
                }
                self.packed_left -= n;
                i += n;
            } else if !self.next_run()? {
                return Err(Abort::RowGroup);
            }
        }
        Ok(())
    }
}

/// Unpacks `out.len() / 8` groups of eight `W`-bit values starting at byte
/// `start`; the caller guarantees `start + groups * W + 8 <= data.len()`.
fn unpack_groups<const W: usize>(data: &[u8], start: usize, out: &mut [u32]) {
    let mask = (1u64 << W) - 1;
    let groups = out.len() / 8;
    if groups == 0 {
        return;
    }
    let data = &data[start..start + (groups - 1) * W + 8];
    for (group, slots) in out.chunks_exact_mut(8).enumerate() {
        let at = group * W;
        let word = u64::from_le_bytes(data[at..at + 8].try_into().expect("8 bytes"));
        for (k, slot) in slots.iter_mut().enumerate() {
            *slot = ((word >> (k * W)) & mask) as u32;
        }
    }
}

/// A typed `INT64` column stream for range / equality filters.
struct IntColumn {
    reader: parquet::column::reader::ColumnReaderImpl<ParquetInt64>,
    max_def: i16,
}

impl IntColumn {
    fn open(
        file: &FileCtx,
        reader: &PreadFile,
        rg: usize,
        leaf: usize,
        max_def: i16,
    ) -> KResult<Self> {
        let pages = file.page_reader(reader, rg, leaf)?;
        let descr = file.metadata.file_metadata().schema_descr().column(leaf);
        let reader =
            get_typed_column_reader::<ParquetInt64>(get_column_reader(descr, Box::new(pages)));
        Ok(Self { reader, max_def })
    }

    /// ANDs `col.pass(value)` into the next `mask.len()` rows.
    fn apply(
        &mut self,
        col: &NeededCol,
        mask: &mut [u8],
        values: &mut Vec<i64>,
        defs: &mut Vec<i16>,
    ) -> KResult<()> {
        let rows = mask.len();
        values.clear();
        defs.clear();
        let mut read = 0;
        while read < rows {
            let (records, _, _) = if self.max_def > 0 {
                self.reader
                    .read_records(rows - read, Some(defs), None, values)?
            } else {
                self.reader.read_records(rows - read, None, None, values)?
            };
            if records == 0 {
                return Err(Abort::RowGroup);
            }
            read += records;
        }
        let pass_null = u8::from(col.pass_null());
        if self.max_def > 0 {
            if defs.len() != rows {
                return Err(Abort::RowGroup);
            }
            let mut next = 0;
            for (slot, &def) in mask.iter_mut().zip(defs.iter()) {
                if def == self.max_def {
                    let value = *values.get(next).ok_or(Abort::RowGroup)?;
                    next += 1;
                    *slot &= u8::from(col.pass_int(Some(value)));
                } else {
                    *slot &= pass_null;
                }
            }
        } else {
            if values.len() != rows {
                return Err(Abort::RowGroup);
            }
            for (slot, &value) in mask.iter_mut().zip(values.iter()) {
                *slot &= u8::from(col.pass_int(Some(value)));
            }
        }
        Ok(())
    }
}

/// Counts one row group from dictionary indices. `Abort::RowGroup` asks for
/// the Arrow reader; nothing has been added to `acc` in that case.
fn process_row_group(
    file: &FileCtx,
    reader: &PreadFile,
    rg: usize,
    spec: &ScanSpec,
    acc: &mut Acc,
    scratch: &mut Scratch,
    reservation: &mut MemoryReservation,
) -> KResult<RgOutcome> {
    let rg_meta = file.metadata.row_group(rg);
    let num_rows = usize::try_from(rg_meta.num_rows()).map_err(|_| Abort::RowGroup)?;
    if num_rows == 0 {
        return Ok(RgOutcome::Pruned);
    }

    // Filter columns, cheapest proofs first: missing columns and statistics.
    let mut str_filters: Vec<(usize, usize, i16, bool)> = Vec::new();
    let mut int_filters: Vec<(usize, usize, i16)> = Vec::new();
    for (index, col) in spec.cols.iter().enumerate() {
        if col.preds.is_empty() {
            continue;
        }
        let ColLoc::Leaf {
            index: leaf,
            max_def,
        } = file.cols[index]
        else {
            if col.pass_null() {
                continue;
            }
            return Ok(RgOutcome::Pruned);
        };
        let stats = rg_meta.column(leaf).statistics();
        let nulls = stats.and_then(ParquetStatistics::null_count_opt);
        let may_be_null = max_def > 0 && nulls != Some(0);
        if max_def > 0 && nulls == Some(num_rows as u64) {
            if col.pass_null() {
                continue;
            }
            return Ok(RgOutcome::Pruned);
        }
        match col.kind {
            ColKind::Int => {
                if let Some(ParquetStatistics::Int64(stats)) = stats
                    && let (Some(&min), Some(&max)) = (stats.min_opt(), stats.max_opt())
                {
                    // Verdicts cover non-null values; NULLs pass iff `pass_null`.
                    let verdicts = col
                        .preds
                        .iter()
                        .map(|p| p.int_range_verdict(min, max))
                        .collect::<Vec<_>>();
                    let nulls_pass = may_be_null && col.pass_null();
                    if verdicts.contains(&Some(false)) && !nulls_pass {
                        return Ok(RgOutcome::Pruned);
                    }
                    if verdicts.iter().all(|v| *v == Some(true))
                        && (!may_be_null || col.pass_null())
                    {
                        continue;
                    }
                }
                int_filters.push((index, leaf, max_def));
            }
            ColKind::Str => str_filters.push((index, leaf, max_def, may_be_null)),
        }
    }

    // String filters: one dictionary page each decides most row groups.
    let mut dict_filters: Vec<(DictColumn, Vec<u8>)> = Vec::new();
    let mut group_filter: Option<Vec<u8>> = None;
    let mut group_column: Option<(DictColumn, Dictionary)> = None;
    for (index, leaf, max_def, may_be_null) in str_filters {
        let col = &spec.cols[index];
        let (column, dictionary) = DictColumn::open(file, reader, rg, leaf, max_def)?;
        let table = dictionary.pass_table(col);
        // The dictionary describes every value only when no data page fell
        // back to another encoding (e.g. after the dictionary overflowed).
        // Otherwise the data pages decide, and a fallback page aborts to Arrow.
        let complete = all_dictionary_encoded(rg_meta.column(leaf));
        let values = &table[..dictionary.ranges.len()];
        let null_passes = table[dictionary.ranges.len()] == 1;
        let any = values.contains(&1) || (may_be_null && null_passes);
        if complete && !any {
            return Ok(RgOutcome::Pruned);
        }
        let all = complete && values.iter().all(|&v| v == 1) && (!may_be_null || null_passes);
        if Some(index) == spec.group {
            if !all {
                group_filter = Some(table);
            }
            group_column = Some((column, dictionary));
        } else if !all {
            dict_filters.push((column, table));
        }
    }

    // Group column (unless it was already opened as a filter).
    let mut null_group_only = false;
    if let Some(group) = spec.group
        && group_column.is_none()
    {
        match file.cols[group] {
            ColLoc::Missing => null_group_only = true,
            ColLoc::Leaf {
                index: leaf,
                max_def,
            } => {
                group_column = Some(DictColumn::open(file, reader, rg, leaf, max_def)?);
            }
        }
    }
    if spec.group.is_some() && group_column.is_none() && !null_group_only {
        return Err(Abort::RowGroup);
    }

    let mut ints = int_filters
        .into_iter()
        .map(|(index, leaf, max_def)| {
            Ok((index, IntColumn::open(file, reader, rg, leaf, max_def)?))
        })
        .collect::<KResult<Vec<_>>>()?;

    // Nothing left to decode: every row passes.
    if dict_filters.is_empty() && ints.is_empty() && group_column.is_none() {
        let rows = num_rows as i64;
        if spec.group.is_some() {
            acc.null_group += rows;
        } else {
            acc.total += rows;
        }
        return Ok(RgOutcome::Dict);
    }

    // Most selective dictionary filter first: later columns are then decoded
    // only at the rows that survive it.
    dict_filters.sort_by_cached_key(|(column, table)| {
        table.iter().filter(|&&pass| pass == 1).count() * 1_000_000 / (column.dict_len as usize + 1)
    });

    let Scratch {
        mask,
        codes,
        defs,
        values,
        int_values,
        int_defs,
        group_counts,
        sel,
        vpos,
    } = scratch;
    mask.resize(CHUNK_ROWS, 0);
    codes.resize(CHUNK_ROWS, 0);
    // Four interleaved histograms break store-to-load dependencies when
    // neighbouring rows share a code.
    let lane_len = group_column
        .as_ref()
        .map_or(0, |(column, _)| table_len(column.dict_len as usize));
    if lane_len > MAX_DICT_AGG_HISTOGRAM_ENTRIES {
        return Err(Abort::Stock(
            "dictionary histogram exceeds size limit".to_string(),
        ));
    }
    let lane_mask = lane_len.saturating_sub(1);
    let hist_slots = lane_len.saturating_mul(4);
    let prev_bytes = group_counts.capacity().saturating_mul(size_of::<u64>());
    let need_bytes = hist_slots.saturating_mul(size_of::<u64>());
    if need_bytes > prev_bytes {
        reservation
            .try_grow(need_bytes - prev_bytes)
            .map_err(|e| Abort::Stock(format!("memory budget exceeded: {e}")))?;
    }
    group_counts.clear();
    group_counts.resize(hist_slots, 0);
    let mut total: u64 = 0;
    let mut null_rows: u64 = 0;
    let mut remaining = num_rows;
    while remaining > 0 {
        let n = remaining.min(CHUNK_ROWS);
        let mask = &mut mask[..n];
        mask.fill(1);
        let codes = &mut codes[..n];
        // While `dense`, every row of the chunk is still selected.
        let mut dense = true;
        for (column, table) in &mut dict_filters {
            let table: &[u8] = table;
            let table_mask = table.len() - 1;
            if !dense && select(mask, sel) {
                column.gather(n, sel, defs, vpos, |row, code| {
                    mask[row] = table[code as usize & table_mask];
                })?;
            } else {
                column.fill(codes, defs, values)?;
                for (slot, &code) in mask.iter_mut().zip(codes.iter()) {
                    *slot &= table[code as usize & table_mask];
                }
            }
            dense = false;
        }
        for (index, column) in &mut ints {
            column.apply(&spec.cols[*index], mask, int_values, int_defs)?;
            dense = false;
        }
        match &mut group_column {
            Some((column, _)) => {
                let (lane0, rest) = group_counts.split_at_mut(lane_len);
                let group_table: Option<&[u8]> = group_filter.as_deref();
                if !dense && select(mask, sel) {
                    column.gather(n, sel, defs, vpos, |_, code| {
                        let code = code as usize & lane_mask;
                        let pass = group_table.is_none_or(|table| table[code] == 1);
                        lane0[code] += u64::from(pass);
                    })?;
                } else {
                    column.fill(codes, defs, values)?;
                    if let Some(table) = group_table {
                        for (slot, &code) in mask.iter_mut().zip(codes.iter()) {
                            *slot &= table[code as usize & lane_mask];
                        }
                    }
                    let (lane1, rest) = rest.split_at_mut(lane_len);
                    let (lane2, lane3) = rest.split_at_mut(lane_len);
                    let mut codes4 = codes.chunks_exact(4);
                    let mut mask4 = mask.chunks_exact(4);
                    for (c, m) in (&mut codes4).zip(&mut mask4) {
                        lane0[c[0] as usize & lane_mask] += u64::from(m[0]);
                        lane1[c[1] as usize & lane_mask] += u64::from(m[1]);
                        lane2[c[2] as usize & lane_mask] += u64::from(m[2]);
                        lane3[c[3] as usize & lane_mask] += u64::from(m[3]);
                    }
                    for (&code, &pass) in codes4.remainder().iter().zip(mask4.remainder()) {
                        lane0[code as usize & lane_mask] += u64::from(pass);
                    }
                }
            }
            None => {
                let passed = mask.iter().map(|&m| u64::from(m)).sum::<u64>();
                if null_group_only {
                    null_rows += passed;
                } else {
                    total += passed;
                }
            }
        }
        remaining -= n;
    }

    // Fold this row group into the worker's accumulator.
    match &group_column {
        Some((column, dictionary)) => {
            let null_code = column.dict_len as usize;
            for code in 0..lane_len {
                let count = group_counts[code]
                    + group_counts[lane_len + code]
                    + group_counts[2 * lane_len + code]
                    + group_counts[3 * lane_len + code];
                if count == 0 {
                    continue;
                }
                let count = count as i64;
                if code == null_code {
                    acc.null_group += count;
                } else {
                    let key = std::str::from_utf8(dictionary.get(code))
                        .map_err(|_| Abort::Stock("invalid UTF-8".to_string()))?;
                    acc.add_group(key, count, reservation)?;
                }
            }
        }
        None => {
            acc.total += total as i64;
            acc.null_group += null_rows as i64;
        }
    }
    Ok(RgOutcome::Dict)
}

/// Length of a lookup table for `dict_len` codes plus NULL: a power of two.
fn table_len(dict_len: usize) -> usize {
    (dict_len + 1).next_power_of_two()
}

/// Collects the selected rows of `mask` into `sel`; `true` when few enough
/// are selected that skipping the others beats decoding every row.
fn select(mask: &[u8], sel: &mut Vec<u32>) -> bool {
    sel.clear();
    sel.resize(mask.len(), 0);
    let mut selected = 0;
    for (row, &pass) in mask.iter().enumerate() {
        sel[selected] = row as u32;
        selected += usize::from(pass);
    }
    sel.truncate(selected);
    selected * GATHER_RATIO < mask.len()
}

/// Whether the chunk's metadata proves every data page is dictionary encoded
/// (the page encoding statistics exist for exactly this question).
fn all_dictionary_encoded(column: &parquet::file::metadata::ColumnChunkMetaData) -> bool {
    let dictionary =
        |e: &Encoding| matches!(e, Encoding::PLAIN_DICTIONARY | Encoding::RLE_DICTIONARY);
    if column.dictionary_page_offset().is_none() {
        return false;
    }
    if let Some(mask) = column.page_encoding_stats_mask() {
        let mut encodings = mask.encodings().peekable();
        return encodings.peek().is_some() && encodings.all(|e| dictionary(&e));
    }
    if let Some(stats) = column.page_encoding_stats() {
        use parquet::basic::PageType;
        let data = stats
            .iter()
            .filter(|s| matches!(s.page_type, PageType::DATA_PAGE | PageType::DATA_PAGE_V2))
            .collect::<Vec<_>>();
        return !data.is_empty() && data.iter().all(|s| dictionary(&s.encoding));
    }
    false
}

/// String access over the Arrow string array types.
enum StrValues<'a> {
    Utf8(&'a StringArray),
    Large(&'a LargeStringArray),
    View(&'a StringViewArray),
}

impl StrValues<'_> {
    fn get(&self, row: usize) -> Option<&str> {
        match self {
            StrValues::Utf8(a) => a.is_valid(row).then(|| a.value(row)),
            StrValues::Large(a) => a.is_valid(row).then(|| a.value(row)),
            StrValues::View(a) => a.is_valid(row).then(|| a.value(row)),
        }
    }
}

/// Counts one row group with the Arrow Parquet reader, row by row.
fn arrow_row_group(
    file: &FileCtx,
    reader: &PreadFile,
    rg: usize,
    spec: &ScanSpec,
    acc: &mut Acc,
    reservation: &mut MemoryReservation,
) -> KResult<()> {
    let descr = file.metadata.file_metadata().schema_descr();
    let mut leaves = file
        .cols
        .iter()
        .filter_map(|c| match c {
            ColLoc::Leaf { index, .. } => Some(*index),
            ColLoc::Missing => None,
        })
        .collect::<Vec<_>>();
    leaves.sort_unstable();
    leaves.dedup();
    let metadata = ArrowReaderMetadata::try_new(
        Arc::clone(&file.metadata),
        ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Skip),
    )?;
    let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(reader.clone(), metadata)
        .with_projection(ProjectionMask::leaves(descr, leaves))
        .with_row_groups(vec![rg])
        .with_batch_size(FALLBACK_BATCH_ROWS)
        .build()?;
    let mut local = Acc::default();
    let mut rows_seen = 0usize;
    for batch in reader {
        let batch = batch.map_err(|e| Abort::Stock(e.to_string()))?;
        rows_seen += batch.num_rows();
        // Column arrays in `spec.cols` order (`None` for missing columns).
        let mut ints: Vec<Option<Int64Array>> = Vec::with_capacity(spec.cols.len());
        let mut strs: Vec<Option<ArrayRef>> = Vec::with_capacity(spec.cols.len());
        for (index, col) in spec.cols.iter().enumerate() {
            let array = match file.cols[index] {
                ColLoc::Missing => None,
                ColLoc::Leaf { .. } => Some(
                    batch
                        .column_by_name(&col.name)
                        .cloned()
                        .ok_or_else(|| Abort::Stock(format!("column {} not read", col.name)))?,
                ),
            };
            match col.kind {
                ColKind::Int => {
                    let array = array
                        .map(|a| {
                            cast(&a, &DataType::Int64)
                                .map(|a| a.as_primitive::<Int64Type>().clone())
                                .map_err(|e| Abort::Stock(e.to_string()))
                        })
                        .transpose()?;
                    ints.push(array);
                    strs.push(None);
                }
                ColKind::Str => {
                    ints.push(None);
                    strs.push(array);
                }
            }
        }
        let str_values = strs
            .iter()
            .map(|a| {
                a.as_ref()
                    .map(|a| match a.data_type() {
                        DataType::Utf8 => Ok(StrValues::Utf8(a.as_string::<i32>())),
                        DataType::LargeUtf8 => Ok(StrValues::Large(a.as_string::<i64>())),
                        DataType::Utf8View => Ok(StrValues::View(a.as_string_view())),
                        other => Err(Abort::Stock(format!("unexpected type {other}"))),
                    })
                    .transpose()
            })
            .collect::<KResult<Vec<_>>>()?;
        'rows: for row in 0..batch.num_rows() {
            for (index, col) in spec.cols.iter().enumerate() {
                if col.preds.is_empty() {
                    continue;
                }
                let pass = match col.kind {
                    ColKind::Int => col.pass_int(
                        ints[index]
                            .as_ref()
                            .and_then(|a| a.is_valid(row).then(|| a.value(row))),
                    ),
                    ColKind::Str => col.pass_str(
                        str_values[index]
                            .as_ref()
                            .and_then(|a| a.get(row))
                            .map(str::as_bytes),
                    ),
                };
                if !pass {
                    continue 'rows;
                }
            }
            match spec.group {
                None => local.total += 1,
                Some(group) => match str_values[group].as_ref().and_then(|a| a.get(row)) {
                    Some(key) => local.add_group(key, 1, reservation)?,
                    None => local.null_group += 1,
                },
            }
        }
    }
    if rows_seen as i64 != file.metadata.row_group(rg).num_rows() {
        // A projection without columns yields no batches; count rows directly.
        if rows_seen != 0 || !file.cols.iter().all(|c| matches!(c, ColLoc::Missing)) {
            return Err(Abort::Stock("row count mismatch".to_string()));
        }
        let rows = file.metadata.row_group(rg).num_rows();
        let all_pass = spec
            .cols
            .iter()
            .all(|c| c.preds.is_empty() || c.pass_null());
        if all_pass {
            match spec.group {
                None => local.total += rows,
                Some(_) => local.null_group += rows,
            }
        }
    }
    acc.merge_local(local)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use datafusion::arrow::array::{Int64Array, TimestampMillisecondArray};
    use datafusion::arrow::datatypes::{Field, Schema};
    use datafusion::arrow::util::pretty::pretty_format_batches;
    use datafusion::catalog::{Session, TableProvider};
    use datafusion::common::ToDFSchema;
    use datafusion::config::TableParquetOptions;
    use datafusion::datasource::TableType;
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::logical_expr::{
        BinaryExpr as LogicalBinary, Expr, TableProviderFilterPushDown,
    };
    use datafusion::physical_plan::filter::FilterExecBuilder;
    use datafusion::physical_plan::{collect, displayable};
    use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::{WriterProperties, WriterVersion};
    use parquet::schema::types::ColumnPath;
    use tempfile::TempDir;

    const BASE_TS: i64 = 1_704_067_200_000; // 2024-01-01T00:00:00Z
    const LEVELS: [&str; 4] = ["error", "warn", "info", "debug"];

    #[derive(Clone, Debug)]
    struct Row {
        ts: i64,
        app: Option<String>,
        level: Option<String>,
        host: Option<String>,
        n: Option<i64>,
    }

    /// Deterministic rows: ~8% NULL `app`, ~9% NULL `level`, unique `host`s.
    fn rows(seed: u64, count: usize, first: usize) -> Vec<Row> {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        (first..first + count)
            .map(|i| {
                let a = next();
                let l = next();
                Row {
                    ts: BASE_TS + i as i64 * 10,
                    app: (a % 13 != 0).then(|| format!("a{}", a % 40)),
                    level: (l % 11 != 0).then(|| LEVELS[(l % 4) as usize].to_string()),
                    host: Some(format!("host-{i:08}-{}", next() % 1000)),
                    n: (i % 17 != 0).then_some((i % 10) as i64),
                }
            })
            .collect()
    }

    fn full_schema(level_nullable: bool) -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("app", DataType::Utf8, true),
            Field::new("level", DataType::Utf8, level_nullable),
            Field::new("host", DataType::Utf8, true),
            Field::new("n", DataType::Int64, true),
        ]))
    }

    /// The table schema; `view` mirrors `schema_force_view_types`.
    fn table_schema(view: bool) -> SchemaRef {
        let string = if view {
            DataType::Utf8View
        } else {
            DataType::Utf8
        };
        Arc::new(Schema::new(vec![
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ),
            Field::new("app", string.clone(), true),
            Field::new("level", string.clone(), true),
            Field::new("host", string, true),
            Field::new("n", DataType::Int64, true),
        ]))
    }

    fn batch(schema: &SchemaRef, rows: &[Row]) -> RecordBatch {
        let columns = schema
            .fields()
            .iter()
            .map(|field| -> ArrayRef {
                let strings = |f: fn(&Row) -> Option<String>| -> ArrayRef {
                    let values = rows.iter().map(f).collect::<Vec<_>>();
                    match field.data_type() {
                        DataType::Utf8View => Arc::new(StringViewArray::from(values)),
                        _ => Arc::new(StringArray::from(values)),
                    }
                };
                match field.name().as_str() {
                    "p_timestamp" => Arc::new(TimestampMillisecondArray::from(
                        rows.iter().map(|r| r.ts).collect::<Vec<_>>(),
                    )),
                    "app" => strings(|r| r.app.clone()),
                    "level" if field.data_type() == &DataType::Int64 => Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.n).collect::<Vec<_>>(),
                    )),
                    "level" if !field.is_nullable() => {
                        strings(|r| Some(r.level.clone().unwrap_or_else(|| "info".into())))
                    }
                    "level" => strings(|r| r.level.clone()),
                    "host" => strings(|r| r.host.clone()),
                    "n" => Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.n).collect::<Vec<_>>(),
                    )),
                    other => panic!("unknown column {other}"),
                }
            })
            .collect();
        RecordBatch::try_new(Arc::clone(schema), columns).unwrap()
    }

    #[derive(Clone, Copy, Debug)]
    enum Layout {
        /// Dictionary everywhere, 300-row row groups, 70-row pages.
        Default,
        /// Data page V2.
        V2,
        /// `level` written without a dictionary.
        PlainLevel,
        /// Tiny dictionary limit: `host` and `app` overflow to PLAIN pages
        /// mid-chunk.
        Overflow,
        /// `level` declared non-nullable (no definition levels).
        RequiredLevel,
        /// An old file without `level` and `n`.
        Evolved,
        /// `level` stored as Int64 (a type DataFusion casts).
        LevelAsInt,
        /// Parseable's writer settings (ZSTD, V1 pages, DELTA_BINARY_PACKED
        /// time, DELTA_LENGTH_BYTE_ARRAY string fallback) with a dictionary
        /// limit small enough that `app` and `host` fall back mid-chunk.
        Parseable,
    }

    fn write_file(dir: &TempDir, name: &str, layout: Layout, rows: &[Row]) -> (String, u64) {
        let schema = match layout {
            Layout::RequiredLevel => full_schema(false),
            Layout::Evolved => Arc::new(full_schema(true).project(&[0, 1, 3]).unwrap()),
            Layout::LevelAsInt => {
                let mut fields = full_schema(true).fields().to_vec();
                fields[2] = Arc::new(Field::new("level", DataType::Int64, true));
                Arc::new(Schema::new(fields))
            }
            _ => full_schema(true),
        };
        let mut props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(300))
            .set_data_page_row_count_limit(70)
            .set_write_batch_size(10);
        props = match layout {
            Layout::V2 => props.set_writer_version(WriterVersion::PARQUET_2_0),
            Layout::PlainLevel => {
                props.set_column_dictionary_enabled(ColumnPath::from("level"), false)
            }
            Layout::Overflow => props
                .set_dictionary_page_size_limit(96)
                .set_data_page_size_limit(64),
            Layout::Parseable => {
                use parquet::basic::{Compression, Encoding, ZstdLevel};
                let mut props = props
                    .set_writer_version(WriterVersion::PARQUET_1_0)
                    .set_dictionary_page_size_limit(200)
                    .set_compression(Compression::ZSTD(ZstdLevel::default()))
                    .set_column_encoding(
                        ColumnPath::from("p_timestamp"),
                        Encoding::DELTA_BINARY_PACKED,
                    );
                for column in ["app", "level", "host"] {
                    props = props.set_column_encoding(
                        ColumnPath::from(column),
                        Encoding::DELTA_LENGTH_BYTE_ARRAY,
                    );
                }
                props
            }
            _ => props,
        };
        let path = dir.path().join(name);
        let mut writer = ArrowWriter::try_new(
            File::create(&path).unwrap(),
            Arc::clone(&schema),
            Some(props.build()),
        )
        .unwrap();
        for chunk in rows.chunks(97) {
            writer.write(&batch(&schema, chunk)).unwrap();
        }
        writer.close().unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        (path.to_string_lossy().into_owned(), size)
    }

    /// A Parseable-like table: optional in-memory staging plus Parquet
    /// segments. Time filters are exact (source predicate on Parquet, a
    /// `FilterExec` on staging); all other filters are inexact.
    #[derive(Debug)]
    struct TestTable {
        schema: SchemaRef,
        staging: Option<RecordBatch>,
        segments: Vec<Vec<(String, u64)>>,
    }

    fn is_exact(filter: &Expr) -> bool {
        matches!(
            filter,
            Expr::BinaryExpr(LogicalBinary { left, op, right })
                if matches!(left.as_ref(), Expr::Column(c) if c.name == "p_timestamp")
                    && matches!(right.as_ref(), Expr::Literal(..))
                    && matches!(op, Operator::Gt | Operator::GtEq | Operator::Lt | Operator::LtEq)
        )
    }

    #[async_trait::async_trait]
    impl TableProvider for TestTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        async fn scan(
            &self,
            state: &dyn Session,
            projection: Option<&Vec<usize>>,
            filters: &[Expr],
            _limit: Option<usize>,
        ) -> Result<Arc<dyn ExecutionPlan>> {
            let schema = Arc::clone(&self.schema);
            let exact = filters
                .iter()
                .filter(|f| is_exact(f))
                .cloned()
                .reduce(Expr::and)
                .map(|expr| state.create_physical_expr(expr, &schema.clone().to_dfschema()?))
                .transpose()?;
            let mut children: Vec<Arc<dyn ExecutionPlan>> = Vec::new();
            if let Some(staging) = &self.staging {
                let memory: Arc<dyn ExecutionPlan> = MemorySourceConfig::try_new_exec(
                    &[vec![staging.clone()]],
                    Arc::clone(&schema),
                    None,
                )?;
                let memory: Arc<dyn ExecutionPlan> = match &exact {
                    Some(predicate) => Arc::new(
                        FilterExecBuilder::new(Arc::clone(predicate), memory)
                            .apply_projection(projection.cloned())?
                            .build()?,
                    ),
                    None => MemorySourceConfig::try_new_exec(
                        &[vec![staging.clone()]],
                        Arc::clone(&schema),
                        projection.cloned(),
                    )?,
                };
                children.push(memory);
            }
            let target = state.config_options().execution.target_partitions;
            let options = TableParquetOptions {
                global: state.config_options().execution.parquet.clone(),
                ..Default::default()
            };
            for segment in &self.segments {
                let mut groups = vec![Vec::new(); target.min(segment.len()).max(1)];
                for (i, (path, size)) in segment.iter().enumerate() {
                    let n = groups.len();
                    groups[i % n].push(PartitionedFile::new(path.clone(), *size));
                }
                let mut source = ParquetSource::new(Arc::clone(&schema))
                    .with_table_parquet_options(options.clone());
                if let Some(predicate) = &exact {
                    source = source.with_predicate(Arc::clone(predicate));
                }
                let mut builder = FileScanConfigBuilder::new(
                    ObjectStoreUrl::local_filesystem(),
                    Arc::new(source),
                )
                .with_file_groups(groups.into_iter().map(FileGroup::new).collect());
                if let Some(projection) = projection {
                    builder = builder.with_projection_indices(Some(projection.clone()))?;
                }
                children.push(DataSourceExec::from_data_source(builder.build()));
            }
            Ok(if children.len() == 1 {
                children.pop().unwrap()
            } else {
                UnionExec::try_new(children)?
            })
        }

        fn supports_filters_pushdown(
            &self,
            filters: &[&Expr],
        ) -> Result<Vec<TableProviderFilterPushDown>> {
            Ok(filters
                .iter()
                .map(|f| {
                    if is_exact(f) {
                        TableProviderFilterPushDown::Exact
                    } else {
                        TableProviderFilterPushDown::Inexact
                    }
                })
                .collect())
        }
    }

    /// Mirrors the options `Query::create_session_state` sets.
    fn session_config(target_partitions: usize, view: bool) -> SessionConfig {
        let mut config = SessionConfig::default()
            .with_parquet_pruning(true)
            .with_prefer_existing_sort(true)
            .with_collect_statistics(true)
            .with_batch_size(64)
            .with_target_partitions(target_partitions);
        let options = config.options_mut();
        options.execution.parquet.pushdown_filters = true;
        options.execution.parquet.reorder_filters = true;
        options.execution.parquet.binary_as_string = true;
        options.execution.parquet.enable_page_index = true;
        options.execution.parquet.schema_force_view_types = view;
        options.execution.enable_file_stream_work_stealing = true;
        options.optimizer.repartition_file_scans = true;
        options.optimizer.repartition_file_min_size = 1;
        options.optimizer.enable_dynamic_filter_pushdown = true;
        options.optimizer.enable_topk_aggregation = true;
        config
    }

    fn context(target_partitions: usize, view: bool, rule: bool) -> SessionContext {
        let mut builder = SessionStateBuilder::new()
            .with_default_features()
            .with_config(session_config(target_partitions, view));
        if rule {
            builder = builder.with_physical_optimizer_rule(Arc::new(ParquetDictAggRule));
        }
        SessionContext::new_with_state(builder.build())
    }

    /// Sorted result rows (header first) of `sql`, plus the physical plan
    /// and the summed dict-agg metrics.
    struct Outcome {
        rows: Vec<String>,
        plan: String,
        metrics: FxHashMap<String, usize>,
    }

    async fn execute(ctx: &SessionContext, sql: &str) -> Outcome {
        let plan = ctx
            .sql(sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap();
        let batches = collect(Arc::clone(&plan), ctx.task_ctx()).await.unwrap();
        let text = pretty_format_batches(&batches).unwrap().to_string();
        let mut lines = text
            .lines()
            .filter(|l| l.starts_with('|'))
            .map(str::to_string)
            .collect::<Vec<_>>();
        if !lines.is_empty() {
            let header = lines.remove(0);
            lines.sort();
            lines.insert(0, header);
        }
        let mut metrics = FxHashMap::default();
        let mut stack = vec![Arc::clone(&plan)];
        while let Some(node) = stack.pop() {
            if node.downcast_ref::<ParquetDictAggExec>().is_some() {
                *metrics.entry("execs".to_string()).or_default() += 1;
                for metric in node.metrics().unwrap().iter() {
                    *metrics
                        .entry(metric.value().name().to_string())
                        .or_default() += metric.value().as_usize();
                }
            }
            stack.extend(node.children().into_iter().cloned());
        }
        Outcome {
            rows: lines,
            plan: displayable(plan.as_ref()).indent(true).to_string(),
            metrics,
        }
    }

    /// Runs `sql` without and with the rule and asserts identical rows.
    async fn differential(
        register: &dyn Fn(&SessionContext),
        target_partitions: usize,
        view: bool,
        sql: &str,
    ) -> Outcome {
        let stock_ctx = context(target_partitions, view, false);
        register(&stock_ctx);
        let stock = execute(&stock_ctx, sql).await;
        let ctx = context(target_partitions, view, true);
        register(&ctx);
        let fast = execute(&ctx, sql).await;
        assert_eq!(
            stock.rows, fast.rows,
            "results differ for {sql} (target_partitions={target_partitions}, view={view})\n\
             stock plan:\n{}\nrewritten plan:\n{}",
            stock.plan, fast.plan
        );
        assert!(
            !stock.plan.contains("ParquetDictAggExec"),
            "stock plan must not use the rule"
        );
        fast
    }

    fn ts(offset_ms: i64) -> String {
        let time = chrono::DateTime::from_timestamp_millis(BASE_TS + offset_ms).unwrap();
        format!("'{}'", time.naive_utc().format("%Y-%m-%dT%H:%M:%S%.3f"))
    }

    /// Queries the rule must rewrite.
    fn rewritten_queries() -> Vec<String> {
        vec![
            "SELECT app, count(*) AS hits FROM t WHERE level = 'error' GROUP BY app".into(),
            "SELECT count(*) AS hits FROM t WHERE app = 'a1' AND level = 'error'".into(),
            "SELECT count(*) FROM t WHERE level IS NULL".into(),
            "SELECT count(*) FROM t WHERE level IS NOT NULL AND app IS NULL".into(),
            "SELECT app, count(1) FROM t WHERE level IS NOT NULL GROUP BY app".into(),
            "SELECT level, count(*) FROM t GROUP BY level".into(),
            "SELECT count(*) FROM t".into(),
            "SELECT count(*) FROM t WHERE level != 'error'".into(),
            "SELECT level, count(*), count(1) FROM t WHERE app IN ('a1', 'a2', 'a3') GROUP BY level".into(),
            "SELECT count(*) FROM t WHERE app NOT IN ('a1', 'a2')".into(),
            "SELECT count(*) FROM t WHERE level = 'nope'".into(),
            "SELECT app, count(*) FROM t WHERE level = 'nope' GROUP BY app".into(),
            "SELECT app, count(*) FROM t WHERE level = 'error' AND n >= 3 AND n < 8 GROUP BY app".into(),
            "SELECT count(*) FROM t WHERE n = 4 AND level = 'warn'".into(),
            "SELECT count(*) FROM t WHERE n IS NULL".into(),
            "SELECT host, count(*) FROM t WHERE level = 'error' AND app = 'a7' GROUP BY host".into(),
            "SELECT count(*) FROM t WHERE host = 'host-00000005-' OR false".into(),
            format!(
                "SELECT app, count(*) AS hits FROM t WHERE level = 'error' AND p_timestamp >= {} AND p_timestamp < {} GROUP BY app",
                ts(1_234),
                ts(17_891)
            ),
            format!(
                "SELECT count(*) FROM t WHERE app = 'a3' AND level = 'error' AND p_timestamp > {} AND p_timestamp <= {}",
                ts(5_000),
                ts(30_000)
            ),
            format!("SELECT count(*) FROM t WHERE p_timestamp < {}", ts(-1)),
        ]
    }

    /// Queries the rule must leave alone; still checked against stock.
    fn untouched_queries() -> Vec<&'static str> {
        vec![
            "SELECT count(app) FROM t WHERE level = 'error'",
            "SELECT app, count(DISTINCT level) FROM t GROUP BY app",
            "SELECT count(*) FROM t WHERE level LIKE 'err%'",
            "SELECT count(*) FROM t WHERE level = 'error' OR app = 'a1'",
            "SELECT app, sum(n) FROM t GROUP BY app",
            "SELECT app, level, count(*) FROM t GROUP BY app, level",
            "SELECT n, count(*) FROM t GROUP BY n",
            "SELECT count(*) FILTER (WHERE level = 'error') FROM t",
            "SELECT upper(app), count(*) FROM t GROUP BY upper(app)",
        ]
    }

    fn table_register(table: Arc<TestTable>) -> impl Fn(&SessionContext) {
        move |ctx: &SessionContext| {
            ctx.register_table("t", Arc::clone(&table) as Arc<dyn TableProvider>)
                .unwrap();
        }
    }

    fn assert_rewritten(sql: &str, outcome: &Outcome) {
        assert!(
            outcome.plan.contains("ParquetDictAggExec"),
            "expected a rewrite for {sql}:\n{}",
            outcome.plan
        );
        assert_eq!(
            outcome.metrics.get("stock_fallbacks").copied().unwrap_or(0),
            0,
            "{sql} fell back to stock:\n{}",
            outcome.plan
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn matches_stock_on_every_layout_and_partitioning() {
        let dir = TempDir::new().unwrap();
        let layouts = [
            Layout::Default,
            Layout::V2,
            Layout::PlainLevel,
            Layout::Overflow,
            Layout::RequiredLevel,
            Layout::Evolved,
            Layout::Parseable,
        ];
        let mut files = Vec::new();
        for (i, layout) in layouts.iter().enumerate() {
            let data = rows(i as u64 + 1, 1_000 + 137 * i, i * 2_000);
            files.push(write_file(&dir, &format!("f{i}.parquet"), *layout, &data));
        }
        for view in [false, true] {
            // One file per layout on its own (post-drain shape) and all
            // together, each with and without staging (live shape).
            let mut tables = Vec::new();
            for (i, file) in files.iter().enumerate() {
                tables.push((format!("{:?}", layouts[i]), None, vec![vec![file.clone()]]));
            }
            let staging = batch(&table_schema(view), &rows(99, 500, 20_000));
            tables.push(("all".into(), None, vec![files.clone()]));
            tables.push((
                "staging+all".into(),
                Some(staging.clone()),
                vec![files.clone()],
            ));
            tables.push((
                "staging+segments".into(),
                Some(staging),
                vec![files[..3].to_vec(), files[3..].to_vec()],
            ));
            for (name, staging, segments) in tables {
                let table = Arc::new(TestTable {
                    schema: table_schema(view),
                    staging,
                    segments,
                });
                let register = table_register(Arc::clone(&table));
                for target_partitions in [1, 3, 8] {
                    for sql in rewritten_queries() {
                        let outcome = differential(&register, target_partitions, view, &sql).await;
                        assert_rewritten(&format!("{sql} [{name}]"), &outcome);
                    }
                    for sql in untouched_queries() {
                        let outcome = differential(&register, target_partitions, view, sql).await;
                        assert!(
                            !outcome.plan.contains("ParquetDictAggExec"),
                            "{sql} must not be rewritten:\n{}",
                            outcome.plan
                        );
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_union_keeps_staging_partials_and_final_merges() {
        let dir = TempDir::new().unwrap();
        let file = write_file(&dir, "f.parquet", Layout::Default, &rows(7, 2_000, 0));
        let staging = batch(&table_schema(true), &rows(8, 300, 5_000));
        let table = Arc::new(TestTable {
            schema: table_schema(true),
            staging: Some(staging),
            segments: vec![vec![file]],
        });
        let register = table_register(table);
        let sql = "SELECT app, count(*) AS hits FROM t WHERE level = 'error' GROUP BY app";
        let outcome = differential(&register, 4, true, sql).await;
        assert!(outcome.plan.contains("UnionExec"), "{}", outcome.plan);
        assert!(
            outcome.plan.contains("ParquetDictAggExec"),
            "{}",
            outcome.plan
        );
        assert!(
            outcome.plan.contains("MemoryExec")
                || outcome.plan.contains("DataSourceExec: partitions"),
            "{}",
            outcome.plan
        );
        assert!(outcome.plan.contains("mode=Final"), "{}", outcome.plan);
        assert!(outcome.plan.contains("mode=Partial"), "{}", outcome.plan);
        assert!(outcome.metrics["row_groups_dict"] > 0);
        assert_eq!(outcome.metrics["row_groups_arrow"], 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn byte_range_splits_count_every_row_group_once() {
        let dir = TempDir::new().unwrap();
        // One file with many row groups, split by DataFusion into byte ranges.
        let data = rows(3, 20_000, 0);
        write_file(&dir, "big.parquet", Layout::Default, &data);
        write_file(
            &dir,
            "small.parquet",
            Layout::Overflow,
            &rows(4, 3_000, 30_000),
        );
        let path = dir.path().to_string_lossy().into_owned();
        for target_partitions in [8, 32] {
            for view in [false, true] {
                let path = path.clone();
                let register = move |ctx: &SessionContext| {
                    let path = path.clone();
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(ctx.register_parquet(
                            "t",
                            &path,
                            ParquetReadOptions::default(),
                        ))
                    })
                    .unwrap();
                };
                let stock_ctx = context(target_partitions, view, false);
                register(&stock_ctx);
                let stock = execute(
                    &stock_ctx,
                    "SELECT app, count(*) FROM t WHERE level = 'error' GROUP BY app",
                )
                .await;
                assert!(
                    stock.plan.contains(".parquet:"),
                    "expected byte-range splits:\n{}",
                    stock.plan
                );
                for sql in rewritten_queries() {
                    let outcome = differential(&register, target_partitions, view, &sql).await;
                    // Exact file statistics answer an unfiltered count.
                    if sql != "SELECT count(*) FROM t" {
                        assert_rewritten(&sql, &outcome);
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn empty_results_follow_sql() {
        let dir = TempDir::new().unwrap();
        let file = write_file(&dir, "f.parquet", Layout::Default, &rows(5, 900, 0));
        let table = Arc::new(TestTable {
            schema: table_schema(true),
            staging: None,
            segments: vec![vec![file]],
        });
        let register = table_register(table);
        let count = differential(
            &register,
            4,
            true,
            "SELECT count(*) AS hits FROM t WHERE app = 'zzz' AND level = 'error'",
        )
        .await;
        assert_eq!(count.rows, vec!["| hits |", "| 0    |"]);
        assert_rewritten("count", &count);
        // Every row group is pruned by its dictionary alone.
        assert_eq!(count.metrics["row_groups_dict"], 0);
        assert!(count.metrics["row_groups_pruned"] > 0);
        let grouped = differential(
            &register,
            4,
            true,
            "SELECT app, count(*) AS hits FROM t WHERE level = 'nope' GROUP BY app",
        )
        .await;
        assert!(grouped.rows.is_empty(), "{:?}", grouped.rows);
        assert_rewritten("grouped", &grouped);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fallback_paths_are_exact() {
        let dir = TempDir::new().unwrap();
        let plain = write_file(
            &dir,
            "plain.parquet",
            Layout::PlainLevel,
            &rows(11, 1_500, 0),
        );
        let overflow = write_file(
            &dir,
            "overflow.parquet",
            Layout::Overflow,
            &rows(12, 1_500, 0),
        );
        let evolved = write_file(&dir, "evolved.parquet", Layout::Evolved, &rows(13, 700, 0));
        let dict = write_file(&dir, "dict.parquet", Layout::Default, &rows(14, 1_500, 0));
        let table = |files: Vec<(String, u64)>| {
            table_register(Arc::new(TestTable {
                schema: table_schema(true),
                staging: None,
                segments: vec![files],
            }))
        };

        // Non-dictionary `level` pages: row groups go through Arrow.
        let outcome = differential(
            &table(vec![plain]),
            4,
            true,
            "SELECT app, count(*) FROM t WHERE level = 'error' GROUP BY app",
        )
        .await;
        assert!(
            outcome.metrics["row_groups_arrow"] > 0,
            "{:?}",
            outcome.metrics
        );
        assert_eq!(outcome.metrics["row_groups_dict"], 0);

        // Dictionary overflow mid-chunk on the group column.
        let outcome = differential(
            &table(vec![overflow.clone()]),
            4,
            true,
            "SELECT host, count(*) FROM t WHERE level = 'error' GROUP BY host",
        )
        .await;
        assert!(
            outcome.metrics["row_groups_arrow"] > 0,
            "{:?}",
            outcome.metrics
        );
        // ... and on a filter column.
        let outcome = differential(
            &table(vec![overflow]),
            4,
            true,
            "SELECT count(*) FROM t WHERE host = 'host-00000005-0' OR host = 'x'",
        )
        .await;
        let _ = outcome;

        // Missing columns: `level = 'error'` never matches, `GROUP BY level`
        // is a NULL group.
        let outcome = differential(
            &table(vec![evolved.clone()]),
            4,
            true,
            "SELECT count(*) FROM t WHERE level = 'error'",
        )
        .await;
        assert_eq!(outcome.rows[1], "| 0        |");
        assert_rewritten("missing", &outcome);
        let outcome = differential(
            &table(vec![evolved.clone(), dict.clone()]),
            4,
            true,
            "SELECT level, count(*) FROM t WHERE app = 'a2' GROUP BY level",
        )
        .await;
        assert!(
            outcome.rows.iter().any(|r| r.starts_with("|       |")),
            "{:?}",
            outcome.rows
        );
        assert_rewritten("missing group", &outcome);

        // Pure dictionary file: no Arrow fallback at all.
        let outcome = differential(
            &table(vec![dict]),
            4,
            true,
            "SELECT app, count(*) FROM t WHERE level = 'error' GROUP BY app",
        )
        .await;
        assert!(outcome.metrics["row_groups_dict"] > 0);
        assert_eq!(outcome.metrics["row_groups_arrow"], 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unexpected_file_types_run_the_stock_aggregate() {
        let dir = TempDir::new().unwrap();
        let int_level = write_file(&dir, "int.parquet", Layout::LevelAsInt, &rows(21, 800, 0));
        let dict = write_file(&dir, "dict.parquet", Layout::Default, &rows(22, 800, 0));
        let register = table_register(Arc::new(TestTable {
            schema: table_schema(false),
            staging: None,
            segments: vec![vec![int_level, dict]],
        }));
        let outcome = differential(
            &register,
            4,
            false,
            "SELECT app, count(*) FROM t WHERE level != 'error' GROUP BY app",
        )
        .await;
        assert!(outcome.plan.contains("ParquetDictAggExec"));
        assert_eq!(outcome.metrics["stock_fallbacks"], 1);
    }

    /// Staging plus interior/boundary Parquet branches built by Parseable's
    /// own scan builder (with or without the small-file cache reader).
    #[derive(Debug)]
    struct ParseableLikeTable {
        schema: SchemaRef,
        staging: RecordBatch,
        interior: Vec<(String, u64)>,
        boundary: Vec<(String, u64)>,
        cache: (usize, usize, bool),
    }

    #[async_trait::async_trait]
    impl TableProvider for ParseableLikeTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        async fn scan(
            &self,
            state: &dyn Session,
            projection: Option<&Vec<usize>>,
            filters: &[Expr],
            limit: Option<usize>,
        ) -> Result<Arc<dyn ExecutionPlan>> {
            use crate::query::stream_schema_provider::exact_source_filters;
            let schema = Arc::clone(&self.schema);
            let mut children: Vec<Arc<dyn ExecutionPlan>> = Vec::new();
            let memory: Arc<dyn ExecutionPlan> = MemorySourceConfig::try_new_exec(
                &[vec![self.staging.clone()]],
                Arc::clone(&schema),
                None,
            )?;
            children.push(
                match exact_source_filters(filters).into_iter().reduce(Expr::and) {
                    Some(expr) => Arc::new(
                        FilterExecBuilder::new(
                            state.create_physical_expr(expr, &schema.clone().to_dfschema()?)?,
                            memory,
                        )
                        .apply_projection(projection.cloned())?
                        .build()?,
                    ),
                    None => MemorySourceConfig::try_new_exec(
                        &[vec![self.staging.clone()]],
                        Arc::clone(&schema),
                        projection.cloned(),
                    )?,
                },
            );
            let target = state.config_options().execution.target_partitions;
            for (files, filters) in [(&self.interior, &[][..]), (&self.boundary, filters)] {
                let mut groups = vec![Vec::new(); target.min(files.len()).max(1)];
                for (i, (path, size)) in files.iter().enumerate() {
                    let n = groups.len();
                    groups[i % n].push(PartitionedFile::new(path.clone(), *size));
                }
                children.push(
                    crate::query::stream_schema_provider::parquet_scan_plan_with_cache_options(
                        Arc::clone(&schema),
                        ObjectStoreUrl::local_filesystem(),
                        groups,
                        datafusion::common::Statistics::new_unknown(&schema),
                        projection,
                        filters,
                        limit,
                        state,
                        64,
                        self.cache,
                    )
                    .await?,
                );
            }
            UnionExec::try_new(children)
        }

        fn supports_filters_pushdown(
            &self,
            filters: &[&Expr],
        ) -> Result<Vec<TableProviderFilterPushDown>> {
            Ok(filters
                .iter()
                .map(|f| {
                    if crate::query::stream_schema_provider::expr_in_boundary(f) {
                        TableProviderFilterPushDown::Exact
                    } else {
                        TableProviderFilterPushDown::Inexact
                    }
                })
                .collect())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parseable_scan_builder_plans_are_rewritten() {
        let dir = TempDir::new().unwrap();
        // Interior rows lie in [0 s, 20 s); boundary rows in [15 s, 45 s).
        let interior = vec![
            write_file(&dir, "i0.parquet", Layout::Default, &rows(31, 1_000, 0)),
            write_file(&dir, "i1.parquet", Layout::V2, &rows(32, 1_000, 1_000)),
        ];
        let boundary = vec![
            write_file(&dir, "b0.parquet", Layout::Default, &rows(33, 1_500, 1_500)),
            write_file(
                &dir,
                "b1.parquet",
                Layout::Overflow,
                &rows(34, 1_500, 3_000),
            ),
        ];
        for view in [false, true] {
            for cache in [(0, 0, false), (7, 64 << 20, true)] {
                let table = Arc::new(ParseableLikeTable {
                    schema: table_schema(view),
                    staging: batch(&table_schema(view), &rows(35, 400, 4_000)),
                    interior: interior.clone(),
                    boundary: boundary.clone(),
                    cache,
                });
                let register = table_register_dyn(table);
                let window = format!("p_timestamp >= {} AND p_timestamp < {}", ts(0), ts(25_000));
                for sql in [
                    format!(
                        "SELECT app, count(*) AS hits FROM t WHERE level = 'error' AND {window} GROUP BY app"
                    ),
                    format!(
                        "SELECT count(*) AS hits FROM t WHERE app = 'a1' AND level = 'error' AND {window}"
                    ),
                    "SELECT app, count(*) AS hits FROM t WHERE level = 'error' GROUP BY app"
                        .to_string(),
                    "SELECT count(*) AS hits FROM t WHERE app = 'a1' AND level = 'error'"
                        .to_string(),
                ] {
                    for target_partitions in [1, 4] {
                        let outcome = differential(&register, target_partitions, view, &sql).await;
                        assert_rewritten(&sql, &outcome);
                        assert_eq!(
                            outcome.metrics["execs"], 2,
                            "both Parquet branches are rewritten:\n{}",
                            outcome.plan
                        );
                    }
                }
            }
        }
    }

    fn table_register_dyn(table: Arc<dyn TableProvider>) -> impl Fn(&SessionContext) {
        move |ctx: &SessionContext| {
            ctx.register_table("t", Arc::clone(&table)).unwrap();
        }
    }

    /// Mirrors `Stream::parquet_writer_props` for an unclustered stream.
    fn parseable_writer_props() -> WriterProperties {
        use parquet::basic::{Compression, Encoding, ZstdLevel};
        let mut props = WriterProperties::builder()
            .set_writer_version(WriterVersion::PARQUET_1_0)
            .set_dictionary_page_size_limit(256 * 1024)
            .set_max_row_group_row_count(Some(262_144))
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .set_column_encoding(
                ColumnPath::from("p_timestamp"),
                Encoding::DELTA_BINARY_PACKED,
            );
        for column in ["app", "level", "host", "message"] {
            props = props
                .set_column_encoding(ColumnPath::from(column), Encoding::DELTA_LENGTH_BYTE_ARRAY);
        }
        props.build()
    }

    /// Release-mode timing of the two dashboard queries, stock vs. rule.
    /// `DICT_AGG_BENCH_ROWS` (default 10M) rows in 1M-row files written with
    /// Parseable's writer settings (256K-row row groups, ZSTD). Run with
    /// `cargo test --release --lib query::dict_agg::tests::bench -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn bench_dashboard_queries() {
        let total: usize = std::env::var("DICT_AGG_BENCH_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000_000);
        let temp = TempDir::new().unwrap();
        // `DICT_AGG_BENCH_DIR` keeps (and reuses) the generated files.
        let dir_path = std::env::var("DICT_AGG_BENCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| temp.path().to_path_buf());
        std::fs::create_dir_all(&dir_path).unwrap();
        let reuse = std::fs::read_dir(&dir_path).unwrap().next().is_some();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("app", DataType::Utf8, true),
            Field::new("level", DataType::Utf8, true),
            Field::new("host", DataType::Utf8, true),
            Field::new("message", DataType::Utf8, true),
            Field::new("latency_ms", DataType::Int64, true),
            Field::new("status", DataType::Int64, true),
        ]));
        let file_rows = 1_000_000;
        let mut start = 0;
        let mut index = 0;
        while !reuse && start < total {
            let count = file_rows.min(total - start);
            let path = dir_path.join(format!("p{index}.parquet"));
            let mut writer = ArrowWriter::try_new(
                File::create(&path).unwrap(),
                Arc::clone(&schema),
                Some(parseable_writer_props()),
            )
            .unwrap();
            let mut state = index as u64 * 7919 + 1;
            for chunk_start in (start..start + count).step_by(8192) {
                let n = 8192.min(start + count - chunk_start);
                let mut next = || {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    state >> 33
                };
                let mut app = Vec::with_capacity(n);
                let mut level = Vec::with_capacity(n);
                let mut host = Vec::with_capacity(n);
                let mut message = Vec::with_capacity(n);
                let mut latency = Vec::with_capacity(n);
                let mut status = Vec::with_capacity(n);
                for i in 0..n {
                    let r = next();
                    app.push((r % 50 != 0).then(|| format!("app-{}", r % 40)));
                    level.push(Some(
                        ["error", "warn", "info", "debug", "trace"][(r >> 8) as usize % 5],
                    ));
                    host.push(Some(format!("host-{}", (r >> 16) % 500)));
                    message.push(Some(format!(
                        "request {} finished with code {}",
                        chunk_start + i,
                        r % 600
                    )));
                    latency.push(Some((r % 5000) as i64));
                    status.push(Some([200i64, 200, 200, 404, 500][(r >> 20) as usize % 5]));
                }
                let ts = (chunk_start..chunk_start + n)
                    .map(|i| BASE_TS + i as i64)
                    .collect::<Vec<_>>();
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(TimestampMillisecondArray::from(ts)),
                        Arc::new(StringArray::from(app)),
                        Arc::new(StringArray::from(level)),
                        Arc::new(StringArray::from(host)),
                        Arc::new(StringArray::from(message)),
                        Arc::new(Int64Array::from(latency)),
                        Arc::new(Int64Array::from(status)),
                    ],
                )
                .unwrap();
                writer.write(&batch).unwrap();
            }
            writer.close().unwrap();
            start += count;
            index += 1;
        }
        let path = dir_path.to_string_lossy().into_owned();
        // `DICT_AGG_BENCH_MODE=dict` times only the rewritten plan.
        let modes: Vec<bool> = match std::env::var("DICT_AGG_BENCH_MODE").as_deref() {
            Ok("dict") => vec![true],
            _ => vec![false, true],
        };
        let cores = num_cpus::get();
        let queries = [
            (
                "count_all_overhead",
                "SELECT count(*) AS hits FROM t WHERE p_timestamp IS NOT NULL",
            ),
            (
                "level_only",
                "SELECT count(*) AS hits FROM t WHERE level = 'error'",
            ),
            (
                "errors_by_app",
                "SELECT app, count(*) AS hits FROM t WHERE level = 'error' GROUP BY app",
            ),
            (
                "app_errors",
                "SELECT count(*) AS hits FROM t WHERE app = 'app-7' AND level = 'error'",
            ),
        ];
        let only = std::env::var("DICT_AGG_BENCH_ONLY").ok();
        for (name, sql) in queries {
            if only.as_deref().is_some_and(|only| only != name) {
                continue;
            }
            let mut results = Vec::new();
            for &rule in &modes {
                let ctx = context(cores, true, rule);
                ctx.register_parquet("t", &path, ParquetReadOptions::default())
                    .await
                    .unwrap();
                let mut best = std::time::Duration::MAX;
                let mut rows = Vec::new();
                let iterations = std::env::var("DICT_AGG_BENCH_ITERS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(7);
                for _ in 0..iterations {
                    let started = std::time::Instant::now();
                    let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
                    best = best.min(started.elapsed());
                    let text = pretty_format_batches(&batches).unwrap().to_string();
                    let mut lines = text.lines().map(str::to_string).collect::<Vec<_>>();
                    lines.sort();
                    rows = lines;
                }
                results.push((best, rows));
            }
            if results.len() == 1 {
                println!("BENCH {name}: dict={:?}", results[0].0);
                continue;
            }
            assert_eq!(results[0].1, results[1].1, "{name} differs");
            println!(
                "BENCH {name}: rows={total} files={index} cores={cores} stock={:?} dict={:?} speedup={:.1}x",
                results[0].0,
                results[1].0,
                results[0].0.as_secs_f64() / results[1].0.as_secs_f64()
            );
        }
    }

    #[test]
    fn rle_decoder_handles_runs_and_bit_packing() {
        // RLE run of 5 x value 3 (bit width 2), then one bit-packed group of
        // 8 values [0, 1, 2, 3, 0, 1, 2, 3].
        let mut data = vec![5 << 1, 3];
        data.push((1 << 1) | 1);
        data.extend_from_slice(&[0b1110_0100, 0b1110_0100]);
        let mut rle = Rle::new(Bytes::from(data), 2);
        let mut out = vec![0u32; 13];
        rle.get_batch(&mut out[..4]).unwrap();
        rle.get_batch(&mut out[4..]).unwrap();
        assert_eq!(out, vec![3, 3, 3, 3, 3, 0, 1, 2, 3, 0, 1, 2, 3]);
        assert!(rle.get_batch(&mut [0u32; 1]).is_err());
    }

    #[test]
    fn bit_packed_runs_decode_at_every_width_and_alignment() {
        for width in 1..=20u32 {
            let values = (0..203u32)
                .map(|i| i.wrapping_mul(2_654_435_761) & ((1u64 << width) - 1) as u32)
                .collect::<Vec<_>>();
            // One bit-packed run of ceil(203 / 8) groups.
            let groups = values.len().div_ceil(8);
            let mut data = Vec::new();
            let mut header = ((groups as u64) << 1) | 1;
            loop {
                let byte = (header & 0x7f) as u8;
                header >>= 7;
                if header == 0 {
                    data.push(byte);
                    break;
                }
                data.push(byte | 0x80);
            }
            let mut packed = vec![0u8; groups * width as usize];
            for (i, &value) in values.iter().enumerate() {
                for b in 0..width as usize {
                    if value >> b & 1 == 1 {
                        let bit = i * width as usize + b;
                        packed[bit / 8] |= 1 << (bit % 8);
                    }
                }
            }
            data.extend_from_slice(&packed);
            let data_copy = data.clone();
            let mut rle = Rle::new(Bytes::from(data), width);
            let mut out = vec![0u32; values.len()];
            let mut at = 0;
            for step in [3, 13, 8, 64, 1, 7].into_iter().cycle() {
                let n = step.min(values.len() - at);
                rle.get_batch(&mut out[at..at + n]).unwrap();
                at += n;
                if at == values.len() {
                    break;
                }
            }
            assert_eq!(out, values, "width {width}");
            // Skipping and single-value reads agree with batch decoding.
            let mut rle = Rle::new(Bytes::from(data_copy), width);
            let mut at = 0;
            for (step, skip) in [(1, 0), (0, 5), (1, 13), (1, 1), (0, 64)]
                .into_iter()
                .cycle()
            {
                if at + skip >= values.len() {
                    break;
                }
                rle.skip(skip).unwrap();
                at += skip;
                if step == 1 {
                    assert_eq!(
                        rle.next_value().unwrap(),
                        values[at],
                        "width {width} at {at}"
                    );
                    at += 1;
                }
            }
        }
    }

    #[test]
    fn predicate_semantics_follow_three_valued_logic() {
        let col = |preds: Vec<Pred>| NeededCol {
            name: "c".into(),
            kind: ColKind::Str,
            target_type: DataType::Utf8,
            nullable: true,
            preds,
        };
        let eq = col(vec![Pred::Cmp(CmpOp::Eq, Lit::Str(b"x".to_vec()))]);
        assert!(eq.pass_str(Some(b"x")) && !eq.pass_str(Some(b"y")) && !eq.pass_null());
        let ne = col(vec![Pred::Cmp(CmpOp::NotEq, Lit::Str(b"x".to_vec()))]);
        assert!(!ne.pass_str(Some(b"x")) && ne.pass_str(Some(b"y")) && !ne.pass_null());
        let not_in_null = col(vec![Pred::In {
            lits: vec![Lit::Str(b"x".to_vec())],
            negated: true,
            has_null: true,
        }]);
        assert!(!not_in_null.pass_str(Some(b"y")) && !not_in_null.pass_null());
        assert!(col(vec![Pred::IsNull]).pass_null());
        let range = Pred::Cmp(CmpOp::GtEq, Lit::Int(10));
        assert_eq!(range.int_range_verdict(10, 20), Some(true));
        assert_eq!(range.int_range_verdict(0, 9), Some(false));
        assert_eq!(range.int_range_verdict(5, 15), None);
        assert_eq!(Pred::IsNull.int_range_verdict(0, 1), Some(false));
    }
}
