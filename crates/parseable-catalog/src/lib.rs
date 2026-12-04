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

//! Catalog metadata models: Parquet column statistics, manifest codecs,
//! snapshot pruning, and partition/retention helpers.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use column::Column;
use parseable_common::{DEFAULT_TENANT, DEFAULT_TIMESTAMP_KEY, time::PartialTimeFilter};
use rayon::prelude::*;
use relative_path::RelativePathBuf;
use snapshot::ManifestItem;

pub use manifest::create_from_parquet_file;

pub mod column;
pub mod manifest;
pub mod snapshot;

pub trait Snapshot {
    fn manifests(&self, time_predicates: &[PartialTimeFilter]) -> Vec<ManifestItem>;
}

pub trait ManifestFile {
    #[allow(unused)]
    fn file_name(&self) -> &str;
    #[allow(unused)]
    fn ingestion_size(&self) -> u64;
    #[allow(unused)]
    fn file_size(&self) -> u64;
    fn num_rows(&self) -> u64;
    fn columns(&self) -> &[Column];
}

impl ManifestFile for manifest::File {
    #[inline]
    fn file_name(&self) -> &str {
        &self.file_path
    }

    #[inline]
    fn ingestion_size(&self) -> u64 {
        self.ingestion_size
    }

    #[inline]
    fn file_size(&self) -> u64 {
        self.file_size
    }

    #[inline]
    fn num_rows(&self) -> u64 {
        self.num_rows
    }

    #[inline]
    fn columns(&self) -> &[Column] {
        self.columns.as_slice()
    }
}

pub fn get_file_bounds(
    file: &manifest::File,
    partition_column: &str,
) -> (DateTime<Utc>, DateTime<Utc>) {
    match file
        .columns()
        .iter()
        .find(|col| col.name == partition_column)
        .unwrap()
        .stats
        .as_ref()
        .unwrap()
    {
        column::TypedStatistics::Int(stats) => (
            DateTime::from_timestamp_millis(stats.min).unwrap(),
            DateTime::from_timestamp_millis(stats.max).unwrap(),
        ),
        _ => unreachable!(),
    }
}

/// Groups manifest file changes by daily time partitions using Rayon for parallel processing.
pub fn group_changes_by_partition(
    changes: Vec<manifest::File>,
    time_partition: &Option<String>,
) -> HashMap<(DateTime<Utc>, DateTime<Utc>), Vec<manifest::File>> {
    if changes.len() < 128 {
        let mut acc = HashMap::<(DateTime<Utc>, DateTime<Utc>), Vec<manifest::File>>::new();
        for change in changes {
            let lower_bound = calculate_time_bound(&change, time_partition);
            let partition_bounds = create_partition_bounds(lower_bound);
            acc.entry(partition_bounds).or_default().push(change);
        }
        return acc;
    }
    changes
        .into_par_iter()
        .map(|change| {
            let lower_bound = calculate_time_bound(&change, time_partition);
            let partition_bounds = create_partition_bounds(lower_bound);
            (partition_bounds, change)
        })
        .fold(
            HashMap::<(DateTime<Utc>, DateTime<Utc>), Vec<manifest::File>>::new,
            |mut acc, (key, change)| {
                acc.entry(key).or_default().push(change);
                acc
            },
        )
        .reduce(
            HashMap::<(DateTime<Utc>, DateTime<Utc>), Vec<manifest::File>>::new,
            |mut acc, map| {
                for (key, mut changes) in map {
                    acc.entry(key).or_default().append(&mut changes);
                }
                acc
            },
        )
}

/// Calculates the time bound for a manifest file based on partition configuration.
fn calculate_time_bound(change: &manifest::File, time_partition: &Option<String>) -> DateTime<Utc> {
    let col = time_partition.as_deref().unwrap_or(DEFAULT_TIMESTAMP_KEY);
    let (lower_bound, _) = get_file_bounds(change, col);
    lower_bound
}

/// Creates daily partition bounds from a given datetime.
fn create_partition_bounds(lower_bound: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let partition_lower = lower_bound.date_naive().and_time(NaiveTime::MIN).and_utc();
    let partition_upper = partition_lower
        .date_naive()
        .and_time(
            NaiveTime::from_num_seconds_from_midnight_opt(23 * 3600 + 59 * 60 + 59, 999_999_999)
                .unwrap_or_else(|| NaiveTime::from_hms_opt(23, 59, 59).unwrap()),
        )
        .and_utc();
    (partition_lower, partition_upper)
}

/// An ingestor resolves the retention cleanup request to the default tenant:
/// the request authenticates with the node token, whose user has no tenant.
/// Until a tenant can be sent with authority, only the default tenant's
/// cleanup can be forwarded.
pub fn ingestor_cleanup_reaches_tenant(tenant_id: &Option<String>) -> bool {
    tenant_id
        .as_deref()
        .is_none_or(|tenant| tenant.is_empty() || tenant == DEFAULT_TENANT)
}

/// Validates that `raw` is a strict `YYYY-MM-DD` calendar date string.
/// Rejects empty strings, prefixes like `date=`, extra path segments, non-ASCII,
/// and invalid calendar dates such as `2025-02-30`.
pub fn validate_retention_date(raw: &str) -> Result<NaiveDate, String> {
    let bytes = raw.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Err(format!(
            "invalid retention date '{raw}': expected strict YYYY-MM-DD format"
        ));
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|_| {
        format!("invalid retention date '{raw}': expected a valid YYYY-MM-DD calendar date")
    })
}

/// Validates every entry in `dates` as a strict `YYYY-MM-DD` calendar date and
/// returns the canonical `date=YYYY-MM-DD` partition segment names.
pub fn retention_date_segments(dates: &[String]) -> Result<Vec<String>, String> {
    dates
        .iter()
        .map(|raw| {
            let parsed = validate_retention_date(raw)?;
            Ok(format!("date={}", parsed.format("%Y-%m-%d")))
        })
        .collect()
}

/// Matches a manifest's path against exact `date=YYYY-MM-DD` path segments rather
/// than arbitrary substring containment (which allowed `""` or partial dates to
/// wipe unrelated manifests).
pub fn manifest_matches_retention_segments(manifest_path: &str, date_segments: &[String]) -> bool {
    manifest_path
        .split('/')
        .any(|segment| date_segments.iter().any(|target| segment == target))
}

/// Partition the path to which this manifest belongs.
/// Useful when uploading the manifest file.
pub fn partition_path(
    stream: &str,
    lower_bound: DateTime<Utc>,
    upper_bound: DateTime<Utc>,
    tenant_id: &Option<String>,
) -> RelativePathBuf {
    let root = tenant_id
        .as_deref()
        .filter(|t| !t.is_empty() && *t != DEFAULT_TENANT)
        .unwrap_or("");
    let lower = lower_bound.date_naive().format("%Y-%m-%d").to_string();
    let upper = upper_bound.date_naive().format("%Y-%m-%d").to_string();
    if lower == upper {
        RelativePathBuf::from_iter([root, stream, &format!("date={lower}")])
    } else {
        RelativePathBuf::from_iter([root, stream, &format!("date={lower}:{upper}")])
    }
}

#[cfg(test)]
mod ingestor_cleanup_tests {
    use chrono::NaiveDate;
    use parseable_common::DEFAULT_TENANT;

    use super::{
        ingestor_cleanup_reaches_tenant, manifest_matches_retention_segments,
        retention_date_segments, validate_retention_date,
    };

    #[test]
    fn only_the_default_tenant_is_forwarded() {
        assert!(ingestor_cleanup_reaches_tenant(&None));
        assert!(ingestor_cleanup_reaches_tenant(&Some(
            DEFAULT_TENANT.to_owned()
        )));
        assert!(ingestor_cleanup_reaches_tenant(&Some(String::new())));
        assert!(!ingestor_cleanup_reaches_tenant(&Some("acme".to_owned())));
    }

    #[test]
    fn retention_date_validation_enforces_strict_calendar_format() {
        assert_eq!(
            validate_retention_date("2025-01-15").unwrap(),
            NaiveDate::from_ymd_opt(2025, 1, 15).unwrap()
        );
        assert_eq!(
            validate_retention_date("2024-02-29").unwrap(),
            NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );

        for invalid in [
            "",
            " ",
            "/",
            "2025",
            "2025-01",
            "2025-1-5",
            "2025-02-29",
            "2025-02-30",
            "2025-13-01",
            "date=2025-01-15",
            "../2025-01-15",
            "2025-01-15/extra",
            "2025-01-15 ",
        ] {
            assert!(
                validate_retention_date(invalid).is_err(),
                "expected invalid retention date to be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn manifest_matching_uses_exact_date_segment_not_substring() {
        let segments = retention_date_segments(&["2025-01-15".to_owned()]).unwrap();
        assert_eq!(segments, vec!["date=2025-01-15"]);

        // Exact date segment matches.
        assert!(manifest_matches_retention_segments(
            "s3://bucket/my-stream/date=2025-01-15/manifest.json.zst",
            &segments,
        ));
        // A stream literally named after the date with a different partition date must NOT match.
        assert!(!manifest_matches_retention_segments(
            "s3://bucket/2025-01-15/date=2025-02-01/manifest.json.zst",
            &segments,
        ));
        // Different date segment must NOT match.
        assert!(!manifest_matches_retention_segments(
            "s3://bucket/my-stream/date=2025-01-16/manifest.json.zst",
            &segments,
        ));
        // Range or suffixed segment must NOT match by substring.
        assert!(!manifest_matches_retention_segments(
            "s3://bucket/my-stream/date=2025-01-150/manifest.json.zst",
            &segments,
        ));
    }
}
