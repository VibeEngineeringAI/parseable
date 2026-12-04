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

use std::path::Path;

use sysinfo::Disks;

#[derive(Clone, Copy)]
pub struct DiskUtil {
    pub total_space: u64,
    pub available_space: u64,
    pub used_space: u64,
}

pub fn disk_usage_for_path(path: &Path) -> Option<DiskUtil> {
    let path = path.canonicalize().ok()?;
    let mut disks = Disks::new_with_refreshed_list();
    // Prefer the most specific mount point containing the requested path.
    disks.sort_by_key(|disk| disk.mount_point().as_os_str().len());
    disks.reverse();

    disks.iter().find_map(|disk| {
        path.starts_with(disk.mount_point()).then(|| DiskUtil {
            total_space: disk.total_space(),
            available_space: disk.available_space(),
            used_space: disk.total_space() - disk.available_space(),
        })
    })
}

/// Atomically renames `path` to a fixed-length unique sibling tombstone before
/// removing it asynchronously, so a cancelled async removal can never delete a
/// freshly recreated directory at `path`, long names cannot hit `ENAMETOOLONG`,
/// and recursive deletion never blocks Tokio.
pub(crate) async fn remove_dir_all_fenced(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return tokio::fs::remove_dir_all(path).await;
    };
    let tombstone = parent.join(format!(".deleting-{}", ulid::Ulid::new()));
    // PERF-ALLOW(blocking-io-in-async): single atomic rename fence before async removal prevents cancellation race
    match std::fs::rename(path, &tombstone) {
        Ok(()) => match tokio::fs::remove_dir_all(&tombstone).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to remove tombstone directory {} (renamed from {}): {err}",
                    tombstone.display(),
                    path.display()
                ),
            )),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::remove_dir_all_fenced;

    #[tokio::test]
    async fn remove_dir_all_fenced_removes_existing_long_name_and_ignores_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let long_name = "a".repeat(230);
        let target = tmp.path().join(long_name);
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(target.join("nested/file.txt"), b"data").unwrap();

        remove_dir_all_fenced(&target).await.unwrap();
        assert!(!target.exists());
        // No leftover `.deleting-*` tombstone directories in parent
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);

        // Missing directory is a no-op
        remove_dir_all_fenced(&target).await.unwrap();
    }
}
