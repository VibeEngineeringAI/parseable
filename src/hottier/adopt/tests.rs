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

use std::os::unix::fs::MetadataExt;

use parseable_hottier::STREAM_HOT_TIER_FILENAME;
use tempfile::TempDir;

use super::*;
use crate::{storage::retention::Retention, utils::disk::DiskUtil};

const SIZE: u64 = 100;

struct Fixture {
    manager: HotTierManager,
    staging: TempDir,
    budget: DiskBudget,
    root: &'static Path,
}

impl Fixture {
    /// A stream `logs` whose hot tier has room for `files` files, after a pass
    /// that has found one of 12:01.
    async fn new(files: u64) -> Self {
        let root = tempfile::tempdir().unwrap().keep();
        let root: &'static Path = Box::leak(root.into_boxed_path());
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let usage = DiskUtil {
            total_space: 1 << 30,
            available_space: 1 << 30,
            used_space: 0,
        };
        let fixture = Self {
            manager: HotTierManager::new(root, sender),
            staging: tempfile::tempdir().unwrap(),
            budget: DiskBudget::new(usage, 80.0),
            root,
        };
        fixture.enable(files);
        fixture.set_watermark(1).await;
        fixture
    }

    fn enable(&self, files: u64) {
        let config = serde_json::json!({
            "version": "v2",
            "size": format!("{} B", files * SIZE),
            "used_size": "0 B",
            "available_size": "0 B",
        });
        fs::create_dir_all(self.root.join("logs")).unwrap();
        let path = self.root.join("logs").join(STREAM_HOT_TIER_FILENAME);
        fs::write(path, config.to_string()).unwrap();
    }

    fn uploaded(&self, minute: u32) -> UploadedFile {
        let staged = self.staging.path().join(format!("{minute}.parquet"));
        fs::write(&staged, [minute as u8; SIZE as usize]).unwrap();
        UploadedFile {
            staged,
            path: path(minute),
            size: SIZE,
        }
    }

    async fn set_watermark(&self, minute: u32) {
        let at = format!("2026-07-16T12:{minute:02}:00Z").parse().unwrap();
        let state = self.state().await;
        state.runtime.lock().await.set_source_watermark(at);
    }

    async fn adopt(&self, files: Vec<UploadedFile>) -> Result<u64, HotTierError> {
        self.adopt_wanted(files, |files| files).await
    }

    async fn adopt_wanted(
        &self,
        files: Vec<UploadedFile>,
        wanted: impl FnOnce(Vec<UploadedFile>) -> Vec<UploadedFile>,
    ) -> Result<u64, HotTierError> {
        self.manager
            .adopt("logs", &None, files, wanted, 15, &self.budget)
            .await
    }

    async fn state(&self) -> Arc<StreamSyncState> {
        self.manager.get_or_load_state("logs", &None).await.unwrap()
    }

    /// The minutes that have a file, and what the stream accounts for.
    async fn kept(&self) -> (Vec<u32>, u64) {
        let minutes = (0..60).filter(|minute| self.root.join(path(*minute)).exists());
        let minutes: Vec<_> = minutes.collect();
        let state = self.state().await;
        let runtime = state.runtime.lock().await;
        assert_eq!(runtime.reserved_bytes(), 0);
        (minutes, runtime.used_bytes())
    }
}

fn path(minute: u32) -> String {
    format!("logs/date=2026-07-16/hour=12/minute={minute:02}/region=west/a.parquet")
}

#[tokio::test]
async fn uploaded_file_is_linked_and_accounted_for_once() {
    let fixture = Fixture::new(3).await;
    let file = fixture.uploaded(1);
    let staged = file.staged.clone();
    let inode = fs::metadata(&staged).unwrap().ino();

    assert_eq!(fixture.adopt(vec![file]).await.unwrap(), 1);
    assert!(staged.exists(), "staging still needs it");
    assert_eq!(fixture.kept().await, (vec![1], SIZE));

    // The same file again, as after a crash before staging was cleaned up.
    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 0);
    assert_eq!(fixture.kept().await, (vec![1], SIZE));

    fs::remove_file(staged).unwrap();
    let kept = fixture.root.join(path(1));
    assert_eq!(fs::metadata(&kept).unwrap().ino(), inode);
    assert_eq!(fs::read(kept).unwrap(), [1; SIZE as usize]);
}

#[tokio::test]
async fn link_takes_no_disk_space_but_a_copy_does() {
    let mut fixture = Fixture::new(3).await;
    let usage = DiskUtil {
        total_space: 1000,
        available_space: 250,
        used_space: 750,
    };
    fixture.budget = DiskBudget::new(usage, 80.0);

    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 1);
    assert_eq!(fixture.budget.deficit(50), 0);

    let state = fixture.state().await;
    let UploadedFile { staged, path, size } = fixture.uploaded(2);
    let item = WorkItem {
        timestamp: chrono::Utc::now(),
        path,
        size,
        disk_size: size,
    };
    let root = fixture.root.join("logs");
    // Only by giving up the older minute, as for a download.
    let source = Source::Copy(staged);
    let copied = fixture
        .manager
        .adopt_file(&state, &root, 3 * SIZE, &fixture.budget, item, source)
        .await;
    assert!(copied.unwrap());
    assert_eq!(fixture.kept().await, (vec![2], SIZE));
}

#[test]
fn copy_appears_complete_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("staged.parquet");
    fs::write(&staged, [7; SIZE as usize]).unwrap();
    let target = dir.path().join("minute=01/a.parquet");
    let files = || fs::read_dir(target.parent().unwrap()).map_or(0, |dir| dir.count());

    for source in [Source::Link(staged.clone()), Source::Copy(staged.clone())] {
        assert!(source.install(&target, SIZE + 1).is_err());
        assert_eq!(files(), 0);
        source.install(&target, SIZE).unwrap();
        assert_eq!(fs::read(&target).unwrap(), [7; SIZE as usize]);
        assert_eq!(files(), 1);
        fs::remove_file(&target).unwrap();
    }
    assert!(copy_synced(&staged, &target, SIZE - 1).is_err());
    assert!(
        Source::Copy(dir.path().join("gone"))
            .install(&target, SIZE)
            .is_err()
    );
}

#[test]
fn links_are_tried_and_leave_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("staged.parquet");
    fs::write(&staged, b"rows").unwrap();
    let root = dir.path().join("logs");
    assert!(!can_link(&staged, &root), "there is no such directory");
    fs::create_dir(&root).unwrap();

    // Also with the leftover of a crash.
    fs::write(root.join("staged.parquet.partial"), b"old").unwrap();
    assert!(can_link(&staged, &root));
    assert!(!can_link(&dir.path().join("gone"), &root));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert_eq!(fs::read(&staged).unwrap(), b"rows");
}

/// Volumes of a container: one filesystem, but two mounts of it.
#[cfg(target_os = "linux")]
#[test]
fn separate_mounts_of_one_filesystem_get_copies() {
    let dir = tempfile::tempdir().unwrap();
    let (staging, cache) = (dir.path().join("staging"), dir.path().join("cache"));
    fs::create_dir(&staging).unwrap();
    fs::create_dir(&cache).unwrap();
    fs::write(staging.join("a.parquet"), [7; SIZE as usize]).unwrap();

    // Mounting needs a namespace, which a thread of its own can enter.
    let mounted = std::thread::spawn(move || {
        let mount = |path: &Path, flags| {
            let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            let none = std::ptr::null();
            // SAFETY: valid C strings, and null where the kernel ignores it.
            unsafe { libc::mount(path.as_ptr(), path.as_ptr(), none, flags, none.cast()) == 0 }
        };
        // SAFETY: gives only this thread its own mounts.
        let entered = unsafe { libc::unshare(libc::CLONE_NEWNS) == 0 };
        // Private first, or the mounts would show up outside as well.
        if !entered
            || !mount(Path::new("/"), libc::MS_REC | libc::MS_PRIVATE)
            || !mount(&staging, libc::MS_BIND)
            || !mount(&cache, libc::MS_BIND)
        {
            return false;
        }
        let staged = staging.join("a.parquet");
        let device = |path: &Path| fs::metadata(path).unwrap().dev();
        assert_eq!(device(&staged), device(&cache));
        assert!(!can_link(&staged, &cache));
        let target = cache.join("minute=01/a.parquet");
        Source::Copy(staged).install(&target, SIZE).unwrap();
        assert_eq!(fs::read(target).unwrap(), [7; SIZE as usize]);
        true
    });
    if !mounted.join().unwrap() {
        eprintln!("skipped: no permission to mount");
    }
}

#[tokio::test]
async fn late_uploads_do_not_replace_newer_files() {
    let fixture = Fixture::new(2).await;
    let newest = vec![fixture.uploaded(40), fixture.uploaded(41)];
    assert_eq!(fixture.adopt(newest).await.unwrap(), 2);
    fixture.set_watermark(41).await;
    let state = fixture.state().await;
    let watermark = state.runtime.lock().await.source_watermark();

    // In the window, but there is no room, and out of it.
    for late in [30, 5] {
        assert_eq!(
            fixture.adopt(vec![fixture.uploaded(late)]).await.unwrap(),
            0
        );
        assert_eq!(fixture.kept().await, (vec![40, 41], 2 * SIZE));
    }
    assert_eq!(fixture.adopt(vec![fixture.uploaded(42)]).await.unwrap(), 1);
    assert_eq!(fixture.kept().await, (vec![41, 42], 2 * SIZE));
    let runtime = state.runtime.lock().await;
    assert_eq!(runtime.source_watermark(), watermark);
}

#[tokio::test]
async fn failed_link_is_left_to_the_next_pass() {
    let fixture = Fixture::new(2).await;
    let file = fixture.uploaded(1);
    fs::write(&file.staged, b"another length").unwrap();

    assert_eq!(fixture.adopt(vec![file]).await.unwrap(), 0);
    assert_eq!(fixture.kept().await, (vec![], 0));
    assert!(fixture.state().await.failures.lock().unwrap().is_empty());
    // The bucket is not taken for busy, either.
    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 1);
}

#[tokio::test]
async fn running_pass_is_not_waited_for() {
    let fixture = Fixture::new(2).await;
    let state = fixture.state().await;
    let pass = state.sync.lock().await;
    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 0);
    drop(pass);
    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 1);
}

#[tokio::test]
async fn nothing_is_put_into_a_hot_tier_that_was_removed() {
    let fixture = Fixture::new(2).await;
    fixture.manager.remove_stream("logs", &None).await;
    assert!(fixture.adopt(vec![fixture.uploaded(1)]).await.is_err());
    assert!(!fixture.root.join("logs").exists());

    // Removed while the uploads waited for their turn, and created again.
    fixture.enable(2);
    fixture.set_watermark(1).await;
    let old = fixture.state().await;
    let removal = old.sync.lock().await;
    let (kept, ()) = tokio::join!(fixture.adopt(vec![fixture.uploaded(1)]), async {
        tokio::task::yield_now().await;
        fs::remove_dir_all(fixture.root.join("logs")).unwrap();
        fixture.manager.invalidate_state("logs", &None).await;
        fixture.enable(2);
        drop(removal);
    });
    assert_eq!(kept.unwrap(), 0);
    assert_eq!(fixture.kept().await, (vec![], 0));
}

#[tokio::test]
async fn removal_waits_for_uploads_and_takes_their_files() {
    let fixture = Fixture::new(2).await;
    let state = fixture.state().await;
    let adopting = state.sync.lock().await;
    let removal = fixture.manager.remove_stream("logs", &None);
    tokio::pin!(removal);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut removal).await;
    assert!(early.is_err());
    fs::create_dir_all(fixture.root.join(path(1))).unwrap();
    drop(adopting);
    removal.await;
    assert!(!fixture.root.join("logs").exists());
}

#[tokio::test]
async fn deleted_tenants_get_no_files() {
    let fixture = Fixture::new(2).await;
    let tenant = Some("gone".to_owned());
    let file = fixture.uploaded(1);
    let kept = fixture
        .manager
        .adopt("logs", &tenant, vec![file], |it| it, 15, &fixture.budget)
        .await;
    assert_eq!(kept.unwrap(), 0);
    assert!(!fixture.root.join("gone").exists());
}

/// While it is removed, no state is loaded that would outlive it.
#[tokio::test]
async fn removal_without_a_state_shuts_out_uploads() {
    let fixture = Fixture::new(2).await;
    fixture.manager.invalidate_state("logs", &None).await;
    let key: StreamKey = (None, "logs".to_owned());
    let removing = fixture.manager.state_init_lock(&key).await;
    let removing = removing.lock().await;
    let upload = fixture.adopt(vec![fixture.uploaded(1)]);
    let removal = fixture.manager.remove_stream("logs", &None);
    tokio::pin!(upload, removal);
    for _ in 0..3 {
        assert!(futures::poll!(&mut removal).is_pending());
        assert!(futures::poll!(&mut upload).is_pending());
        tokio::task::yield_now().await;
    }
    drop(removing);
    let (kept, ()) = tokio::join!(upload, removal);
    assert!(kept.is_err());
    assert!(!fixture.root.join("logs").exists());
    assert!(fixture.manager.state_cache.read().await.is_empty());
}

/// A second lock would let a load run while the hot tier is deleted.
#[tokio::test]
async fn whoever_waits_for_a_state_waits_for_the_same_lock() {
    let fixture = Fixture::new(2).await;
    let manager = &fixture.manager;
    let key: StreamKey = (None, "logs".to_owned());
    manager.invalidate_state("logs", &None).await;

    let waiting = manager.state_init_lock(&key).await;
    let is_same = async || Arc::ptr_eq(&waiting, &manager.state_init_lock(&key).await);
    fixture.state().await;
    assert!(is_same().await, "after a load");
    manager.remove_stream("logs", &None).await;
    assert!(is_same().await, "after a removal");
    assert!(manager.get_or_load_state("logs", &None).await.is_err());
    assert!(is_same().await, "after a failed load");
    drop(waiting);

    // Nobody has it anymore, and the next lock clears it away.
    assert!(manager.get_or_load_state("logs", &None).await.is_err());
    let other: StreamKey = (None, "other".to_owned());
    let _other = manager.state_init_lock(&other).await;
    let locks = manager.state_init_locks.lock().await;
    assert_eq!(locks.keys().collect::<Vec<_>>(), [&other]);
}

#[tokio::test]
async fn backlog_is_not_kept_before_the_first_pass() {
    let fixture = Fixture::new(2).await;
    fixture.manager.invalidate_state("logs", &None).await;
    let state = fixture.state().await;
    assert!(state.runtime.lock().await.source_watermark().is_none());
    assert_eq!(fixture.adopt(vec![fixture.uploaded(1)]).await.unwrap(), 0);
    assert_eq!(fixture.kept().await, (vec![], 0));
}

/// A deletion or a shutdown may come while an upload waits for its turn.
#[tokio::test]
async fn uploads_are_checked_again_after_the_wait() {
    let fixture = Fixture::new(2).await;
    let state = fixture.state().await;
    let pass = state.sync.lock().await;
    let wanted = std::cell::Cell::new(true);
    let files = vec![fixture.uploaded(1)];
    let upload = fixture.adopt_wanted(files, |files| if wanted.get() { files } else { vec![] });
    tokio::pin!(upload);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut upload).await;
    assert!(early.is_err());
    wanted.set(false);
    drop(pass);
    assert_eq!(upload.await.unwrap(), 0);
    assert_eq!(fixture.kept().await, (vec![], 0));
}

#[tokio::test]
async fn only_the_registered_stream_keeps_its_files() {
    crate::parseable::install_default_test_parseable();
    let fixture = Fixture::new(2).await;
    let name = format!("adopt-{}", ulid::Ulid::new()).to_lowercase();
    let create = || {
        let metadata = crate::metadata::LogStreamMetadata::default();
        let options = PARSEABLE.options.clone();
        PARSEABLE
            .streams
            .get_or_create(options, name.clone(), metadata, None, &None)
    };
    let wanted = |stream| still_wanted(vec![fixture.uploaded(1)], stream, &None).len();
    let old = create();
    assert_eq!(wanted(&old), 1);
    old.mark_deleting();
    assert_eq!(wanted(&old), 0);

    PARSEABLE.streams.delete(&name, &None);
    let new = create();
    old.clear_deleting();
    assert_eq!((wanted(&old), wanted(&new)), (0, 1));
    PARSEABLE.streams.delete(&name, &None);
}

#[test]
fn what_retention_deletes_is_not_kept() {
    let retention: Retention = serde_json::from_value(serde_json::json!([
        {"description": "", "action": "delete", "duration": "2d"}
    ]))
    .unwrap();
    let day = |day| NaiveDate::from_ymd_opt(2026, 7, day).unwrap();
    let kept = |today| {
        let file = UploadedFile {
            staged: PathBuf::new(),
            path: path(1),
            size: SIZE,
        };
        retained(vec![file], retention.retain_until(today)).len()
    };
    // The file is of July 16.
    assert_eq!((kept(day(18)), kept(day(19))), (1, 0));
    assert_eq!(Retention::default().retain_until(day(19)), None);
}
