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

//! What a cold scan of manifest-listed files reads from the store, against
//! real Parquet files.

use std::sync::Arc;

use arrow_array::{ArrayRef, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use datafusion::datasource::physical_plan::FileScanConfigBuilder;
use datafusion::{
    datasource::source::DataSourceExec,
    execution::object_store::ObjectStoreUrl,
    prelude::{SessionConfig, SessionContext},
};
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};
use parquet::{
    arrow::ArrowWriter,
    file::{metadata::ParquetMetaDataReader, properties::WriterProperties},
};

use super::{build_parquet_scan_components, parquet_tail_hint, partitioned_files};
use crate::{
    catalog::{
        column::Column,
        manifest::{File, create_from_parquet_metadata},
    },
    event::DEFAULT_TIMESTAMP_KEY,
    query::PARQUET_METADATA_SIZE_HINT,
    storage::{StorageMetricWindow, metrics_layer::MetricLayer},
};

const COLUMNS: usize = 12;
const ROW_GROUPS: usize = 3;

/// Incompressible columns, several row groups, page indexes and bloom
/// filters: everything that can sit between the column data and the footer.
fn parquet(rows: usize) -> (SchemaRef, Vec<u8>) {
    let schema = Arc::new(Schema::new(
        (0..COLUMNS)
            .map(|i| Field::new(format!("c{i}"), DataType::Int64, false))
            .collect::<Vec<_>>(),
    ));
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let columns = (0..COLUMNS)
        .map(|_| {
            Arc::new(Int64Array::from_iter_values((0..rows).map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as i64
            }))) as ArrayRef
        })
        .collect();
    let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
    let properties = WriterProperties::builder()
        .set_max_row_group_row_count(Some(rows / ROW_GROUPS))
        .set_bloom_filter_enabled(true)
        .set_bloom_filter_max_ndv(64)
        .build();
    let mut body = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut body, schema.clone(), Some(properties)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    (schema, body)
}

fn manifest_file(path: &str, body: &[u8]) -> File {
    let metadata = ParquetMetaDataReader::new()
        .parse_and_finish(&bytes::Bytes::copy_from_slice(body))
        .unwrap();
    create_from_parquet_metadata(path.to_owned(), body.len() as u64, &metadata)
}

#[tokio::test]
async fn cold_scan_reads_the_footer_and_not_a_fixed_tail() {
    let provider = "parquet-tail-hint";
    let store: Arc<dyn ObjectStore> = Arc::new(MetricLayer::new(InMemory::new(), provider));
    let (schema, body) = parquet(9_000);
    // Large enough not to be read whole by the small-file cache, and smaller
    // than the fixed hint, which used to fetch all of it for the footer.
    assert!(body.len() as u64 > parseable_query_core::small_file_cache::MAX_FILE);
    assert!(body.len() < PARQUET_METADATA_SIZE_HINT);
    store
        .put(&Path::from("tail/a.parquet"), body.clone().into())
        .await
        .unwrap();
    let file = manifest_file("tail/a.parquet", &body);
    let column_bytes = file.columns[0].compressed_size;
    let tail = parquet_tail_hint(file.file_size, &file.columns) as u64;

    let mut config = SessionConfig::new();
    let options = &mut config.options_mut().execution.parquet;
    options.metadata_size_hint = Some(PARQUET_METADATA_SIZE_HINT);
    options.enable_page_index = true;
    let context = SessionContext::new_with_config(config);
    let url = ObjectStoreUrl::parse("s3://parquet-tail-hint").unwrap();
    context
        .runtime_env()
        .register_object_store(url.as_ref(), store);
    let (groups, _, _) =
        partitioned_files(&schema, &None, vec![file], 1, false, DEFAULT_TIMESTAMP_KEY);
    let (_, source) = build_parquet_scan_components(schema, &[], &context.state()).unwrap();
    let mut builder = FileScanConfigBuilder::new(url, Arc::new(source));
    for group in groups {
        builder = builder.with_file_group(group.into());
    }
    let plan = DataSourceExec::from_data_source(
        builder
            .with_projection_indices(Some(vec![0]))
            .unwrap()
            .build(),
    );

    let window = StorageMetricWindow::start(provider);
    let batches = datafusion::physical_plan::collect(plan, context.task_ctx())
        .await
        .unwrap();
    let read = window.delta();
    assert_eq!(
        batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        9_000
    );
    assert!(
        read.read_bytes <= tail + column_bytes,
        "read {} bytes of a {}-byte file; its tail is {tail} and the column {column_bytes}",
        read.read_bytes,
        body.len(),
    );
    // One read for all the metadata, then one per row group: a hint that is
    // too small needs another read before the first page.
    assert_eq!(
        read.get_requests + read.get_ranges_requests,
        1 + ROW_GROUPS as u64,
        "{read:?}"
    );
}

#[test]
fn tail_hint_covers_footer_and_page_indexes() {
    let (_, body) = parquet(3_000);
    let file = manifest_file("a.parquet", &body);
    let data = file.columns.iter().map(|c| c.compressed_size).sum::<u64>();
    let hint = parquet_tail_hint(file.file_size, &file.columns);
    assert_eq!(hint as u64, body.len() as u64 - data);

    let metadata = ParquetMetaDataReader::new()
        .parse_and_finish(&bytes::Bytes::from(body.clone()))
        .unwrap();
    let first_index = metadata
        .row_groups()
        .iter()
        .flat_map(|group| group.columns())
        .flat_map(|column| [column.column_index_offset(), column.offset_index_offset()])
        .map(|offset| offset.expect("file has page indexes"))
        .min()
        .unwrap();
    assert!(hint >= body.len() - first_index as usize);
}

#[test]
fn unknown_or_inconsistent_sizes_never_shrink_the_hint_below_the_metadata() {
    let column = |compressed_size| Column {
        name: "a".into(),
        stats: None,
        uncompressed_size: 0,
        compressed_size,
        null_count: None,
        stats_provenance: None,
    };
    // No columns recorded: the whole file may be metadata.
    assert_eq!(parquet_tail_hint(1_000, &[]), 1_000);
    assert_eq!(parquet_tail_hint(u64::MAX, &[]), PARQUET_METADATA_SIZE_HINT);
    // More column data than file, or no room left for a footer.
    assert_eq!(
        parquet_tail_hint(1_000, &[column(600), column(600)]),
        PARQUET_METADATA_SIZE_HINT
    );
    assert_eq!(
        parquet_tail_hint(1_000, &[column(995)]),
        PARQUET_METADATA_SIZE_HINT
    );
    assert_eq!(parquet_tail_hint(1_000, &[column(600)]), 400);
}
