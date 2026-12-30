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

mod adopt;

pub(crate) use adopt::{UploadedFile, keep_uploaded_files};

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, OwnedRwLockReadGuard, RwLock as AsyncRwLock, mpsc};

use crate::{
    catalog::manifest::File,
    handlers::http::cluster::PMETA_STREAM_NAME,
    metrics::{
        HOT_TIER_ACTIVE_MISSING_BYTES, HOT_TIER_ACTIVE_MISSING_FILES, HOT_TIER_DOWNLOAD_BYTES,
        HOT_TIER_DOWNLOAD_OUTCOMES, HOT_TIER_INFLIGHT_FILES, HOT_TIER_INVENTORY_DURATION,
        HOT_TIER_OLDEST_MISSING_LAG_SECONDS, HOT_TIER_RESERVED_BYTES,
        HOT_TIER_SOURCE_WATERMARK_SECONDS, HOT_TIER_TICK_DURATION, HOT_TIER_USED_BYTES,
    },
    parseable::{DEFAULT_TENANT, PARSEABLE},
    storage::{ObjectStorageError, field_stats::DATASET_STATS_STREAM_NAME},
    tenants::TENANT_METADATA,
    utils::{
        disk::{DiskUtil, disk_usage_for_path},
        human_size::bytes_to_human_size,
    },
    validator::error::HotTierValidationError,
};
use chrono::{DateTime, NaiveDate, Utc};
use futures::{StreamExt, TryStreamExt};
use futures_util::TryFutureExt;
use object_store::{ObjectStoreExt, local::LocalFileSystem};
use parquet::errors::ParquetError;
use relative_path::RelativePathBuf;
use std::time::{Duration, Instant};
use tokio::fs::{self, DirEntry};
use tokio_stream::wrappers::ReadDirStream;
use tracing::{Instrument, error, info};

pub use parseable_hottier::{
    CURRENT_HOT_TIER_VERSION, INTERNAL_STREAM_HOT_TIER_SIZE_BYTES, MIN_STREAM_HOT_TIER_SIZE_BYTES,
    ManifestFiles, STREAM_HOT_TIER_FILENAME, SourceInventory, StreamHotTier, StreamKey,
};
use parseable_hottier::{
    DiskBudget, DiskReservation, DownloadFailures, QueryPin, ReclaimBudget, build_local_inventory,
    classify_manifest_files_with, floor_to_minute, hot_tier_disk_path as raw_hot_tier_disk_path,
    inventory_dates, local_file_size,
    local_state::{
        RuntimeState, cleanup_stale_partials, load_or_rebuild, persist_checkpoint, verify_bucket,
    },
    manifest_check_concurrency,
    planner::{self, WorkItem},
    reconcile_active_buckets, required_reclaim, run_bounded_newest_first,
};

pub(crate) fn hot_tier_disk_path(
    root: &Path,
    manifest_path: &str,
) -> object_store::Result<PathBuf> {
    raw_hot_tier_disk_path(root, manifest_path).map_err(|source| object_store::Error::Generic {
        store: "hot-tier",
        source: Box::new(source),
    })
}

pub enum HotTierMessage {
    StartTask(StreamKey),
    KillTask(StreamKey),
    // KillAll,
    StartAll,
}

pub static GLOBAL_HOTTIER: OnceLock<HotTierManager> = OnceLock::new();

/// Per-stream in-memory bookkeeping. Downloads run outside the lock.
#[derive(Default)]
struct StreamSyncState {
    sync: AsyncMutex<()>,
    failures: StdMutex<DownloadFailures>,
    runtime: AsyncMutex<RuntimeState>,
    /// The manifests the last pass read, so that the next one only reads those
    /// that have changed. Replaced as a whole, under `sync`.
    source: StdMutex<Arc<SourceInventory>>,
    eviction: Arc<AsyncRwLock<()>>,
    query_pins: StdMutex<HashMap<u64, QueryPin>>,
    next_query_pin: AtomicU64,
}

/// Keeps hot-tier buckets needed by an active query from being evicted.
pub struct HotTierQueryGuard {
    state: Arc<StreamSyncState>,
    pin_id: u64,
    _tenant_admission: Option<OwnedRwLockReadGuard<bool>>,
}

impl Drop for HotTierQueryGuard {
    fn drop(&mut self) {
        self.state
            .query_pins
            .lock()
            .expect("hot-tier query pins lock poisoned")
            .remove(&self.pin_id);
    }
}

impl StreamSyncState {
    fn bucket_is_pinned(&self, minute: &str) -> bool {
        self.query_pins
            .lock()
            .expect("hot-tier query pins lock poisoned")
            .values()
            .any(|pin| pin.contains(minute))
    }

    fn pin_query(self: &Arc<Self>, start: DateTime<Utc>, end: DateTime<Utc>) -> HotTierQueryGuard {
        let pin_id = self.next_query_pin.fetch_add(1, Ordering::Relaxed);
        self.query_pins
            .lock()
            .expect("hot-tier query pins lock poisoned")
            .insert(pin_id, QueryPin { start, end });
        HotTierQueryGuard {
            state: self.clone(),
            pin_id,
            _tenant_admission: None,
        }
    }
}

#[derive(Clone)]
struct DownloadContext {
    stream: String,
    tenant_id: Option<String>,
    tenant_label: String,
    state: Arc<StreamSyncState>,
    stream_root: PathBuf,
    quota: u64,
    disk_budget: DiskBudget,
    active: Arc<AtomicUsize>,
    maximum: Arc<AtomicUsize>,
}

enum DownloadTarget {
    Skip,
    Missing,
    Removed(u64),
}

struct PreparedWork {
    reservation: DiskReservation,
    _download_permits: tokio::sync::OwnedSemaphorePermit,
    item: WorkItem,
    minute: String,
    evicted_bytes: u64,
}

const GLOBAL_DOWNLOAD_BYTES: u32 = 256 * 1024 * 1024;
// Charge at least one default range per file to bound simultaneous small downloads, too.
const MIN_DOWNLOAD_CHARGE: u32 = 8 * 1024 * 1024;

#[derive(Debug, Default)]
struct TickStats {
    inventory_files: usize,
    missing_files: usize,
    missing_bytes: u64,
    downloaded: usize,
    failed: usize,
    capacity: usize,
    downloaded_bytes: u64,
    evicted_bytes: u64,
    max_in_flight: usize,
}

enum DownloadKind {
    Downloaded(u64),
    Failed,
    Capacity,
}

struct DownloadOutcome {
    kind: DownloadKind,
    evicted_bytes: u64,
}

impl DownloadOutcome {
    fn downloaded(bytes: u64, evicted_bytes: u64) -> Self {
        Self {
            kind: DownloadKind::Downloaded(bytes),
            evicted_bytes,
        }
    }

    fn failed(evicted_bytes: u64) -> Self {
        Self {
            kind: DownloadKind::Failed,
            evicted_bytes,
        }
    }

    fn capacity(evicted_bytes: u64) -> Self {
        Self {
            kind: DownloadKind::Capacity,
            evicted_bytes,
        }
    }
}

struct InFlightGuard {
    active: Arc<AtomicUsize>,
    stream: String,
    tenant: String,
}

impl InFlightGuard {
    fn new(
        active: Arc<AtomicUsize>,
        maximum: &AtomicUsize,
        stream: String,
        tenant: String,
    ) -> Self {
        let now = active.fetch_add(1, Ordering::Relaxed) + 1;
        maximum.fetch_max(now, Ordering::Relaxed);
        HOT_TIER_INFLIGHT_FILES
            .with_label_values(&[&stream, &tenant])
            .inc();
        Self {
            active,
            stream,
            tenant,
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
        HOT_TIER_INFLIGHT_FILES
            .with_label_values(&[&self.stream, &self.tenant])
            .dec();
    }
}

pub type HotTierResponse = Result<(), HotTierError>;

struct StreamTasks {
    latest: tokio::task::JoinHandle<()>,
}

pub struct HotTierManager {
    filesystem: LocalFileSystem,
    disk_budget: AsyncRwLock<Option<(Instant, DiskBudget)>>,
    disk_refresh: AsyncMutex<()>,
    download_bytes: Arc<tokio::sync::Semaphore>,
    hot_tier_path: &'static Path,
    tenant_gates: AsyncMutex<HashMap<String, Arc<AsyncRwLock<bool>>>>,
    state_cache: AsyncRwLock<HashMap<StreamKey, Arc<StreamSyncState>>>,
    /// Alive for as long as somebody holds or waits for them.
    state_init_locks: AsyncMutex<HashMap<StreamKey, Weak<AsyncMutex<()>>>>,
    tasks: AsyncRwLock<HashMap<StreamKey, StreamTasks>>,
    sender: mpsc::UnboundedSender<HotTierMessage>,
}

#[tokio::main(flavor = "multi_thread")]
pub async fn hottier_runtime(
    mut receiver: mpsc::UnboundedReceiver<HotTierMessage>,
    // sender: mpsc::UnboundedSender<HotTierResponse>,
) {
    while let Some(msg) = receiver.recv().await {
        match msg {
            HotTierMessage::StartTask((tenant_id, stream)) => {
                tokio::spawn(async move {
                    if let Some(htm) = GLOBAL_HOTTIER.get() {
                        htm.spawn_stream_task_inner(stream, tenant_id).await;
                    }
                });
            }
            HotTierMessage::KillTask((tenant_id, stream)) => {
                if let Some(htm) = GLOBAL_HOTTIER.get() {
                    htm.remove_stream(&stream, &tenant_id).await;
                }
            }
            HotTierMessage::StartAll => {
                let htm = GLOBAL_HOTTIER.get().unwrap();

                let startup_span = tracing::info_span!("hottier.startup.bootstrap");
                let span = startup_span.clone();
                tokio::spawn(
            async move {
                // pstats hot tier may need to be created on boot before any tasks
                // can pick it up.
                if let Err(e) = htm.create_pstats_hot_tier().await {
                    tracing::error!("Skipping pstats hot tier creation because of error: {e}");
                }
                let tenants = if let Some(tenants) = PARSEABLE.list_tenants() {
                    tenants.into_iter().map(Some).collect::<Vec<_>>()
                } else {
                    vec![None]
                };
                for tenant_id in tenants {
                    for stream in PARSEABLE.streams.list(&tenant_id) {
                        if htm.check_stream_hot_tier_exists(&stream, &tenant_id) {
                            let tenant_id = tenant_id.clone();

                            tokio::spawn(
                                async move {
                                    htm.spawn_stream_task_inner(stream, tenant_id).await;
                                }
                                .instrument(span.clone()),
                            );
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        } else {
                            // check for potential orphan directory on disk
                            let path = if let Some(tenant_id) = tenant_id.as_ref() {
                                htm.hot_tier_path.join(tenant_id).join(stream)
                            } else {
                                htm.hot_tier_path.join(stream)
                            };
                            if path.exists() {
                                // delete this entire folder as stream meta says no hottier for stream
                                if let Err(e) = fs::remove_dir_all(&path).await {
                                    tracing::error!(
                                        "Unable to remove orphaned hottier dir- `{path:?}` with error- {e}"
                                    );
                                };
                            }
                        }
                    }
                }
            }
            .instrument(startup_span.clone()),
        );
            }
        }
    }
}

impl HotTierManager {
    pub fn new(
        hot_tier_path: &'static Path,
        sender: mpsc::UnboundedSender<HotTierMessage>,
    ) -> Self {
        std::fs::create_dir_all(hot_tier_path).unwrap();
        HotTierManager {
            filesystem: LocalFileSystem::new(),
            disk_budget: AsyncRwLock::new(None),
            disk_refresh: AsyncMutex::new(()),
            download_bytes: Arc::new(tokio::sync::Semaphore::new(GLOBAL_DOWNLOAD_BYTES as usize)),
            hot_tier_path,
            tenant_gates: AsyncMutex::new(HashMap::new()),
            state_cache: AsyncRwLock::new(HashMap::new()),
            state_init_locks: AsyncMutex::new(HashMap::new()),
            tasks: AsyncRwLock::new(HashMap::new()),
            sender,
        }
    }

    async fn tenant_gate(&self, tenant_id: &str) -> Arc<AsyncRwLock<bool>> {
        self.tenant_gates
            .lock()
            .await
            .entry(tenant_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncRwLock::new(false)))
            .clone()
    }

    async fn tenant_admission(
        &self,
        tenant_id: &Option<String>,
    ) -> Result<Option<OwnedRwLockReadGuard<bool>>, ()> {
        let Some(tenant_id) = tenant_id else {
            return Ok(None);
        };
        let admission = self.tenant_gate(tenant_id).await.read_owned().await;
        if *admission || !TENANT_METADATA.contains_tenant(tenant_id) {
            return Err(());
        }
        Ok(Some(admission))
    }

    #[tracing::instrument(name = "hottier.startup", skip(self))]
    pub async fn start_all_tasks(&'static self) {
        let _ = tokio::spawn(async move {
            self.sender.send(HotTierMessage::StartAll).unwrap();
        })
        .instrument(tracing::Span::current())
        .await;
    }

    /// The lock under which the state of a stream is loaded, and its hot tier
    /// deleted. Everyone gets the same one while anyone has it.
    async fn state_init_lock(&self, key: &StreamKey) -> Arc<AsyncMutex<()>> {
        let mut locks = self.state_init_locks.lock().await;
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(key.clone(), Arc::downgrade(&lock));
        lock
    }

    /// Lazy-load and cache reconstructible local state for a (tenant, stream) pair.
    async fn get_or_load_state(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<Arc<StreamSyncState>, HotTierError> {
        let admission = self
            .tenant_admission(tenant_id)
            .await
            .map_err(|()| HotTierValidationError::NotFound(stream.to_owned()))?;
        let state = self
            .get_or_load_state_with_admission(stream, tenant_id)
            .await?;
        drop(admission);
        Ok(state)
    }

    async fn get_or_load_state_with_admission(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<Arc<StreamSyncState>, HotTierError> {
        let key: StreamKey = (tenant_id.clone(), stream.to_owned());
        {
            if let Some(state) = self.state_cache.read().await.get(&key).cloned() {
                return Ok(state);
            }
        }
        let init_lock = self.state_init_lock(&key).await;
        let _init_guard = init_lock.lock().await;
        if let Some(state) = self.state_cache.read().await.get(&key).cloned() {
            return Ok(state);
        }
        // Ensure the stream configuration exists before creating runtime state.
        self.read_hot_tier_config(stream, tenant_id).await?;
        let stream_root = self.stream_root(stream, tenant_id);
        match cleanup_stale_partials(stream_root.clone()).await {
            Ok(removed) if removed > 0 => info!(removed, "removed stale hot-tier partials"),
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        let runtime = load_or_rebuild(&stream_root).await?;
        let state = Arc::new(StreamSyncState {
            runtime: AsyncMutex::new(runtime),
            ..StreamSyncState::default()
        });
        self.state_cache.write().await.insert(key, state.clone());
        Ok(state)
    }

    fn stream_root(&self, stream: &str, tenant_id: &Option<String>) -> PathBuf {
        if let Some(tenant_id) = tenant_id {
            self.hot_tier_path.join(tenant_id).join(stream)
        } else {
            self.hot_tier_path.join(stream)
        }
    }

    pub fn disk_path(&self, manifest_path: &str) -> object_store::Result<PathBuf> {
        hot_tier_disk_path(self.hot_tier_path, manifest_path)
    }

    /// Prevent eviction of buckets in the queried time range while local files are in use.
    pub async fn query_guard(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HotTierQueryGuard, HotTierError> {
        let admission = self
            .tenant_admission(tenant_id)
            .await
            .map_err(|()| HotTierValidationError::NotFound(stream.to_owned()))?;
        let state = self
            .get_or_load_state_with_admission(stream, tenant_id)
            .await?;
        let registration_guard = state.eviction.read().await;
        let mut query_guard = state.pin_query(start, end);
        query_guard._tenant_admission = admission;
        drop(registration_guard);
        Ok(query_guard)
    }

    /// Stop the hot tier of a stream and delete its files.
    async fn remove_stream(&self, stream: &str, tenant_id: &Option<String>) {
        self.abort_stream_tasks(stream, tenant_id).await;
        let key: StreamKey = (tenant_id.clone(), stream.to_owned());
        // Uploads put files into the hot tier, too. Those that have its state
        // finish first, and then find that it is gone. The others cannot load
        // it before the directory is gone, and with it the configuration.
        let init_lock = self.state_init_lock(&key).await;
        let _init_guard = init_lock.lock().await;
        let state = self.state_cache.read().await.get(&key).cloned();
        let _sync = match &state {
            Some(state) => Some(state.sync.lock().await),
            None => None,
        };
        let path = self.stream_root(stream, tenant_id);
        if let Err(error) = fs::remove_dir_all(path).await {
            error!(%stream, ?tenant_id, ?error, "failed to delete the hot tier of a stream");
        }
        self.invalidate_state(stream, tenant_id).await;
    }

    /// Drop cached state for a stream (used after delete).
    pub async fn invalidate_state(&self, stream: &str, tenant_id: &Option<String>) {
        let key: StreamKey = (tenant_id.clone(), stream.to_owned());
        {
            self.state_cache.write().await.remove(&key);
        }
    }

    /// Stop all hot-tier work and discard cached state for a deleted tenant.
    pub async fn cleanup_tenant(&self, tenant_id: &str) {
        let tenant = Some(tenant_id.to_owned());
        let gate = self.tenant_gate(tenant_id).await;
        *gate.write().await = true;
        let removed_tasks = {
            let mut tasks = self.tasks.write().await;
            tasks
                .extract_if(|(task_tenant, _), _| task_tenant == &tenant)
                .map(|(_, task)| task)
                .collect::<Vec<_>>()
        };

        for task in removed_tasks {
            task.latest.abort();
            let _ = task.latest.await;
        }

        self.state_cache
            .write()
            .await
            .retain(|(state_tenant, _), _| state_tenant != &tenant);

        // Remove the tenant's on-disk hot-tier directory while the tenant gate
        // is closed so stale cached files cannot resurrect if the tenant is recreated.
        if !tenant_id.is_empty()
            && tenant_id != DEFAULT_TENANT
            && !tenant_id.starts_with('.')
            && !tenant_id.contains('/')
            && !tenant_id.contains('\\')
        {
            let tenant_dir = self.hot_tier_path.join(tenant_id);
            if let Err(err) = tokio::fs::remove_dir_all(&tenant_dir).await
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    tenant = tenant_id,
                    path = %tenant_dir.display(),
                    %err,
                    "Failed to remove hot-tier directory for deleted tenant"
                );
            }
        }
    }

    /// Remove the closed admission gate after tenant metadata is gone.
    pub async fn finish_tenant_cleanup(&self, tenant_id: &str) {
        self.tenant_gates.lock().await.remove(tenant_id);
    }

    /// get the total hot tier size for all streams
    #[tracing::instrument(
        name = "hottier.get_hot_tiers_size",
        skip(self),
        fields(current_stream = %current_stream, current_tenant = ?current_tenant_id),
        err
    )]
    pub async fn get_hot_tiers_size(
        &self,
        current_stream: &str,
        current_tenant_id: &Option<String>,
    ) -> Result<(u64, u64), HotTierError> {
        let mut total_hot_tier_size = 0;
        let mut total_hot_tier_used_size = 0;
        let tenants = if let Some(tenants) = PARSEABLE.list_tenants() {
            tenants.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        for tenant_id in tenants {
            for stream in PARSEABLE.streams.list(&tenant_id) {
                if self.check_stream_hot_tier_exists(&stream, &tenant_id)
                    && !(stream == current_stream && tenant_id == *current_tenant_id)
                {
                    let stream_hot_tier = self.get_hot_tier(&stream, &tenant_id).await?;
                    total_hot_tier_size += &stream_hot_tier.size;
                    total_hot_tier_used_size += stream_hot_tier.used_size;
                }
            }
        }

        Ok((total_hot_tier_size, total_hot_tier_used_size))
    }

    /// validate if hot tier size can be fit in the disk
    /// check disk usage and hot tier size of all other streams
    /// check if total hot tier size of all streams is less than max disk usage
    /// delete all the files from hot tier once validation is successful and hot tier is ready to be updated
    #[tracing::instrument(
        name = "hottier.validate_size",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id, size = stream_hot_tier_size),
        err
    )]
    pub async fn validate_hot_tier_size(
        &self,
        stream: &str,
        stream_hot_tier_size: u64,
        tenant_id: &Option<String>,
    ) -> Result<u64, HotTierError> {
        let mut existing_hot_tier_used_size = 0;
        if self.check_stream_hot_tier_exists(stream, tenant_id) {
            //delete existing hot tier if its size is less than the updated hot tier size else return error
            let existing_hot_tier = self.get_hot_tier(stream, tenant_id).await?;
            existing_hot_tier_used_size = existing_hot_tier.used_size;

            if stream_hot_tier_size < existing_hot_tier_used_size {
                return Err(HotTierError::ObjectStorageError(
                    ObjectStorageError::Custom(format!(
                        "Reducing hot tier size is not supported, failed to reduce the hot tier size from {} to {}",
                        bytes_to_human_size(existing_hot_tier_used_size),
                        bytes_to_human_size(stream_hot_tier_size)
                    )),
                ));
            }
        }

        let DiskUtil {
            total_space,
            used_space,
            ..
        } = self
            .get_disk_usage()
            .expect("Codepath should only be hit if hottier is enabled");

        let (total_hot_tier_size, total_hot_tier_used_size) =
            self.get_hot_tiers_size(stream, tenant_id).await?;
        let disk_threshold = (PARSEABLE.options.max_disk_usage * total_space as f64) / 100.0;
        let max_allowed_hot_tier_size = disk_threshold
            - total_hot_tier_size as f64
            - (used_space as f64
                - total_hot_tier_used_size as f64
                - existing_hot_tier_used_size as f64);

        if stream_hot_tier_size as f64 > max_allowed_hot_tier_size {
            error!(
                "disk_threshold: {}, used_disk_space: {}, total_hot_tier_used_size: {}, existing_hot_tier_used_size: {}, total_hot_tier_size: {}",
                bytes_to_human_size(disk_threshold as u64),
                bytes_to_human_size(used_space),
                bytes_to_human_size(total_hot_tier_used_size),
                bytes_to_human_size(existing_hot_tier_used_size),
                bytes_to_human_size(total_hot_tier_size)
            );

            return Err(HotTierError::ObjectStorageError(
                ObjectStorageError::Custom(format!(
                    "{} is the total usable disk space for hot tier, cannot set a bigger value.",
                    bytes_to_human_size(max_allowed_hot_tier_size as u64)
                )),
            ));
        }

        Ok(existing_hot_tier_used_size)
    }

    /// get the hot tier metadata file for the stream
    #[tracing::instrument(
        name = "hottier.get_hot_tier",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id),
        err
    )]
    pub async fn get_hot_tier(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<StreamHotTier, HotTierError> {
        let mut stream_hot_tier = self.read_hot_tier_config(stream, tenant_id).await?;
        let state = self.get_or_load_state(stream, tenant_id).await?;
        let runtime = state.runtime.lock().await;
        stream_hot_tier.used_size = runtime.used_bytes();
        stream_hot_tier.available_size = stream_hot_tier.size.saturating_sub(
            runtime
                .used_bytes()
                .saturating_add(runtime.reserved_bytes()),
        );
        drop(runtime);
        stream_hot_tier.oldest_date_time_entry =
            self.get_oldest_date_time_entry(stream, tenant_id).await?;

        Ok(stream_hot_tier)
    }

    async fn read_hot_tier_config(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<StreamHotTier, HotTierError> {
        if !self.check_stream_hot_tier_exists(stream, tenant_id) {
            return Err(HotTierValidationError::NotFound(stream.to_owned()).into());
        }
        let path = self.hot_tier_file_path(stream, tenant_id)?;
        let bytes = self
            .filesystem
            .get(&path)
            .and_then(|resp| resp.bytes())
            .await?;

        Ok(serde_json::from_slice(&bytes)?)
    }

    #[tracing::instrument(
        name = "hottier.delete_hot_tier",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id),
        err
    )]
    pub async fn delete_hot_tier(
        &'static self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<(), HotTierError> {
        if !self.check_stream_hot_tier_exists(stream, tenant_id) {
            return Err(HotTierValidationError::NotFound(stream.to_owned()).into());
        }
        let stream_name = stream.to_owned();
        let tenant = tenant_id.to_owned();
        let _ = tokio::spawn(async move {
            self.sender
                .send(HotTierMessage::KillTask((tenant, stream_name)))
                .unwrap();
        })
        .instrument(tracing::Span::current())
        .await;

        Ok(())
    }

    /// put the hot tier metadata file for the stream
    /// set the updated_date_range in the hot tier metadata file
    #[tracing::instrument(
        name = "hottier.put_hot_tier",
        skip(self, hot_tier),
        fields(stream = %stream, tenant = ?tenant_id, size = hot_tier.size),
        err
    )]
    pub async fn put_hot_tier(
        &self,
        stream: &str,
        hot_tier: &mut StreamHotTier,
        tenant_id: &Option<String>,
    ) -> Result<(), HotTierError> {
        let path = self.hot_tier_file_path(stream, tenant_id)?;
        let bytes = serde_json::to_vec(&hot_tier)?.into();
        self.filesystem.put(&path, bytes).await?;
        Ok(())
    }

    /// get the hot tier file path for the stream
    pub fn hot_tier_file_path(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<object_store::path::Path, HotTierError> {
        let path = if let Some(tenant_id) = tenant_id.as_ref() {
            self.hot_tier_path
                .join(tenant_id)
                .join(stream)
                .join(STREAM_HOT_TIER_FILENAME)
        } else {
            self.hot_tier_path
                .join(stream)
                .join(STREAM_HOT_TIER_FILENAME)
        };
        let path = object_store::path::Path::from_absolute_path(path)?;

        Ok(path)
    }

    #[tracing::instrument(name = "hottier.abort", skip(self))]
    pub async fn abort_all(&self) {
        {
            let guard = self.tasks.write().await;
            for (streamkey, task) in guard.iter() {
                task.latest.abort();
                info!("aborted hot tier tasks for- {streamkey:?}");
            }
        }
    }

    #[tracing::instrument(
        name = "hottier.spawn_stream_task",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id)
    )]
    pub async fn spawn_stream_task(&'static self, stream: String, tenant_id: Option<String>) {
        let Ok(admission) = self.tenant_admission(&tenant_id).await else {
            return;
        };
        self.sender
            .send(HotTierMessage::StartTask((tenant_id, stream)))
            .unwrap();
        drop(admission);
    }

    /// Spawn Latest loop for a single stream. Idempotent:
    /// if tasks already exist for this (tenant, stream), no-op.
    async fn spawn_stream_task_inner(&'static self, stream: String, tenant_id: Option<String>) {
        let Ok(admission) = self.tenant_admission(&tenant_id).await else {
            return;
        };
        let key: StreamKey = (tenant_id.clone(), stream.clone());

        let mut tasks = self.tasks.write().await;
        if let Some(existing) = tasks.get(&key)
            && !existing.latest.is_finished()
        {
            return;
        }

        let latest_interval = Duration::from_secs(30);

        info!(stream = %stream, tenant = ?tenant_id, "spawning per-stream hot tier tasks");

        let s = stream.clone();
        let t = tenant_id.clone();
        let latest = tokio::spawn(async move {
            let mut interval = tokio::time::interval(latest_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if t.as_deref()
                    .is_some_and(|tenant| !TENANT_METADATA.contains_tenant(tenant))
                {
                    info!(stream = %s, tenant = ?t, "stopping hot tier task for deleted tenant");
                    break;
                }
                let anchor = floor_to_minute(Utc::now());
                let tick_span = tracing::info_span!(
                    "hottier.tick",
                    stream = %s,
                    tenant = ?t,
                    anchor = %anchor
                );
                async {
                    if let Err(err) = self.process_stream(s.clone(), t.clone(), anchor).await {
                        error!("latest sync error: {err:?}");
                    }
                }
                .instrument(tick_span)
                .await;
            }
        });

        if let Some(old) = tasks.insert(key, StreamTasks { latest }) {
            old.latest.abort();
        }
        drop(tasks);
        drop(admission);
    }

    /// Abort and remove per-stream tasks. Caller must ensure no further work
    /// will be enqueued for the stream after this returns.
    async fn abort_stream_tasks(&self, stream: &str, tenant_id: &Option<String>) {
        let key: StreamKey = (tenant_id.clone(), stream.to_owned());
        {
            if let Some(t) = self.tasks.write().await.remove(&key) {
                t.latest.abort();
                info!(stream = %stream, tenant = ?tenant_id, "aborted per-stream hot tier tasks");
            }
        }
    }

    /// process the hot tier files for the stream
    /// delete the files from the hot tier directory if the available date range is outside the hot tier range
    #[tracing::instrument(
        name = "hottier.process_stream",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id, anchor = %anchor),
        err
    )]
    async fn process_stream(
        &self,
        stream: String,
        tenant_id: Option<String>,
        anchor: DateTime<Utc>,
    ) -> Result<(), HotTierError> {
        if tenant_id
            .as_deref()
            .is_some_and(|tenant| TENANT_METADATA.is_workspace_suspended(tenant))
        {
            return Ok(());
        }

        let stream_start = std::time::Instant::now();
        self.process_manifest(&stream, &tenant_id, anchor)
            .await
            .map_err(|e| {
                error!(
                    stream = %stream,
                    tenant = ?tenant_id,
                    error = ?e
                );
                e
            })?;

        info!(
            stream = %stream,
            tenant = ?tenant_id,
            elapsed_seconds = stream_start.elapsed().as_secs_f64(),
            delayed = stream_start.elapsed().as_secs() > 30,
            "stream sync done"
        );
        Ok(())
    }

    /// Inventory the active source window, reconcile its local buckets, and
    /// run bounded unordered downloads. Individual file failures are outcomes,
    /// not pass failures.
    #[tracing::instrument(
        name = "hottier.process_manifest",
        skip(self),
        fields(
            stream = %stream,
            tenant = ?tenant_id,
            anchor = %anchor,
            candidate_dates = tracing::field::Empty,
            work_count = tracing::field::Empty,
            total_bytes = tracing::field::Empty,
        ),
        err
    )]
    async fn process_manifest(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        anchor: DateTime<Utc>,
    ) -> Result<(), HotTierError> {
        let started = std::time::Instant::now();
        let state = self.get_or_load_state(stream, tenant_id).await?;
        let _sync = state.sync.lock().await;
        let latest_minutes = PARSEABLE.options.hot_tier_latest_minutes;
        let previous_watermark = state.runtime.lock().await.source_watermark();
        let candidate_dates = inventory_dates(anchor, previous_watermark, latest_minutes);
        let inventory_started = std::time::Instant::now();

        let known = state
            .source
            .lock()
            .expect("hot-tier source inventory lock poisoned")
            .clone();
        let source = Arc::new(
            self.fetch_manifests(stream, tenant_id, &candidate_dates, &known)
                .await?,
        );
        drop(known);
        *state
            .source
            .lock()
            .expect("hot-tier source inventory lock poisoned") = source.clone();
        let cache_root = self.hot_tier_path;
        let stream_root = self.stream_root(stream, tenant_id);
        let inventory_root = stream_root.clone();
        let mut scans = state.runtime.lock().await.take_scans();
        let (plan, verified, scans) = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let (plan, observations) = build_local_inventory(&source, latest_minutes, cache_root);
            let verified =
                reconcile_active_buckets(&mut scans, &plan, observations, &inventory_root, anchor)?;
            Ok((plan, verified, scans))
        })
        .await
        .map_err(|error| HotTierError::Anyhow(error.into()))??;
        let total_bytes: u64 = plan.items.iter().map(|item| item.size).sum();
        let oldest_missing_lag_seconds = plan
            .items
            .last()
            .map(|item| (anchor - item.timestamp).num_seconds().max(0))
            .unwrap_or_default();
        let tenant_label = tenant_id.as_deref().unwrap_or(DEFAULT_TENANT);
        HOT_TIER_INVENTORY_DURATION
            .with_label_values(&[stream, tenant_label])
            .observe(inventory_started.elapsed().as_secs_f64());
        HOT_TIER_ACTIVE_MISSING_FILES
            .with_label_values(&[stream, tenant_label])
            .set(plan.items.len().min(i64::MAX as usize) as i64);
        HOT_TIER_ACTIVE_MISSING_BYTES
            .with_label_values(&[stream, tenant_label])
            .set(total_bytes.min(i64::MAX as u64) as i64);
        HOT_TIER_OLDEST_MISSING_LAG_SECONDS
            .with_label_values(&[stream, tenant_label])
            .set(oldest_missing_lag_seconds);
        tracing::Span::current()
            .record("work_count", plan.items.len())
            .record("total_bytes", total_bytes);

        {
            let mut runtime = state.runtime.lock().await;
            if let Some(watermark) = plan.source_watermark {
                runtime.set_source_watermark(watermark);
            }
            for (key, totals) in verified {
                runtime.set_bucket(key, totals);
            }
            runtime.restore_scans(scans);
        }

        let stats = TickStats {
            inventory_files: plan.inventory_files,
            missing_files: plan.items.len(),
            missing_bytes: total_bytes,
            ..self
                .download_work(stream, tenant_id, &state, &stream_root, plan.items)
                .await?
        };
        let (used, reserved, watermark) = self
            .flush_state_if_dirty(stream, tenant_id, &state, false)
            .await?;

        if let Some(watermark) = watermark {
            HOT_TIER_SOURCE_WATERMARK_SECONDS
                .with_label_values(&[stream, tenant_label])
                .set(watermark.timestamp());
        }
        HOT_TIER_USED_BYTES
            .with_label_values(&[stream, tenant_label])
            .set(used.min(i64::MAX as u64) as i64);
        HOT_TIER_RESERVED_BYTES
            .with_label_values(&[stream, tenant_label])
            .set(reserved.min(i64::MAX as u64) as i64);
        HOT_TIER_DOWNLOAD_BYTES
            .with_label_values(&[stream, tenant_label])
            .inc_by(stats.downloaded_bytes);
        for (outcome, count) in [
            ("downloaded", stats.downloaded),
            ("failed", stats.failed),
            ("capacity", stats.capacity),
        ] {
            HOT_TIER_DOWNLOAD_OUTCOMES
                .with_label_values(&[stream, tenant_label, outcome])
                .inc_by(count as u64);
        }
        HOT_TIER_TICK_DURATION
            .with_label_values(&[stream, tenant_label])
            .observe(started.elapsed().as_secs_f64());
        info!(
            stream = %stream,
            tenant = ?tenant_id,
            source_watermark = ?watermark,
            inventory_files = stats.inventory_files,
            missing_files = stats.missing_files,
            missing_bytes = stats.missing_bytes,
            downloaded = stats.downloaded,
            failed = stats.failed,
            capacity = stats.capacity,
            downloaded_bytes = stats.downloaded_bytes,
            evicted_bytes = stats.evicted_bytes,
            max_in_flight = stats.max_in_flight,
            configured_concurrency = PARSEABLE.options.hot_tier_files_per_stream_concurrency,
            used_bytes = used,
            reserved_bytes = reserved,
            oldest_missing_lag_seconds,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "hot-tier tick summary"
        );

        Ok(())
    }

    // Callers hold the per-stream sync guard, so checkpoint publication is ordered.
    async fn flush_state_if_dirty(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        state: &StreamSyncState,
        force: bool,
    ) -> Result<(u64, u64, Option<DateTime<Utc>>), HotTierError> {
        let runtime = state.runtime.lock().await;
        let usage = (
            runtime.used_bytes(),
            runtime.reserved_bytes(),
            runtime.source_watermark(),
        );
        let Some((generation, snapshot)) = runtime.checkpoint_if_due(force, Instant::now()) else {
            return Ok(usage);
        };
        drop(runtime);
        let mut metadata = self.read_hot_tier_config(stream, tenant_id).await?;
        persist_checkpoint(&self.stream_root(stream, tenant_id), snapshot).await?;
        metadata.used_size = usage.0;
        metadata.available_size = metadata
            .size
            .saturating_sub(usage.0)
            .saturating_sub(usage.1);
        self.put_hot_tier(stream, &mut metadata, tenant_id).await?;
        state
            .runtime
            .lock()
            .await
            .checkpoint_written(generation, Instant::now());
        Ok(usage)
    }

    async fn fetch_manifests(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        candidate_dates: &[String],
        known: &SourceInventory,
    ) -> Result<SourceInventory, HotTierError> {
        PARSEABLE
            .metastore
            .get_manifest_inventory(stream, tenant_id, candidate_dates, known)
            .await
            .map_err(|e| {
                error!(
                    stream = %stream, tenant = ?tenant_id,
                    error = ?e, "manifest fetch failed"
                );
                HotTierError::ObjectStorageError(ObjectStorageError::MetastoreError(Box::new(
                    e.to_detail(),
                )))
            })
    }

    async fn download_work(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        state: &Arc<StreamSyncState>,
        stream_root: &Path,
        mut work: Vec<WorkItem>,
    ) -> Result<TickStats, HotTierError> {
        {
            let failures = state
                .failures
                .lock()
                .expect("hot-tier failure lock poisoned");
            let now = Instant::now();
            work.retain(|item| failures.ready(&item.path, now));
        }
        if work.is_empty() {
            return Ok(TickStats::default());
        }
        let quota = self.read_hot_tier_config(stream, tenant_id).await?.size;
        let concurrency = PARSEABLE.options.hot_tier_files_per_stream_concurrency as usize;
        let Some(disk_budget) = self.shared_disk_budget().await else {
            return Ok(TickStats {
                capacity: work.len(),
                ..TickStats::default()
            });
        };
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let context = DownloadContext {
            stream: stream.to_owned(),
            tenant_id: tenant_id.clone(),
            tenant_label: tenant_id.as_deref().unwrap_or(DEFAULT_TENANT).to_owned(),
            state: state.clone(),
            stream_root: stream_root.to_path_buf(),
            quota,
            disk_budget: disk_budget.clone(),
            active: active.clone(),
            maximum: maximum.clone(),
        };
        let prepare_context = context.clone();
        let start_context = context;
        let results = run_bounded_newest_first(
            work,
            concurrency,
            |item| {
                let context = prepare_context.clone();
                async move { self.prepare_work_item(context, item).await }
            },
            |prepared| {
                let context = start_context.clone();
                async move { self.process_prepared_item(context, prepared).await }
            },
        )
        .await;
        let mut stats = TickStats {
            max_in_flight: maximum.load(Ordering::Relaxed),
            ..TickStats::default()
        };
        for outcome in results {
            stats.evicted_bytes = stats.evicted_bytes.saturating_add(outcome.evicted_bytes);
            match outcome.kind {
                DownloadKind::Downloaded(bytes) => {
                    stats.downloaded += 1;
                    stats.downloaded_bytes = stats.downloaded_bytes.saturating_add(bytes);
                }
                DownloadKind::Failed => stats.failed += 1,
                DownloadKind::Capacity => stats.capacity += 1,
            }
        }
        Ok(stats)
    }

    async fn reserve_download_bytes(&self, size: u64) -> tokio::sync::OwnedSemaphorePermit {
        let charge = size.clamp(MIN_DOWNLOAD_CHARGE.into(), GLOBAL_DOWNLOAD_BYTES.into()) as u32;
        self.download_bytes
            .clone()
            .acquire_many_owned(charge)
            .await
            .expect("hot-tier download semaphore remains open")
    }

    /// The bucket of a file, by which its stream accounts for it.
    fn minute_key(&self, stream_root: &Path, path: &str) -> Option<String> {
        let local_path = self.hot_tier_path.join(path);
        let minute = planner::minute_ancestor(&local_path)
            .and_then(|minute| minute.strip_prefix(stream_root).ok());
        if minute.is_none() {
            error!(file = %path, "invalid hot-tier minute path");
        }
        minute.map(|minute| minute.to_string_lossy().into_owned())
    }

    async fn prepare_work_item(
        &self,
        context: DownloadContext,
        item: WorkItem,
    ) -> Result<PreparedWork, DownloadOutcome> {
        let Some(minute) = self.minute_key(&context.stream_root, &item.path) else {
            return Err(DownloadOutcome::failed(0));
        };
        let permits = self.reserve_download_bytes(item.size).await;
        let reservation = self
            .reserve_item(
                &context.state,
                &context.stream_root,
                &minute,
                &item,
                context.quota,
                &context.disk_budget,
            )
            .await;
        let (evicted_bytes, reservation) = match reservation {
            Ok(Some(reserved)) => reserved,
            Ok(None) => return Err(DownloadOutcome::capacity(0)),
            Err(error) => {
                error!(stream = %context.stream, tenant = ?context.tenant_id, file = %item.path, %error, "reservation failed");
                return Err(DownloadOutcome::failed(0));
            }
        };
        Ok(PreparedWork {
            reservation,
            _download_permits: permits,
            item,
            minute,
            evicted_bytes,
        })
    }

    async fn process_prepared_item(
        &self,
        context: DownloadContext,
        prepared: PreparedWork,
    ) -> DownloadOutcome {
        let PreparedWork {
            reservation,
            _download_permits,
            item,
            minute,
            evicted_bytes,
        } = prepared;
        let _inflight = InFlightGuard::new(
            context.active.clone(),
            &context.maximum,
            context.stream.clone(),
            context.tenant_label.clone(),
        );

        let local_path = self.hot_tier_path.join(&item.path);
        if let Some(parent) = local_path.parent()
            && let Err(error) = fs::create_dir_all(parent).await
        {
            self.finish_reservation(&context.state, reservation, &item, &minute, false)
                .await;
            error!(file = %item.path, %error, "failed to create hot-tier directory");
            return DownloadOutcome::failed(evicted_bytes);
        }
        let result = PARSEABLE
            .hottier_connection_pool
            .parallel_chunked_download(
                &RelativePathBuf::from(item.path.clone()),
                &context.tenant_id,
                local_path.clone(),
                item.size,
            )
            .await;
        let valid = result.is_ok()
            && fs::metadata(&local_path)
                .await
                .is_ok_and(|metadata| metadata.len() == item.size);
        if !valid {
            self.remove_file_if_unpinned(&context.state, &minute, &local_path)
                .await;
        }
        self.finish_reservation(&context.state, reservation, &item, &minute, valid)
            .await;

        match result {
            Ok(()) if valid => DownloadOutcome::downloaded(item.size, evicted_bytes),
            Ok(()) => {
                error!(file = %item.path, expected_size = item.size, "hot-tier download size mismatch");
                DownloadOutcome::failed(evicted_bytes)
            }
            Err(error) => {
                error!(stream = %context.stream, tenant = ?context.tenant_id, file = %item.path, %error, "hot-tier download failed");
                DownloadOutcome::failed(evicted_bytes)
            }
        }
    }

    async fn reserve_item(
        &self,
        state: &Arc<StreamSyncState>,
        stream_root: &Path,
        minute: &str,
        item: &WorkItem,
        quota: u64,
        disk_budget: &DiskBudget,
    ) -> Result<Option<(u64, DiskReservation)>, HotTierError> {
        if item.size > quota {
            return Ok(None);
        }
        let local = self
            .prepare_local_file_for_download(state, minute, item, disk_budget)
            .await?;
        let mut runtime = state.runtime.lock().await;
        match local {
            DownloadTarget::Skip => return Ok(None),
            DownloadTarget::Missing => {}
            DownloadTarget::Removed(bytes) => runtime.remove_file(minute, bytes),
        }
        runtime.mark_bucket_inflight(minute);
        let reclaim_target = required_reclaim(
            runtime.free_bytes(quota),
            disk_budget.deficit(item.disk_size),
            item.size,
        );
        let mut reclaim = ReclaimBudget::new(reclaim_target);
        let mut evicted = 0_u64;
        let _eviction_guard = if reclaim.needs_more() {
            // Query registrations hold read access only long enough to publish their time range.
            // Waiting here cannot wait for query execution, and writer priority prevents a steady
            // stream of new registrations from starving eviction.
            Some(state.eviction.write().await)
        } else {
            None
        };
        while reclaim.needs_more() {
            let oldest = {
                let query_pins = state
                    .query_pins
                    .lock()
                    .expect("hot-tier query pins lock poisoned");
                runtime
                    .oldest_evictable_bucket_before_with(minute, |candidate| {
                        query_pins.values().any(|pin| pin.contains(candidate))
                    })
                    .map(str::to_owned)
            };
            let Some(oldest) = oldest else {
                runtime.unmark_bucket_inflight(minute);
                return Ok(None);
            };
            let totals = match verify_bucket(stream_root, &oldest).await {
                Ok(totals) => totals,
                Err(error) => {
                    runtime.unmark_bucket_inflight(minute);
                    return Err(error.into());
                }
            };
            runtime.set_bucket(oldest.clone(), totals);
            let path = stream_root.join(&oldest);
            match fs::remove_dir_all(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    runtime.unmark_bucket_inflight(minute);
                    return Err(error.into());
                }
            }
            let removed = runtime.remove_bucket(&oldest);
            disk_budget.credit_eviction(removed);
            evicted = evicted.saturating_add(removed);
            reclaim.record_eviction(removed);
        }
        if let Some(reservation) = disk_budget.try_reserve(&item.path, item.disk_size)
            && runtime.try_reserve(&item.path, item.size, quota)
        {
            return Ok(Some((evicted, reservation)));
        }
        runtime.unmark_bucket_inflight(minute);
        Ok(None)
    }

    async fn prepare_local_file_for_download(
        &self,
        state: &Arc<StreamSyncState>,
        minute: &str,
        item: &WorkItem,
        disk_budget: &DiskBudget,
    ) -> Result<DownloadTarget, HotTierError> {
        let local_path = self.hot_tier_path.join(&item.path);
        let target = match fs::metadata(&local_path).await {
            Ok(metadata) if metadata.len() == item.size => return Ok(DownloadTarget::Skip),
            Ok(_) => {
                let _reconciliation_guard = state.eviction.write().await;
                if state.bucket_is_pinned(minute) {
                    return Ok(DownloadTarget::Skip);
                }
                match fs::metadata(&local_path).await {
                    Ok(metadata) if metadata.len() == item.size => return Ok(DownloadTarget::Skip),
                    Ok(metadata) => {
                        let removed_bytes = metadata.len();
                        fs::remove_file(&local_path).await?;
                        disk_budget.credit_eviction(removed_bytes);
                        DownloadTarget::Removed(removed_bytes)
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        DownloadTarget::Missing
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => DownloadTarget::Missing,
            Err(error) => return Err(error.into()),
        };
        Ok(target)
    }

    async fn remove_file_if_unpinned(
        &self,
        state: &Arc<StreamSyncState>,
        minute: &str,
        path: &Path,
    ) {
        let _reconciliation_guard = state.eviction.write().await;
        if !state.bucket_is_pinned(minute) {
            let _ = fs::remove_file(path).await;
        }
    }

    async fn finish_reservation(
        &self,
        state: &StreamSyncState,
        mut reservation: DiskReservation,
        item: &WorkItem,
        minute: &str,
        commit: bool,
    ) {
        state
            .runtime
            .lock()
            .await
            .finish_item(&item.path, minute, commit);
        reservation.committed = commit;
        let mut failures = state
            .failures
            .lock()
            .expect("hot-tier failure lock poisoned");
        if commit {
            failures.remove(&item.path);
        } else {
            failures.record(&item.path, Instant::now());
        }
    }

    /// Revisit local dates even after the remote inventory has forgotten them.
    /// A date pinned on this run can then be reclaimed on a later retention pass.
    pub(crate) async fn prune_retention_dates(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        retain_until: NaiveDate,
        failed_deletions: &HashSet<String>,
    ) -> Result<(), HotTierError> {
        if !self.check_stream_hot_tier_exists(stream, tenant_id) {
            return Ok(());
        }
        let admission = self
            .tenant_admission(tenant_id)
            .await
            .map_err(|()| HotTierValidationError::NotFound(stream.to_owned()))?;
        let state = self
            .get_or_load_state_with_admission(stream, tenant_id)
            .await?;
        // Finish any inventory/download that started before the remote deletion.
        let _sync = state.sync.lock().await;
        let stream_root = self.stream_root(stream, tenant_id);
        let mut prune_err: Option<HotTierError> = None;
        for date in self.fetch_hot_tier_dates(stream, tenant_id).await? {
            let key = format!("date={date}");
            if date >= retain_until || failed_deletions.contains(&key) {
                continue;
            }
            let _eviction = state.eviction.write().await;
            if state
                .query_pins
                .lock()
                .expect("hot-tier query pins lock poisoned")
                .values()
                .any(|pin| pin.start.date_naive() <= date && date <= pin.end.date_naive())
            {
                continue;
            }
            match fs::remove_dir_all(stream_root.join(&key)).await {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    error!(stream = %stream, tenant = ?tenant_id, date = %key, error = %err, "Failed to prune hot-tier date directory");
                    prune_err.get_or_insert_with(|| err.into());
                    continue;
                }
            }
            state.runtime.lock().await.remove_date(&key);
        }
        self.flush_state_if_dirty(stream, tenant_id, &state, true)
            .await?;
        drop(admission);
        if let Some(err) = prune_err {
            return Err(err);
        }
        Ok(())
    }

    /// fetch the list of dates available in the hot tier directory for the stream and sort them
    #[tracing::instrument(
        name = "hottier.fetch_dates",
        skip(self),
        fields(stream = %stream, tenant = ?tenant_id),
        err
    )]
    pub async fn fetch_hot_tier_dates(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<Vec<NaiveDate>, HotTierError> {
        let mut date_list = Vec::new();
        let path = if let Some(tenant) = tenant_id.as_ref() {
            self.hot_tier_path.join(tenant).join(stream)
        } else {
            self.hot_tier_path.join(stream)
        };
        // let path = self.hot_tier_path.join(stream);
        if !path.exists() {
            return Ok(date_list);
        }

        let directories = fs::read_dir(&path).await?;
        let mut dates = ReadDirStream::new(directories);
        while let Some(date) = dates.next().await {
            let date = date?;
            if !date.path().is_dir() {
                continue;
            }
            let name = date.file_name();
            let name = name.to_string_lossy();
            if let Some(value) = name.strip_prefix("date=")
                && let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d")
            {
                date_list.push(date);
            }
        }
        date_list.sort();

        Ok(date_list)
    }

    /// get hot tier path for the stream and date
    pub fn get_stream_path_for_date(
        &self,
        stream: &str,
        date: &NaiveDate,
        tenant_id: &Option<String>,
    ) -> PathBuf {
        if let Some(tenant) = tenant_id.as_ref() {
            self.hot_tier_path
                .join(tenant)
                .join(stream)
                .join(format!("date={date}"))
        } else {
            self.hot_tier_path.join(stream).join(format!("date={date}"))
        }
    }

    /// Returns the list of manifest files present in hot tier directory for the stream
    pub async fn get_hot_tier_manifest_files(
        &self,
        manifest_files: &mut Vec<File>,
    ) -> Result<Vec<File>, HotTierError> {
        let files = std::mem::take(manifest_files);
        let concurrency = manifest_check_concurrency(files.len(), num_cpus::get());
        let (hot_tier_files, remaining) =
            classify_manifest_files_with(self.hot_tier_path, files, concurrency, local_file_size)
                .await;
        *manifest_files = remaining;
        Ok(hot_tier_files)
    }

    ///check if the hot tier metadata file exists for the stream
    pub fn check_stream_hot_tier_exists(&self, stream: &str, tenant_id: &Option<String>) -> bool {
        let path = if let Some(tenant_id) = tenant_id.as_ref() {
            self.hot_tier_path
                .join(tenant_id)
                .join(stream)
                .join(STREAM_HOT_TIER_FILENAME)
        } else {
            self.hot_tier_path
                .join(stream)
                .join(STREAM_HOT_TIER_FILENAME)
        };
        path.exists()
    }

    /// check if the disk is available to download the parquet file
    /// check if the disk usage is above the threshold
    pub async fn is_disk_available(&self, size_to_download: u64) -> bool {
        self.shared_disk_budget()
            .await
            .is_some_and(|budget| budget.deficit(size_to_download) == 0)
    }

    // Clones the Arc-backed DiskBudget so no RwLock guard is held across download
    // batches. Periodic refreshes update the counters in place while preserving
    // active in-flight reservations.
    async fn shared_disk_budget(&self) -> Option<DiskBudget> {
        let fresh = |budget: &Option<(Instant, DiskBudget)>| {
            budget
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(30))
        };
        {
            let budget = self.disk_budget.read().await;
            if fresh(&budget) {
                return budget.as_ref().map(|(_, b)| b.clone());
            }
        }
        let _refresh = self.disk_refresh.lock().await;
        {
            let budget = self.disk_budget.read().await;
            if fresh(&budget) {
                return budget.as_ref().map(|(_, b)| b.clone());
            }
        }
        let path = self.hot_tier_path;
        let usage = tokio::task::spawn_blocking(move || disk_usage_for_path(path)).await;
        let mut budget = self.disk_budget.write().await;
        match usage {
            Ok(Some(usage)) => {
                let refreshed = if let Some((_, existing)) = budget.as_ref() {
                    existing.refresh(usage, PARSEABLE.options.max_disk_usage);
                    existing.clone()
                } else {
                    DiskBudget::new(usage, PARSEABLE.options.max_disk_usage)
                };
                *budget = Some((Instant::now(), refreshed.clone()));
                Some(refreshed)
            }
            _ => {
                error!("Cannot measure available hot-tier disk space; postponing downloads");
                *budget = None;
                None
            }
        }
    }

    pub async fn get_oldest_date_time_entry(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
    ) -> Result<Option<String>, HotTierError> {
        let date_list = self.fetch_hot_tier_dates(stream, tenant_id).await?;
        if date_list.is_empty() {
            return Ok(None);
        }

        for date in date_list {
            let path = self.get_stream_path_for_date(stream, &date, tenant_id);
            let hours_dir = ReadDirStream::new(fs::read_dir(&path).await?);
            let mut hours: Vec<DirEntry> = hours_dir.try_collect().await?;
            hours.retain(|entry| {
                entry.path().is_dir() && entry.file_name().to_string_lossy().starts_with("hour=")
            });
            hours.sort_by_key(|entry| entry.file_name().to_string_lossy().to_string());

            for hour in hours {
                let hour_str = hour
                    .file_name()
                    .to_string_lossy()
                    .trim_start_matches("hour=")
                    .to_string();

                let minutes_dir = ReadDirStream::new(fs::read_dir(hour.path()).await?);
                let mut minutes: Vec<DirEntry> = minutes_dir.try_collect().await?;
                minutes.retain(|entry| {
                    entry.path().is_dir()
                        && entry.file_name().to_string_lossy().starts_with("minute=")
                });
                minutes.sort_by_key(|entry| entry.file_name().to_string_lossy().to_string());

                if let Some(minute) = minutes.first() {
                    let minute_str = minute
                        .file_name()
                        .to_string_lossy()
                        .trim_start_matches("minute=")
                        .to_string();
                    let oldest_date_time = format!("{date}T{hour_str}:{minute_str}:00.000Z");
                    return Ok(Some(oldest_date_time));
                }
            }
        }

        Ok(None)
    }

    #[tracing::instrument(name = "hottier.put_internal_stream", skip(self), err)]
    pub async fn put_internal_stream_hot_tier(&self) -> Result<(), HotTierError> {
        let tenants = if let Some(tenants) = PARSEABLE.list_tenants() {
            tenants.into_iter().map(Some).collect()
        } else {
            vec![None]
        };

        for tenant_id in tenants {
            // Skip suspended tenants — their hot tier directories are cleaned up on suspension
            if let Some(tid) = tenant_id.as_ref()
                && TENANT_METADATA.is_workspace_suspended(tid)
            {
                continue;
            }

            if !self.check_stream_hot_tier_exists(PMETA_STREAM_NAME, &tenant_id) {
                let mut stream_hot_tier = StreamHotTier {
                    version: Some(CURRENT_HOT_TIER_VERSION.to_string()),
                    size: INTERNAL_STREAM_HOT_TIER_SIZE_BYTES,
                    used_size: 0,
                    available_size: INTERNAL_STREAM_HOT_TIER_SIZE_BYTES,
                    oldest_date_time_entry: None,
                };
                self.put_hot_tier(PMETA_STREAM_NAME, &mut stream_hot_tier, &tenant_id)
                    .await?;
            }
        }
        Ok(())
    }

    /// Creates hot tier for pstats internal stream if the stream exists in storage
    #[tracing::instrument(name = "hottier.create_pstats", skip(self), err)]
    async fn create_pstats_hot_tier(&self) -> Result<(), HotTierError> {
        let tenants = if let Some(tenants) = PARSEABLE.list_tenants() {
            tenants.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        for tenant_id in tenants {
            // Skip suspended tenants — their hot tier directories are cleaned up on suspension
            if let Some(tid) = tenant_id.as_ref()
                && TENANT_METADATA.is_workspace_suspended(tid)
            {
                continue;
            }

            // Check if pstats hot tier already exists
            if !self.check_stream_hot_tier_exists(DATASET_STATS_STREAM_NAME, &tenant_id) {
                // Check if pstats stream exists in storage by attempting to load it
                if PARSEABLE
                    .check_or_load_stream(DATASET_STATS_STREAM_NAME, &tenant_id)
                    .await
                {
                    let mut stream_hot_tier = StreamHotTier {
                        version: Some(CURRENT_HOT_TIER_VERSION.to_string()),
                        size: MIN_STREAM_HOT_TIER_SIZE_BYTES,
                        used_size: 0,
                        available_size: MIN_STREAM_HOT_TIER_SIZE_BYTES,
                        oldest_date_time_entry: None,
                    };
                    self.put_hot_tier(DATASET_STATS_STREAM_NAME, &mut stream_hot_tier, &tenant_id)
                        .await?;
                }
            }
        }

        Ok(())
    }

    /// Get the disk usage for the hot tier storage path. If we have a three disk paritions
    /// mounted as follows:
    /// 1. /
    /// 2. /home/parseable
    /// 3. /home/example/ignore
    ///
    /// And parseable is running with `P_HOT_TIER_DIR` pointing to a directory in
    /// `/home/parseable`, we should return the usage stats of the disk mounted there.
    fn get_disk_usage(&self) -> Option<DiskUtil> {
        disk_usage_for_path(self.hot_tier_path)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HotTierError {
    #[error("{0}")]
    Serde(#[from] serde_json::Error),
    #[error("{0}")]
    IOError(#[from] io::Error),
    #[error("{0}")]
    MoveError(#[from] fs_extra::error::Error),
    #[error("{0}")]
    ObjectStoreError(#[from] object_store::Error),
    #[error("{0}")]
    ObjectStorePathError(#[from] object_store::path::Error),
    #[error("{0}")]
    ObjectStorageError(#[from] ObjectStorageError),
    #[error("{0}")]
    ParquetError(#[from] ParquetError),
    #[error("{0}")]
    HotTierValidationError(#[from] HotTierValidationError),
    #[error("{0}")]
    Anyhow(#[from] anyhow::Error),
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use chrono::{TimeZone, Utc};

    use super::{DiskBudget, DiskUtil, HotTierManager, StreamSyncState, WorkItem};
    use parseable_hottier::local_state::{self, MinuteTotals, RuntimeState};

    fn disk_budget() -> DiskBudget {
        DiskBudget::new(
            DiskUtil {
                total_space: 1_000,
                available_space: 400,
                used_space: 600,
            },
            80.0,
        )
    }

    #[tokio::test]
    async fn cleanup_tenant_removes_tenant_hot_tier_directory_and_preserves_other_tenants() {
        let dir = tempfile::tempdir().unwrap();
        let root: &'static std::path::Path = Box::leak(dir.path().to_path_buf().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);

        let victim_file = root.join("acme/logs/date=2026-01-01/data.parquet");
        let sibling_file = root.join("other/logs/date=2026-01-01/data.parquet");
        let default_file = root.join("logs/date=2026-01-01/data.parquet");
        for path in [&victim_file, &sibling_file, &default_file] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"parquet-bytes").unwrap();
        }

        manager.cleanup_tenant("acme").await;
        manager.finish_tenant_cleanup("acme").await;

        assert!(
            !root.join("acme").exists(),
            "deleted tenant's hot-tier directory must be removed from disk"
        );
        assert!(
            sibling_file.exists(),
            "other tenant's hot-tier data must survive"
        );
        assert!(
            default_file.exists(),
            "default-tenant hot-tier data must survive"
        );
    }

    #[tokio::test]
    async fn tenant_cleanup_closes_admission_before_draining() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager: &'static HotTierManager =
            Box::leak(Box::new(HotTierManager::new(root, sender)));
        let tenant = "hot-tier-cleanup-admission-test".to_owned();
        let gate = manager.tenant_gate(&tenant).await;
        let admission = gate.clone().read_owned().await;

        let cleanup_tenant = tenant.clone();
        let cleanup = tokio::spawn(async move {
            manager.cleanup_tenant(&cleanup_tenant).await;
        });
        tokio::task::yield_now().await;
        assert!(!cleanup.is_finished());

        drop(admission);
        tokio::time::timeout(Duration::from_secs(1), cleanup)
            .await
            .unwrap()
            .unwrap();
        assert!(*gate.read().await);

        manager.finish_tenant_cleanup(&tenant).await;
    }

    #[tokio::test]
    async fn idle_tick_skips_writes_and_failed_checkpoints_are_retried() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);
        let state = StreamSyncState::default();
        // Even the config is absent: an idle flush must do no filesystem I/O.
        manager
            .flush_state_if_dirty("logs", &None, &state, false)
            .await
            .unwrap();
        assert!(!root.join("logs").exists());
        state.runtime.lock().await.set_source_watermark(Utc::now());
        assert!(
            manager
                .flush_state_if_dirty("logs", &None, &state, false)
                .await
                .is_err()
        );
        assert!(state.runtime.lock().await.is_dirty());
        assert!(!root.join("logs").exists());
        tokio::fs::create_dir_all(root.join("logs")).await.unwrap();
        tokio::fs::write(
            root.join("logs").join(super::STREAM_HOT_TIER_FILENAME),
            serde_json::to_vec(&super::StreamHotTier::default()).unwrap(),
        )
        .await
        .unwrap();
        manager
            .flush_state_if_dirty("logs", &None, &state, false)
            .await
            .unwrap();
        assert!(!state.runtime.lock().await.is_dirty());
        let checkpoint = root.join("logs").join(local_state::INDEX_FILENAME);
        tokio::fs::remove_file(&checkpoint).await.unwrap();
        manager
            .flush_state_if_dirty("logs", &None, &state, false)
            .await
            .unwrap();
        assert!(!checkpoint.exists());
        state
            .runtime
            .lock()
            .await
            .set_source_watermark(Utc::now() + chrono::Duration::minutes(1));
        manager
            .flush_state_if_dirty("logs", &None, &state, false)
            .await
            .unwrap();
        assert!(state.runtime.lock().await.is_dirty());
        assert!(!checkpoint.exists());
        tokio::fs::create_dir(&checkpoint).await.unwrap();
        assert!(
            manager
                .flush_state_if_dirty("logs", &None, &state, true)
                .await
                .is_err()
        );
        assert!(state.runtime.lock().await.is_dirty());
        tokio::fs::remove_dir(&checkpoint).await.unwrap();
        manager
            .flush_state_if_dirty("logs", &None, &state, true)
            .await
            .unwrap();
        assert!(checkpoint.is_file());
        assert!(!state.runtime.lock().await.is_dirty());
    }

    #[tokio::test]
    async fn retention_revisits_pinned_dates_and_preserves_failed_dates() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);
        let stream_root = root.join("logs");
        for day in 1..=4 {
            let minute = stream_root.join(format!("date=2026-07-0{day}/hour=12/minute=00"));
            tokio::fs::create_dir_all(&minute).await.unwrap();
            tokio::fs::write(minute.join("entry.parquet"), [1])
                .await
                .unwrap();
        }
        tokio::fs::write(
            stream_root.join(super::STREAM_HOT_TIER_FILENAME),
            serde_json::to_vec(&super::StreamHotTier::default()).unwrap(),
        )
        .await
        .unwrap();
        let start = Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap();
        let pin = manager
            .query_guard("logs", &None, start, start)
            .await
            .unwrap();
        let retained = start.date_naive() + chrono::Days::new(3);
        let failed = std::collections::HashSet::from(["date=2026-07-02".to_owned()]);
        manager
            .prune_retention_dates("logs", &None, retained, &failed)
            .await
            .unwrap();
        assert!(stream_root.join("date=2026-07-01").exists());
        assert!(stream_root.join("date=2026-07-02").exists());
        assert!(!stream_root.join("date=2026-07-03").exists());
        assert!(stream_root.join("date=2026-07-04").exists());
        drop(pin);
        manager
            .prune_retention_dates("logs", &None, retained, &failed)
            .await
            .unwrap();
        assert!(!stream_root.join("date=2026-07-01").exists());
        assert_eq!(
            manager
                .get_or_load_state("logs", &None)
                .await
                .unwrap()
                .runtime
                .lock()
                .await
                .used_bytes(),
            2
        );
    }

    #[tokio::test]
    async fn reservation_evicts_only_until_initial_deficit_is_covered() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let stream_root = root.join("logs");
        let oldest = "date=2026-07-16/hour=12/minute=00";
        let next = "date=2026-07-16/hour=12/minute=01";
        for minute in [oldest, next] {
            let directory = stream_root.join(minute);
            tokio::fs::create_dir_all(&directory).await.unwrap();
            tokio::fs::write(directory.join("cached.parquet"), [0_u8; 100])
                .await
                .unwrap();
        }
        let mut runtime = RuntimeState::default();
        for minute in [oldest, next] {
            runtime.set_bucket(
                minute.to_owned(),
                MinuteTotals {
                    bytes: 100,
                    files: 1,
                    verified: true,
                },
            );
        }
        let state = Arc::new(StreamSyncState {
            runtime: tokio::sync::Mutex::new(runtime),
            ..StreamSyncState::default()
        });
        let item = WorkItem {
            timestamp: Utc::now(),
            path: "logs/date=2026-07-16/hour=12/minute=02/new.parquet".to_owned(),
            size: 275,
            disk_size: 275,
        };
        let budget = disk_budget();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);

        let evicted = manager
            .reserve_item(
                &state,
                &stream_root,
                "date=2026-07-16/hour=12/minute=02",
                &item,
                1_000,
                &budget,
            )
            .await
            .unwrap();

        assert_eq!(evicted.map(|(bytes, _)| bytes), Some(100));
        assert!(!stream_root.join(oldest).exists());
        assert!(stream_root.join(next).exists());
    }

    #[tokio::test]
    async fn active_query_protects_overlapping_bucket() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let stream_root = root.join("logs");
        let oldest = "date=2026-07-16/hour=12/minute=00";
        let oldest_directory = stream_root.join(oldest);
        tokio::fs::create_dir_all(&oldest_directory).await.unwrap();
        tokio::fs::write(oldest_directory.join("cached.parquet"), [0_u8; 100])
            .await
            .unwrap();

        let mut runtime = RuntimeState::default();
        runtime.set_bucket(
            oldest.to_owned(),
            MinuteTotals {
                bytes: 100,
                files: 1,
                verified: true,
            },
        );
        let state = Arc::new(StreamSyncState {
            runtime: tokio::sync::Mutex::new(runtime),
            ..StreamSyncState::default()
        });
        let query_guard = state.pin_query(
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 30).unwrap(),
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 59).unwrap(),
        );
        let budget = disk_budget();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);
        let item = WorkItem {
            timestamp: Utc::now(),
            path: "logs/date=2026-07-16/hour=12/minute=01/new.parquet".to_owned(),
            size: 100,
            disk_size: 100,
        };

        let evicted = manager
            .reserve_item(
                &state,
                &stream_root,
                "date=2026-07-16/hour=12/minute=01",
                &item,
                100,
                &budget,
            )
            .await
            .unwrap();

        assert!(evicted.is_none());
        assert!(oldest_directory.exists());

        drop(query_guard);
        let evicted = manager
            .reserve_item(
                &state,
                &stream_root,
                "date=2026-07-16/hour=12/minute=01",
                &item,
                100,
                &budget,
            )
            .await
            .unwrap();
        assert_eq!(evicted.map(|(bytes, _)| bytes), Some(100));
        assert!(!oldest_directory.exists());
    }

    #[tokio::test]
    async fn active_query_protects_wrong_sized_file_during_reconciliation() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let stream_root = root.join("logs");
        let minute = "date=2026-07-16/hour=12/minute=00";
        let local_path = stream_root.join(minute).join("cached.parquet");
        tokio::fs::create_dir_all(local_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&local_path, [0_u8; 100]).await.unwrap();

        let mut runtime = RuntimeState::default();
        runtime.set_bucket(
            minute.to_owned(),
            MinuteTotals {
                bytes: 100,
                files: 1,
                verified: true,
            },
        );
        // Another download has published its file and is waiting to commit.
        // Rescanning here would charge these bytes twice.
        let pending = "logs/date=2026-07-16/hour=12/minute=00/pending.parquet";
        runtime.mark_bucket_inflight(minute);
        assert!(runtime.try_reserve(pending, 30, 1000));
        tokio::fs::write(root.join(pending), [0; 30]).await.unwrap();
        let state = Arc::new(StreamSyncState {
            runtime: tokio::sync::Mutex::new(runtime),
            ..StreamSyncState::default()
        });
        let query_guard = state.pin_query(
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 59).unwrap(),
        );
        let item = WorkItem {
            timestamp: Utc::now(),
            path: "logs/date=2026-07-16/hour=12/minute=00/cached.parquet".to_owned(),
            size: 50,
            disk_size: 50,
        };
        let budget = DiskBudget::new(
            DiskUtil {
                total_space: 1_000,
                available_space: 0,
                used_space: 1_000,
            },
            100.0,
        );
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);

        let reservation = manager
            .reserve_item(&state, &stream_root, minute, &item, 1_000, &budget)
            .await
            .unwrap();

        assert!(reservation.is_none());
        assert_eq!(tokio::fs::metadata(&local_path).await.unwrap().len(), 100);

        drop(query_guard);
        let reservation = manager
            .reserve_item(&state, &stream_root, minute, &item, 1_000, &budget)
            .await
            .unwrap();

        assert_eq!(reservation.map(|(bytes, _)| bytes), Some(0));
        assert!(!local_path.exists());
        let mut runtime = state.runtime.lock().await;
        assert_eq!(runtime.used_bytes(), 0);
        runtime.finish_item(pending, minute, true);
        assert_eq!(runtime.used_bytes(), 30);
        assert_eq!(runtime.reserved_bytes(), 50);
    }

    #[tokio::test]
    async fn active_recent_query_does_not_block_old_bucket_eviction() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let stream_root = root.join("logs");
        let oldest = "date=2026-07-16/hour=12/minute=00";
        let pinned = "date=2026-07-16/hour=12/minute=01";
        for minute in [oldest, pinned] {
            let directory = stream_root.join(minute);
            tokio::fs::create_dir_all(&directory).await.unwrap();
            tokio::fs::write(directory.join("cached.parquet"), [0_u8; 100])
                .await
                .unwrap();
        }

        let mut runtime = RuntimeState::default();
        for minute in [oldest, pinned] {
            runtime.set_bucket(
                minute.to_owned(),
                MinuteTotals {
                    bytes: 100,
                    files: 1,
                    verified: true,
                },
            );
        }
        let state = Arc::new(StreamSyncState {
            runtime: tokio::sync::Mutex::new(runtime),
            ..StreamSyncState::default()
        });
        let _query_guard = state.pin_query(
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 1, 30).unwrap(),
            Utc.with_ymd_and_hms(2026, 7, 16, 12, 1, 59).unwrap(),
        );
        let item = WorkItem {
            timestamp: Utc::now(),
            path: "logs/date=2026-07-16/hour=12/minute=02/new.parquet".to_owned(),
            size: 100,
            disk_size: 100,
        };
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);

        let evicted = manager
            .reserve_item(
                &state,
                &stream_root,
                "date=2026-07-16/hour=12/minute=02",
                &item,
                200,
                &disk_budget(),
            )
            .await
            .unwrap();

        assert_eq!(evicted.map(|(bytes, _)| bytes), Some(100));
        assert!(!stream_root.join(oldest).exists());
        assert!(stream_root.join(pinned).exists());
    }

    #[tokio::test]
    async fn large_hot_tier_downloads_cannot_overlap_across_streams() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);
        let first = manager.reserve_download_bytes(200 * 1024 * 1024).await;
        let second = manager.reserve_download_bytes(64 * 1024 * 1024);
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(first);
        drop(second.await);
        let oversized = manager.reserve_download_bytes(u64::MAX).await;
        assert_eq!(
            oversized.num_permits(),
            super::GLOBAL_DOWNLOAD_BYTES as usize
        );
        assert_eq!(manager.download_bytes.available_permits(), 0);
    }

    #[tokio::test]
    async fn concurrent_initialization_uses_same_stream_lock() {
        let root = Box::leak(tempfile::tempdir().unwrap().keep().into_boxed_path());
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let manager = HotTierManager::new(root, sender);
        let key = (None, "logs".to_owned());

        let (first, second) =
            tokio::join!(manager.state_init_lock(&key), manager.state_init_lock(&key),);

        assert!(Arc::ptr_eq(&first, &second));
    }
}
