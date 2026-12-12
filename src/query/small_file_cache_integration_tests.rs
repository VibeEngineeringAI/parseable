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

//! Small-file cache tests that need the server: `LocalFS` invalidation,
//! `MetricLayer` request accounting, request contexts, CLI options, the
//! query-memory budget wrapper and soft-pressure relief.

use bytes::Bytes;
use datafusion::{
    datasource::{listing::PartitionedFile, physical_plan::parquet::ParquetFileMetrics},
    physical_plan::metrics::ExecutionPlanMetricsSet,
};
use object_store::{GetOptions, GetRange, ObjectStore, path::Path};
use parquet::{
    arrow::arrow_reader::ArrowReaderOptions,
    file::metadata::{PageIndexPolicy, ParquetMetaDataReader},
};
use std::{
    path::Path as FsPath,
    sync::{Arc, LazyLock, atomic::Ordering},
};

use parseable_query_core::small_file_cache::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StorageMetricWindow, metrics_layer::MetricLayer};
    use object_store::{ObjectStoreExt, memory::InMemory};

    #[tokio::test]
    async fn hit_miss_overwrite_delete_recreate_and_store_isolation() {
        let store: Arc<dyn ObjectStore> =
            Arc::new(MetricLayer::new(InMemory::new(), "small-cache-test"));
        let cache = ShardedCache::default();
        let path = Path::from("tenant/stream/file.parquet");
        store
            .put(&path, Bytes::from_static(b"old").into())
            .await
            .unwrap();
        let window = StorageMetricWindow::start("small-cache-test");
        assert_eq!(
            load(&cache, 1, &store, &path, "", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "old"
        );
        assert_eq!(
            load(&cache, 1, &store, &path, "", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "old"
        );
        assert_eq!(window.delta().get_requests, 2, "one validation per reader");
        assert_eq!(window.delta().read_bytes, 3);
        assert_eq!(window.delta().not_modified_requests, 1);
        assert_eq!(window.delta().non_2xx_requests, 0);
        assert_eq!(
            crate::metrics::STORAGE_REQUEST_RESPONSE_TIME
                .with_label_values(&["small-cache-test", "GET", "304"])
                .get_sample_count(),
            1
        );
        assert_eq!(cache.len(), 1);
        store
            .put(&path, Bytes::from_static(b"new").into())
            .await
            .unwrap();
        assert_eq!(
            load(&cache, 1, &store, &path, "", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "new"
        );
        store.delete(&path).await.unwrap();
        assert!(load(&cache, 1, &store, &path, "", MAX_BYTES).await.is_err());
        assert!(cache.is_empty());
        store
            .put(&path, Bytes::from_static(b"reborn").into())
            .await
            .unwrap();
        assert_eq!(
            load(&cache, 1, &store, &path, "", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "reborn"
        );
        let other: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        other
            .put(&path, Bytes::from_static(b"separate").into())
            .await
            .unwrap();
        assert_eq!(
            load(&cache, 1, &other, &path, "s3://other/", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "separate"
        );
        assert_eq!(
            load(&cache, 1, &store, &path, "s3://original/", MAX_BYTES)
                .await
                .unwrap()
                .1
                .unwrap(),
            "reborn"
        );
        other.delete(&path).await.unwrap();
        assert!(load(&cache, 2, &other, &path, "", MAX_BYTES).await.is_err());
        store
            .put(&path, Bytes::from(vec![0; MAX_FILE as usize + 1]).into())
            .await
            .unwrap();
        assert!(
            load(&cache, 1, &store, &path, "", MAX_BYTES)
                .await
                .unwrap()
                .1
                .is_none()
        );
        assert!(cache.remove(1, &path).is_none());
    }

    #[tokio::test]
    async fn concurrent_readers_share_validation_but_new_requests_do_not() {
        use object_store::throttle::{ThrottleConfig, ThrottledStore};
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(
            ThrottledStore::new(
                InMemory::new(),
                ThrottleConfig {
                    wait_get_per_call: std::time::Duration::from_millis(10),
                    ..Default::default()
                },
            ),
            "request-cache-concurrent",
        ));
        let path = Path::from("concurrent/file.parquet");
        store
            .put(&path, Bytes::from_static(b"first").into())
            .await
            .unwrap();
        for request in 0..2 {
            let view = RequestView::default();
            let window = StorageMetricWindow::start("request-cache-concurrent");
            let readers =
                (0..32).map(|_| load_for_scan(&view, 99882, &store, &path, "", MAX_BYTES));
            for result in futures_util::future::join_all(readers).await {
                assert_eq!(
                    result.unwrap().1.unwrap(),
                    if request == 0 { "first" } else { "second" }
                );
            }
            assert_eq!(window.delta().get_requests, 1);
            store
                .put(&path, Bytes::from_static(b"second").into())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn request_context_keeps_catalog_and_isolates_validation_views() {
        let shared = datafusion::prelude::SessionContext::new();
        shared
            .register_table(
                "sentinel",
                Arc::new(datafusion::datasource::empty::EmptyTable::new(Arc::new(
                    arrow_schema::Schema::empty(),
                ))),
            )
            .unwrap();
        let first = super::super::request_context_with(shared.state(), false);
        let second = super::super::request_context_with(shared.state(), false);
        assert!(!Arc::ptr_eq(
            &first
                .state()
                .config()
                .get_extension::<RequestView>()
                .unwrap(),
            &second
                .state()
                .config()
                .get_extension::<RequestView>()
                .unwrap()
        ));
        assert!(
            shared
                .state()
                .config()
                .get_extension::<RequestView>()
                .is_none()
        );
        for context in [&shared, &first, &second] {
            assert!(context.table("sentinel").await.is_ok());
        }
    }

    #[test]
    fn cache_boolean_matches_existing_boolean_options() {
        use clap::Parser;
        for value in ["true", "false", "1", "0", "yes", "no", "TRUE", "FALSE"] {
            let cache = crate::cli::Cli::try_parse_from([
                "parseable",
                "local-store",
                "target/cache-cli-test",
                "--small-file-cache-enabled",
                value,
            ]);
            let existing = crate::cli::Cli::try_parse_from([
                "parseable",
                "local-store",
                "target/cache-cli-test",
                "--dashboard-agent-writes",
                value,
            ]);
            assert_eq!(cache.is_ok(), existing.is_ok(), "{value}");
            assert_eq!(cache.is_ok(), matches!(value, "true" | "false"));
        }
    }
}

#[cfg(test)]
mod measurement {
    use super::*;
    use crate::{
        promql::{self, QueryPlan, Sample, Series},
        storage::{StorageMetricWindow, metrics_layer::MetricLayer},
    };
    use arrow_array::{Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
    use datafusion::{
        catalog::Session,
        datasource::TableProvider,
        execution::object_store::ObjectStoreUrl,
        logical_expr::TableType,
        physical_plan::ExecutionPlan,
        prelude::{Expr, SessionConfig, SessionContext},
    };
    use object_store::ObjectStoreExt;
    use parquet::arrow::ArrowWriter;

    fn metric_writer(schema: &Schema) -> parquet::file::properties::WriterProperties {
        use crate::{
            cli::{Cli, StorageOptions},
            event::format::{LogSource, LogSourceEntry},
            metadata::LogStreamMetadata,
            parseable::Stream,
        };
        use clap::Parser;
        let StorageOptions::Local(args) =
            Cli::try_parse_from(["parseable", "local-store", "target/cache-fixture-store"])
                .unwrap()
                .storage
        else {
            unreachable!()
        };
        let stream = Stream::new(
            Arc::new(args.options),
            "cache-fixture",
            LogStreamMetadata {
                log_source: vec![LogSourceEntry::new(
                    LogSource::OtelMetrics,
                    Default::default(),
                )],
                ..Default::default()
            },
            None,
            &None,
        );
        stream.parquet_writer_props(schema, None, None, false)
    }

    /// Synthetic historical minute partitions, using the ingest writer and manifest
    /// builder. Publish before starting the isolated server; normal OTLP ingestion
    /// can then populate its staging window without waiting 390 wall-clock minutes.
    #[tokio::test]
    #[ignore = "publishes an isolated HTTP reproduction fixture to MinIO"]
    async fn publish_request_fixture() {
        use crate::{
            catalog::{
                manifest::{Manifest, create_from_parquet_file, encode_manifest},
                snapshot::ManifestItem,
            },
            event::format::{LogSource, LogSourceEntry},
            storage::ObjectStoreFormat,
        };
        let endpoint = std::env::var("P_CACHE_TEST_MINIO_ENDPOINT").unwrap();
        let store = s3(&endpoint);
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ),
            Field::new(
                "time_unix_nano",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ),
            Field::new("metric_name", DataType::Utf8, true),
            Field::new("metric_type", DataType::Utf8, true),
            Field::new("host", DataType::Utf8, true),
            Field::new("metric_description", DataType::Utf8, true),
            Field::new("data_point_value", DataType::Float64, true),
        ]));
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
        let mut days = std::collections::BTreeMap::<String, Manifest>::new();
        let local = std::path::Path::new("target/cache-repro");
        std::fs::create_dir_all(local).unwrap();
        for minute in 3..393 {
            let time = end - minute * 60_000;
            let times: Vec<_> = (0..480).map(|i| time + (i % 120) * 500).collect();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(TimestampMillisecondArray::from(times.clone())),
                    Arc::new(TimestampMillisecondArray::from(times)),
                    Arc::new(StringArray::from(
                        (0..480)
                            .map(|i| ["cpu", "disk", "memory", "network"][(i / 120) as usize])
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(vec!["gauge"; 480])),
                    Arc::new(StringArray::from(
                        (0..480)
                            .map(|i| format!("host-{}", i % 12))
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..480)
                            .map(|i| {
                                format!(
                                    "{:016x}{:04x}",
                                    ((minute * 480 + i) as u64).wrapping_mul(0x9e3779b97f4a7c15),
                                    (i as u16).wrapping_mul(40503)
                                )
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(Float64Array::from(
                        (0..480)
                            .map(|i| ((minute * 480 + i) as f64).sin())
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .unwrap();
            let date = chrono::DateTime::from_timestamp_millis(time)
                .unwrap()
                .format("%Y-%m-%d")
                .to_string();
            let path = format!("repro/date={date}/{minute}.parquet");
            let file = local.join("minute.parquet");
            let mut writer = ArrowWriter::try_new(
                std::fs::File::create(&file).unwrap(),
                schema.clone(),
                Some(metric_writer(&schema)),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            days.entry(date)
                .or_default()
                .files
                .push(create_from_parquet_file(path.clone(), &file).unwrap());
            store
                .put(
                    &Path::from(path),
                    Bytes::from(std::fs::read(&file).unwrap()).into(),
                )
                .await
                .unwrap();
        }
        let mut format = ObjectStoreFormat {
            created_at: chrono::DateTime::from_timestamp_millis(end - 393 * 60_000)
                .unwrap()
                .to_rfc3339(),
            log_source: vec![LogSourceEntry::new(
                LogSource::OtelMetrics,
                Default::default(),
            )],
            ..Default::default()
        };
        for (date, manifest) in days {
            let lower = chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc();
            let path = format!("repro/date={date}/manifest.json");
            store
                .put(
                    &Path::from(path.clone()),
                    encode_manifest(&manifest).unwrap().into(),
                )
                .await
                .unwrap();
            format.snapshot.manifest_list.push(ManifestItem {
                manifest_path: path,
                time_lower_bound: lower,
                time_upper_bound: lower + chrono::Duration::days(1)
                    - chrono::Duration::nanoseconds(1),
                events_ingested: 0,
                ingestion_size: 0,
                storage_size: 0,
            });
        }
        store
            .put(
                &Path::from("repro/.stream/.stream.json"),
                Bytes::from(serde_json::to_vec(&format).unwrap()).into(),
            )
            .await
            .unwrap();
        store
            .put(
                &Path::from("repro/.stream/.schema"),
                Bytes::from(serde_json::to_vec(schema.as_ref()).unwrap()).into(),
            )
            .await
            .unwrap();
        println!("Published 390 production-writer minute files ending at {end}");
    }

    #[derive(Debug)]
    struct Table {
        schema: SchemaRef,
        files: Vec<PartitionedFile>,
        cached: bool,
        disabled: bool,
    }
    #[async_trait::async_trait]
    impl TableProvider for Table {
        fn schema(&self) -> SchemaRef {
            self.schema.clone()
        }
        fn table_type(&self) -> TableType {
            TableType::Base
        }
        fn supports_filters_pushdown(
            &self,
            filters: &[&Expr],
        ) -> datafusion::common::Result<Vec<datafusion::logical_expr::TableProviderFilterPushDown>>
        {
            Ok(vec![datafusion::logical_expr::TableProviderFilterPushDown::Inexact; filters.len()])
        }
        async fn scan(
            &self,
            state: &dyn Session,
            projection: Option<&Vec<usize>>,
            filters: &[Expr],
            limit: Option<usize>,
        ) -> datafusion::common::Result<Arc<dyn ExecutionPlan>> {
            super::super::stream_schema_provider::parquet_scan_plan_with_cache_options(
                self.schema.clone(),
                ObjectStoreUrl::parse("s3://cache-measurement").unwrap(),
                self.files.chunks(15).map(|files| files.to_vec()).collect(),
                datafusion::common::Statistics::new_unknown(&self.schema),
                projection,
                filters,
                limit,
                state,
                8192,
                (12345, MAX_BYTES, self.cached && !self.disabled),
            )
            .await
        }
    }

    fn split_context(store: Arc<dyn ObjectStore>, files: Vec<PartitionedFile>) -> SessionContext {
        let mut config = SessionConfig::new().with_target_partitions(32);
        config.options_mut().optimizer.repartition_file_min_size = 1;
        config.options_mut().optimizer.repartition_file_scans = true;
        config
            .options_mut()
            .execution
            .enable_file_stream_work_stealing = true;
        let shared = SessionContext::new_with_config(config);
        shared
            .runtime_env()
            .register_object_store(&url::Url::parse("s3://cache-measurement").unwrap(), store);
        shared
            .register_table(
                "metrics",
                Arc::new(Table {
                    schema: Arc::new(Schema::new(vec![Field::new(
                        "value",
                        DataType::Int64,
                        false,
                    )])),
                    files,
                    cached: true,
                    disabled: false,
                }),
            )
            .unwrap();
        shared
    }

    #[tokio::test]
    async fn production_request_validates_once_across_range_readers() {
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(
            object_store::memory::InMemory::new(),
            "production-request",
        ));
        let body = parquet((0..1000).collect());
        let mut files = Vec::new();
        for i in 0..4 {
            let path = format!("production/{i}.parquet");
            store
                .put(&Path::from(path.clone()), body.clone().into())
                .await
                .unwrap();
            files.push(PartitionedFile::new(path, body.len() as u64));
        }
        let shared = split_context(store, files);
        for _ in 0..2 {
            let ctx = super::super::request_context_with(shared.state(), false);
            let window = StorageMetricWindow::start("production-request");
            let plan = ctx
                .sql("SELECT SUM(value) FROM metrics WHERE value >= 0 UNION ALL SELECT SUM(value) FROM metrics WHERE value > -1")
                .await
                .unwrap()
                .create_physical_plan()
                .await
                .unwrap();
            let display = datafusion::physical_plan::displayable(plan.as_ref())
                .indent(true)
                .to_string();
            assert!(
                display.contains("parquet:0.."),
                "must split into byte ranges: {display}"
            );
            let batches = datafusion::physical_plan::collect(plan, ctx.task_ctx())
                .await
                .unwrap();
            assert_eq!(
                batches.iter().map(|batch| batch.num_rows()).sum::<usize>(),
                2
            );
            for batch in &batches {
                for value in batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow_array::Int64Array>()
                    .unwrap()
                    .values()
                {
                    assert_eq!(*value, 4 * 999 * 1000 / 2);
                }
            }
            assert_eq!(window.delta().get_requests, 4);
            assert_eq!(window.delta().get_ranges_requests, 0);
        }
    }

    #[tokio::test]
    async fn trusted_request_skips_revalidation_of_resident_bodies() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = phase3_track3b_tests::GLOBAL_CACHE_TEST_LOCK.lock().await;
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(
            object_store::memory::InMemory::new(),
            "trusted-request",
        ));
        let body = parquet((0..1000).collect());
        let mut files = Vec::new();
        for i in 0..4 {
            let path = format!("trusted/{i}.parquet");
            store
                .put(&Path::from(path.clone()), body.clone().into())
                .await
                .unwrap();
            files.push(PartitionedFile::new(path, body.len() as u64));
        }
        let shared = split_context(store, files);
        for expected_gets in [4, 0, 0] {
            let ctx = super::super::request_context_with(shared.state(), true);
            let window = StorageMetricWindow::start("trusted-request");
            let batches = ctx
                .sql("SELECT SUM(value) FROM metrics")
                .await
                .unwrap()
                .collect()
                .await
                .unwrap();
            let sum = batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<arrow_array::Int64Array>()
                .unwrap()
                .value(0);
            assert_eq!(sum, 4 * 999 * 1000 / 2);
            assert_eq!(window.delta().get_requests, expected_gets);
            assert_eq!(window.delta().not_modified_requests, 0);
        }
        // An untrusting request still validates every resident body.
        let ctx = super::super::request_context_with(shared.state(), false);
        let window = StorageMetricWindow::start("trusted-request");
        ctx.sql("SELECT SUM(value) FROM metrics")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(window.delta().get_requests, 4);
        assert_eq!(window.delta().not_modified_requests, 4);
    }

    #[tokio::test]
    async fn trusted_load_requires_the_planned_size() {
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(
            object_store::memory::InMemory::new(),
            "trusted-load",
        ));
        let cache = ShardedCache::default();
        let path = Path::from("trusted/size.parquet");
        store
            .put(&path, Bytes::from_static(b"old").into())
            .await
            .unwrap();
        let window = StorageMetricWindow::start("trusted-load");
        // Nothing resident yet: trust cannot skip the first fetch.
        let first = load_trusting(&cache, 1, &store, &path, "", MAX_BYTES, Some(3))
            .await
            .unwrap();
        assert_eq!(first.1.unwrap().bytes, "old");
        let hit = load_trusting(&cache, 1, &store, &path, "", MAX_BYTES, Some(3))
            .await
            .unwrap();
        assert_eq!(hit.0, 3);
        assert_eq!(hit.1.unwrap().bytes, Bytes::from_static(b"old"));
        assert_eq!(window.delta().get_requests, 1, "trusted hit is local");
        // A manifest that records a different size revalidates and refreshes.
        store
            .put(&path, Bytes::from_static(b"longer").into())
            .await
            .unwrap();
        let changed = load_trusting(&cache, 1, &store, &path, "", MAX_BYTES, Some(6))
            .await
            .unwrap();
        assert_eq!(changed.1.unwrap().bytes, "longer");
        assert_eq!(window.delta().get_requests, 2);
        // Untrusted loads keep revalidating.
        load_trusting(&cache, 1, &store, &path, "", MAX_BYTES, None)
            .await
            .unwrap();
        assert_eq!(window.delta().get_requests, 3);
        assert_eq!(window.delta().not_modified_requests, 1);
    }

    #[tokio::test]
    async fn ranged_growth_must_fail_instead_of_losing_row_groups() {
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        // Separate uncompressed row groups put first-page offsets beyond the
        // stale manifest EOF, for both formerly small and formerly large files.
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(arrow_array::Int64Array::from(
                (0..100_000).collect::<Vec<i64>>(),
            )) as arrow_array::ArrayRef,
        )])
        .unwrap();
        let mut body = Vec::new();
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(1000))
            .set_dictionary_enabled(false)
            .build();
        let mut writer = ArrowWriter::try_new(&mut body, batch.schema(), Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let metadata = ParquetMetaDataReader::new()
            .parse_and_finish(&Bytes::copy_from_slice(&body))
            .unwrap();
        for planned in [1024, MAX_FILE + 1024] {
            assert!(
                metadata
                    .row_groups()
                    .iter()
                    .any(|rg| rg.column(0).data_page_offset() as u64 >= planned)
            );
            store
                .put(
                    &Path::from("growth.parquet"),
                    Bytes::copy_from_slice(&body).into(),
                )
                .await
                .unwrap();
            let shared = split_context(
                store.clone(),
                vec![PartitionedFile::new("growth.parquet", planned)],
            );
            let ctx = super::super::request_context_with(shared.state(), false);
            let df = ctx.sql("SELECT SUM(value) FROM metrics").await.unwrap();
            assert!(
                df.collect().await.is_err(),
                "growth beyond planned ranges must not succeed with missing rows"
            );
        }
        // A fetched small body may also grow beyond its stale planned ranges.
        let body = parquet((0..1000).collect());
        store
            .put(&Path::from("growth.parquet"), body.into())
            .await
            .unwrap();
        let ctx = super::super::request_context_with(
            split_context(store, vec![PartitionedFile::new("growth.parquet", 32)]).state(),
            false,
        );
        assert!(
            ctx.sql("SELECT SUM(value) FROM metrics")
                .await
                .unwrap()
                .collect()
                .await
                .is_err()
        );
    }

    // This uses the production ParquetFormat, scan components, metrics layer,
    // and PromQL evaluator. It isolates file I/O from HTTP admission and mutable
    // catalog reads; those costs must not be presented as measured here.
    #[tokio::test]
    #[ignore = "requires real MinIO; set P_CACHE_TEST_MINIO_ENDPOINT and run --ignored --nocapture"]
    async fn repeated_sixty_file_queries() {
        let endpoint = std::env::var("P_CACHE_TEST_MINIO_ENDPOINT")
            .expect("HTTP test requires P_CACHE_TEST_MINIO_ENDPOINT");
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new(
                "time_unix_nano",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("metric_name", DataType::Utf8, false),
            Field::new("job", DataType::Utf8, false),
            Field::new("data_point_value", DataType::Float64, false),
        ]));
        let backend: Arc<dyn ObjectStore> = s3(&endpoint);
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(backend, "cache-measurement"));
        let mut files = Vec::new();
        for minute in 0..60 {
            let times: Vec<i64> = (0..480).map(|i| minute * 60_000 + i * 125).collect();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(TimestampMillisecondArray::from(times.clone())),
                    Arc::new(TimestampMillisecondArray::from(times)),
                    Arc::new(StringArray::from(vec!["requests"; 480])),
                    Arc::new(StringArray::from(
                        (0..480)
                            .map(|i| if i % 2 == 0 { "api" } else { "worker" })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(Float64Array::from(
                        (0..480)
                            .map(|i| (minute * 480 + i) as f64)
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .unwrap();
            let mut body = Vec::new();
            let mut writer =
                ArrowWriter::try_new(&mut body, schema.clone(), Some(metric_writer(&schema)))
                    .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            let metadata = ParquetMetaDataReader::new()
                .parse_and_finish(&Bytes::copy_from_slice(&body))
                .unwrap();
            let metric = metadata
                .row_group(0)
                .column(schema.index_of("metric_name").unwrap());
            assert!(metric.bloom_filter_offset().is_some());
            assert!(metric.column_index_offset().is_some());
            assert!(metric.offset_index_offset().is_some());
            let path = format!("metrics/{minute}.parquet");
            files.push(PartitionedFile::new(path.clone(), body.len() as u64));
            store
                .put(&Path::from(path), Bytes::from(body).into())
                .await
                .unwrap();
        }
        println!(
            "CACHE_MEASUREMENT stored_bytes={} files={}",
            files.iter().map(|file| file.object_meta.size).sum::<u64>(),
            files.len()
        );
        let queries = [
            ("count", "SELECT COUNT(*) FROM metrics"),
            (
                "group",
                "SELECT job, SUM(data_point_value) FROM metrics WHERE data_point_value > 100 GROUP BY job ORDER BY job",
            ),
            (
                "promql",
                "SELECT time_unix_nano, data_point_value FROM metrics WHERE metric_name = 'requests' AND job = 'api' ORDER BY time_unix_nano",
            ),
        ];
        for (name, sql) in queries {
            let mut reference = None;
            let mut reference_bytes = None;
            for (cached, disabled) in [(false, false), (false, true), (true, false)] {
                if cached {
                    for file in &files {
                        CACHE.remove(
                            12345,
                            &Path::from(format!(
                                "s3://cache-measurement/{}",
                                file.object_meta.location
                            )),
                        );
                    }
                }
                let runtime = Arc::new(datafusion::execution::runtime_env::RuntimeEnv::default());
                for run in 0..2 {
                    let mut config = SessionConfig::new()
                        .with_target_partitions(32)
                        .with_extension(Arc::new(RequestView::default()));
                    config
                        .options_mut()
                        .execution
                        .enable_file_stream_work_stealing = true;
                    config
                        .options_mut()
                        .execution
                        .use_row_number_estimates_to_optimize_partitioning = true;
                    // Exercise byte-range splits even for this compact fixture.
                    config.options_mut().optimizer.repartition_file_min_size = 1;
                    config.options_mut().execution.parquet.metadata_size_hint =
                        Some(2 * 1024 * 1024);
                    config.options_mut().execution.parquet.enable_page_index = true;
                    config.options_mut().execution.parquet.pushdown_filters = true;
                    let ctx = super::super::request_context_with(
                        SessionContext::new_with_config_rt(config, runtime.clone()).state(),
                        false,
                    );
                    ctx.runtime_env().register_object_store(
                        &url::Url::parse("s3://cache-measurement").unwrap(),
                        store.clone(),
                    );
                    ctx.register_table(
                        "metrics",
                        Arc::new(Table {
                            schema: schema.clone(),
                            files: files.clone(),
                            cached,
                            disabled,
                        }),
                    )
                    .unwrap();
                    let not_modified = || {
                        crate::metrics::STORAGE_REQUEST_RESPONSE_TIME
                            .with_label_values(&["cache-measurement", "GET", "304"])
                            .get_sample_count()
                    };
                    let before_304 = not_modified();
                    let window = StorageMetricWindow::start("cache-measurement");
                    let df = ctx.sql(sql).await.unwrap();
                    let task = ctx.task_ctx();
                    let plan = df.create_physical_plan().await.unwrap();
                    let batches = datafusion::physical_plan::collect(plan.clone(), task)
                        .await
                        .unwrap();
                    let scanned = scanned_bytes(&plan);
                    if let Some(expected) = reference_bytes {
                        assert_eq!(scanned, expected, "{name} cached={cached} run={run}");
                    } else {
                        reference_bytes = Some(scanned);
                    }
                    let result = arrow::util::pretty::pretty_format_batches(&batches)
                        .unwrap()
                        .to_string();
                    if let Some(reference) = &reference {
                        assert_eq!(&result, reference);
                    } else {
                        reference = Some(result);
                    }
                    if name == "promql" {
                        let mut samples = Vec::new();
                        for batch in &batches {
                            let times = batch
                                .column(0)
                                .as_any()
                                .downcast_ref::<TimestampMillisecondArray>()
                                .unwrap();
                            let values = batch
                                .column(1)
                                .as_any()
                                .downcast_ref::<Float64Array>()
                                .unwrap();
                            for i in 0..times.len() {
                                samples.push(Sample {
                                    timestamp_ms: times.value(i),
                                    value: values.value(i),
                                });
                            }
                        }
                        let series = Series {
                            histograms: Vec::new(),
                            labels: [
                                ("__name__".into(), "requests".into()),
                                ("job".into(), "api".into()),
                            ]
                            .into(),
                            samples,
                        };
                        let plan =
                            QueryPlan::parse("sum(rate(requests{job=\"api\"}[5m]))").unwrap();
                        let result =
                            promql::evaluate_range(&plan, &[series], 300_000, 3_540_000, 60_000)
                                .unwrap();
                        let json = result.into_json();
                        let values = json["result"][0]["values"].as_array().unwrap();
                        assert_eq!(values.len(), 55);
                        for (i, point) in values.iter().enumerate() {
                            assert_eq!(point[0].as_f64().unwrap(), 300.0 + i as f64 * 60.0);
                            let value: f64 = point[1].as_str().unwrap().parse().unwrap();
                            assert!((value - 8.0).abs() < 1e-9, "{point}");
                        }
                    }
                    let delta = window.delta();
                    // The original reader's request count varies with concurrent
                    // metadata-cache races across byte-range partitions. Plan
                    // identity below tests the kill switch deterministically.
                    println!(
                        "CACHE_MEASUREMENT {name} cached={cached} disabled={disabled} run={run} GET={} GET_RANGES={}",
                        delta.get_requests, delta.get_ranges_requests
                    );
                    if cached {
                        assert_eq!(delta.non_2xx_requests, 0);
                        assert_eq!(
                            delta.read_bytes,
                            if run == 0 {
                                files.iter().map(|f| f.object_meta.size).sum()
                            } else {
                                0
                            }
                        );
                        if run == 1 {
                            assert_eq!(
                                not_modified() - before_304,
                                60,
                                "warm scans validate with 304"
                            );
                        }
                        assert_eq!(delta.get_ranges_requests, 0);
                        assert_eq!(delta.get_requests, 60);
                    }
                }
            }
        }
    }
    #[tokio::test]
    async fn disabled_and_oversized_install_preserve_original_plan() {
        let ctx = SessionContext::new();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        ctx.runtime_env().register_object_store(
            &url::Url::parse("s3://cache-measurement").unwrap(),
            store.clone(),
        );
        for count in [1, MAX_ENTRIES + 1] {
            let table = Table {
                schema: Arc::new(Schema::new(vec![Field::new(
                    "value",
                    DataType::Int64,
                    false,
                )])),
                files: (0..count)
                    .map(|i| PartitionedFile::new(format!("{i}.parquet"), 10))
                    .collect(),
                cached: false,
                disabled: false,
            };
            let plan = table.scan(&ctx.state(), None, &[], None).await.unwrap();
            for (enabled, budget) in [(false, MAX_BYTES), (true, 0), (true, 9)] {
                let actual = install(
                    plan.clone(),
                    store.clone(),
                    0,
                    budget,
                    enabled,
                    Arc::default(),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&actual, &plan));
            }
            if count > MAX_ENTRIES {
                assert!(Arc::ptr_eq(
                    &install(
                        plan.clone(),
                        store.clone(),
                        0,
                        MAX_BYTES,
                        true,
                        Arc::default()
                    )
                    .unwrap(),
                    &plan
                ));
            }
        }
    }

    fn s3(endpoint: &str) -> Arc<dyn ObjectStore> {
        Arc::new(
            object_store::aws::AmazonS3Builder::new()
                .with_retry(object_store::RetryConfig {
                    max_retries: 0,
                    ..Default::default()
                })
                .with_endpoint(endpoint)
                .with_allow_http(true)
                .with_region("us-east-1")
                .with_bucket_name("cache-measurement")
                .with_access_key_id("minioadmin")
                .with_secret_access_key("minioadmin")
                .build()
                .unwrap(),
        )
    }

    fn scanned_bytes(plan: &Arc<dyn ExecutionPlan>) -> usize {
        plan.metrics()
            .and_then(|m| m.sum_by_name("bytes_scanned"))
            .map(|m| m.as_usize())
            .unwrap_or(0)
            + plan
                .children()
                .iter()
                .map(|p| scanned_bytes(p))
                .sum::<usize>()
    }

    struct Proxy(std::process::Child);
    impl Drop for Proxy {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn query(
        store: Arc<dyn ObjectStore>,
        size: u64,
        cached: bool,
    ) -> datafusion::common::Result<Vec<i64>> {
        let ctx = SessionContext::new();
        ctx.runtime_env()
            .register_object_store(&url::Url::parse("s3://cache-measurement").unwrap(), store);
        ctx.register_table(
            "metrics",
            Arc::new(Table {
                schema: Arc::new(Schema::new(vec![Field::new(
                    "value",
                    DataType::Int64,
                    false,
                )])),
                files: vec![PartitionedFile::new("mutations/data.parquet", size)],
                cached,
                disabled: false,
            }),
        )?;
        let batches = ctx
            .sql("SELECT value FROM metrics ORDER BY value")
            .await?
            .collect()
            .await?;
        Ok(batches
            .iter()
            .flat_map(|b| {
                b.column(0)
                    .as_any()
                    .downcast_ref::<arrow_array::Int64Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect())
    }

    fn parquet(values: Vec<i64>) -> Bytes {
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(arrow_array::Int64Array::from(values)) as arrow_array::ArrayRef,
        )])
        .unwrap();
        let mut body = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut body, batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        Bytes::from(body)
    }

    #[tokio::test]
    #[ignore = "requires real MinIO; set P_CACHE_TEST_MINIO_ENDPOINT and run --ignored --nocapture"]
    async fn http_mutations_and_faults() {
        use std::io::{BufRead, BufReader};
        let endpoint = std::env::var("P_CACHE_TEST_MINIO_ENDPOINT")
            .expect("HTTP test requires P_CACHE_TEST_MINIO_ENDPOINT");
        let dir = tempfile::tempdir_in(".").unwrap();
        let mode = dir.path().join("mode");
        std::fs::write(&mode, "normal").unwrap();
        let mut proxy = Proxy(
            std::process::Command::new("python3")
                .args([
                    "-u",
                    concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/fixtures/cache_http_proxy.py"
                    ),
                    &endpoint,
                    mode.to_str().unwrap(),
                ])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut port = String::new();
        BufReader::new(proxy.0.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let backend = s3(&endpoint);
        let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(
            s3(&format!("http://127.0.0.1:{}", port.trim())),
            "http-mutations",
        ));
        let path = Path::from("mutations/data.parquet");
        let old = parquet(vec![1, 2, 3]);
        let new = parquet(vec![4, 5, 6]);
        assert_eq!(old.len(), new.len());
        backend.put(&path, old.clone().into()).await.unwrap();
        for _ in 0..2 {
            assert_eq!(
                query(store.clone(), old.len() as u64, true).await.unwrap(),
                [1, 2, 3]
            );
        }
        backend.put(&path, new.clone().into()).await.unwrap();
        assert_eq!(
            query(store.clone(), old.len() as u64, true).await.unwrap(),
            [4, 5, 6]
        );
        backend.delete(&path).await.unwrap();
        assert!(query(store.clone(), old.len() as u64, false).await.is_err());
        assert!(query(store.clone(), old.len() as u64, true).await.is_err());
        backend.put(&path, old.clone().into()).await.unwrap();
        assert_eq!(
            query(store.clone(), old.len() as u64, true).await.unwrap(),
            [1, 2, 3]
        );
        std::fs::write(&mode, "fail").unwrap();
        assert!(query(store.clone(), old.len() as u64, true).await.is_err());
        std::fs::write(&mode, "normal").unwrap();
        assert_eq!(
            query(store.clone(), old.len() as u64, true).await.unwrap(),
            [1, 2, 3]
        );
        backend.put(&path, new.clone().into()).await.unwrap();
        std::fs::write(&mode, "broken").unwrap();
        assert!(query(store.clone(), old.len() as u64, true).await.is_err());
        assert!(!CACHE.contains_key(
            12345,
            &Path::from("s3://cache-measurement/mutations/data.parquet")
        ));
        std::fs::write(&mode, "normal").unwrap();
        assert_eq!(
            query(store.clone(), new.len() as u64, true).await.unwrap(),
            [4, 5, 6]
        );
        for fault in ["absent", "weak", "full"] {
            // Remove a prior strong validator, then exercise two independent scans.
            backend.delete(&path).await.unwrap();
            assert!(query(store.clone(), old.len() as u64, true).await.is_err());
            backend.put(&path, new.clone().into()).await.unwrap();
            std::fs::write(&mode, fault).unwrap();
            std::fs::write(mode.with_extension("requests"), "").unwrap();
            if fault == "full" {
                let error = store
                    .get_opts(
                        &path,
                        GetOptions {
                            range: Some(GetRange::Bounded(0..MAX_FILE + 1)),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap_err();
                assert!(matches!(error, object_store::Error::Generic { .. }));
                assert!(
                    non_partial(&error),
                    "object_store non-partial error contract changed: {error:?}"
                );
            }
            let window = StorageMetricWindow::start("http-mutations");
            for _ in 0..2 {
                assert_eq!(
                    query(store.clone(), new.len() as u64, true).await.unwrap(),
                    [4, 5, 6]
                );
            }
            assert_eq!(window.delta().not_modified_requests, 0, "{fault}");
            if fault != "full" {
                assert_eq!(
                    std::fs::read_to_string(mode.with_extension("requests")).unwrap(),
                    "False\nFalse\n",
                    "{fault}"
                );
            }
            std::fs::write(&mode, "normal").unwrap();
        }
        std::fs::write(&mode, "headfail").unwrap();
        backend
            .put(&path, Bytes::from(vec![0; MAX_FILE as usize + 1]).into())
            .await
            .unwrap();
        let original = query(store.clone(), MAX_FILE + 1, false)
            .await
            .unwrap_err()
            .to_string();
        let recovered = query(store.clone(), MAX_FILE + 1, true)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            recovered, original,
            "HEAD failure must preserve the metadata error"
        );
        std::fs::write(&mode, "normal").unwrap();
        // Unique integers defeat dictionary compression, producing a real large parquet file.
        let values = (0..100_000).collect::<Vec<i64>>();
        let large = parquet(values.clone());
        assert!(large.len() as u64 > MAX_FILE);
        backend.put(&path, large.clone().into()).await.unwrap();
        for size in [old.len(), large.len()] {
            assert_eq!(
                query(store.clone(), size as u64, true).await.unwrap(),
                values
            );
        }
        backend.put(&path, old.clone().into()).await.unwrap();
        for size in [large.len(), old.len()] {
            assert_eq!(
                query(store.clone(), size as u64, true).await.unwrap(),
                [1, 2, 3]
            );
        }
        backend.delete(&path).await.unwrap();
    }
}

#[cfg(test)]
mod phase3_track3b_tests {
    use super::*;
    use crate::storage::{LocalFS, ObjectStorage, StorageMetricWindow, metrics_layer::MetricLayer};
    use arrow_array::{Int64Array, RecordBatch};
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::{
        datasource::{
            file_format::{FileFormat, parquet::ParquetFormat},
            physical_plan::{FileGroup, FileScanConfigBuilder, ParquetSource},
        },
        execution::object_store::ObjectStoreUrl,
        prelude::{SessionConfig, SessionContext},
    };
    use object_store::local::LocalFileSystem;
    use parquet::{
        arrow::ArrowWriter,
        file::properties::{EnabledStatistics, WriterProperties},
    };
    use relative_path::RelativePath;

    pub(super) static GLOBAL_CACHE_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
        LazyLock::new(|| tokio::sync::Mutex::new(()));

    fn test_parquet(values: Vec<i64>, page_index: bool) -> Bytes {
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(Int64Array::from(values)) as arrow_array::ArrayRef,
        )])
        .unwrap();
        let mut body = Vec::new();
        let props = if page_index {
            WriterProperties::builder()
                .set_statistics_enabled(EnabledStatistics::Page)
                .build()
        } else {
            WriterProperties::default()
        };
        let mut writer = ArrowWriter::try_new(&mut body, batch.schema(), Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        Bytes::from(body)
    }

    fn int64_schema() -> Arc<Schema> {
        Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]))
    }

    async fn build_parquet_plan(
        ctx: &SessionContext,
        url: ObjectStoreUrl,
        files: Vec<PartitionedFile>,
    ) -> Arc<dyn datafusion::physical_plan::ExecutionPlan> {
        let schema = int64_schema();
        let source = ParquetSource::new(schema.clone());
        let conf = FileScanConfigBuilder::new(url, Arc::new(source))
            .with_file_groups(vec![FileGroup::new(files)])
            .build();
        ParquetFormat::default()
            .create_physical_plan(&ctx.state(), conf)
            .await
            .unwrap()
    }

    async fn collect_i64_values(
        plan: Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        ctx: &SessionContext,
    ) -> datafusion::common::Result<Vec<i64>> {
        let batches = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await?;
        let mut values: Vec<i64> = batches
            .iter()
            .flat_map(|b| {
                b.column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect();
        values.sort_unstable();
        Ok(values)
    }

    fn scanned_bytes(plan: &Arc<dyn datafusion::physical_plan::ExecutionPlan>) -> usize {
        plan.metrics()
            .and_then(|m| m.sum_by_name("bytes_scanned"))
            .map(|m| m.as_usize())
            .unwrap_or(0)
            + plan
                .children()
                .iter()
                .map(|p| scanned_bytes(p))
                .sum::<usize>()
    }

    fn fs_path_to_object_path(path: &FsPath) -> Path {
        Path::from_filesystem_path(path).unwrap()
    }

    #[tokio::test]
    async fn local_immutable_warm_hit_zero_store_reads_stat_ctime_non_thrash_and_staging_bypass() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = GLOBAL_CACHE_TEST_LOCK.lock().await;
        invalidate_prefix(801, "");
        invalidate_prefix(803, "");

        let dir = tempfile::tempdir().unwrap();
        let mut pfiles = Vec::new();
        let mut expected = Vec::new();
        for i in 0..16i64 {
            let vals: Vec<i64> = (i * 10..(i + 1) * 10).collect();
            expected.extend_from_slice(&vals);
            let bytes = test_parquet(vals, true);
            let path = dir.path().join(format!("part-{i}.parquet"));
            std::fs::write(&path, &bytes).unwrap();
            pfiles.push(PartitionedFile::new(
                fs_path_to_object_path(&path).as_ref().to_owned(),
                bytes.len() as u64,
            ));
        }

        let store: Arc<dyn ObjectStore> =
            Arc::new(MetricLayer::new(LocalFileSystem::new(), "local-imm-test"));
        let mut cfg = SessionConfig::new();
        cfg.options_mut().execution.parquet.enable_page_index = true;
        let ctx = SessionContext::new_with_config(cfg);
        ctx.runtime_env()
            .register_object_store(&url::Url::parse("file:///").unwrap(), store.clone());

        // Reference uncached scan bytes_scanned.
        let ref_plan = build_parquet_plan(
            &ctx,
            ObjectStoreUrl::parse("file:///").unwrap(),
            pfiles.clone(),
        )
        .await;
        let ref_rows = collect_i64_values(ref_plan.clone(), &ctx).await.unwrap();
        let ref_scanned = scanned_bytes(&ref_plan);
        assert_eq!(ref_rows, expected);

        let window = StorageMetricWindow::start("local-imm-test");
        for run in 0..2 {
            let plan = build_parquet_plan(
                &ctx,
                ObjectStoreUrl::parse("file:///").unwrap(),
                pfiles.clone(),
            )
            .await;
            let installed = install_with_policy(
                plan,
                store.clone(),
                ParquetCachePolicy::local_immutable(
                    801,
                    MAX_BYTES,
                    LocalValidationMode::InProcessInvalidation,
                ),
                Arc::new(RequestView::default()),
            )
            .unwrap();
            let rows = collect_i64_values(installed.clone(), &ctx).await.unwrap();
            assert_eq!(rows, expected, "run={run}");
            assert_eq!(
                scanned_bytes(&installed),
                ref_scanned,
                "bytes_scanned parity on run={run}"
            );
        }
        // LocalImmutable bypasses LocalFileSystem's chunked_stream completely.
        let delta = window.delta();
        assert_eq!(delta.get_requests, 0);
        assert_eq!(delta.get_ranges_requests, 0);
        for pf in &pfiles {
            let key = Path::from(format!("file:///{}", pf.object_meta.location));
            let body = CACHE
                .get(801, &key)
                .expect("every local parquet file must remain resident");
            assert_eq!(
                body.parse_count.load(Ordering::Relaxed),
                1,
                "each file must be parsed once on cold run and 0 times on warm run"
            );
        }

        // Stat mode + ctime non-thrash: hard-link/unlink bumps ctime & nlink
        // (like staging query leases) and must NOT invalidate the cache entry.
        let local_cache = ShardedCache::new();
        let stat_path = dir.path().join("stat-ctime.parquet");
        let v1 = test_parquet(vec![100, 200], false);
        std::fs::write(&stat_path, &v1).unwrap();
        let stat_obj = fs_path_to_object_path(&stat_path);

        let first = match load_local_immutable(
            &local_cache,
            802,
            &stat_obj,
            &stat_path,
            "file:///",
            MAX_BYTES,
            DEFAULT_LOCAL_MAX_FILE,
            LocalValidationMode::Stat,
            v1.len() as u64,
        )
        .await
        .unwrap()
        {
            LocalLoadResult::Cached(b) => b,
            LocalLoadResult::LargePinned { .. } => panic!("expected cached small file"),
        };

        // Simulate staging hard-link lease creation & drop (bumps ctime).
        let lease_link = dir.path().join("sim.lease");
        std::fs::hard_link(&stat_path, &lease_link).unwrap();
        std::fs::remove_file(&lease_link).unwrap();

        let second = match load_local_immutable(
            &local_cache,
            802,
            &stat_obj,
            &stat_path,
            "file:///",
            MAX_BYTES,
            DEFAULT_LOCAL_MAX_FILE,
            LocalValidationMode::Stat,
            v1.len() as u64,
        )
        .await
        .unwrap()
        {
            LocalLoadResult::Cached(b) => b,
            LocalLoadResult::LargePinned { .. } => panic!("expected cached small file"),
        };
        assert!(
            Arc::ptr_eq(&first, &second),
            "ctime bump from hard-link lease must NOT thrash Stat-validated cache"
        );

        // Atomic rename replacement with new content must be detected immediately.
        let v2 = test_parquet(vec![300, 400, 500], false);
        let tmp = dir.path().join("replace.tmp");
        std::fs::write(&tmp, &v2).unwrap();
        std::fs::rename(&tmp, &stat_path).unwrap();
        let third = match load_local_immutable(
            &local_cache,
            802,
            &stat_obj,
            &stat_path,
            "file:///",
            MAX_BYTES,
            DEFAULT_LOCAL_MAX_FILE,
            LocalValidationMode::Stat,
            v1.len() as u64,
        )
        .await
        .unwrap()
        {
            LocalLoadResult::Cached(b) => b,
            LocalLoadResult::LargePinned { .. } => panic!("expected cached small file"),
        };
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(third.bytes, v2);

        // Ephemeral staging leases & temp files must bypass LocalImmutable completely.
        let lease_dir = dir.path().join(".query-parquet-9999-1-abcd");
        std::fs::create_dir_all(&lease_dir).unwrap();
        let lease_file = lease_dir.join("0.lease");
        std::fs::write(&lease_file, &v1).unwrap();
        assert!(!is_cacheable_local_parquet_path(&lease_file));
        assert!(!is_cacheable_local_parquet_path(
            &dir.path().join(".parseable-upload-123.tmp")
        ));
        assert!(!is_cacheable_local_parquet_path(
            &dir.path().join("foo.parquet.partial")
        ));
        assert!(!is_cacheable_local_parquet_path(
            &dir.path().join("manifest.json")
        ));

        invalidate_prefix(801, "");
        invalidate_prefix(803, "");
        let lease_obj = fs_path_to_object_path(&lease_file);
        let lease_plan = build_parquet_plan(
            &ctx,
            ObjectStoreUrl::parse("file:///").unwrap(),
            vec![PartitionedFile::new(
                lease_obj.as_ref().to_owned(),
                v1.len() as u64,
            )],
        )
        .await;
        let returned = install_with_policy(
            lease_plan.clone(),
            store,
            ParquetCachePolicy::local_immutable(
                803,
                MAX_BYTES,
                LocalValidationMode::InProcessInvalidation,
            ),
            Arc::new(RequestView::default()),
        )
        .unwrap();
        assert!(
            Arc::ptr_eq(&returned, &lease_plan),
            "staging lease scan must bypass LocalImmutable untouched"
        );
        assert!(!CACHE.contains_key(803, &Path::from(format!("file:///{}", lease_obj.as_ref()))));
    }

    #[tokio::test]
    async fn localfs_overwrite_retention_delete_and_epoch_guard() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = GLOBAL_CACHE_TEST_LOCK.lock().await;
        // `LocalFS` writes reach the cache through the server wiring.
        crate::query::ensure_small_file_cache_wired();
        invalidate_prefix(901, "");

        let dir = tempfile::tempdir().unwrap();
        let storage = LocalFS::new(dir.path().to_path_buf());
        let rel = RelativePath::new("logs/date=2026-01-01/part.parquet");
        let v1 = test_parquet(vec![1, 2, 3], false);
        let v2 = test_parquet(vec![4, 5, 6], false);
        assert_eq!(v1.len(), v2.len());
        storage.put_object(rel, v1.clone(), &None).await.unwrap();

        let abs = storage.path_in_root(rel);
        let obj = fs_path_to_object_path(&abs);
        let cache_key = Path::from(format!("file:///{}", obj.as_ref()));
        let ctx = SessionContext::new();
        let local_store: Arc<dyn ObjectStore> = Arc::new(LocalFileSystem::new());

        let run_query = |size: u64| {
            let ctx = ctx.clone();
            let local_store = local_store.clone();
            let obj = obj.clone();
            async move {
                let plan = build_parquet_plan(
                    &ctx,
                    ObjectStoreUrl::parse("file:///").unwrap(),
                    vec![PartitionedFile::new(obj.as_ref().to_owned(), size)],
                )
                .await;
                let installed = install_with_policy(
                    plan,
                    local_store,
                    ParquetCachePolicy::local_immutable(
                        901,
                        MAX_BYTES,
                        LocalValidationMode::InProcessInvalidation,
                    ),
                    Arc::new(RequestView::default()),
                )
                .unwrap();
                collect_i64_values(installed, &ctx).await
            }
        };

        assert_eq!(run_query(v1.len() as u64).await.unwrap(), vec![1, 2, 3]);
        assert!(CACHE.contains_key(901, &cache_key));

        // Overwrite same-size Parquet via LocalFS::put_object -> must invalidate immediately!
        storage.put_object(rel, v2.clone(), &None).await.unwrap();
        assert!(
            !CACHE.contains_key(901, &cache_key),
            "LocalFS::put_object must invalidate cache"
        );
        assert_eq!(run_query(v2.len() as u64).await.unwrap(), vec![4, 5, 6]);
        assert!(CACHE.contains_key(901, &cache_key));

        // Retention delete_prefix -> must invalidate immediately and subsequent scan errors.
        storage
            .delete_prefix(RelativePath::new("logs/date=2026-01-01"), &None)
            .await
            .unwrap();
        assert!(
            !CACHE.contains_key(901, &cache_key),
            "LocalFS::delete_prefix must evict cached partition files"
        );
        assert!(run_query(v2.len() as u64).await.is_err());

        // Upload via upload_multipart, cache, then delete_stream -> must invalidate.
        let staged = dir.path().join("staged.parquet");
        std::fs::write(&staged, &v1).unwrap();
        let rel2 = RelativePath::new("metrics/date=2026-01-02/m.parquet");
        storage
            .upload_multipart(rel2, &staged, &None)
            .await
            .unwrap();
        let abs2 = storage.path_in_root(rel2);
        let obj2 = fs_path_to_object_path(&abs2);
        let cache_key2 = Path::from(format!("file:///{}", obj2.as_ref()));
        let _ = load_local_immutable(
            &CACHE,
            901,
            &obj2,
            &abs2,
            "file:///",
            MAX_BYTES,
            DEFAULT_LOCAL_MAX_FILE,
            LocalValidationMode::InProcessInvalidation,
            v1.len() as u64,
        )
        .await
        .unwrap();
        assert!(CACHE.contains_key(901, &cache_key2));
        storage.delete_stream("metrics", &None).await.unwrap();
        assert!(
            !CACHE.contains_key(901, &cache_key2),
            "LocalFS::delete_stream must evict cached stream files"
        );

        // Epoch guard blocks late stale fill after invalidation.
        let cache = ShardedCache::new();
        let cleaned_abs = path_clean::clean(&abs);
        let epoch_before = cache.local_epoch_for(&cleaned_abs);
        cache.invalidate_local_path(&abs);
        let stale = Arc::new(CachedBody::new_local(v1, cleaned_abs, None));
        assert!(
            !cache.insert_local_with_epoch(
                902,
                Path::from("stale.parquet"),
                stale,
                MAX_BYTES,
                epoch_before,
            ),
            "late cold fill started before invalidation must not repopulate cache"
        );
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn budget_coupling_with_query_memory_limit() {
        const MIB: usize = 1024 * 1024;
        const GIB: u64 = 1024 * 1024 * 1024;
        use crate::option::Mode;

        // Abundant RAM (16 GiB, Mode::All -> 8 GiB pool, 8 GiB headroom): keeps 64 MiB default.
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                DEFAULT_SMALL_FILE_CACHE_SIZE,
                false,
                None,
                Mode::All,
                16 * GIB,
            ),
            64 * MIB
        );

        // Tight 512 MiB container with explicit P_QUERY_MEMORY_LIMIT = 400 MiB ->
        // headroom = 112 MiB, headroom / 4 = 28 MiB.
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                DEFAULT_SMALL_FILE_CACHE_SIZE,
                false,
                Some(400 * MIB),
                Mode::All,
                512 * MIB as u64,
            ),
            28 * MIB
        );

        // Tight 256 MiB container in Mode::Query (70% pool -> 30% headroom = 76.8 MiB -> /4 = 19.2 MiB).
        let expected_256 = (256 * MIB - ((256 * MIB) as f64 * 0.70) as usize) / 4;
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                DEFAULT_SMALL_FILE_CACHE_SIZE,
                false,
                None,
                Mode::Query,
                256 * MIB as u64,
            ),
            expected_256
        );

        // Zero headroom disables default cache cleanly.
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                DEFAULT_SMALL_FILE_CACHE_SIZE,
                false,
                Some(512 * MIB),
                Mode::All,
                512 * MIB as u64,
            ),
            0
        );

        // Explicit P_SMALL_FILE_CACHE_SIZE override is respected verbatim.
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                128 * MIB,
                true,
                Some(512 * MIB),
                Mode::All,
                512 * MIB as u64,
            ),
            128 * MIB
        );

        // Configured 0 always disables caching.
        assert_eq!(
            crate::query::resolve_small_file_cache_budget_for_mode(
                0,
                false,
                None,
                Mode::All,
                16 * GIB
            ),
            0
        );
    }

    #[tokio::test]
    async fn soft_pressure_relief_clears_all_shards_and_bound_metadata() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = GLOBAL_CACHE_TEST_LOCK.lock().await;
        invalidate_prefix(990, "");

        let dir = tempfile::tempdir().unwrap();
        let mut raw_total = 0usize;
        let mut keys = Vec::with_capacity(32);
        for i in 0..32 {
            let bytes = test_parquet(vec![i, i + 1, i + 2], true);
            raw_total += bytes.len();
            let path = dir.path().join(format!("pressure-{i}.parquet"));
            std::fs::write(&path, &bytes).unwrap();
            let obj = fs_path_to_object_path(&path);
            let key = Path::from(format!("file:///{}", obj.as_ref()));
            let body = Arc::new(CachedBody::new_local(bytes, path, None));
            assert!(CACHE.insert_with_epoch(990, key.clone(), Arc::clone(&body), MAX_BYTES, None));
            let (meta_res, delta) = body.get_or_parse_metadata(None);
            let _meta = meta_res.unwrap();
            CACHE.charge_metadata(990, &key, &body, delta, MAX_BYTES);
            keys.push(key);
        }

        assert!(keys.iter().all(|k| CACHE.contains_key(990, k)));
        assert!(
            CACHE.bytes() > raw_total,
            "resident bytes must include bound ParquetMetaData"
        );

        crate::handlers::http::resource_check::run_soft_pressure_relief();

        assert!(
            keys.iter().all(|k| !CACHE.contains_key(990, k)),
            "soft pressure must evict every shard"
        );
        assert_eq!(
            invalidate_prefix(990, ""),
            0,
            "soft pressure must release both raw bodies and bound ParquetMetaData"
        );
    }

    #[tokio::test]
    async fn pinned_local_metadata_replacement_and_localfs_invalidation() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = GLOBAL_CACHE_TEST_LOCK.lock().await;
        // `LocalFS` writes reach the cache through the server wiring.
        crate::query::ensure_small_file_cache_wired();
        clear_cache();

        let dir = tempfile::tempdir().unwrap();
        let meta_cache: &'static PinnedMetadataCache =
            Box::leak(Box::new(PinnedMetadataCache::new()));
        let metrics = ExecutionPlanMetricsSet::new();

        // 1. Atomic rename replacement (new inode) & in-place rewrite miss cleanly.
        let path = dir.path().join("replace-me.parquet");
        let v1 = test_parquet((0..100).collect(), true);
        std::fs::write(&path, &v1).unwrap();
        let fm = ParquetFileMetrics::new(0, "replace-me.parquet", &metrics);
        let mut r1 = PinnedLocalFileReader::open(path.clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(meta_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        let m1 = r1.get_metadata(None).await.unwrap();
        assert_eq!(m1.file_metadata().num_rows(), 100);
        assert_eq!(meta_cache.parse_count.load(Ordering::Relaxed), 1);

        // Atomic rename replacement with new inode (and different row count).
        let v2 = test_parquet((0..250).collect(), true);
        let tmp = dir.path().join("replace-me.tmp");
        std::fs::write(&tmp, &v2).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        let mut r2 = PinnedLocalFileReader::open(path.clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(meta_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        let m2 = r2.get_metadata(None).await.unwrap();
        assert_eq!(m2.file_metadata().num_rows(), 250);
        assert_eq!(meta_cache.parse_count.load(Ordering::Relaxed), 2);
        assert!(!Arc::ptr_eq(&m1, &m2));

        // In-place rewrite changing size/content.
        let v3 = test_parquet((0..400).collect(), true);
        std::fs::write(&path, &v3).unwrap();
        let mut r3 = PinnedLocalFileReader::open(path.clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(meta_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        let m3 = r3.get_metadata(None).await.unwrap();
        assert_eq!(m3.file_metadata().num_rows(), 400);
        assert_eq!(meta_cache.parse_count.load(Ordering::Relaxed), 3);

        // 2. LocalFS::put_object same-size overwrite and delete_prefix invalidate
        // PINNED_METADATA_CACHE through FSConfig::register_local_cache_invalidator.
        let storage = LocalFS::new(dir.path().to_path_buf());
        let rel = RelativePath::new("stream/date=2026-01-01/big.parquet");
        let a = test_parquet(vec![1, 2, 3], true);
        let b = test_parquet(vec![4, 5, 6], true);
        assert_eq!(a.len(), b.len());
        storage.put_object(rel, a.clone(), &None).await.unwrap();

        let abs = storage.path_in_root(rel);
        let fp_a = LocalFileFingerprint::from_metadata(&std::fs::metadata(&abs).unwrap()).unwrap();
        let obj = fs_path_to_object_path(&abs);
        let ctx = SessionContext::new();
        let local_store: Arc<dyn ObjectStore> = Arc::new(LocalFileSystem::new());

        let run_pinned_query = |size: u64| {
            let ctx = ctx.clone();
            let local_store = local_store.clone();
            let obj = obj.clone();
            async move {
                let plan = build_parquet_plan(
                    &ctx,
                    ObjectStoreUrl::parse("file:///").unwrap(),
                    vec![PartitionedFile::new(obj.as_ref().to_owned(), size)],
                )
                .await;
                let installed = install_with_policy(
                    plan,
                    local_store,
                    ParquetCachePolicy::LocalImmutable {
                        scope: 1002,
                        budget: MAX_BYTES,
                        max_file_bytes: 64,
                        validate: LocalValidationMode::InProcessInvalidation,
                    },
                    Arc::new(RequestView::default()),
                )
                .unwrap();
                collect_i64_values(installed, &ctx).await
            }
        };

        assert_eq!(
            run_pinned_query(a.len() as u64).await.unwrap(),
            vec![1, 2, 3]
        );
        assert!(
            PINNED_METADATA_CACHE.contains_fp(&fp_a),
            "pinned metadata must be resident after scan"
        );

        storage.put_object(rel, b.clone(), &None).await.unwrap();
        assert!(
            !PINNED_METADATA_CACHE.contains_fp(&fp_a),
            "LocalFS::put_object must invalidate PINNED_METADATA_CACHE"
        );
        let fp_b = LocalFileFingerprint::from_metadata(&std::fs::metadata(&abs).unwrap()).unwrap();
        assert_eq!(
            run_pinned_query(b.len() as u64).await.unwrap(),
            vec![4, 5, 6]
        );
        assert!(PINNED_METADATA_CACHE.contains_fp(&fp_b));

        storage
            .delete_prefix(RelativePath::new("stream/date=2026-01-01"), &None)
            .await
            .unwrap();
        assert!(
            !PINNED_METADATA_CACHE.contains_fp(&fp_b),
            "LocalFS::delete_prefix must evict PINNED_METADATA_CACHE entries"
        );

        // 3. PageIndexPolicy::Required on a file without page indexes errors
        // while still caching the parsed metadata for subsequent Skip/Optional calls.
        let no_idx_path = dir.path().join("no-page-index.parquet");
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(Int64Array::from(vec![10, 20, 30])) as arrow_array::ArrayRef,
        )])
        .unwrap();
        let mut raw = Vec::new();
        let props = WriterProperties::builder()
            .set_offset_index_disabled(true)
            .build();
        let mut writer = ArrowWriter::try_new(&mut raw, batch.schema(), Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        std::fs::write(&no_idx_path, &raw).unwrap();

        let no_idx_cache: &'static PinnedMetadataCache =
            Box::leak(Box::new(PinnedMetadataCache::new()));
        let required_opts =
            ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Required);
        let optional_opts =
            ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional);

        let mut r_req = PinnedLocalFileReader::open(no_idx_path.clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(no_idx_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        assert!(
            r_req.get_metadata(Some(&required_opts)).await.is_err(),
            "Required page index must error when absent in file"
        );
        assert_eq!(no_idx_cache.parse_count.load(Ordering::Relaxed), 1);
        assert_eq!(no_idx_cache.len(), 1);

        // A brand-new reader requesting Skip or Optional hits cache with 0 parses.
        let mut r_opt = PinnedLocalFileReader::open(no_idx_path, fm)
            .await
            .unwrap()
            .with_metadata_cache(no_idx_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        assert_eq!(
            r_opt
                .get_metadata(None)
                .await
                .unwrap()
                .file_metadata()
                .num_rows(),
            3
        );
        assert_eq!(
            r_opt
                .get_metadata(Some(&optional_opts))
                .await
                .unwrap()
                .file_metadata()
                .num_rows(),
            3
        );
        assert_eq!(
            no_idx_cache.parse_count.load(Ordering::Relaxed),
            1,
            "Optional/Skip calls must reuse cached metadata even when file lacks page indexes"
        );
    }

    #[tokio::test]
    async fn pinned_metadata_cache_budget_eviction_and_pressure_relief() {
        let _soft_guard = crate::handlers::http::resource_check::SOFT_PRESSURE_TEST_LOCK
            .lock()
            .await;
        let _guard = GLOBAL_CACHE_TEST_LOCK.lock().await;
        clear_cache();

        let dir = tempfile::tempdir().unwrap();
        let metrics = ExecutionPlanMetricsSet::new();
        let fm = ParquetFileMetrics::new(0, "evict.parquet", &metrics);

        let mut paths = Vec::new();
        let mut fps = Vec::new();
        for i in 0..3i64 {
            let bytes = test_parquet((i * 100..(i + 1) * 100).collect(), true);
            let p = dir.path().join(format!("evict-{i}.parquet"));
            std::fs::write(&p, &bytes).unwrap();
            fps.push(LocalFileFingerprint::from_metadata(&std::fs::metadata(&p).unwrap()).unwrap());
            paths.push(p);
        }

        // Measure one entry's exact memory_size().
        let probe_cache: &'static PinnedMetadataCache =
            Box::leak(Box::new(PinnedMetadataCache::new()));
        let mut probe_reader = PinnedLocalFileReader::open(paths[0].clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(probe_cache, DEFAULT_PINNED_METADATA_CACHE_SIZE);
        let entry_size = probe_reader.get_metadata(None).await.unwrap().memory_size();
        assert!(entry_size > 0);

        // Budget fits 2 entries, NOT 3.
        let budget = entry_size * 2 + (entry_size / 2);
        let cache: &'static PinnedMetadataCache = Box::leak(Box::new(PinnedMetadataCache::new()));

        let load = |idx: usize| {
            let p = paths[idx].clone();
            let fm = fm.clone();
            async move {
                let mut reader = PinnedLocalFileReader::open(p, fm)
                    .await
                    .unwrap()
                    .with_metadata_cache(cache, budget);
                reader.get_metadata(None).await.unwrap()
            }
        };

        let _ = load(0).await;
        let _ = load(1).await;
        assert_eq!(cache.len(), 2);
        assert!(cache.bytes() <= budget);
        assert_eq!(cache.parse_count.load(Ordering::Relaxed), 2);

        // Promote entry 0 to MRU so entry 1 is LRU.
        let _ = load(0).await;
        assert_eq!(cache.parse_count.load(Ordering::Relaxed), 2);

        // Loading entry 2 must evict LRU entry 1 and keep entries 0 and 2.
        let _ = load(2).await;
        assert_eq!(cache.parse_count.load(Ordering::Relaxed), 3);
        assert_eq!(cache.len(), 2);
        assert!(cache.bytes() <= budget);
        assert!(cache.contains_fp(&fps[0]), "MRU entry 0 must remain cached");
        assert!(!cache.contains_fp(&fps[1]), "LRU entry 1 must be evicted");
        assert!(cache.contains_fp(&fps[2]), "new entry 2 must be cached");

        // Re-loading evicted entry 1 re-parses and keeps bytes <= budget.
        let _ = load(1).await;
        assert_eq!(cache.parse_count.load(Ordering::Relaxed), 4);
        assert!(cache.bytes() <= budget);
        assert!(cache.contains_fp(&fps[1]));

        // Zero budget and oversized single-entry budget must admit nothing.
        let zero_cache: &'static PinnedMetadataCache =
            Box::leak(Box::new(PinnedMetadataCache::new()));
        let mut r_zero = PinnedLocalFileReader::open(paths[0].clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(zero_cache, 0);
        assert!(r_zero.get_metadata(None).await.is_ok());
        assert_eq!(zero_cache.len(), 0);
        assert_eq!(zero_cache.bytes(), 0);

        let tiny_cache: &'static PinnedMetadataCache =
            Box::leak(Box::new(PinnedMetadataCache::new()));
        let mut r_tiny = PinnedLocalFileReader::open(paths[0].clone(), fm.clone())
            .await
            .unwrap()
            .with_metadata_cache(tiny_cache, entry_size - 1);
        assert!(r_tiny.get_metadata(None).await.is_ok());
        assert_eq!(tiny_cache.len(), 0);
        assert_eq!(tiny_cache.bytes(), 0);

        // Global PINNED_METADATA_CACHE must be cleared by soft memory pressure relief.
        let mut r_global = PinnedLocalFileReader::open(paths[0].clone(), fm)
            .await
            .unwrap();
        let _ = r_global.get_metadata(None).await.unwrap();
        assert!(PINNED_METADATA_CACHE.contains_fp(&fps[0]));
        crate::handlers::http::resource_check::run_soft_pressure_relief();
        assert!(!PINNED_METADATA_CACHE.contains_fp(&fps[0]));
        assert_eq!(PINNED_METADATA_CACHE.bytes(), 0);
    }
}
