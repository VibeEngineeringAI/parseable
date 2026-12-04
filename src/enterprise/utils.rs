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

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use datafusion::{common::Column, prelude::Expr};
use itertools::Itertools;
use relative_path::RelativePathBuf;
use tracing::warn;

use crate::query::stream_schema_provider::extract_primary_filter;
use crate::{
    catalog::{Snapshot, manifest::File, snapshot},
    event,
    parseable::PARSEABLE,
    query::{PartialTimeFilter, PartialTimeFilterExt, stream_schema_provider::ManifestExt},
    storage::{ObjectStorageError, ObjectStoreFormat},
    utils::time::TimeRange,
};

pub fn create_time_filter(
    time_range: &TimeRange,
    time_partition: Option<String>,
    table_name: &str,
) -> Vec<Expr> {
    let mut new_filters = vec![];
    let start_time = time_range.start.naive_utc();
    let end_time = time_range.end.naive_utc();
    let mut _start_time_filter: Expr;
    let mut _end_time_filter: Expr;

    match time_partition {
        Some(time_partition) => {
            _start_time_filter = PartialTimeFilter::Low(std::ops::Bound::Included(start_time))
                .binary_expr(Expr::Column(Column::new(
                    Some(table_name.to_owned()),
                    time_partition.clone(),
                )));
            _end_time_filter =
                PartialTimeFilter::High(std::ops::Bound::Excluded(end_time)).binary_expr(
                    Expr::Column(Column::new(Some(table_name.to_owned()), time_partition)),
                );
        }
        None => {
            _start_time_filter = PartialTimeFilter::Low(std::ops::Bound::Included(start_time))
                .binary_expr(Expr::Column(Column::new(
                    Some(table_name.to_owned()),
                    event::DEFAULT_TIMESTAMP_KEY,
                )));
            _end_time_filter = PartialTimeFilter::High(std::ops::Bound::Excluded(end_time))
                .binary_expr(Expr::Column(Column::new(
                    Some(table_name.to_owned()),
                    event::DEFAULT_TIMESTAMP_KEY,
                )));
        }
    }

    new_filters.push(_start_time_filter);
    new_filters.push(_end_time_filter);

    new_filters
}

pub async fn fetch_parquet_file_paths(
    stream: &str,
    time_range: &TimeRange,
    tenant_id: &Option<String>,
) -> Result<HashMap<RelativePathBuf, Vec<File>>, ObjectStorageError> {
    let object_store_format: ObjectStoreFormat = serde_json::from_slice(
        &PARSEABLE
            .metastore
            .get_stream_json(stream, false, tenant_id, false)
            .await
            .map_err(|e| ObjectStorageError::MetastoreError(Box::new(e.to_detail())))?,
    )?;

    let time_partition = object_store_format.time_partition;

    let time_filter_expr = create_time_filter(time_range, time_partition.clone(), stream);

    let time_filters = extract_primary_filter(&time_filter_expr, &time_partition);

    let mut merged_snapshot: snapshot::Snapshot = snapshot::Snapshot::default();

    let obs = PARSEABLE
        .metastore
        .get_all_stream_jsons(stream, None, tenant_id, false)
        .await;
    if let Ok(obs) = obs {
        for ob in obs {
            if let Ok(object_store_format) = serde_json::from_slice::<ObjectStoreFormat>(&ob) {
                let snapshot = object_store_format.snapshot;
                for manifest in snapshot.manifest_list {
                    merged_snapshot.manifest_list.push(manifest);
                }
            }
        }
    }

    let mut manifest_files = Vec::new();

    for manifest_item in merged_snapshot.manifests(&time_filters) {
        if let Some(manifest) = PARSEABLE
            .metastore
            .get_manifest(
                stream,
                manifest_item.time_lower_bound,
                manifest_item.time_upper_bound,
                Some(manifest_item.manifest_path),
                tenant_id,
            )
            .await
            .map_err(|e| ObjectStorageError::MetastoreError(Box::new(e.to_detail())))?
        {
            manifest_files.push(manifest);
        }
    }

    let mut parquet_files: HashMap<RelativePathBuf, Vec<File>> = HashMap::new();

    let mut selected_files = manifest_files
        .into_iter()
        .flat_map(|file| file.files)
        .rev()
        .collect_vec();

    for filter in time_filter_expr {
        selected_files.retain(|file| !file.can_be_pruned(&filter))
    }

    for file in selected_files {
        let Some((file_date, partition_path)) = parse_partition_timestamp_and_path(&file.file_path)
        else {
            warn!(
                file_path = %file.file_path,
                "Skipping parquet file with unrecognized partition path format"
            );
            continue;
        };

        if file_date >= time_range.start {
            parquet_files.entry(partition_path).or_default().push(file);
        }
    }

    Ok(parquet_files)
}

/// Extracts the UTC partition timestamp and canonical `date=.../hour=.../minute=...`
/// relative partition path from a Parquet file path by matching `date=`, `hour=`,
/// and `minute=` path segments rather than assuming fixed path indices.
///
/// Works for default-tenant paths, multi-tenant paths (`{tenant}/{stream}/date=...`),
/// S3 key prefixes, LocalFS absolute roots, and trailing custom partitions.
/// Returns `None` without panicking on unexpected or malformed paths.
pub(crate) fn parse_partition_timestamp_and_path(
    file_path: &str,
) -> Option<(DateTime<Utc>, RelativePathBuf)> {
    let mut date_seg: Option<(&str, NaiveDate)> = None;
    let mut hour_seg: Option<(&str, u32)> = None;
    let mut minute_seg: Option<(&str, u32)> = None;

    // Scan from the end so partition segments win even if an outer prefix directory
    // happens to contain a similar key=value segment.
    for seg in file_path.split(['/', '\\']).rev() {
        if minute_seg.is_none()
            && let Some(val) = seg.strip_prefix("minute=")
            && let Ok(minute) = val.parse::<u32>()
            && minute < 60
        {
            minute_seg = Some((seg, minute));
            continue;
        }
        if hour_seg.is_none()
            && let Some(val) = seg.strip_prefix("hour=")
            && let Ok(hour) = val.parse::<u32>()
            && hour < 24
        {
            hour_seg = Some((seg, hour));
            continue;
        }
        if date_seg.is_none()
            && let Some(val) = seg.strip_prefix("date=")
            && let Ok(date) = NaiveDate::parse_from_str(val, "%Y-%m-%d")
        {
            date_seg = Some((seg, date));
            continue;
        }
        if date_seg.is_some() && hour_seg.is_some() && minute_seg.is_some() {
            break;
        }
    }

    let (date_raw, naive_date) = date_seg?;
    let (hour_raw, hour) = hour_seg?;
    let (minute_raw, minute) = minute_seg?;

    let naive_dt = naive_date.and_hms_opt(hour, minute, 0)?;
    let timestamp = Utc.from_utc_datetime(&naive_dt);

    let mut partition_path = RelativePathBuf::new();
    partition_path.push(date_raw);
    partition_path.push(hour_raw);
    partition_path.push(minute_raw);

    Some((timestamp, partition_path))
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use relative_path::RelativePathBuf;

    use super::parse_partition_timestamp_and_path;

    #[test]
    fn parses_default_tenant_multi_tenant_s3_prefix_and_localfs_paths() {
        let expected_ts = Utc.with_ymd_and_hms(2025, 3, 10, 14, 5, 0).unwrap();
        let expected_rel = RelativePathBuf::from("date=2025-03-10/hour=14/minute=05");

        let cases = [
            // Default tenant
            "my_stream/date=2025-03-10/hour=14/minute=05/part-0.parquet",
            // Multi-tenant
            "tenant-a/my_stream/date=2025-03-10/hour=14/minute=05/part-0.parquet",
            // S3 prefix + multi-tenant
            "prod/us-east-1/tenant-a/my_stream/date=2025-03-10/hour=14/minute=05/part-0.parquet",
            // LocalFS absolute root
            "/var/lib/parseable/data/my_stream/date=2025-03-10/hour=14/minute=05/part-0.parquet",
            // Trailing custom partition segment
            "tenant-a/my_stream/date=2025-03-10/hour=14/minute=05/env=prod/part-0.parquet",
            // Duplicate/leading slashes
            "///my_stream//date=2025-03-10/hour=14/minute=05/part-0.parquet",
            // Outer prefix containing a bogus date= segment before the actual partition
            "date=not-a-date/my_stream/date=2025-03-10/hour=14/minute=05/part-0.parquet",
        ];

        for path in cases {
            let (ts, rel) = parse_partition_timestamp_and_path(path)
                .unwrap_or_else(|| panic!("expected path to parse: {path}"));
            assert_eq!(ts, expected_ts, "path={path}");
            assert_eq!(rel, expected_rel, "path={path}");
        }
    }

    #[test]
    fn rejects_unexpected_and_malformed_paths_without_panicking() {
        let invalid_cases = [
            "",
            "just-a-file.parquet",
            "stream/date=2025-03-10/part.parquet",
            "stream/date=2025-02-30/hour=14/minute=05/part.parquet",
            "stream/date=2025-03-10/hour=25/minute=05/part.parquet",
            "stream/date=2025-03-10/hour=14/minute=60/part.parquet",
            "stream/date=2025/hour=ab/minute=cd/part.parquet",
            "stream/date=🔥/hour=1/minute=2/part.parquet",
        ];

        for path in invalid_cases {
            assert!(
                parse_partition_timestamp_and_path(path).is_none(),
                "expected None for malformed path: {path}"
            );
        }
    }
}
