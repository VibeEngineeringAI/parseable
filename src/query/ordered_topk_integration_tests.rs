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

//! `ProgressiveTopKRule` over staging sources built by the server's own
//! planner (`stream_schema_provider::staging_execution_plans`).

use std::sync::Arc;

use arrow_array::{Int64Array, StringArray, TimestampMillisecondArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::common::stats::Precision;
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{ColumnStatistics, ScalarValue, Statistics};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::union::UnionExec;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use parquet::arrow::ArrowWriter;
use parseable_query_core::ordered_topk::ProgressiveTopKExec;
use parseable_query_core::ordered_topk::test_support::{
    prepare_unit, rewrite_topk, staging_unit_plans,
};
use tempfile::TempDir;

use crate::event::DEFAULT_TIMESTAMP_KEY;

/// Mirrors the options `Query::create_session_state` sets.
fn session_config(target_partitions: usize) -> SessionConfig {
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
    options.execution.parquet.schema_force_view_types = true;
    options.execution.enable_file_stream_work_stealing = true;
    options.optimizer.repartition_file_scans = true;
    options.optimizer.enable_dynamic_filter_pushdown = true;
    options.optimizer.enable_topk_aggregation = true;
    options.optimizer.enable_topk_repartition = true;
    options.optimizer.enable_sort_pushdown = true;
    config
}

fn ts(value: i64) -> ScalarValue {
    ScalarValue::TimestampMillisecond(Some(value), None)
}

fn staging_batch(times: &[Option<i64>], first_id: i64) -> RecordBatch {
    let ts_type = DataType::Timestamp(TimeUnit::Millisecond, None);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(DEFAULT_TIMESTAMP_KEY, ts_type.clone(), true),
        Field::new("event_time", ts_type, true),
        Field::new("payload", DataType::Int64, false),
        Field::new("message", DataType::Utf8, false),
    ]));
    let ids = first_id..first_id + times.len() as i64;
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from_iter_values(ids.clone())),
            Arc::new(TimestampMillisecondArray::from(times.to_vec())),
            Arc::new(TimestampMillisecondArray::from_iter_values(ids.clone())),
            Arc::new(Int64Array::from_iter_values(ids.clone().map(|id| 3 * id))),
            Arc::new(StringArray::from_iter_values(
                ids.map(|id| format!("log {id}")),
            )),
        ],
    )
    .unwrap()
}

fn staging_captures(
    dir: &TempDir,
    batches: &[RecordBatch],
) -> [(&'static str, crate::parseable::StagingCapture); 3] {
    use crate::parseable::staging::writer::{MemWriter, Writer};
    use crate::parseable::{StagingCapture, StagingDiskSource, StagingMemoryBudget};
    use crate::utils::time::TimeRange;

    let mut writer = Writer {
        mem: Some(MemWriter::with_budget(StagingMemoryBudget::new(0))),
        disk: Default::default(),
    };
    let range =
        TimeRange::granularity_range(chrono::Utc::now(), crate::OBJECT_STORE_DATA_GRANULARITY);
    for batch in batches {
        writer
            .push_disk_and_memory(
                "test.arrows",
                "k",
                batch,
                dir.path().join("test.arrows"),
                range.clone(),
            )
            .unwrap();
    }
    let indexed = writer.capture(&batches[0].schema()).unwrap();
    let file = &indexed.disk[0];
    let unindexed =
        StagingDiskSource::open_first(&[file.path()], file.start(), file.len()).unwrap();
    [
        (
            "memory",
            StagingCapture {
                memory: batches.to_vec(),
                disk: vec![],
            },
        ),
        ("indexed", indexed),
        (
            "unindexed",
            StagingCapture {
                memory: vec![],
                disk: vec![unindexed],
            },
        ),
    ]
}

#[tokio::test]
async fn staging_certification_respects_inclusive_and_exclusive_bounds_before_the_epoch() {
    use crate::parseable::StagingCapture;
    use crate::query::stream_schema_provider::staging_execution_plans;
    use datafusion::prelude::{col, lit};

    let ctx = SessionContext::new();
    let batch = staging_batch(&[Some(-2), Some(-1)], 0);
    for (predicate, inside) in [
        (col(DEFAULT_TIMESTAMP_KEY).gt_eq(lit(ts(-2))), true),
        (col(DEFAULT_TIMESTAMP_KEY).gt_eq(lit(ts(-1))), false),
        (col(DEFAULT_TIMESTAMP_KEY).gt(lit(ts(-2))), false),
        (col(DEFAULT_TIMESTAMP_KEY).lt(lit(ts(0))), true),
        (col(DEFAULT_TIMESTAMP_KEY).lt_eq(lit(ts(-2))), false),
        (col(DEFAULT_TIMESTAMP_KEY).eq(lit(ts(-2))), false),
    ] {
        let mut plans = Vec::new();
        staging_execution_plans(
            &batch.schema(),
            &mut plans,
            None,
            std::slice::from_ref(&predicate),
            None,
            &ctx.state(),
            (
                StagingCapture {
                    memory: vec![batch.clone()],
                    disk: vec![],
                },
                vec![],
            ),
            64,
            None,
        )
        .await
        .unwrap();
        assert_eq!(!plans[0].is::<FilterExec>(), inside, "{predicate}");
    }
}

#[tokio::test]
async fn staging_topk_matches_vanilla_for_time_bounds_nulls_and_ties() {
    use crate::query::stream_schema_provider::staging_execution_plans;
    use datafusion::datasource::MemTable;
    use datafusion::prelude::{col, lit};

    let dir = TempDir::new().unwrap();
    // The first and last timestamp in a batch can agree despite a backdated
    // or NULL row between them. Each source uses the same projected schema.
    let mut files = Vec::new();
    let mut persisted = Vec::new();
    for i in 0..6 {
        let time = 10 + i;
        let batch = staging_batch(&[Some(time)], i);
        let path = dir.path().join(format!("{i}.parquet"));
        let mut writer =
            ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), batch.schema(), None)
                .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let mut stats = Statistics::new_unknown(&batch.schema());
        stats.column_statistics[1] = ColumnStatistics {
            min_value: Precision::Exact(ts(time)),
            max_value: Precision::Exact(ts(time)),
            null_count: Precision::Exact(0),
            ..ColumnStatistics::new_unknown()
        };
        files.push(
            PartitionedFile::new(path.to_str().unwrap(), path.metadata().unwrap().len())
                .with_statistics(Arc::new(stats)),
        );
        persisted.push(batch);
    }

    for (middle, custom, residual, expect_time_filter) in [
        (Some(12), false, false, false), // strictly interior
        (Some(10), false, false, false), // inclusive start
        (Some(9), false, false, true),   // crosses start
        (Some(20), false, false, true),  // exclusive end
        (None, false, false, true),      // no non-NULL certificate
        (Some(12), true, true, true),    // custom partition
        (Some(12), false, true, false),  // independent residual
    ] {
        let ctx = SessionContext::new_with_config(session_config(1));
        let batch = staging_batch(&[Some(18), middle, Some(18), Some(15), Some(18)], 100);
        let staged = vec![batch.slice(0, 3), batch.slice(3, 1), batch.slice(4, 1)];
        let schema = batch.schema();
        let raw = persisted.iter().chain(&staged).cloned().collect();
        ctx.register_table(
            "raw",
            Arc::new(MemTable::try_new(schema.clone(), vec![raw]).unwrap()),
        )
        .unwrap();
        let mut filters = vec![
            col(DEFAULT_TIMESTAMP_KEY).gt_eq(lit(ts(10))),
            col(DEFAULT_TIMESTAMP_KEY).lt(lit(ts(20))),
        ];
        let mut predicate =
            "p_timestamp >= to_timestamp_millis(10) AND p_timestamp < to_timestamp_millis(20)"
                .to_owned();
        if residual {
            filters.push(col("event_time").lt(lit(ts(104))));
            predicate.push_str(" AND event_time < to_timestamp_millis(104)");
        }
        let ipc_dir = TempDir::new().unwrap();
        for (source, capture) in staging_captures(&ipc_dir, &staged) {
            let mut sources = Vec::new();
            let projection = vec![3, 1, 0, 4]; // residual event_time is filter-only
            staging_execution_plans(
                &schema,
                &mut sources,
                Some(&projection),
                &filters,
                None,
                &ctx.state(),
                (capture, files.clone()),
                64,
                custom.then_some("event_time"),
            )
            .await
            .unwrap();
            let order = LexOrdering::new([
                PhysicalSortExpr::new_default(Arc::new(Column::new(DEFAULT_TIMESTAMP_KEY, 1)))
                    .desc(),
                PhysicalSortExpr::new_default(Arc::new(Column::new("id", 2))).desc(),
            ])
            .unwrap();
            let union = UnionExec::try_new(sources).unwrap();
            for fetch in [2, 4, 8] {
                let sort: Arc<dyn ExecutionPlan> = Arc::new(
                    SortExec::new(order.clone(), Arc::clone(&union)).with_fetch(Some(fetch)),
                );
                let plan = rewrite_topk(&sort, 1).unwrap().expect("mixed TopK");
                let exec = plan.downcast_ref::<ProgressiveTopKExec>().unwrap();
                let staging_units = staging_unit_plans(exec);
                let n_units = staging_units.len();
                assert_eq!(n_units, if source == "indexed" { 2 } else { 1 });
                let mut time_filters = 0;
                for unit in staging_units {
                    let prepared = prepare_unit(&unit).unwrap();
                    let mut predicates = Vec::new();
                    prepared
                        .apply(|node| {
                            if let Some(filter) = node.downcast_ref::<FilterExec>() {
                                assert_eq!(filter.batch_size(), 1);
                                predicates.push(filter.predicate().to_string());
                            }
                            Ok(TreeNodeRecursion::Continue)
                        })
                        .unwrap();
                    let predicates = predicates.join(" AND ");
                    time_filters += usize::from(predicates.contains(DEFAULT_TIMESTAMP_KEY));
                    assert_eq!(predicates.contains("event_time"), residual);
                    if source == "memory" && expect_time_filter && !residual && fetch == 2 {
                        let filtered = collect(prepared, ctx.task_ctx()).await.unwrap();
                        assert_eq!(filtered.len(), 3, "surviving input batches pass through");
                        assert!(
                            filtered[1].column(0).to_data().buffers()[0]
                                .ptr_eq(&staged[1].column(3).to_data().buffers()[0])
                        );
                    }
                }
                let expected_filters = if source == "unindexed" || custom {
                    n_units
                } else {
                    usize::from(expect_time_filter)
                };
                assert_eq!(
                    time_filters, expected_filters,
                    "{source} {middle:?} custom={custom}"
                );
                let sql = format!(
                    "SELECT payload, p_timestamp, id, message FROM raw WHERE {predicate} ORDER BY p_timestamp DESC, id DESC LIMIT {fetch}"
                );
                let expected = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
                let actual = collect(Arc::clone(&plan), ctx.task_ctx()).await.unwrap();
                assert_eq!(
                    pretty_format_batches(&actual).unwrap().to_string(),
                    pretty_format_batches(&expected).unwrap().to_string(),
                    "{sql}"
                );
                if fetch == 2 {
                    assert_eq!(
                        exec.metrics()
                            .unwrap()
                            .sum_by_name("units_pruned")
                            .unwrap()
                            .as_usize(),
                        6
                    );
                }
            }
        }
    }
}
