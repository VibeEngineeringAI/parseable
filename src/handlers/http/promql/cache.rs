// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry as RowEntry},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
};

use super::{ApiError, Labels, QueryPlan, Sample, ScanPlan, Series, promql};
use crate::parseable::{Stream, StreamRef};

const MAX_ENTRIES: usize = 64;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_TTL: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Key {
    tenant: Option<String>,
    dataset: String,
    stream: Weak<Stream>,
    query: String,
    step: i64,
}

impl Key {
    fn matches(&self, other: &Self) -> bool {
        self.step == other.step
            && Weak::ptr_eq(&self.stream, &other.stream)
            && self.tenant == other.tenant
            && self.dataset == other.dataset
            && self.query == other.query
    }
}

struct Entry {
    key: Key,
    start: i64,
    end: i64,
    born: Instant,
    expires: Instant,
    rows: Arc<[Series]>,
    bytes: usize,
}

static CACHE: LazyLock<Mutex<VecDeque<Entry>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

pub(super) struct RangeCache;
pub(super) struct RangeReuse {
    key: Key,
    start: i64,
    end: i64,
    born: Instant,
    expires: Instant,
    prefix: Option<(i64, Arc<[Series]>)>,
}

impl RangeCache {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        tenant: Option<&str>,
        dataset: &str,
        stream: &StreamRef,
        query: &str,
        plan: &QueryPlan,
        start: i64,
        end: i64,
        step: i64,
        ttl: Duration,
    ) -> Option<RangeReuse> {
        if ttl.is_zero() || stream.is_deleted() {
            return None;
        }
        let scan = ScanPlan::new(plan, start, end, step, 1).ok()?;
        let partition = scan.partitions()[0];
        let end = partition.end_ms;
        let now = Instant::now();
        let ttl = ttl.min(MAX_TTL);
        let key = Key {
            tenant: tenant.map(String::from),
            dataset: dataset.into(),
            stream: Arc::downgrade(stream),
            query: query.into(),
            step,
        };
        let mut reuse = RangeReuse {
            key,
            start,
            end,
            born: now,
            expires: now + ttl,
            prefix: None,
        };
        let mut entries = CACHE.lock().ok()?;
        entries.retain(|entry| entry.expires > now && entry.key.stream.strong_count() > 0);
        // A rolling scan with intervals narrower than its step also validates
        // rows in the gaps. Splitting across such a gap would skip validation.
        let (from, through) = plan.selectors()[0]
            .sample_bounds(start, start, Some(step))
            .ok()?;
        let continuous = through - from + 1 >= step;
        if let Some(entry) = entries.iter().rev().find(|entry| {
            entry.key.matches(&reuse.key)
                && now < entry.born + ttl
                && entry.start <= start
                && start <= entry.end
                && (start - entry.start) % step == 0
                && (entry.end >= end || continuous)
        }) {
            reuse.born = entry.born;
            reuse.expires = entry.expires.min(entry.born + ttl);
            reuse.prefix = Some((entry.end.min(end), Arc::clone(&entry.rows)));
        }
        Some(reuse)
    }
}

impl RangeReuse {
    pub(super) fn missing(&self) -> Option<(i64, i64)> {
        match &self.prefix {
            None => Some((self.start, self.end)),
            Some((through, _)) if *through < self.end => Some((through + self.key.step, self.end)),
            _ => None,
        }
    }

    pub(super) fn reused_steps(&self) -> usize {
        self.prefix.as_ref().map_or(0, |(end, _)| {
            ((end - self.start) / self.key.step + 1) as usize
        })
    }

    pub(super) fn finish(
        self,
        fresh: Option<promql::QueryValue>,
    ) -> Result<promql::QueryValue, ApiError> {
        let missing = self.missing();
        let mut builder = Matrix::default();
        if let Some((through, cached)) = &self.prefix {
            for row in cached.iter() {
                let first = row.samples.partition_point(|p| p.timestamp_ms < self.start);
                let last = row.samples.partition_point(|p| p.timestamp_ms <= *through);
                if first < last {
                    builder.append(row.labels.clone(), row.samples[first..last].to_vec())?;
                }
            }
        }
        match (missing, fresh) {
            (Some((start, end)), Some(promql::QueryValue::Matrix(rows))) => {
                if rows.windows(2).any(|p| p[0].labels >= p[1].labels) {
                    return Err(ApiError::execution("unordered PromQL cache input"));
                }
                for row in rows {
                    if !row.histograms.is_empty()
                        || row.samples.is_empty()
                        || row
                            .samples
                            .windows(2)
                            .any(|p| p[0].timestamp_ms >= p[1].timestamp_ms)
                        || row.samples.iter().any(|p| {
                            p.timestamp_ms < start
                                || p.timestamp_ms > end
                                || (p.timestamp_ms - start) % self.key.step != 0
                        })
                    {
                        return Err(ApiError::execution("invalid PromQL cache input"));
                    }
                    builder.append(row.labels, row.samples)?;
                }
            }
            (None, None) => {}
            _ => return Err(ApiError::execution("incomplete PromQL cached range")),
        }
        // Recheck after execution, including on a completed hit. A deleted
        // stream can remain strongly referenced by other in-flight queries.
        let stream = self
            .key
            .stream
            .upgrade()
            .filter(|s| !s.is_deleted())
            .ok_or_else(|| ApiError::execution("PromQL dataset is no longer available"))?;
        let bytes = builder.cache_bytes
            + size_of::<Entry>()
            + self.key.query.len()
            + self.key.dataset.len()
            + self.key.tenant.as_ref().map_or(0, String::len);
        let rows = builder
            .rows
            .into_iter()
            .map(|(labels, samples)| Series {
                labels,
                samples,
                histograms: vec![],
            })
            .collect::<Vec<_>>();
        if missing.is_some()
            && bytes <= CACHE_BYTES
            && Instant::now() < self.expires
            && !stream.is_deleted()
        {
            // Clone before taking the lock. Its vectors and strings allocate
            // only the lengths billed here, irrespective of builder capacity.
            let entry = Entry {
                key: self.key,
                start: self.start,
                end: self.end,
                born: self.born,
                expires: self.expires,
                rows: Arc::from(rows.as_slice()),
                bytes,
            };
            if let Ok(mut entries) = CACHE.lock() {
                publish(&mut entries, entry, Instant::now());
            }
        }
        Ok(promql::QueryValue::Matrix(rows))
    }
}

fn publish(entries: &mut VecDeque<Entry>, entry: Entry, now: Instant) {
    if entry.expires <= now {
        return;
    }
    entries.retain(|e| e.expires > now && e.key.stream.strong_count() > 0);
    if entries.iter().any(|e| {
        e.key.matches(&entry.key)
            && (e.born > entry.born
                || (e.born == entry.born && e.start <= entry.start && e.end >= entry.end))
    }) {
        return;
    }
    entries.retain(|e| !e.key.matches(&entry.key));
    let mut bytes = entries.iter().map(|e| e.bytes).sum::<usize>() + entry.bytes;
    while bytes > CACHE_BYTES || entries.len() >= MAX_ENTRIES {
        let Some(oldest) = entries.pop_front() else {
            return;
        };
        bytes -= oldest.bytes;
    }
    entries.push_back(entry);
}

#[derive(Default)]
struct Matrix {
    rows: BTreeMap<Labels, Vec<Sample>>,
    points: usize,
    output_bytes: usize,
    cache_bytes: usize,
}

impl Matrix {
    fn append(&mut self, labels: Labels, points: Vec<Sample>) -> Result<(), ApiError> {
        let sample_bytes = size_of_val(points.as_slice());
        self.points += points.len();
        self.output_bytes += sample_bytes;
        self.cache_bytes += sample_bytes;
        let at_capacity = self.rows.len() == promql::MAX_SERIES;
        let entry = self.rows.entry(labels);
        if let RowEntry::Vacant(slot) = &entry {
            if at_capacity {
                return Err(ApiError::execution("cached range exceeds series limit"));
            }
            let labels = slot.key();
            let label_bytes = labels
                .iter()
                .map(|(k, v)| size_of::<(String, String)>() + k.len() + v.len())
                .sum::<usize>();
            self.output_bytes += label_bytes + size_of::<Series>();
            // Upper bound for BTree nodes, including a sparsely occupied leaf.
            self.cache_bytes += label_bytes + size_of::<Series>() + labels.len() * 640;
        }
        if self.points > promql::MAX_OUTPUT_SAMPLES || self.output_bytes > OUTPUT_BYTES {
            return Err(ApiError::execution("cached range exceeds output limit"));
        }
        match entry {
            RowEntry::Vacant(slot) => {
                slot.insert(points);
            }
            RowEntry::Occupied(mut slot) => {
                let previous = slot.get_mut();
                if previous
                    .last()
                    .zip(points.first())
                    .is_some_and(|(a, b)| a.timestamp_ms >= b.timestamp_ms)
                {
                    return Err(ApiError::execution("overlapping PromQL cached samples"));
                }
                previous.extend(points);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUERY: &str = "topk(1,sum by (job)(rate(c[15s])))";

    fn stream() -> StreamRef {
        Stream::new(
            Default::default(),
            "metrics",
            Default::default(),
            None,
            &None,
        )
    }

    fn range(stream: &StreamRef, tenant: &str, start: i64, end: i64, step: i64) -> RangeReuse {
        RangeCache::prepare(
            Some(tenant),
            "metrics",
            stream,
            QUERY,
            &QueryPlan::parse(QUERY).unwrap(),
            start,
            end,
            step,
            Duration::from_secs(60),
        )
        .unwrap()
    }

    fn data(times: &[i64]) -> promql::QueryValue {
        promql::QueryValue::Matrix(vec![Series {
            labels: Labels::from([("job".into(), "db".into())]),
            samples: times
                .iter()
                .map(|&timestamp_ms| Sample {
                    timestamp_ms,
                    value: timestamp_ms as f64,
                })
                .collect(),
            histograms: vec![],
        }])
    }

    #[test]
    fn fresh_buffers_move_to_output_but_spare_capacity_stays_out_of_cache() {
        let stream = stream();
        let times = [1000, 2000];
        let promql::QueryValue::Matrix(mut fresh) = data(&times) else {
            panic!()
        };
        fresh[0].samples.reserve(4096);
        let buffer = fresh[0].samples.as_ptr();
        let result = range(&stream, "a", 1000, 2000, 1000)
            .finish(Some(promql::QueryValue::Matrix(fresh)))
            .unwrap();
        let promql::QueryValue::Matrix(mut rows) = result else {
            panic!()
        };
        assert_eq!(rows[0].samples.as_ptr(), buffer);
        rows[0].samples[0].value = -1.;

        let hit = range(&stream, "a", 1000, 2000, 1000);
        let (_, cached) = hit.prefix.as_ref().unwrap();
        assert_eq!(cached[0].samples.capacity(), times.len());
        assert_eq!(hit.finish(None).unwrap(), data(&times));
    }

    #[test]
    fn aligned_sliding_windows_merge_sparse_samples_and_preserve_deadline() {
        let stream = stream();
        let first = range(&stream, "a", 1000, 5500, 1000);
        let expires = first.expires;
        assert_eq!(expires - first.born, MAX_TTL);
        assert_eq!(first.missing(), Some((1000, 5000)));
        first.finish(Some(data(&[1000, 3000, 5000]))).unwrap();
        let sliding = range(&stream, "a", 3000, 7001, 1000);
        assert_eq!(sliding.reused_steps(), 3);
        assert_eq!(sliding.expires, expires);
        assert_eq!(sliding.missing(), Some((6000, 7000)));
        assert_eq!(
            sliding.finish(Some(data(&[7000]))).unwrap(),
            data(&[3000, 5000, 7000])
        );
        let hit = range(&stream, "a", 4000, 6000, 1000);
        assert_eq!(hit.missing(), None);
        assert_eq!(hit.finish(None).unwrap(), data(&[5000]));
        assert_eq!(range(&stream, "a", 3500, 6500, 1000).reused_steps(), 0);
        assert_eq!(range(&stream, "b", 3000, 7000, 1000).reused_steps(), 0);
        assert_eq!(
            range(&self::stream(), "a", 3000, 7000, 1000).reused_steps(),
            0
        );
        let deleted = range(&stream, "a", 4000, 6000, 1000);
        stream.fence_deleted();
        assert!(deleted.finish(None).is_err());
    }

    #[test]
    fn rejects_overlapping_and_missing_suffix_and_recomputes_unscanned_gaps() {
        let stream = stream();
        range(&stream, "b", 0, 20000, 20000)
            .finish(Some(data(&[0, 20000])))
            .unwrap();
        assert_eq!(
            range(&stream, "b", 0, 40000, 20000).missing(),
            Some((0, 40000))
        );
        range(&stream, "b", 0, 2000, 1000)
            .finish(Some(data(&[0, 2000])))
            .unwrap();
        assert!(
            range(&stream, "b", 0, 3000, 1000)
                .finish(Some(data(&[2000])))
                .is_err()
        );
        assert!(range(&stream, "b", 0, 3000, 1000).finish(None).is_err());
        assert!(
            RangeCache::prepare(
                None,
                "metrics",
                &stream,
                QUERY,
                &QueryPlan::parse(QUERY).unwrap(),
                0,
                2000,
                1000,
                Duration::ZERO
            )
            .is_none()
        );
    }

    #[test]
    fn byte_and_entry_eviction_expiry_and_out_of_order_publication() {
        let stream = stream();
        let now = Instant::now();
        let entry = |id: usize, born: Instant, bytes: usize| Entry {
            key: Key {
                dataset: "metrics".into(),
                tenant: None,
                stream: Arc::downgrade(&stream),
                query: id.to_string(),
                step: 1,
            },
            start: 0,
            end: 1,
            born,
            expires: born + MAX_TTL,
            rows: Arc::from([]),
            bytes,
        };
        let mut entries = VecDeque::new();
        for i in 0..MAX_ENTRIES + 2 {
            publish(&mut entries, entry(i, now, 100), now);
        }
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries.front().unwrap().key.query, "2");
        publish(&mut entries, entry(100, now, CACHE_BYTES), now);
        assert_eq!(entries.len(), 1);
        publish(
            &mut entries,
            entry(100, now - Duration::from_secs(1), 100),
            now,
        );
        assert_eq!(entries[0].bytes, CACHE_BYTES);
        publish(&mut entries, entry(1, now + MAX_TTL, 10), now + MAX_TTL);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key.query, "1");
        drop(stream);
        assert_eq!(entries[0].key.stream.strong_count(), 0);
    }
}
