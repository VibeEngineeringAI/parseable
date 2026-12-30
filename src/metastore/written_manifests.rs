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

//! The manifests this node wrote last, as it wrote them.
//!
//! Each upload reads the manifest of its day, adds its files and writes the
//! manifest back, and the hot tier reads what was written once more. Both can
//! do without the transfer if the store still has the version that this node
//! wrote.
//!
//! An entry only supplies a candidate. Whoever uses one has to ask the store
//! for the current version of the manifest first, so there is nothing to
//! invalidate when another node writes it, or when it is deleted.

use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use indexmap::IndexMap;

use super::decoded_manifest_cache::Scope;
use crate::storage::listed_bodies::strong_e_tag;

/// Manifests are compressed, and only those of the current day are written.
const MAX_BYTES: usize = 16 * 1024 * 1024;

static WRITTEN: LazyLock<Mutex<Written>> = LazyLock::new(Mutex::default);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WrittenManifest {
    /// What the store called this version when it accepted it: an ETag, or the
    /// version of a row.
    pub version: String,
    pub body: Bytes,
}

/// In the order they were written, the oldest first.
#[derive(Default)]
struct Written {
    entries: IndexMap<(Scope, String), WrittenManifest>,
    bytes: usize,
}

impl Written {
    fn remove(&mut self, key: &(Scope, String)) {
        if let Some(old) = self.entries.shift_remove(key) {
            self.bytes -= old.body.len();
        }
    }

    fn insert(&mut self, key: (Scope, String), written: WrittenManifest, max_bytes: usize) {
        self.remove(&key);
        if written.body.len() > max_bytes {
            return;
        }
        self.bytes += written.body.len();
        self.entries.insert(key, written);
        while self.bytes > max_bytes
            && let Some((_, old)) = self.entries.shift_remove_index(0)
        {
            self.bytes -= old.body.len();
        }
    }
}

fn lock() -> MutexGuard<'static, Written> {
    WRITTEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The version of the manifest at `path` that this node wrote last, if any.
pub(crate) fn get(scope: &Scope, path: &str) -> Option<WrittenManifest> {
    let key = (scope.clone(), path.to_owned());
    lock().entries.get(&key).cloned()
}

/// Records that the store accepted `body` for `path` as `version`. Without a
/// version, as after a failed write, or with an ETag that other contents may
/// have as well, nothing is known about the manifest.
pub(crate) fn record(scope: &Scope, path: &str, version: Option<String>, body: &Bytes) {
    let key = (scope.clone(), path.to_owned());
    match version.filter(|version| strong_e_tag(version).is_some()) {
        Some(version) => {
            let body = Bytes::copy_from_slice(body);
            lock().insert(key, WrittenManifest { version, body }, MAX_BYTES);
        }
        None => lock().remove(&key),
    }
}

/// Drops every manifest and returns the bytes they held.
pub(crate) fn clear() -> usize {
    std::mem::take(&mut *lock()).bytes
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn budget_drops_what_was_written_longest_ago() {
        let owner: Arc<dyn std::fmt::Debug + Send + Sync> = Arc::new(());
        let scope = Scope::new(owner.clone());
        let key = |path: &str| (scope.clone(), path.to_owned());
        let manifest = |bytes: usize| WrittenManifest {
            version: "1".to_owned(),
            body: vec![0; bytes].into(),
        };
        let mut written = Written::default();
        for path in ["a", "b", "a"] {
            written.insert(key(path), manifest(40), 100);
        }
        assert_eq!(written.bytes, 80);

        written.insert(key("c"), manifest(50), 100);
        let kept: Vec<_> = written.entries.keys().map(|(_, path)| &**path).collect();
        assert_eq!((kept, written.bytes), (vec!["a", "c"], 90));

        // Too large to be kept, and its previous version is outdated.
        written.insert(key("a"), manifest(101), 100);
        assert_eq!((written.entries.len(), written.bytes), (1, 50));
    }
}
