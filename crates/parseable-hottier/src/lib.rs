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

//! Hot-tier local disk cache state, work planning, disk/reclaim budgets,
//! failure backoff, and file classification helpers.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Timelike, Utc};
use futures::StreamExt;
use parseable_catalog::manifest::{File, Manifest};
use parseable_common::{DiskUtil, time::extract_datetime};
use tokio::fs;

pub mod human_size;
pub mod local_state;
pub mod planner;

use local_state::{BucketScan, MinuteTotals};
use planner::{build_work, local_file_matches_expected_size};

pub const STREAM_HOT_TIER_FILENAME: &str = ".hot_tier.json";
pub const MIN_STREAM_HOT_TIER_SIZE_BYTES: u64 = 10_737_418_240; // 10 GiB
pub const INTERNAL_STREAM_HOT_TIER_SIZE_BYTES: u64 = 10_485_760; // 10 MiB
pub const CURRENT_HOT_TIER_VERSION: &str = "v2";
pub const MAX_DOWNLOAD_FAILURES: usize = 1024;

pub type StreamKey = (Option<String>, String);

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize, Default)]
pub struct StreamHotTier {
    pub version: Option<String>,
    #[serde(with = "crate::human_size")]
    pub size: u64,
    #[serde(default, with = "crate::human_size")]
    pub used_size: u64,
    #[serde(default, with = "crate::human_size")]
    pub available_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_date_time_entry: Option<String>,
}

#[derive(Default)]
pub struct MinuteInventory {
    pub files: BTreeMap<PathBuf, u64>,
    pub mismatch: bool,
}

/// What the hot tier needs of one manifest: the path and size of its files.
///
/// `version` is what the metastore had for the body these were read from: the
/// strong ETag of an object, or the version of a database row. While the
/// metastore still reports the same one, the manifest does not have to be read
/// again. `None` means it always has to be.
#[derive(Debug, Default)]
pub struct ManifestFiles {
    pub version: Option<String>,
    pub files: Vec<(Box<str>, u64)>,
}

impl ManifestFiles {
    pub fn new(version: Option<String>, manifest: Manifest) -> Self {
        Self {
            version,
            files: manifest
                .files
                .into_iter()
                .map(|file| (file.file_path.into_boxed_str(), file.file_size))
                .collect(),
        }
    }
}

/// The manifests of the dates one pass looks at, by manifest path.
pub type SourceInventory = BTreeMap<String, Arc<ManifestFiles>>;

pub fn build_local_inventory(
    source: &SourceInventory,
    latest_minutes: u64,
    cache_root: &Path,
) -> (planner::WorkPlan, HashMap<PathBuf, MinuteInventory>) {
    let observations = RefCell::new(HashMap::<PathBuf, MinuteInventory>::new());
    let files = source
        .values()
        .flat_map(|manifest| &manifest.files)
        .map(|(path, size)| (&**path, *size));
    let plan = build_work(files, latest_minutes, cache_root, |path, size| {
        let valid = local_file_matches_expected_size(path, size);
        if let Some(minute) = planner::minute_ancestor(path) {
            let mut observations = observations.borrow_mut();
            let inventory = observations.entry(minute.to_owned()).or_default();
            inventory.files.insert(path.to_owned(), size);
            inventory.mismatch |= !valid;
        }
        valid
    });
    (plan, observations.into_inner())
}

pub fn reconcile_active_buckets(
    scans: &mut HashMap<String, BucketScan>,
    plan: &planner::WorkPlan,
    mut observations: HashMap<PathBuf, MinuteInventory>,
    stream_root: &Path,
    current_minute: DateTime<Utc>,
) -> io::Result<Vec<(String, MinuteTotals)>> {
    scans.retain(|key, _| plan.active_minute_paths.contains(&stream_root.join(key)));
    let mut verified = Vec::new();
    for path in &plan.active_minute_paths {
        let Ok(minute) = path.strip_prefix(stream_root) else {
            continue;
        };
        let key = minute.to_string_lossy();
        let completed =
            extract_datetime(&key).is_some_and(|start| start.and_utc() < current_minute);
        let manifest = observations
            .remove(path)
            .filter(|minute| completed && !minute.mismatch)
            .map(|minute| minute.files);
        if let Some(files) = &manifest
            && scans
                .get(key.as_ref())
                .is_some_and(|scan| scan.unchanged(files))
        {
            continue;
        }
        let cacheable = manifest.is_some();
        let scan = BucketScan::read(path, manifest)?;
        verified.push((key.to_string(), scan.totals.clone()));
        if cacheable {
            scans.insert(key.into_owned(), scan);
        } else {
            scans.remove(key.as_ref());
        }
    }
    Ok(verified)
}

pub async fn run_bounded_newest_first<T, P, O, Prepare, PrepareFut, Start, StartFut>(
    work: Vec<T>,
    concurrency: usize,
    mut prepare: Prepare,
    mut start: Start,
) -> Vec<O>
where
    Prepare: FnMut(T) -> PrepareFut,
    PrepareFut: Future<Output = Result<P, O>>,
    Start: FnMut(P) -> StartFut,
    StartFut: Future<Output = O>,
{
    let mut pending = VecDeque::from(work);
    let mut in_flight = futures::stream::FuturesUnordered::new();
    let mut outcomes = Vec::new();
    let concurrency = concurrency.max(1);

    loop {
        while in_flight.len() < concurrency {
            let Some(item) = pending.pop_front() else {
                break;
            };
            let preparing = prepare(item);
            tokio::pin!(preparing);
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut preparing => break result,
                    Some(outcome) = in_flight.next(), if !in_flight.is_empty() => outcomes.push(outcome),
                }
            };
            let prepared = match result {
                Ok(prepared) => prepared,
                Err(outcome) => {
                    outcomes.push(outcome);
                    continue;
                }
            };
            let start_future = start(prepared);
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let future = Box::pin(async move {
                let _ = started_tx.send(());
                start_future.await
            });
            match futures::future::select(started_rx, future).await {
                futures::future::Either::Left((_started, future)) => in_flight.push(future),
                futures::future::Either::Right((outcome, _started)) => outcomes.push(outcome),
            }
        }

        let Some(outcome) = in_flight.next().await else {
            if pending.is_empty() {
                break;
            }
            continue;
        };
        outcomes.push(outcome);
    }

    outcomes
}

pub fn manifest_check_concurrency(files: usize, cpus: usize) -> Option<usize> {
    let cpus = cpus.max(1);
    if files <= cpus.saturating_mul(4) {
        None
    } else {
        Some(files.min(cpus.saturating_mul(16).max(64)).min(512))
    }
}

pub async fn classify_local_file_with<GetSize, GetSizeFut>(
    root: PathBuf,
    file: File,
    get_size: GetSize,
) -> (File, bool)
where
    GetSize: Fn(PathBuf) -> GetSizeFut,
    GetSizeFut: Future<Output = io::Result<u64>>,
{
    let hot_tier_path = root.join(&file.file_path);
    match get_size(hot_tier_path.clone()).await {
        Ok(size) if size == file.file_size => (file, true),
        Ok(_) => {
            tracing::error!(
                "hot tier file metadata check failed for {hot_tier_path:?} - meta.len() != file.file_size"
            );
            (file, false)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(
                path = ?hot_tier_path,
                "hot tier file not cached; using object storage"
            );
            (file, false)
        }
        Err(error) => {
            tracing::error!("hot tier file metadata check failed for {hot_tier_path:?} - {error}");
            (file, false)
        }
    }
}

pub async fn classify_manifest_files_with<GetSize, GetSizeFut>(
    root: &Path,
    files: Vec<File>,
    concurrency: Option<usize>,
    get_size: GetSize,
) -> (Vec<File>, Vec<File>)
where
    GetSize: Fn(PathBuf) -> GetSizeFut + Clone,
    GetSizeFut: Future<Output = io::Result<u64>>,
{
    let root = root.to_path_buf();
    let checked = if let Some(concurrency) = concurrency {
        futures::stream::iter(files)
            .map(|file| classify_local_file_with(root.clone(), file, get_size.clone()))
            .buffer_unordered(concurrency.max(1))
            .collect::<Vec<_>>()
            .await
    } else {
        let mut checked = Vec::with_capacity(files.len());
        for file in files {
            checked.push(classify_local_file_with(root.clone(), file, get_size.clone()).await);
        }
        checked
    };

    let mut hot_tier_files = Vec::new();
    let mut remaining = Vec::new();
    for (file, valid) in checked {
        if valid {
            hot_tier_files.push(file);
        } else {
            remaining.push(file);
        }
    }
    hot_tier_files.sort_unstable_by(|left, right| right.file_path.cmp(&left.file_path));
    remaining.sort_unstable_by(|left, right| right.file_path.cmp(&left.file_path));
    (hot_tier_files, remaining)
}

pub async fn local_file_size(path: PathBuf) -> io::Result<u64> {
    fs::metadata(path).await.map(|metadata| metadata.len())
}

/// Validates that `manifest_path` is a safe relative object-store path
/// (matching `object_store::path::Path::parse` semantics: relative, no empty
/// segments, no `.` or `..` segments, and no ASCII control characters, while
/// permitting backslashes that may appear in custom-partition values) and
/// joins it beneath `root`.
pub fn hot_tier_disk_path(root: &Path, manifest_path: &str) -> io::Result<PathBuf> {
    if Path::new(manifest_path).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hot-tier manifest path must be relative",
        ));
    }
    let normalized = manifest_path.strip_suffix('/').unwrap_or(manifest_path);
    if normalized.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hot-tier manifest path must be non-empty",
        ));
    }
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.bytes().any(|b| b.is_ascii_control())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hot-tier manifest path contains invalid or traversal segment",
            ));
        }
    }
    Ok(root.join(normalized))
}

/// Floor a timestamp to the start of its minute (seconds + sub-second zeroed).
/// Used to produce a stable per-tick anchor so all spans within one tick share
/// the same cutoff value.
#[inline]
pub fn floor_to_minute(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(ts)
}

pub fn inventory_dates(
    anchor: DateTime<Utc>,
    previous_watermark: Option<DateTime<Utc>>,
    latest_minutes: u64,
) -> Vec<String> {
    let mut dates = BTreeSet::from([
        anchor
            .date_naive()
            .pred_opt()
            .unwrap_or_else(|| anchor.date_naive()),
        anchor.date_naive(),
    ]);
    let inventory_watermark = previous_watermark.unwrap_or(anchor);
    let cutoff = inventory_watermark - chrono::Duration::minutes(latest_minutes as i64);
    let mut date = cutoff.date_naive();
    let last = inventory_watermark.date_naive().max(anchor.date_naive());
    while date <= last {
        dates.insert(date);
        let Some(next) = date.succ_opt() else {
            break;
        };
        date = next;
    }
    dates
        .into_iter()
        .map(|date| format!("date={date}"))
        .collect()
}

pub struct QueryPin {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl QueryPin {
    pub fn contains(&self, minute: &str) -> bool {
        extract_datetime(minute)
            .map(|timestamp| timestamp.and_utc())
            .is_none_or(|bucket_start| {
                let bucket_end = bucket_start + chrono::Duration::minutes(1);
                bucket_end > self.start && bucket_start <= self.end
            })
    }
}

#[derive(Default)]
pub struct DownloadFailures(indexmap::IndexMap<String, (u8, Instant)>);

impl DownloadFailures {
    pub fn ready(&self, path: &str, now: Instant) -> bool {
        self.0
            .get(path)
            .is_none_or(|(_, retry_at)| now >= *retry_at)
    }

    pub fn record(&mut self, path: &str, now: Instant) {
        let previous = self.0.shift_remove(path).map_or(0, |(count, _)| count);
        if self.0.len() == MAX_DOWNLOAD_FAILURES {
            self.0.shift_remove_index(0);
        }
        let delay = [60, 300, 900][usize::from(previous.min(2))];
        self.0.insert(
            path.to_owned(),
            (previous.saturating_add(1), now + Duration::from_secs(delay)),
        );
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains_key(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }

    pub fn remove(&mut self, path: &str) {
        self.0.shift_remove(path);
    }
}

#[derive(Clone)]
pub struct DiskBudget {
    state: Arc<StdMutex<DiskBudgetState>>,
}

struct DiskBudgetState {
    total_space: u64,
    available_space: u64,
    used_space: u64,
    max_used_space: u64,
    reservations: HashMap<String, u64>,
}

impl DiskBudget {
    pub fn new(usage: DiskUtil, max_disk_usage: f64) -> Self {
        let state = DiskBudgetState {
            total_space: usage.total_space,
            available_space: usage.available_space,
            used_space: usage.used_space,
            max_used_space: ((max_disk_usage * usage.total_space as f64) / 100.0) as u64,
            reservations: HashMap::new(),
        };
        Self {
            state: Arc::new(StdMutex::new(state)),
        }
    }

    pub fn refresh(&self, usage: DiskUtil, max_disk_usage: f64) {
        let mut state = self.state.lock().expect("disk budget lock poisoned");
        let reserved: u64 = state
            .reservations
            .values()
            .copied()
            .fold(0u64, u64::saturating_add);
        state.total_space = usage.total_space;
        state.max_used_space = ((max_disk_usage * usage.total_space as f64) / 100.0) as u64;
        state.available_space = usage.available_space.saturating_sub(reserved);
        state.used_space = usage.used_space.saturating_add(reserved);
    }

    pub fn deficit(&self, bytes: u64) -> u64 {
        let state = self.state.lock().expect("disk budget lock poisoned");
        bytes.saturating_sub(state.available_space).max(
            state
                .used_space
                .saturating_add(bytes)
                .saturating_sub(state.max_used_space),
        )
    }

    pub fn try_reserve(&self, path: &str, bytes: u64) -> Option<DiskReservation> {
        let mut state = self.state.lock().expect("disk budget lock poisoned");
        if state.reservations.contains_key(path)
            || bytes > state.available_space
            || state.used_space.saturating_add(bytes) > state.max_used_space
        {
            return None;
        }
        state.available_space -= bytes;
        state.used_space = state.used_space.saturating_add(bytes);
        state.reservations.insert(path.to_owned(), bytes);
        Some(DiskReservation {
            budget: self.clone(),
            path: path.to_owned(),
            committed: false,
        })
    }

    fn finish(&self, path: &str, commit: bool) {
        let mut state = self.state.lock().expect("disk budget lock poisoned");
        let Some(bytes) = state.reservations.remove(path) else {
            return;
        };
        if !commit {
            state.used_space = state.used_space.saturating_sub(bytes);
            state.available_space = state
                .available_space
                .saturating_add(bytes)
                .min(state.total_space);
        }
    }

    pub fn credit_eviction(&self, bytes: u64) {
        let mut state = self.state.lock().expect("disk budget lock poisoned");
        state.used_space = state.used_space.saturating_sub(bytes);
        state.available_space = state
            .available_space
            .saturating_add(bytes)
            .min(state.total_space);
    }
}

pub struct DiskReservation {
    budget: DiskBudget,
    path: String,
    pub committed: bool,
}

impl Drop for DiskReservation {
    fn drop(&mut self) {
        self.budget.finish(&self.path, self.committed);
    }
}

#[inline]
pub fn required_reclaim(stream_free_bytes: u64, disk_deficit: u64, item_bytes: u64) -> u64 {
    item_bytes
        .saturating_sub(stream_free_bytes)
        .max(disk_deficit)
}

pub struct ReclaimBudget {
    target: u64,
    evicted: u64,
}

impl ReclaimBudget {
    pub fn new(target: u64) -> Self {
        Self { target, evicted: 0 }
    }

    #[inline]
    pub fn needs_more(&self) -> bool {
        self.evicted < self.target
    }

    #[inline]
    pub fn record_eviction(&mut self, bytes: u64) {
        self.evicted = self.evicted.saturating_add(bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fs,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant, SystemTime},
    };

    use chrono::{TimeZone, Utc};
    use parseable_catalog::manifest::{File, Manifest};
    use parseable_common::DiskUtil;
    use tokio::sync::Semaphore;

    use super::{
        DiskBudget, DownloadFailures, MAX_DOWNLOAD_FAILURES, ManifestFiles, QueryPin,
        ReclaimBudget, build_local_inventory, classify_manifest_files_with, hot_tier_disk_path,
        inventory_dates, manifest_check_concurrency, reconcile_active_buckets, required_reclaim,
        run_bounded_newest_first,
    };

    fn manifest_file(path: &str, size: u64) -> File {
        File {
            file_path: path.to_owned(),
            file_size: size,
            ..File::default()
        }
    }

    async fn local_file_len(path: PathBuf) -> std::io::Result<u64> {
        tokio::fs::metadata(path)
            .await
            .map(|metadata| metadata.len())
    }

    fn manifest_paths(files: &[File]) -> Vec<&str> {
        files.iter().map(|file| file.file_path.as_str()).collect()
    }

    fn disk_budget() -> DiskBudget {
        DiskBudget::new(
            DiskUtil {
                total_space: 1000,
                available_space: 400,
                used_space: 600,
            },
            80.0,
        )
    }

    async fn wait_until_len(values: &Arc<Mutex<Vec<u8>>>, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while values.lock().unwrap().len() < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("ordered download did not start in time");
    }

    #[test]
    fn hot_tier_disk_path_resolves_below_root() {
        let root = tempfile::tempdir().unwrap();

        assert_eq!(
            hot_tier_disk_path(root.path(), "logs/date=2026-07-21/a.parquet").unwrap(),
            root.path().join("logs/date=2026-07-21/a.parquet")
        );
    }

    #[test]
    fn hot_tier_disk_path_rejects_absolute_path() {
        let root = tempfile::tempdir().unwrap();
        let absolute = root.path().join("outside.parquet");

        assert!(hot_tier_disk_path(root.path(), absolute.to_str().unwrap()).is_err());
    }

    #[test]
    fn hot_tier_disk_path_rejects_parent_traversal() {
        let root = tempfile::tempdir().unwrap();

        assert!(hot_tier_disk_path(root.path(), "../outside.parquet").is_err());
    }

    #[test]
    fn hot_tier_disk_path_matches_object_store_edge_cases() {
        let root = tempfile::tempdir().unwrap();

        // Backslashes inside custom-partition values are valid object keys.
        assert_eq!(
            hot_tier_disk_path(root.path(), r"a/user=DOM\alice/f.parquet").unwrap(),
            root.path().join(r"a/user=DOM\alice/f.parquet")
        );
        // Single trailing slash is normalized cleanly.
        assert_eq!(
            hot_tier_disk_path(root.path(), "a/b/").unwrap(),
            root.path().join("a/b")
        );
        // Percent-encoded and non-ASCII segments are permitted literally.
        assert_eq!(
            hot_tier_disk_path(root.path(), "a/%2E%2E/café.parquet").unwrap(),
            root.path().join("a/%2E%2E/café.parquet")
        );

        for bad in [
            "", "/", "a//b", "a/b//", "./a", "a/./b", "a/.", "..", "a/../b", "a/b\nc", "a/b\tc",
            "a/b\0c",
        ] {
            assert!(
                hot_tier_disk_path(root.path(), bad).is_err(),
                "expected hot_tier_disk_path to reject {bad:?}"
            );
        }
    }

    #[test]
    fn query_pin_treats_unparseable_bucket_as_overlapping() {
        let pin = QueryPin {
            start: Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 30).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 7, 16, 12, 5, 0).unwrap(),
        };

        assert!(pin.contains("invalid-minute-bucket"));
    }

    #[test]
    fn disk_budget_reports_threshold_deficit() {
        assert_eq!(disk_budget().deficit(250), 50);
    }

    #[test]
    fn disk_budget_reservations_are_shared_and_refunded_on_drop() {
        let budget = disk_budget();
        let other_stream = budget.clone();
        let reservation = budget.try_reserve("first", 150).unwrap();
        assert!(other_stream.try_reserve("second", 100).is_none());
        drop(reservation);
        assert!(other_stream.try_reserve("second", 200).is_some());
    }

    #[test]
    fn disk_budget_successful_download_consumes_capacity() {
        let budget = disk_budget();
        let mut reservation = budget.try_reserve("first", 200).unwrap();
        reservation.committed = true;
        drop(reservation);
        assert!(budget.try_reserve("second", 1).is_none());
    }

    #[test]
    fn disk_budget_eviction_credits_capacity() {
        let budget = disk_budget();
        budget.credit_eviction(75);
        assert!(budget.try_reserve("file", 250).is_some());
    }

    #[test]
    fn failed_downloads_back_off_and_tracking_is_bounded() {
        let mut failures = DownloadFailures::default();
        let mut now = Instant::now();
        for delay in [60, 300, 900, 900] {
            assert!(failures.ready("bad", now));
            failures.record("bad", now);
            assert!(!failures.ready("bad", now + Duration::from_secs(delay - 1)));
            now += Duration::from_secs(delay);
        }
        for i in 0..MAX_DOWNLOAD_FAILURES {
            failures.record(&format!("file-{i}"), now);
        }
        assert_eq!(failures.len(), MAX_DOWNLOAD_FAILURES);
        assert!(!failures.contains_key("bad"));
    }

    #[test]
    fn reconciles_live_mismatched_and_modified_minutes_and_skips_unchanged_trees() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let stream = cache.join("logs");
        let key = "date=2026-07-16/hour=12/minute=00";
        let minute = stream.join(key);
        let nested = minute.join("region=west");
        fs::create_dir_all(&nested).unwrap();
        let known = nested.join("known.parquet");
        let extra = nested.join("extra.parquet");
        fs::write(&known, [0; 7]).unwrap();
        fs::write(&extra, [0; 3]).unwrap();
        for dir in [&nested, &minute] {
            fs::File::open(dir)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        let mut scans = HashMap::new();
        let timestamp = Utc.with_ymd_and_hms(2026, 7, 16, 12, 0, 0).unwrap();
        let later = timestamp + chrono::Duration::minutes(1);
        let file = |path: &std::path::Path, size| {
            manifest_file(path.strip_prefix(cache).unwrap().to_str().unwrap(), size)
        };
        let mut files = vec![file(&known, 7)];
        let mut tick = |files: &[File], now| {
            let manifest = Manifest {
                files: files.to_vec(),
                ..Default::default()
            };
            let manifests =
                BTreeMap::from([("date".into(), Arc::new(ManifestFiles::new(None, manifest)))]);
            let (plan, observations) = build_local_inventory(&manifests, 5, cache);
            reconcile_active_buckets(&mut scans, &plan, observations, &stream, now)
                .unwrap()
                .into_iter()
                .map(|(_, totals)| totals.bytes)
                .collect::<Vec<_>>()
        };
        assert_eq!(tick(&files, timestamp), [10]);
        assert_eq!(tick(&files, timestamp), [10]);
        assert_eq!(tick(&files, later), [10]);
        assert!(tick(&files, later).is_empty());

        let replacement = nested.join("replacement.parquet");
        fs::write(&replacement, [0; 7]).unwrap();
        fs::File::open(&nested)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(tick(&files, later), [17]);
        assert!(tick(&files, later).is_empty());
        files[0] = file(&replacement, 7);
        assert_eq!(tick(&files, later), [17]);
        assert!(tick(&files, later).is_empty());
        files[0] = file(&known, 7);
        fs::remove_file(replacement).unwrap();
        fs::File::open(&nested)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(tick(&files, later), [10]);

        fs::write(&extra, [0; 12]).unwrap();
        assert_eq!(tick(&files, later), [19]);
        assert!(tick(&files, later).is_empty());
        let new_file = nested.join("late.parquet");
        fs::write(&new_file, [0; 5]).unwrap();
        assert_eq!(tick(&files, later), [24]);
        fs::remove_file(new_file).unwrap();
        assert_eq!(tick(&files, later), [19]);

        fs::File::open(&nested)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(tick(&files, later), [19]);
        assert!(tick(&files, later).is_empty());
        fs::write(&known, [0; 1]).unwrap();
        assert_eq!(tick(&files, later), [13]);
        assert_eq!(tick(&files, later), [13]);
        fs::remove_dir_all(&minute).unwrap();
        assert_eq!(tick(&files, later), [0]);
    }

    #[test]
    fn required_reclaim_uses_larger_quota_or_disk_deficit() {
        assert_eq!(required_reclaim(60, 90, 100), 90);
        assert_eq!(required_reclaim(20, 40, 100), 80);
    }

    #[test]
    fn reclaim_budget_stops_after_covering_deficit() {
        let mut budget = ReclaimBudget::new(100);
        assert!(budget.needs_more());
        budget.record_eviction(60);
        assert!(budget.needs_more());
        budget.record_eviction(40);
        assert!(!budget.needs_more());
    }

    #[tokio::test]
    async fn bounded_downloads_prepare_and_start_newest_first() {
        let prepared = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(Mutex::new(Vec::new()));
        let gates = Arc::new(Semaphore::new(0));

        let task = tokio::spawn(run_bounded_newest_first(
            vec![14_u8, 13, 12, 11],
            2,
            {
                let prepared = Arc::clone(&prepared);
                move |item| {
                    prepared.lock().unwrap().push(item);
                    async move { Ok::<_, u8>(item) }
                }
            },
            {
                let started = Arc::clone(&started);
                let gates = Arc::clone(&gates);
                move |item| {
                    started.lock().unwrap().push(item);
                    let gates = Arc::clone(&gates);
                    async move {
                        gates.acquire_owned().await.unwrap().forget();
                        item
                    }
                }
            },
        ));

        wait_until_len(&started, 2).await;
        assert_eq!(*prepared.lock().unwrap(), vec![14, 13]);
        assert_eq!(*started.lock().unwrap(), vec![14, 13]);

        gates.add_permits(1);
        wait_until_len(&started, 3).await;
        assert_eq!(*started.lock().unwrap(), vec![14, 13, 12]);

        gates.add_permits(3);
        let mut outcomes = task.await.unwrap();
        outcomes.sort_unstable();
        assert_eq!(outcomes, vec![11, 12, 13, 14]);
    }

    #[tokio::test]
    async fn waiting_for_global_bytes_drives_existing_downloads() {
        let bytes = Arc::new(Semaphore::new(1));
        let work = run_bounded_newest_first(
            vec![1, 2, 3],
            4,
            |item| {
                let bytes = bytes.clone();
                async move { Ok::<_, i32>((item, bytes.acquire_owned().await.unwrap())) }
            },
            |(item, permit)| async move {
                tokio::task::yield_now().await;
                drop(permit);
                item
            },
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), work)
                .await
                .unwrap(),
            [1, 2, 3]
        );
    }

    #[tokio::test]
    async fn failed_newer_download_does_not_reorder_remaining_starts() {
        let started = Arc::new(Mutex::new(Vec::new()));

        let outcomes = run_bounded_newest_first(
            vec![14_u8, 13, 12],
            2,
            |item| async move { Ok::<_, (u8, bool)>(item) },
            {
                let started = Arc::clone(&started);
                move |item| {
                    started.lock().unwrap().push(item);
                    async move { (item, item != 14) }
                }
            },
        )
        .await;

        assert_eq!(*started.lock().unwrap(), vec![14, 13, 12]);
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes.contains(&(14, false)));
    }

    #[test]
    fn manifest_check_concurrency_matches_policy() {
        assert_eq!(manifest_check_concurrency(32, 8), None);
        assert_eq!(manifest_check_concurrency(33, 8), Some(33));
        assert_eq!(manifest_check_concurrency(1_000, 8), Some(128));
        assert_eq!(manifest_check_concurrency(1_000, 64), Some(512));
        assert_eq!(manifest_check_concurrency(70, 1), Some(64));
    }

    #[tokio::test]
    async fn manifest_classification_is_identical_serial_and_parallel() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("z.parquet"), [1_u8; 5])
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("y.parquet"), [1_u8; 2])
            .await
            .unwrap();
        let files = vec![
            manifest_file("x.parquet", 3),
            manifest_file("z.parquet", 5),
            manifest_file("y.parquet", 7),
        ];

        let serial =
            classify_manifest_files_with(temp.path(), files.clone(), None, local_file_len).await;
        let parallel =
            classify_manifest_files_with(temp.path(), files, Some(64), local_file_len).await;

        assert_eq!(manifest_paths(&serial.0), vec!["z.parquet"]);
        assert_eq!(manifest_paths(&serial.1), vec!["y.parquet", "x.parquet"]);
        assert_eq!(manifest_paths(&parallel.0), manifest_paths(&serial.0));
        assert_eq!(manifest_paths(&parallel.1), manifest_paths(&serial.1));
    }

    #[tokio::test]
    async fn manifest_parallelism_is_bounded() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let files = (0..100)
            .map(|index| manifest_file(&format!("{index:03}.parquet"), 1))
            .collect();
        let root = PathBuf::from("/unused");
        let task = tokio::spawn({
            let active = Arc::clone(&active);
            let maximum = Arc::clone(&maximum);
            let release = Arc::clone(&release);
            async move {
                classify_manifest_files_with(&root, files, Some(64), move |_path| {
                    let active = Arc::clone(&active);
                    let maximum = Arc::clone(&maximum);
                    let release = Arc::clone(&release);
                    async move {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(current, Ordering::SeqCst);
                        release.acquire_owned().await.unwrap().forget();
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(1)
                    }
                })
                .await
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while maximum.load(Ordering::SeqCst) < 64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("parallel manifest checks did not fill concurrency");
        assert_eq!(active.load(Ordering::SeqCst), 64);
        assert_eq!(maximum.load(Ordering::SeqCst), 64);

        release.add_permits(100);
        let (local, remaining) = task.await.unwrap();
        assert_eq!(local.len(), 100);
        assert!(remaining.is_empty());
        assert_eq!(maximum.load(Ordering::SeqCst), 64);
    }

    #[test]
    fn inventory_dates_cover_watermark_and_midnight_rollover() {
        let anchor = Utc.with_ymd_and_hms(2026, 7, 16, 0, 2, 0).unwrap();
        let watermark = Utc.with_ymd_and_hms(2026, 7, 14, 23, 59, 0).unwrap();

        assert_eq!(
            inventory_dates(anchor, Some(watermark), 15),
            vec!["date=2026-07-14", "date=2026-07-15", "date=2026-07-16",]
        );
    }

    #[test]
    fn inventory_dates_walk_from_watermark_cutoff_through_anchor() {
        let anchor = Utc.with_ymd_and_hms(2026, 7, 23, 12, 0, 0).unwrap();
        let watermark = Utc.with_ymd_and_hms(2026, 7, 20, 0, 5, 0).unwrap();

        assert_eq!(
            inventory_dates(anchor, Some(watermark), 15),
            vec![
                "date=2026-07-19",
                "date=2026-07-20",
                "date=2026-07-21",
                "date=2026-07-22",
                "date=2026-07-23",
            ]
        );
    }

    #[test]
    fn inventory_dates_include_each_watermark_window_date() {
        let anchor = Utc.with_ymd_and_hms(2026, 7, 23, 12, 0, 0).unwrap();
        let watermark = Utc.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap();

        assert_eq!(
            inventory_dates(anchor, Some(watermark), 3 * 24 * 60),
            vec![
                "date=2026-07-17",
                "date=2026-07-18",
                "date=2026-07-19",
                "date=2026-07-20",
                "date=2026-07-21",
                "date=2026-07-22",
                "date=2026-07-23",
            ]
        );
    }

    #[test]
    fn inventory_dates_without_watermark_use_configured_lookback() {
        let anchor = Utc.with_ymd_and_hms(2026, 7, 24, 12, 0, 0).unwrap();

        assert_eq!(
            inventory_dates(anchor, None, 3 * 24 * 60),
            vec![
                "date=2026-07-21",
                "date=2026-07-22",
                "date=2026-07-23",
                "date=2026-07-24",
            ]
        );
    }
}
