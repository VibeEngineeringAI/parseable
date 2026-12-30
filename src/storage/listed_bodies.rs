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

//! Bodies of small metadata objects, reused while a listing shows that they
//! have not changed.
//!
//! Every distributed query lists a stream's `.stream/` directory to see the
//! schemas and stream JSONs that other nodes wrote, then reads each of them.
//! The listing already carries the ETag of every object, so an object whose
//! ETag is the one its last body was served with needs no further request. The
//! node records in `.parseable/` are read the same way.
//!
//! A hit therefore depends only on the caller's own listing and is exactly as
//! fresh as reading the object again: there is no TTL, and nothing to
//! invalidate when an object is overwritten or deleted.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use object_store::ObjectMeta;

use super::{ObjectStorageError, PARSEABLE_ROOT_DIRECTORY, STREAM_ROOT_DIRECTORY};

/// Upper bound on the bytes of resident bodies, over all stores.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// A single body above this is always read again.
const MAX_BODY: usize = MAX_BYTES / 8;
const MAX_ENTRIES: usize = 4096;

static LISTED_BODIES: LazyLock<ListedBodies> = LazyLock::new(ListedBodies::default);

/// Drops every resident body and returns the bytes they held.
pub(crate) fn clear() -> usize {
    std::mem::take(&mut *LISTED_BODIES.lock()).bytes
}

/// Scope of one configured store, so that two buckets with the same paths
/// never share a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct StoreScope(u64);

impl StoreScope {
    pub(super) fn unique() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The body of `object`, which a listing just reported: the resident one if it
/// was served with the listed ETag, or else the one `fetch` reads. `fetch`
/// returns the ETag that came with the body it read, which is what the body is
/// kept under, so an object replaced after the listing is never mislabelled.
pub(super) async fn get_or_fetch<Fut>(
    scope: StoreScope,
    object: &ObjectMeta,
    fetch: Fut,
) -> Result<Bytes, ObjectStorageError>
where
    Fut: Future<Output = Result<(Option<String>, Bytes), ObjectStorageError>>,
{
    LISTED_BODIES.get_or_fetch(scope, object, fetch).await
}

#[derive(Default)]
struct ListedBodies(Mutex<Resident>);

#[derive(Default)]
struct Resident {
    entries: HashMap<(StoreScope, String), Entry>,
    bytes: usize,
    clock: u64,
}

struct Entry {
    e_tag: String,
    body: Bytes,
    used: u64,
}

impl ListedBodies {
    fn lock(&self) -> MutexGuard<'_, Resident> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn get_or_fetch<Fut>(
        &self,
        scope: StoreScope,
        object: &ObjectMeta,
        fetch: Fut,
    ) -> Result<Bytes, ObjectStorageError>
    where
        Fut: Future<Output = Result<(Option<String>, Bytes), ObjectStorageError>>,
    {
        // Other listings hold documents that are read once, at startup.
        if !is_read_repeatedly(object) {
            return fetch.await.map(|(_, body)| body);
        }
        let key = (scope, object.location.to_string());
        if let Some(listed) = object.e_tag.as_deref().and_then(strong_e_tag)
            && let Some(body) = self.lock().get(&key, listed, object.size)
        {
            return Ok(body);
        }
        let (e_tag, body) = fetch.await?;
        if let Some(e_tag) = e_tag.as_deref().and_then(strong_e_tag) {
            self.lock().insert(key, e_tag, &body);
        }
        Ok(body)
    }
}

impl Resident {
    fn get(&mut self, key: &(StoreScope, String), e_tag: &str, size: u64) -> Option<Bytes> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        if entry.e_tag != e_tag || entry.body.len() as u64 != size {
            return None;
        }
        entry.used = self.clock;
        Some(entry.body.clone())
    }

    fn insert(&mut self, key: (StoreScope, String), e_tag: &str, body: &Bytes) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.body.len();
        }
        if body.len() > MAX_BODY {
            return;
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes + body.len() > MAX_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.body.len();
            }
        }
        self.clock += 1;
        self.bytes += body.len();
        self.entries.insert(
            key,
            Entry {
                e_tag: e_tag.to_owned(),
                // A small body can be a slice of a large network buffer.
                body: Bytes::copy_from_slice(body),
                used: self.clock,
            },
        );
    }
}

/// Schemas and stream JSONs, and the records of the cluster's nodes, which
/// every request to other nodes starts by reading.
fn is_read_repeatedly(object: &ObjectMeta) -> bool {
    object.location.parent().is_some_and(|directory| {
        matches!(
            directory.filename(),
            Some(STREAM_ROOT_DIRECTORY | PARSEABLE_ROOT_DIRECTORY)
        )
    })
}

/// A weak ETag does not promise identical bytes, and `*` matches any. Azure
/// lists ETags without the quotes it serves them with.
pub(crate) fn strong_e_tag(e_tag: &str) -> Option<&str> {
    let e_tag = e_tag.trim();
    if e_tag.starts_with("W/") {
        return None;
    }
    let e_tag = e_tag.trim_matches('"');
    (!matches!(e_tag, "" | "*")).then_some(e_tag)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn listed(path: &str, e_tag: Option<&str>, size: usize) -> ObjectMeta {
        ObjectMeta {
            location: path.into(),
            last_modified: chrono::DateTime::UNIX_EPOCH,
            size: size as u64,
            e_tag: e_tag.map(str::to_owned),
            version: None,
        }
    }

    /// Reads `object` through the cache from a store that has `body` under
    /// `served`, and returns what it got and whether the store was asked.
    async fn read(
        cache: &ListedBodies,
        scope: StoreScope,
        object: &ObjectMeta,
        served: Option<&str>,
        body: &'static [u8],
    ) -> (Bytes, bool) {
        let fetches = AtomicUsize::new(0);
        let read = cache
            .get_or_fetch(scope, object, async {
                fetches.fetch_add(1, Ordering::SeqCst);
                Ok((served.map(str::to_owned), Bytes::from_static(body)))
            })
            .await
            .unwrap();
        (read, fetches.into_inner() == 1)
    }

    #[tokio::test]
    async fn only_the_listed_version_is_reused() {
        let cache = ListedBodies::default();
        let (scope, other) = (StoreScope::unique(), StoreScope::unique());
        let path = "logs/.stream/.schema";
        let v1 = listed(path, Some("\"1\""), 3);
        assert!(read(&cache, scope, &v1, Some("\"1\""), b"one").await.1);
        assert_eq!(
            read(&cache, scope, &v1, None, b"unused").await,
            (Bytes::from_static(b"one"), false)
        );
        // Azure's listing leaves out the quotes.
        let unquoted = listed(path, Some("1"), 3);
        assert!(!read(&cache, scope, &unquoted, None, b"unused").await.1);
        // Another bucket, an overwrite, and a listed size that is off.
        assert!(read(&cache, other, &v1, Some("\"1\""), b"one").await.1);
        assert!(
            read(&cache, scope, &listed(path, Some("\"1\""), 4), None, b"x")
                .await
                .1
        );
        let v2 = listed(path, Some("\"2\""), 3);
        assert_eq!(
            read(&cache, scope, &v2, Some("\"2\""), b"two").await,
            (Bytes::from_static(b"two"), true)
        );
        assert!(read(&cache, scope, &v1, Some("\"2\""), b"two").await.1);
    }

    #[tokio::test]
    async fn body_replaced_after_the_listing_is_kept_under_its_own_e_tag() {
        let cache = ListedBodies::default();
        let scope = StoreScope::unique();
        let path = "logs/.stream/.schema";
        let old = listed(path, Some("\"1\""), 3);
        assert!(read(&cache, scope, &old, Some("\"2\""), b"two").await.1);
        // A listing that still shows version 1 must not be given version 2's
        // body as if it had been validated.
        assert!(read(&cache, scope, &old, Some("\"2\""), b"two").await.1);
        let new = listed(path, Some("\"2\""), 3);
        assert!(!read(&cache, scope, &new, None, b"unused").await.1);
    }

    #[tokio::test]
    async fn weak_missing_and_foreign_objects_are_always_read() {
        let cache = ListedBodies::default();
        let scope = StoreScope::unique();
        for (path, e_tag) in [
            ("logs/.stream/.schema", None),
            ("logs/.stream/.schema", Some("W/\"1\"")),
            ("logs/.stream/.schema", Some("\"\"")),
            (".users/credentials.json", Some("\"1\"")),
            ("logs/date=2026-01-01/.stream", Some("\"1\"")),
        ] {
            let object = listed(path, e_tag, 1);
            for _ in 0..2 {
                assert!(
                    read(&cache, scope, &object, e_tag, b"a").await.1,
                    "{path} {e_tag:?}"
                );
            }
        }
        assert_eq!(cache.lock().bytes, 0);
        let node = listed(".parseable/ingestor.a.json", Some("\"1\""), 1);
        assert!(read(&cache, scope, &node, Some("\"1\""), b"a").await.1);
        assert!(!read(&cache, scope, &node, None, b"unused").await.1);
    }

    #[test]
    fn residency_is_bounded_and_drops_the_least_recently_used() {
        let mut resident = Resident::default();
        let scope = StoreScope::unique();
        let key = |i: usize| (scope, format!("s{i}/.stream/.schema"));
        let body = Bytes::from(vec![0; MAX_BODY]);
        for i in 0..8 {
            resident.insert(key(i), "1", &body);
        }
        assert_eq!(resident.bytes, MAX_BYTES);
        assert!(resident.get(&key(0), "1", MAX_BODY as u64).is_some());
        resident.insert(key(8), "1", &body);
        assert_eq!(resident.bytes, MAX_BYTES);
        assert!(resident.get(&key(0), "1", MAX_BODY as u64).is_some());
        assert!(resident.get(&key(1), "1", MAX_BODY as u64).is_none());
        // Too large to keep: the version it replaces must go as well.
        resident.insert(key(0), "2", &Bytes::from(vec![0; MAX_BODY + 1]));
        assert!(resident.get(&key(0), "1", MAX_BODY as u64).is_none());
        for i in 0..MAX_ENTRIES + 10 {
            resident.insert(key(100 + i), "1", &Bytes::from_static(b"a"));
        }
        assert!(resident.entries.len() <= MAX_ENTRIES);
        let held = resident
            .entries
            .values()
            .map(|e| e.body.len())
            .sum::<usize>();
        assert_eq!(resident.bytes, held);
    }
}
