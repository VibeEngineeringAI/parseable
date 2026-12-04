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

//! Server-coupled integration tests for `parseable-event-format` covering
//! Actix `PostError` status codes, `TestRequest` headers, `LiveTail` ordering,
//! and `LogStreamMetadata` schema commit parity.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use actix_web::{ResponseError, http::StatusCode, test::TestRequest};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use itertools::Itertools;
use proptest::prelude::*;
use serde_json::{Value, json};

use crate::{
    event::{
        DEFAULT_TIMESTAMP_KEY, Event, commit_ingested_schemas,
        format::{
            EventFormat,
            json::{Event as JsonEvent, PartitionedEvents},
            known_schema::Error as KnownSchemaError,
        },
        get_schema_key,
    },
    handlers::{
        TelemetryType,
        http::{
            ingest::PostError,
            modal::utils::ingest_utils::{get_custom_fields_from_header, json_byte_size},
        },
    },
    metadata::{LogStreamMetadata, SchemaVersion},
};

type Observation = (Vec<(String, RecordBatch)>, Vec<(String, u64, usize)>);

fn observe(events: &PartitionedEvents) -> Observation {
    let mut files = Vec::new();
    let mut stats = Vec::new();
    for event in events.ordered_rows() {
        let key = format!(
            "{}:{}:{:?}",
            get_schema_key(&event.rb.schema().fields),
            event.parsed_timestamp.format("%Y%m%d%H%M"),
            event.custom_partition_values.iter().sorted().collect_vec()
        );
        for row in 0..event.rb.num_rows() {
            files.push((key.clone(), event.rb.slice(row, 1)));
        }
        stats.push((
            format!(
                "{}:{}:{}",
                event.parsed_timestamp.date(),
                event.origin_format,
                event.telemetry_type
            ),
            event.origin_size,
            event.rb.num_rows(),
        ));
    }
    (files, stats)
}

fn regression(records: Vec<Value>, batch: bool) -> anyhow::Result<PartitionedEvents> {
    let schema = [
        Field::new("service", DataType::Utf8, true),
        Field::new("id", DataType::Float64, true),
        Field::new(
            "ts",
            DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None),
            true,
        ),
    ]
    .into_iter()
    .map(|f| (f.name().clone(), Arc::new(f)))
    .collect();
    JsonEvent::partitioned_events(
        records
            .into_iter()
            .map(|v| {
                let size = json_byte_size(&v);
                (v, size)
            })
            .collect(),
        DateTime::parse_from_rfc3339("2026-11-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        "partition_order_regression",
        &schema,
        true,
        Some(&"service".to_owned()),
        None,
        SchemaVersion::V1,
        &HashMap::new(),
        TelemetryType::Logs,
        &None,
        false,
        batch,
    )
}

#[test]
fn empty_json_batch_maps_to_bad_request() {
    let error = JsonEvent::new(json!([]), Utc::now())
        .into_recordbatch(
            &HashMap::new(),
            false,
            None,
            SchemaVersion::V1,
            &HashMap::new(),
            true,
        )
        .expect_err("empty JSON batch must fail");
    assert_eq!(
        PostError::Invalid(error).status_code(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn known_schema_invalid_shape_maps_to_bad_request() {
    let mut json_value = json!(42);
    let mut p_custom_fields = HashMap::new();
    let err = crate::event::format::known_schema::KNOWN_SCHEMA_LIST
        .extract_from_inline_log(
            &mut json_value,
            &mut p_custom_fields,
            "access_log",
            Some("raw_log"),
        )
        .expect_err("scalar must be rejected");
    assert!(matches!(err, KnownSchemaError::InvalidShape));
    assert_eq!(
        ResponseError::status_code(&PostError::from(err)),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn interleaved_partitions_keep_live_tail_batches_and_accounting_in_input_order() {
    let records = vec![
        json!({"service":"a", "id":1}),
        json!({"service":"b", "id":2}),
        json!({"service":"a", "id":3}),
    ];
    let old = regression(records.clone(), false).unwrap();
    let new = regression(records, true).unwrap();
    assert_eq!(new.len(), 2);
    assert_eq!(observe(&old), observe(&new));
    let tail = crate::livetail::LiveTail::default();
    let mut receiver = tail.new_pipe("test".into(), None, "partition_order_regression".into());
    let mut accounting = Vec::new();
    new.process_with(
        |_| Ok::<_, ()>(()),
        |event, offset, size, timestamp| {
            accounting.push((size, timestamp));
            tail.process_row(
                event.tenant_id.as_deref(),
                &event.stream_name,
                &event.rb,
                offset,
            );
        },
    )
    .unwrap();
    for (index, expected) in old.iter().enumerate() {
        assert_eq!(
            receiver.next().await,
            Some(crate::livetail::Message::Record(expected.rb.clone()))
        );
        assert_eq!(
            accounting[index],
            (expected.origin_size, expected.parsed_timestamp)
        );
    }
    let mut stages = 0;
    let mut delivered = Vec::new();
    assert_eq!(
        new.process_with(
            |_| {
                stages += 1;
                if stages == 2 { Err(()) } else { Ok(()) }
            },
            |event, offset, _, _| delivered.push(event.rb.slice(offset, 1))
        ),
        Err(())
    );
    // Group a (rows 1,3) is staged; both rows must be accounted.
    assert_eq!(delivered, vec![old[0].rb.clone(), old[2].rb.clone()]);
}

#[test]
fn partition_batching_matches_per_record_conversion_and_commits() {
    let now = DateTime::parse_from_rfc3339("2026-11-09T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let headers = HashMap::from([("env".to_owned(), "test".to_owned())]);
    let mut corpus = Vec::new();
    for i in 0..96 {
        let mut row = json!({"service": format!("svc-{}", i % 3), "count": i,
            "timestamp": format!("2026-11-{:02}T23:{:02}:00Z", 8 + i % 2, i % 4), "message": "hello"});
        if i % 7 == 0 {
            row["message"] = Value::Null;
        }
        if i % 9 == 0 {
            row.as_object_mut().unwrap().remove("message");
        }
        corpus.push(row);
    }
    let base = corpus.clone();
    corpus[15]["env"] = json!("payload");
    corpus[16]["p_timestamp"] = json!("reserved");
    let mut fallback = corpus.clone();
    fallback.insert(20, json!({"service":"svc-0", "count":"conflict", "new_field":true, "timestamp":"2026-11-09T23:00:00Z"}));
    fallback.insert(
        40,
        json!({"service":"svc-0", "count":[1,2], "timestamp":"2026-11-09T23:00:00Z"}),
    );
    let mut collision = base.clone();
    for (i, row) in collision.iter_mut().enumerate() {
        let object = row.as_object_mut().unwrap();
        if i % 2 == 0 {
            object.insert("a".to_owned(), json!(i));
            object.insert("bc".to_owned(), json!(i));
        } else {
            object.insert("ab".to_owned(), json!(i));
            object.insert("c".to_owned(), json!(i));
        }
    }
    let collision_runs = collision
        .iter()
        .flat_map(|row| [row.clone(), row.clone()])
        .collect::<Vec<_>>();
    let reordered = base
        .iter()
        .enumerate()
        .map(|(i, row)| {
            if i % 2 == 0 {
                return row.clone();
            }
            let reversed = row
                .as_object()
                .unwrap()
                .iter()
                .rev()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            Value::Object(reversed)
        })
        .collect::<Vec<_>>();
    let long_fallback = (0..192)
        .map(|i| {
            json!({
                "service": "svc-0", "count": [i, i + 1],
                "timestamp": "2026-11-09T23:00:00Z"
            })
        })
        .collect::<Vec<_>>();
    let mut invalid_fallback = long_fallback.clone();
    invalid_fallback[80] = json!({"count": [1], "timestamp": "bad timestamp"});
    invalid_fallback[120] = json!({"service": "svc-0", "count": [1], "timestamp": 42});
    let mut invalid = base.clone();
    invalid[30] = json!({"count":1,"timestamp":"bad timestamp"});
    let multi_invalid = vec![
        json!({"service":"a", "timestamp":"2026-11-10T12:00:00Z"}),
        json!({"service":"b", "timestamp":"bad-first"}),
        json!({"service":"a", "timestamp":"bad-second"}),
    ];
    let mixed_runs = [1, 2, 3, 4, 31, 32, 33]
        .into_iter()
        .map(|run| {
            let mut records = base.clone();
            for (i, record) in records.iter_mut().enumerate() {
                if i % (run + 1) == run {
                    record["count"] = json!([i, i + 1]);
                }
            }
            records
        })
        .collect_vec();
    for infer_timestamp in [false, true] {
        for version in [SchemaVersion::V0, SchemaVersion::V1] {
            for static_schema in [false, true] {
                for empty in [false, true] {
                    let schema = if empty {
                        HashMap::new()
                    } else {
                        let (rb, _) = JsonEvent::new(Value::Array(base.clone()), now)
                            .into_recordbatch(
                                &HashMap::new(),
                                false,
                                None,
                                version,
                                &HashMap::new(),
                                false,
                            )
                            .unwrap();
                        rb.schema()
                            .fields()
                            .iter()
                            .map(|f| (f.name().clone(), f.clone()))
                            .collect()
                    };
                    let mut schema = schema;
                    if !empty {
                        schema.insert(
                            "timestamp".to_owned(),
                            Arc::new(Field::new(
                                "timestamp",
                                DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None),
                                true,
                            )),
                        );
                        for name in ["a", "ab", "bc", "c"] {
                            schema.insert(
                                name.to_owned(),
                                Arc::new(Field::new(name, DataType::Float64, true)),
                            );
                        }
                    }
                    for custom in [None, Some("service".to_owned())] {
                        for time in [None, Some("timestamp".to_owned())] {
                            for records in [
                                &base,
                                &multi_invalid,
                                &fallback,
                                &invalid,
                                &corpus,
                                &collision,
                                &collision_runs,
                                &reordered,
                                &long_fallback,
                                &invalid_fallback,
                            ]
                            .into_iter()
                            .chain(mixed_runs.iter())
                            {
                                let run = |batch| {
                                    JsonEvent::partitioned_events(
                                        records
                                            .iter()
                                            .map(|v| (v.clone(), json_byte_size(v)))
                                            .collect(),
                                        now,
                                        "test",
                                        &schema,
                                        static_schema,
                                        custom.as_ref(),
                                        time.as_ref(),
                                        version,
                                        &headers,
                                        TelemetryType::Logs,
                                        &None,
                                        infer_timestamp,
                                        batch,
                                    )
                                };
                                let old = run(false);
                                let new = run(true);
                                match (old, new) {
                                    (Ok(old), Ok(new)) => {
                                        assert_eq!(observe(&old), observe(&new));
                                        for limit in [1, 6, 1000] {
                                            let commit = |events: &[Event]| {
                                                let metadata = RwLock::new(LogStreamMetadata {
                                                    schema: schema.clone(),
                                                    static_schema_flag: static_schema,
                                                    ..Default::default()
                                                });
                                                let schemas = events
                                                    .iter()
                                                    .map(|e| (e.rb.schema(), e.is_first_event))
                                                    .collect_vec();
                                                let result = commit_ingested_schemas(
                                                    "test", &metadata, &schemas, limit,
                                                )
                                                .map_err(|e| e.to_string());
                                                let fields =
                                                    metadata.read().unwrap().schema.clone();
                                                (result, fields)
                                            };
                                            assert_eq!(commit(&old), commit(&new));
                                        }
                                        if !empty
                                            && !static_schema
                                            && custom.is_some()
                                            && time.is_none()
                                            && std::ptr::eq(records, &base)
                                        {
                                            assert!(new.len() < old.len());
                                        }
                                    }
                                    (Err(old), Err(new)) => {
                                        assert_eq!(old.to_string(), new.to_string())
                                    }
                                    _ => panic!("conversion outcomes differ"),
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

proptest! {
    #[test]
    fn http_headers_cannot_supply_internal_columns(text in "[ -~]{1,180}") {
        let request = TestRequest::default()
            .insert_header(("x-p-p_timestamp", text.as_str()))
            .insert_header(("x-p-p_src_ip", text.as_str()))
            .insert_header(("x-p-p_user_agent", text.as_str()))
            .insert_header(("user-agent", "trusted-agent"))
            .insert_header(("x-p-extra", text.as_str()))
            .to_http_request();
        let fields = get_custom_fields_from_header(&request);
        prop_assert!(!fields.contains_key(DEFAULT_TIMESTAMP_KEY));
        prop_assert_eq!(fields["p_src_ip"].as_str(), "unknown");
        prop_assert_eq!(fields["p_user_agent"].as_str(), "trusted-agent");
        prop_assert_eq!(fields["extra"].as_str(), &text[..text.len().min(100)]);
    }
}
