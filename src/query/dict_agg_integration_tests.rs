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

//! `ParquetDictAggRule` over plans built by the server's own scan builder
//! (`stream_schema_provider`), with and without the small-file cache reader.

use std::sync::Arc;

use datafusion::arrow::datatypes::SchemaRef;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::{Result, ToDFSchema};
use datafusion::datasource::TableType;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::filter::FilterExecBuilder;
use datafusion::physical_plan::union::UnionExec;
use parseable_query_core::dict_agg::test_fixtures::{
    Layout, assert_rewritten, batch, differential, rows, table_register_dyn, table_schema, ts,
    write_file,
};
use tempfile::TempDir;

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
                "SELECT count(*) AS hits FROM t WHERE app = 'a1' AND level = 'error'".to_string(),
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
