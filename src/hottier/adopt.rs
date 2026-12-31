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

//! Fills the hot tier with the files this node has just uploaded, instead of
//! downloading them again.
//!
//! Only published files get here, and staging keeps its copy until the caller
//! is done with it, so a crash at any point leaves nothing worse than a file
//! the next pass downloads. Whatever stops a file from being kept, the regular
//! pass remains the fallback.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::{NaiveDate, Utc};
use parseable_common::time::extract_datetime;
use parseable_hottier::{
    DiskBudget, StreamKey,
    planner::{self, WorkItem},
};
use tracing::{debug, info, warn};

use super::{GLOBAL_HOTTIER, HotTierError, HotTierManager, StreamSyncState};
use crate::{
    handlers::http::health_check::is_shutting_down,
    metrics::HOT_TIER_DOWNLOAD_OUTCOMES,
    parseable::{DEFAULT_TENANT, PARSEABLE, Stream},
    storage::{object_storage::is_registered, partial_path},
    tenants::TENANT_METADATA,
};

/// How long an upload pass waits for the stream's running hot-tier pass. That
/// takes milliseconds, unless it has files to download, and then those that
/// were just uploaded can wait for the next one.
const PASS_WAIT: Duration = Duration::from_secs(2);

/// A Parquet file that is uploaded and listed in its manifest.
#[derive(Debug)]
pub(crate) struct UploadedFile {
    /// Where it still is in staging. Nothing writes to it anymore.
    pub staged: PathBuf,
    /// Its path in the manifest, which decides its place in the hot tier.
    pub path: String,
    pub size: u64,
}

/// Keeps `files` in the hot tier of `stream`, the instance that uploaded them,
/// if this node has one.
pub(crate) async fn keep_uploaded_files(
    stream: &Arc<Stream>,
    tenant_id: &Option<String>,
    files: impl Iterator<Item = UploadedFile>,
) {
    let Some(manager) = GLOBAL_HOTTIER.get() else {
        return;
    };
    if is_shutting_down()
        || !manager.check_stream_hot_tier_exists(&stream.stream_name, tenant_id)
        || tenant_id
            .as_deref()
            .is_some_and(|tenant| TENANT_METADATA.is_workspace_suspended(tenant))
    {
        return;
    }
    let (instance, tenant_id, files) = (stream.clone(), tenant_id.clone(), files.collect());
    // On its own task: a caller that goes away must not release the locks
    // while a blocking link or copy is still running.
    let kept = tokio::spawn(async move {
        let Some(budget) = manager.shared_disk_budget().await else {
            return;
        };
        let stream = &instance.stream_name;
        let window = PARSEABLE.options.hot_tier_latest_minutes;
        let wanted = |files| still_wanted(files, &instance, &tenant_id);
        match manager
            .adopt(stream, &tenant_id, files, wanted, window, &budget)
            .await
        {
            Ok(0) => {}
            Ok(kept) => {
                let tenant = tenant_id.as_deref().unwrap_or(DEFAULT_TENANT);
                HOT_TIER_DOWNLOAD_OUTCOMES
                    .with_label_values(&[stream.as_str(), tenant, "kept"])
                    .inc_by(kept);
                info!(%stream, ?tenant_id, kept, "kept uploaded files in the hot tier");
            }
            Err(error) => {
                warn!(%stream, ?tenant_id, %error, "uploaded files are left for the next hot-tier pass");
            }
        }
    });
    if let Err(error) = kept.await {
        warn!(%error, "keeping uploaded files in the hot tier did not finish");
    }
}

/// Which of the `files` of `stream` may still go into the hot tier. To be asked
/// under the lock of the hot tier, as all of this can change until then.
fn still_wanted(
    files: Vec<UploadedFile>,
    stream: &Arc<Stream>,
    tenant_id: &Option<String>,
) -> Vec<UploadedFile> {
    // A shutdown aborts the regular passes and what they have reserved. And a
    // stream of the same name has its own files and quota.
    if is_shutting_down() || !is_registered(stream, tenant_id) {
        return Vec::new();
    }
    let retention = stream.get_retention();
    let first_date = retention.and_then(|it| it.retain_until(Utc::now().date_naive()));
    retained(files, first_date)
}

/// Retention takes the same lock when it prunes the hot tier. What it has
/// deleted before is older than `first_date`, and what is put there earlier it
/// deletes itself.
fn retained(mut files: Vec<UploadedFile>, first_date: Option<NaiveDate>) -> Vec<UploadedFile> {
    if let Some(first) = first_date {
        files.retain(|file| extract_datetime(&file.path).is_some_and(|at| at.date() >= first));
    }
    files
}

impl HotTierManager {
    /// Returns how many of `files` are new in the hot tier. Of those, `wanted`
    /// picks the ones to keep once nothing else changes the hot tier.
    async fn adopt(
        &self,
        stream: &str,
        tenant_id: &Option<String>,
        files: Vec<UploadedFile>,
        wanted: impl FnOnce(Vec<UploadedFile>) -> Vec<UploadedFile>,
        latest_minutes: u64,
        disk_budget: &DiskBudget,
    ) -> Result<u64, HotTierError> {
        let Ok(_admission) = self.tenant_admission(tenant_id).await else {
            return Ok(0);
        };
        let state = self
            .get_or_load_state_with_admission(stream, tenant_id)
            .await?;
        // Serializes with the regular pass, with retention and with the end of
        // the hot tier, so that no two of them account for the same file.
        let Ok(_sync) = tokio::time::timeout(PASS_WAIT, state.sync.lock()).await else {
            debug!(%stream, "a hot-tier pass is running, uploaded files are left to the next one");
            return Ok(0);
        };
        let key: StreamKey = (tenant_id.clone(), stream.to_owned());
        let is_current = (self.state_cache.read().await.get(&key))
            .is_some_and(|current| Arc::ptr_eq(current, &state));
        if !is_current {
            // The hot tier was switched off in the meantime, and maybe on again.
            return Ok(0);
        }
        // Only a pass knows the newest file of the stream, where the window
        // ends. Without one, a backlog could be taken for the latest files.
        let Some(watermark) = state.runtime.lock().await.source_watermark() else {
            return Ok(0);
        };
        let files = wanted(files);
        if files.is_empty() {
            return Ok(0);
        }
        let quota = self.read_hot_tier_config(stream, tenant_id).await?.size;
        let stream_root = self.stream_root(stream, tenant_id);

        let cache_root = self.hot_tier_path;
        let root = stream_root.clone();
        let (work, mut staged, link) = tokio::task::spawn_blocking(move || {
            let sizes = files.iter().map(|file| (file.path.as_str(), file.size));
            let valid = planner::local_file_matches_expected_size;
            let mut work = planner::build_work(sizes, latest_minutes, cache_root, valid).items;
            // The newest file is not necessarily among the uploads.
            let cutoff = watermark - chrono::Duration::minutes(latest_minutes as i64);
            work.retain(|item| item.timestamp > cutoff);
            let link = (files.first()).is_some_and(|file| can_link(&file.staged, &root));
            let staged: HashMap<_, _> = files
                .into_iter()
                .map(|file| (file.path, file.staged))
                .collect();
            (work, staged, link)
        })
        .await
        .map_err(|error| HotTierError::Anyhow(error.into()))?;

        let mut kept = 0;
        // Newest first, like downloads. Making room only ever evicts minutes
        // older than the file's own.
        for mut item in work {
            let Some(staged) = staged.remove(&item.path) else {
                continue;
            };
            let source = if link {
                // Staging occupies the disk space already.
                item.disk_size = 0;
                Source::Link(staged)
            } else {
                Source::Copy(staged)
            };
            let new = self
                .adopt_file(&state, &stream_root, quota, disk_budget, item, source)
                .await?;
            kept += u64::from(new);
        }
        Ok(kept)
    }

    async fn adopt_file(
        &self,
        state: &Arc<StreamSyncState>,
        stream_root: &Path,
        quota: u64,
        disk_budget: &DiskBudget,
        item: WorkItem,
        source: Source,
    ) -> Result<bool, HotTierError> {
        let Some(minute) = self.minute_key(stream_root, &item.path) else {
            return Ok(false);
        };
        let Some((_, reservation)) = self
            .reserve_item(state, stream_root, &minute, &item, quota, disk_budget)
            .await?
        else {
            return Ok(false);
        };
        let target = self.hot_tier_path.join(&item.path);
        let size = item.size;
        let installed = tokio::task::spawn_blocking(move || source.install(&target, size))
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        self.finish_reservation(state, reservation, &item, &minute, installed.is_ok())
            .await;
        let Err(error) = installed else {
            return Ok(true);
        };
        warn!(file = %item.path, %error, "could not keep an uploaded file in the hot tier");
        // It was not a download that failed: the next pass need not wait.
        state
            .failures
            .lock()
            .expect("hot-tier failure lock poisoned")
            .remove(&item.path);
        Ok(false)
    }
}

/// How a staged file gets into the hot tier. Staging keeps it either way.
enum Source {
    /// Both are on one mount: the file gets a second name.
    Link(PathBuf),
    Copy(PathBuf),
}

impl Source {
    /// Makes the complete file visible at `target`, or nothing.
    fn install(&self, target: &Path, size: u64) -> io::Result<()> {
        let (Self::Link(staged) | Self::Copy(staged)) = self;
        let staged_size = fs::metadata(staged)?.len();
        if staged_size != size {
            return Err(io::Error::other(format!(
                "the staged file is {staged_size} bytes, its manifest entry says {size}"
            )));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        match self {
            // Staging synced the contents before it published the file.
            Self::Link(staged) => fs::hard_link(staged, target),
            Self::Copy(staged) => {
                let partial = partial_path(target).map_err(io::Error::other)?;
                let copied =
                    copy_synced(staged, &partial, size).and_then(|()| fs::rename(&partial, target));
                if copied.is_err() {
                    let _ = fs::remove_file(&partial);
                }
                copied
            }
        }
    }
}

/// Queries trust a local file for having the right length, which a file can
/// have after a power failure without having its contents.
fn copy_synced(from: &Path, to: &Path, size: u64) -> io::Result<()> {
    let mut to = fs::File::create(to)?;
    let copied = io::copy(&mut fs::File::open(from)?, &mut to)?;
    if copied != size {
        return Err(io::Error::other(format!("copied {copied} of {size} bytes")));
    }
    to.sync_data()
}

/// Whether files of staging can get a second name in `stream_root`. Only a try
/// tells: two mounts of one filesystem, as volumes of a container are, share
/// their device number and refuse links all the same.
fn can_link(staged: &Path, stream_root: &Path) -> bool {
    let Some(name) = staged.file_name() else {
        return false;
    };
    // A crash in between leaves what the next start removes as a partial file.
    let Ok(probe) = partial_path(&stream_root.join(name)) else {
        return false;
    };
    let _ = fs::remove_file(&probe);
    let linked = fs::hard_link(staged, &probe).is_ok();
    if linked {
        let _ = fs::remove_file(&probe);
    }
    linked
}

#[cfg(test)]
mod tests;
