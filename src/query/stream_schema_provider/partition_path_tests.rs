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

//! Custom partition values with characters that object stores encode in keys.
//!
//! Local stores and the hot tier have the plain value on disk, and manifests spell it that way
//! for every store. Each value has one file with the value's position as its only `id`, so a scan
//! that takes one value for another is seen.

use std::{
    fs,
    path::{Path, PathBuf},
};

use arrow_array::{Int64Array, RecordBatch};
use arrow_schema::{DataType, Field};
use chrono::NaiveDate;
use clap::Args;
use datafusion::{physical_plan::collect, prelude::SessionContext};
use object_store::{
    ObjectStore, ObjectStoreExt, local::LocalFileSystem, memory::InMemory, path::Path as StorePath,
};
use parquet::arrow::ArrowWriter;
use relative_path::{RelativePath, RelativePathBuf};
use temp_dir::TempDir;

use super::*;
use crate::{
    catalog::create_from_parquet_file,
    storage::{AzureBlobConfig, LocalFS, ObjectStorageProvider, S3Config, to_object_store_path},
    test_http::serve_keep_alive,
};

const VALUES: [&str; 14] = [
    "plain",
    "München",
    "São Paulo",
    "50%",
    "50%25",
    "50%2525",
    "tag#1",
    "tag%231",
    "what?",
    "a*b",
    "[x]",
    "~x|y",
    // Names of files here, and neither the parent directory nor a separator.
    "%2e%2e",
    "%2F",
];

fn key(value: &str) -> RelativePathBuf {
    format!("app/date=2026-10-17/hour=12/minute=29/city={value}/host.data.1.parquet").into()
}

fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]))
}

/// A staged file for each value, with its key.
fn staged(dir: &TempDir) -> Vec<(RelativePathBuf, PathBuf)> {
    let write = |(id, value): (usize, &&str)| {
        let path = dir.path().join(format!("{id}.parquet"));
        let ids = Arc::new(Int64Array::from(vec![id as i64]));
        let batch = RecordBatch::try_new(schema(), vec![ids]).unwrap();
        let file = fs::File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        (key(value), path)
    };
    VALUES.iter().enumerate().map(write).collect()
}

fn manifest(storage: &dyn ObjectStorage, files: &[(RelativePathBuf, PathBuf)]) -> Vec<File> {
    let entry = |(key, path): &(RelativePathBuf, PathBuf)| {
        create_from_parquet_file(storage.absolute_url(key).to_string(), path).unwrap()
    };
    files.iter().map(entry).collect()
}

fn client<C: Args + ObjectStorageProvider>(options: &[(&str, &str)]) -> Arc<dyn ObjectStorage> {
    let arguments = options.iter().flat_map(|(name, value)| [*name, *value]);
    let matches = C::augment_args(clap::Command::new("store"))
        .get_matches_from(std::iter::once("store").chain(arguments));
    C::from_arg_matches(&matches).unwrap().construct_client()
}

fn s3(endpoint: &str) -> Arc<dyn ObjectStorage> {
    client::<S3Config>(&[
        ("--endpoint-url", endpoint.trim_end_matches('/')),
        ("--access-key-id", "key"),
        ("--secret-key", "secret"),
        ("--region", "us-east-1"),
        ("--bucket-name", "partition-paths"),
    ])
}

fn azure(endpoint: &str) -> Arc<dyn ObjectStorage> {
    client::<AzureBlobConfig>(&[
        ("--endpoint-url", endpoint.trim_end_matches('/')),
        ("--account", "account"),
        ("--access-key", "a2V5"),
        ("--container", "partition-paths"),
    ])
}

/// A bucket with the files under the keys that uploads give them.
async fn bucket(
    context: &SessionContext,
    store_url: url::Url,
    files: &[(RelativePathBuf, PathBuf)],
) -> Arc<InMemory> {
    let bucket = Arc::new(InMemory::new());
    for (key, path) in files {
        let body = fs::read(path).unwrap().into();
        let key = to_object_store_path(key);
        bucket.put(&key, body).await.unwrap();
    }
    context.register_object_store(&store_url, bucket.clone());
    bucket
}

fn provider() -> StandardTableProvider {
    crate::parseable::install_default_test_parseable();
    StandardTableProvider {
        schema: schema(),
        storage_schema: schema(),
        stream: "app".to_owned(),
        tenant_id: None,
        time_partition: None,
        hot_tier_guarded: true,
        planning_cache: None,
    }
}

async fn ids(context: &SessionContext, plans: Vec<Arc<dyn ExecutionPlan>>) -> Vec<i64> {
    let mut ids = Vec::new();
    for plan in plans {
        for batch in collect(plan, context.task_ctx()).await.unwrap() {
            let column = batch.column(0).as_any().downcast_ref::<Int64Array>();
            ids.extend_from_slice(column.unwrap().values());
        }
    }
    ids.sort_unstable();
    ids
}

/// The rows of files in a manifest of the store at `store_url`.
async fn published(context: &SessionContext, store_url: url::Url, files: Vec<File>) -> Vec<i64> {
    let mut plans = Vec::new();
    provider()
        .push_manifest_parquet_plans(
            &mut plans,
            ObjectStoreUrl::parse(store_url).unwrap(),
            files,
            ParquetScanSource::Published,
            DEFAULT_TIMESTAMP_KEY,
            None,
            &ExactTimeFilterPlan::new(&[], &None),
            None,
            &context.state(),
        )
        .await
        .unwrap();
    ids(context, plans).await
}

/// The rows of files that are in no manifest.
async fn listed(context: &SessionContext, storage: Arc<dyn ObjectStorage>) -> Vec<i64> {
    let day = NaiveDate::from_ymd_opt(2026, 10, 17).unwrap();
    let minute = |minute| day.and_hms_opt(12, minute, 0).unwrap();
    let time_filters = [
        PartialTimeFilter::Low(Bound::Included(minute(29))),
        PartialTimeFilter::High(Bound::Excluded(minute(30))),
    ];
    let table = ListingTableBuilder::new("app".to_owned())
        .populate_via_listing(storage.clone(), &time_filters)
        .await
        .unwrap()
        .build(schema(), |prefixes| storage.query_prefixes(prefixes), None)
        .unwrap()
        .expect("files are listed");
    let plan = table.scan(&context.state(), None, &[], None).await.unwrap();
    ids(context, vec![plan]).await
}

fn all() -> Vec<i64> {
    (0..VALUES.len() as i64).collect()
}

#[tokio::test]
async fn a_local_store_is_read_by_the_names_on_disk() {
    let (staging, store) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    // Not only the partition can have such a name.
    let root = store.path().join("Überwachung 50%");
    let storage: Arc<dyn ObjectStorage> = Arc::new(LocalFS::new(root.clone()));
    let staged = staged(&staging);
    let files = manifest(storage.as_ref(), &staged);
    for (key, path) in &staged {
        // As an upload does.
        let stored = root.join(key.as_str());
        fs::create_dir_all(stored.parent().unwrap()).unwrap();
        fs::copy(path, stored).unwrap();
    }
    let context = SessionContext::new();
    for (id, file) in files.iter().enumerate() {
        let rows = published(&context, storage.store_url(), vec![file.clone()]).await;
        assert_eq!(rows, [id as i64], "{}", file.file_path);
    }
    assert_eq!(published(&context, storage.store_url(), files).await, all());
    assert_eq!(listed(&context, storage).await, all());
}

/// Reads all files from an object store. `client` makes one for an endpoint, and `listing` is its
/// answer with the directories that it finds.
async fn read_object_store(
    client: fn(&str) -> Arc<dyn ObjectStorage>,
    listing: fn(&[StorePath]) -> String,
) {
    let staging = TempDir::new().unwrap();
    let staged = staged(&staging);
    let context = SessionContext::new();
    let bucket = bucket(&context, client("http://127.0.0.1:9").store_url(), &staged).await;
    // The directories at the prefix that is asked for. The client names the bucket itself.
    let server = serve_keep_alive(move |request| {
        let url = url::Url::parse(&format!("http://store{}", request.path)).unwrap();
        if url.path().trim_end_matches('/') != "/partition-paths" {
            return (404, String::new(), String::new());
        }
        let prefix = url.query_pairs().find(|(key, _)| key == "prefix");
        let prefix = StorePath::parse(prefix.map_or_else(String::new, |(_, v)| v.into())).unwrap();
        let listed =
            futures::executor::block_on(bucket.list_with_delimiter(Some(&prefix))).unwrap();
        (200, String::new(), listing(&listed.common_prefixes))
    })
    .await;
    let storage = client(&server.base_url);
    let files = manifest(storage.as_ref(), &staged);
    for (id, file) in files.iter().enumerate() {
        let rows = published(&context, storage.store_url(), vec![file.clone()]).await;
        assert_eq!(rows, [id as i64], "{}", file.file_path);
    }
    assert_eq!(published(&context, storage.store_url(), files).await, all());
    assert_eq!(listed(&context, storage).await, all());
}

#[tokio::test]
async fn s3_is_read_by_its_encoded_keys() {
    read_object_store(s3, |directories| {
        let directories = directories
            .iter()
            .map(|path| format!("<CommonPrefixes><Prefix>{path}/</Prefix></CommonPrefixes>"));
        format!(
            "<ListBucketResult><IsTruncated>false</IsTruncated>{}</ListBucketResult>",
            directories.collect::<String>()
        )
    })
    .await;
}

#[tokio::test]
async fn azure_is_read_by_its_encoded_keys() {
    read_object_store(azure, |directories| {
        let directories = directories
            .iter()
            .map(|path| format!("<BlobPrefix><Name>{path}/</Name></BlobPrefix>"));
        format!(
            "<EnumerationResults><Blobs>{}</Blobs><NextMarker/></EnumerationResults>",
            directories.collect::<String>()
        )
    })
    .await;
}

#[tokio::test]
async fn the_hot_tier_is_read_by_the_names_on_disk() {
    let (staging, hot_tier) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let staged = staged(&staging);
    let context = SessionContext::new();
    let storage = s3("http://127.0.0.1:9");
    bucket(&context, storage.store_url(), &staged).await;
    let mut files = manifest(storage.as_ref(), &staged);
    let root: &'static Path = Box::leak(hot_tier.path().to_owned().into_boxed_path());
    let manager = HotTierManager::new(root, tokio::sync::mpsc::unbounded_channel().0);
    // Every second file is in the hot tier, where a download puts it.
    for ((_, path), file) in staged.iter().zip(&files).step_by(2) {
        let cached = root.join(&file.file_path);
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::copy(path, cached).unwrap();
    }
    let mut plans = Vec::new();
    provider()
        .get_hottier_exectuion_plan(
            &mut plans,
            &manager,
            &mut files,
            None,
            &ExactTimeFilterPlan::new(&[], &None),
            None,
            &context.state(),
            None,
        )
        .await
        .unwrap();
    let (cached, remote) = all().into_iter().partition::<Vec<_>, _>(|id| id % 2 == 0);
    assert_eq!(ids(&context, plans).await, cached);
    assert_eq!(
        published(&context, storage.store_url(), files).await,
        remote
    );
}

/// A name that says where to go is a name, or no file at all.
#[test]
fn no_value_leads_out_of_its_directory() {
    let store = LocalFileSystem::new();
    for value in ["%2e%2e", "%2E%2E", "%2F", "..%2F..", "%252e%252e", "..\\x"] {
        let path = format!("data/city={value}/{value}/a.parquet");
        let file = manifest_scan_file(path.clone(), 1, true);
        let on_disk = store.path_to_filesystem(file.path()).unwrap();
        assert_eq!(on_disk, Path::new("/").join(&path));
        let listed = LocalFS::new("/data".into()).query_prefixes(vec![format!("city={value}")]);
        assert_eq!(listed[0].prefix().as_ref(), format!("data/city={value}"));
        let key = to_object_store_path(RelativePath::new(&path));
        let listed = crate::storage::listing_url("s3://bucket".parse().unwrap(), key.as_ref());
        assert_eq!(listed.prefix(), &key);
    }
    for path in [
        "data/../a.parquet",
        "/data/city=x/../../../a.parquet",
        "../a",
    ] {
        let file = manifest_scan_file(path.to_owned(), 1, true);
        let on_disk = store.path_to_filesystem(file.path()).unwrap();
        assert!(!path_clean::clean(&on_disk).starts_with("/a"), "{path}");
        assert!(!on_disk.to_str().unwrap().contains("/../"), "{path}");
    }
}
