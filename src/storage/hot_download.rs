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

//! Downloads of whole Parquet objects into the hot tier, for every cloud store.
//!
//! The manifest records the size of each file, so nothing has to ask the store
//! for it first. The size is still checked: every response carries the size of
//! the whole object, and one that differs from the manifest fails the download
//! before anything becomes visible.

use std::{
    ops::Range,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

use chrono::Utc;
use futures::{StreamExt, TryStreamExt};
use object_store::{GetOptions, ObjectStore, path::Path};
use relative_path::RelativePath;

use super::{ObjectStorageError, partial_path, to_object_store_path, write_all_at};
use crate::{
    metrics::{
        increment_bytes_scanned_in_object_store_calls_by_date,
        increment_files_scanned_in_object_store_calls_by_date,
        increment_object_store_calls_by_date,
        increment_partial_file_scans_in_object_store_calls_by_date,
    },
    parseable::{DEFAULT_TENANT, PARSEABLE},
};

/// Downloads the `size` bytes of the object at `path` to `write_path`, which
/// only appears once the file is complete.
pub(super) async fn download<S: ObjectStore>(
    client: &S,
    path: &RelativePath,
    tenant_id: &Option<String>,
    write_path: PathBuf,
    size: u64,
) -> Result<(), ObjectStorageError> {
    let chunk = PARSEABLE.options.hot_tier_download_chunk_size;
    let concurrency = PARSEABLE.options.hot_tier_download_concurrency as usize;
    let src = to_object_store_path(path);
    let requests = publish(client, &src, &write_path, size, chunk, concurrency).await?;

    let tenant = tenant_id.as_deref().unwrap_or(DEFAULT_TENANT);
    let date = Utc::now().date_naive().to_string();
    increment_object_store_calls_by_date("GET", &date, tenant);
    increment_files_scanned_in_object_store_calls_by_date("GET", 1, &date, tenant);
    increment_bytes_scanned_in_object_store_calls_by_date("GET", size, &date, tenant);
    increment_partial_file_scans_in_object_store_calls_by_date("GET", requests, &date, tenant);
    Ok(())
}

/// Fetches into a partial file next to `write_path`, then renames it. A
/// failure leaves neither behind.
async fn publish<S: ObjectStore>(
    client: &S,
    src: &Path,
    write_path: &FsPath,
    size: u64,
    chunk: u64,
    concurrency: usize,
) -> Result<u64, ObjectStorageError> {
    let partial = partial_path(write_path)?;
    let requests = match fetch(client, src, &partial, size, chunk, concurrency).await {
        Ok(requests) => requests,
        Err(e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(e);
        }
    };
    if let Err(e) = tokio::fs::rename(&partial, write_path).await {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(e.into());
    }
    Ok(requests)
}

/// Writes the object to `partial` and returns how many requests that took: one
/// plain GET up to `chunk` bytes, and one ranged GET per chunk above it.
#[tracing::instrument(
    name = "object_store.hot_tier_download",
    skip(client, partial, chunk, concurrency),
    fields(path = %src),
    err
)]
async fn fetch<S: ObjectStore>(
    client: &S,
    src: &Path,
    partial: &FsPath,
    size: u64,
    chunk: u64,
    concurrency: usize,
) -> Result<u64, ObjectStorageError> {
    if let Some(parent) = partial.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let file = tokio::fs::File::create(partial).await?;
    file.set_len(size).await?;
    let file = Arc::new(file.into_std().await);

    let ranges: Vec<Option<Range<u64>>> = if size <= chunk {
        vec![None]
    } else {
        (0..size)
            .step_by(chunk as usize)
            .map(|start| Some(start..(start + chunk).min(size)))
            .collect()
    };
    let requests = ranges.len() as u64;

    futures::stream::iter(ranges)
        .map(|range| {
            let file = file.clone();
            async move {
                let expected = range.clone().unwrap_or(0..size);
                let options = GetOptions {
                    range: range.map(Into::into),
                    ..Default::default()
                };
                let response = client.get_opts(src, options).await?;
                // A range of a larger object has the expected length, so the
                // length of the body alone would not reveal the difference.
                if response.meta.size != size {
                    return Err(ObjectStorageError::Custom(format!(
                        "{src} is {} bytes in the object store, its manifest entry says {size}",
                        response.meta.size
                    )));
                }
                let bytes = response.bytes().await?;
                if bytes.len() as u64 != expected.end - expected.start {
                    return Err(ObjectStorageError::Custom(format!(
                        "short read for {src}: expected bytes {expected:?}, got {}",
                        bytes.len()
                    )));
                }
                tokio::task::spawn_blocking(move || write_all_at(&file, &bytes, expected.start))
                    .await
                    .map_err(|e| ObjectStorageError::Custom(format!("join: {e}")))??;
                Ok(())
            }
        })
        .buffer_unordered(concurrency)
        .try_collect::<()>()
        .await?;
    Ok(requests)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::stream::BoxStream;
    use object_store::{
        CopyOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStoreExt,
        PutMultipartOptions, PutOptions, PutPayload, PutResult, Result as StoreResult,
        memory::InMemory,
    };

    use super::*;

    /// An in-memory store that records what is asked of it.
    #[derive(Debug, Default)]
    struct Recording {
        inner: InMemory,
        gets: Mutex<Vec<(bool, Option<GetRange>)>>,
    }

    impl std::fmt::Display for Recording {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Recording({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for Recording {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> StoreResult<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }
        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> StoreResult<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }
        async fn get_opts(&self, location: &Path, options: GetOptions) -> StoreResult<GetResult> {
            let request = (options.head, options.range.clone());
            self.gets.lock().unwrap().push(request);
            self.inner.get_opts(location, options).await
        }
        fn delete_stream(
            &self,
            locations: BoxStream<'static, StoreResult<Path>>,
        ) -> BoxStream<'static, StoreResult<Path>> {
            self.inner.delete_stream(locations)
        }
        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, StoreResult<ObjectMeta>> {
            self.inner.list(prefix)
        }
        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> StoreResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }
        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> StoreResult<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    const CHUNK: u64 = 10;

    async fn stored(body: &[u8]) -> (Recording, Path) {
        let (store, path) = (Recording::default(), Path::from("logs/a.parquet"));
        store.put(&path, body.to_vec().into()).await.unwrap();
        (store, path)
    }

    #[tokio::test]
    async fn small_file_is_one_plain_get_and_large_file_one_get_per_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("minute=00/a.parquet.partial");
        let body: Vec<u8> = (0..25).collect();
        for (size, ranges) in [
            (0, vec![None]),
            (9, vec![None]),
            (10, vec![None]),
            (25, vec![Some(0..10), Some(10..20), Some(20..25)]),
        ] {
            let (store, path) = stored(&body[..size]).await;
            let requests = fetch(&store, &path, &partial, size as u64, CHUNK, 4).await;

            assert_eq!(requests.unwrap(), ranges.len() as u64);
            assert_eq!(std::fs::read(&partial).unwrap(), &body[..size]);
            let expected: Vec<_> = ranges
                .into_iter()
                .map(|range| (false, range.map(GetRange::Bounded)))
                .collect();
            assert_eq!(*store.gets.lock().unwrap(), expected, "no HEAD at {size}");
        }
    }

    #[tokio::test]
    async fn another_size_than_the_manifests_fails_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("a.parquet.partial");
        // Shorter and longer objects, with one request and with several. The
        // ranges of a longer object are all served in full.
        for (stored_size, manifest_size) in [(8, 9), (9, 8), (24, 25), (26, 25), (25, 9), (9, 25)] {
            let (store, path) = stored(&vec![7; stored_size]).await;
            let result = fetch(&store, &path, &partial, manifest_size, CHUNK, 4).await;
            assert!(
                result.is_err(),
                "{stored_size} stored, {manifest_size} listed"
            );
        }
    }

    #[tokio::test]
    async fn failed_download_leaves_no_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.parquet");
        let (store, path) = stored(&[1, 2, 3]).await;

        let truncated = publish(&store, &path, &target, 4, CHUNK, 4).await;
        assert!(truncated.is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        publish(&store, &path, &target, 3, CHUNK, 4).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), [1, 2, 3]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
