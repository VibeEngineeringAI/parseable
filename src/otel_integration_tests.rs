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

//! Cross-crate integration tests verifying parity between `parseable-otel`
//! columnar fast paths and the root crate's `EventFormat` / Arrow staging and
//! Prometheus metrics hooks.

mod sink_parity {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow_schema::{DataType, Field};
    use opentelemetry_proto::tonic::common::v1::any_value::Value as OtelValue;
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use serde_json::Value;

    use crate::metadata::SchemaVersion;
    use crate::otel::logs::flatten_logs_into;
    use crate::otel::sink::test_fixtures::{
        attr, log_chunks, metric_chunks, metric_request, scalar_request, trace_chunks,
        trace_request,
    };
    use crate::otel::sink::{
        CHUNK_LIMITS, ChunkLimits, Chunker, LogRow, MetricChunkRow, TraceChunker, TraceRow,
        log_record_batch, metric_record_batch, row_bytes, trace_record_batch,
    };
    use crate::utils::json::flatten::{FlattenBudget, FlattenLimits, JsonFlattenError};

    #[test]
    fn known_log_batches_match_row_staging() {
        use crate::{
            event::format::{EventFormat, json::Event},
            utils::arrow::add_parseable_fields,
        };

        let request = scalar_request();
        let mut legacy = vec![];
        flatten_logs_into(
            &request,
            &mut FlattenBudget::new(FlattenLimits::DEFAULT),
            &mut legacy,
        )
        .unwrap();
        assert_eq!(legacy[0]["p_log_category"], "INFO");
        assert_eq!(legacy[1]["p_log_category"], "FATAL");
        let now = chrono::Utc::now();
        let headers = HashMap::from([
            ("collector".into(), "west".into()),
            ("body".into(), "ignored".into()),
        ]);
        for (version, infer_time) in [
            (SchemaVersion::V0, false),
            (SchemaVersion::V1, false),
            (SchemaVersion::V1, true),
        ] {
            let convert = |rows: Vec<Value>, schema: &HashMap<_, _>, fixed: bool| {
                Event {
                    json: Value::Array(rows),
                    p_timestamp: now,
                }
                .into_recordbatch(schema, fixed, None, version, &headers, infer_time)
                .unwrap()
                .0
            };
            let schema: HashMap<_, _> = convert(legacy.clone(), &HashMap::new(), false)
                .schema()
                .fields
                .iter()
                .map(|f| (f.name().clone(), f.clone()))
                .collect();
            // Only the last scope has region. A new field or a conflicting
            // type there must discard already-built columns and replay once.
            for conflict in [false, true] {
                let mut changed = schema.clone();
                if conflict {
                    changed.insert(
                        "region".into(),
                        Arc::new(Field::new("region", DataType::Boolean, true)),
                    );
                } else {
                    changed.remove("region");
                }
                let (rows, _) = log_chunks(&request, CHUNK_LIMITS).pop().unwrap();
                assert!(log_record_batch(&rows, &changed, version).is_none());
                let replay = rows.into_iter().map(LogRow::into_json).collect();
                assert_eq!(
                    convert(replay, &changed, false),
                    convert(legacy.clone(), &changed, false)
                );
            }
            let first_bytes = row_bytes(legacy[0].as_object().unwrap());
            for limits in [
                CHUNK_LIMITS,
                ChunkLimits {
                    rows: 3,
                    bytes: usize::MAX,
                },
                ChunkLimits {
                    rows: usize::MAX,
                    bytes: first_bytes,
                },
                ChunkLimits {
                    rows: usize::MAX,
                    bytes: first_bytes + 1,
                },
            ] {
                let mut expected = vec![];
                let mut old = Chunker::new(limits, |rows, bytes| {
                    expected.push((rows, bytes));
                    Ok::<_, JsonFlattenError>(())
                });
                flatten_logs_into(
                    &request,
                    &mut FlattenBudget::new(FlattenLimits::DEFAULT),
                    &mut old,
                )
                .unwrap();
                old.finish().unwrap();
                let chunks = log_chunks(&request, limits);
                assert_eq!(chunks.len(), expected.len());
                for ((rows, bytes), (old_rows, old_bytes)) in chunks.into_iter().zip(expected) {
                    assert_eq!(bytes, old_bytes);
                    let (batch, origin) =
                        log_record_batch(&rows, &schema, version).expect("all fields known");
                    let batch = add_parseable_fields(batch, now, &headers, &schema).unwrap();
                    let serialized = serde_json::to_vec(&old_rows).unwrap();
                    assert_eq!(origin, serialized.len() as u64);
                    assert_eq!(batch, convert(old_rows.clone(), &schema, false));
                    assert_eq!(batch, convert(old_rows, &schema, true));
                    assert_eq!(
                        serde_json::to_vec(
                            &rows.into_iter().map(LogRow::into_json).collect::<Vec<_>>()
                        )
                        .unwrap(),
                        serialized
                    );
                }
            }
        }
    }

    #[test]
    fn known_metric_batches_match_row_staging() {
        use crate::{
            event::format::{EventFormat, json::Event},
            otel::metrics::{SERIES_HASH_COLUMN, compute_series_hash, flatten_metrics_into},
            utils::{arrow::add_parseable_fields, json::flatten::flatten},
        };

        let request = metric_request();
        let now = chrono::Utc::now();
        let headers = HashMap::from([
            ("collector".into(), "west".into()),
            ("metric_name".into(), "ignored".into()),
        ]);

        for flatten_exemplars in [false, true] {
            let mut legacy = vec![];
            flatten_metrics_into(&request, flatten_exemplars, &mut legacy).unwrap();
            // Verify target_info is emitted at the end of the resource
            assert_eq!(legacy.last().unwrap()["metric_name"], "target_info");

            // Note: in V0, Gauge has AsDouble (Float64) while Sum/target_info have AsInt (Int64)
            // on the shared `data_point_value` column, so V0 triggers schema conflict renaming
            // (tested separately below). V1 widens all numbers (except __series_hash_u64) to Float64.
            for (version, infer_time) in [(SchemaVersion::V1, false), (SchemaVersion::V1, true)] {
                let flatten_for_stage = |rows: Vec<Value>| {
                    let mut budget = FlattenBudget::new(FlattenLimits::DEFAULT);
                    let mut value = Value::Array(rows);
                    flatten(&mut value, "_", None, None, None, true, &mut budget).unwrap();
                    value
                };
                let convert = |rows: Vec<Value>, schema: &HashMap<_, _>, fixed: bool| {
                    Event {
                        json: flatten_for_stage(rows),
                        p_timestamp: now,
                    }
                    .into_recordbatch(schema, fixed, None, version, &headers, infer_time)
                    .unwrap()
                    .0
                };
                let schema: HashMap<_, _> = convert(legacy.clone(), &HashMap::new(), false)
                    .schema()
                    .fields
                    .iter()
                    .map(|f| (f.name().clone(), f.clone()))
                    .collect();

                // Verify __series_hash_u64 is UInt64 in the stream schema
                assert_eq!(schema[SERIES_HASH_COLUMN].data_type(), &DataType::UInt64);

                // Unseen column or conflicting type must drop builders and fall back cleanly.
                for conflict in [false, true] {
                    let mut changed = schema.clone();
                    if conflict {
                        changed.insert(
                            "region".into(),
                            Arc::new(Field::new("region", DataType::Boolean, true)),
                        );
                    } else {
                        changed.remove("region");
                    }
                    let (mut chunks, _) = metric_chunks(&request, flatten_exemplars, CHUNK_LIMITS);
                    let (rows, _) = chunks.pop().unwrap();
                    assert!(metric_record_batch(&rows, &changed, version).is_none());
                    let replay = rows.into_iter().map(MetricChunkRow::into_json).collect();
                    assert_eq!(
                        convert(replay, &changed, false),
                        convert(legacy.clone(), &changed, false)
                    );
                }

                let first_bytes = row_bytes(legacy[0].as_object().unwrap());
                for limits in [
                    CHUNK_LIMITS,
                    ChunkLimits {
                        rows: 3,
                        bytes: usize::MAX,
                    },
                    ChunkLimits {
                        rows: usize::MAX,
                        bytes: first_bytes,
                    },
                    ChunkLimits {
                        rows: usize::MAX,
                        bytes: first_bytes + 1,
                    },
                ] {
                    let mut expected = vec![];
                    let mut old = Chunker::new(limits, |rows, bytes| {
                        expected.push((rows, bytes));
                        Ok::<_, JsonFlattenError>(())
                    });
                    flatten_metrics_into(&request, flatten_exemplars, &mut old).unwrap();
                    old.finish().unwrap();
                    let old_staged = old.staged();

                    let (chunks, staged) = metric_chunks(&request, flatten_exemplars, limits);
                    assert_eq!(staged, old_staged);
                    assert_eq!(chunks.len(), expected.len());
                    for ((rows, bytes), (old_rows, old_bytes)) in chunks.into_iter().zip(expected) {
                        assert_eq!(bytes, old_bytes);
                        let (batch, origin) = metric_record_batch(&rows, &schema, version)
                            .expect("all metric fields known");
                        let batch = add_parseable_fields(batch, now, &headers, &schema).unwrap();
                        let flattened_old = flatten_for_stage(old_rows.clone());
                        let flattened_serialized = serde_json::to_vec(&flattened_old).unwrap();
                        assert_eq!(origin, flattened_serialized.len() as u64);
                        assert_eq!(batch, convert(old_rows.clone(), &schema, false));
                        assert_eq!(batch, convert(old_rows.clone(), &schema, true));

                        // Verify bit-exact __series_hash_u64 directly from Arrow UInt64Array
                        let hash_col = batch
                            .column_by_name(SERIES_HASH_COLUMN)
                            .unwrap()
                            .as_any()
                            .downcast_ref::<arrow_array::UInt64Array>()
                            .unwrap();
                        for (i, row) in old_rows.iter().enumerate() {
                            assert_eq!(
                                hash_col.value(i),
                                compute_series_hash(row.as_object().unwrap())
                            );
                        }

                        // Verify replay JSON matches legacy row-for-row byte-for-byte
                        assert_eq!(
                            serde_json::to_vec(
                                &rows
                                    .into_iter()
                                    .map(MetricChunkRow::into_json)
                                    .collect::<Vec<_>>()
                            )
                            .unwrap(),
                            serde_json::to_vec(&old_rows).unwrap()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn known_metric_batches_v0_and_v0_conflict_fallback() {
        use crate::{
            event::format::{EventFormat, json::Event},
            otel::metrics::{SERIES_HASH_COLUMN, flatten_metrics_into},
            utils::{arrow::add_parseable_fields, json::flatten::flatten},
        };
        use opentelemetry_proto::tonic::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point::Value as NumberDataPointValue,
        };

        // Homogeneous V0 integer gauge + target_info (both Int64 data_point_value)
        let req_int = vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![attr("service.name", OtelValue::StringValue("svc".into()))],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "int.gauge".into(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint {
                            start_time_unix_nano: 1_700_000_000_000_000_000,
                            time_unix_nano: 1_700_000_001_000_000_000,
                            value: Some(NumberDataPointValue::AsInt(42)),
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];

        let mut legacy = vec![];
        flatten_metrics_into(&req_int, false, &mut legacy).unwrap();
        let now = chrono::Utc::now();
        let headers = HashMap::new();
        let convert = |rows: Vec<Value>, schema: &HashMap<_, _>| {
            let mut budget = FlattenBudget::new(FlattenLimits::DEFAULT);
            let mut json = Value::Array(rows);
            flatten(&mut json, "_", None, None, None, true, &mut budget).unwrap();
            Event {
                json,
                p_timestamp: now,
            }
            .into_recordbatch(schema, false, None, SchemaVersion::V0, &headers, false)
            .unwrap()
            .0
        };
        let schema: HashMap<_, _> = convert(vec![legacy[0].clone()], &HashMap::new())
            .schema()
            .fields
            .iter()
            .map(|f| (f.name().clone(), f.clone()))
            .collect();
        assert_eq!(schema["data_point_value"].data_type(), &DataType::Int64);
        assert_eq!(schema[SERIES_HASH_COLUMN].data_type(), &DataType::UInt64);

        let (mut chunks, _) = metric_chunks(&req_int, false, CHUNK_LIMITS);
        let (rows, _) = chunks.pop().unwrap();
        let (batch, origin) =
            metric_record_batch(&rows, &schema, SchemaVersion::V0).expect("V0 int gauge matches");
        let batch = add_parseable_fields(batch, now, &headers, &schema).unwrap();
        assert_eq!(batch, convert(legacy.clone(), &schema));
        assert_eq!(origin, serde_json::to_vec(&legacy).unwrap().len() as u64);

        // In V0, sending a Float64 value when schema has Int64 (or Int64 when Float64) must fall back.
        let mut float_schema = schema.clone();
        float_schema.insert(
            "data_point_value".into(),
            Arc::new(Field::new("data_point_value", DataType::Float64, true)),
        );
        assert!(metric_record_batch(&rows, &float_schema, SchemaVersion::V0).is_none());
    }

    #[test]
    fn known_trace_batches_match_row_staging() {
        use crate::{
            event::format::{EventFormat, json::Event},
            otel::traces::{
                SpanParents, flatten_traces_into, resource_span_fields, scope_span_fields,
                span_rows,
            },
            utils::arrow::add_parseable_fields,
        };

        let request = trace_request();
        let mut legacy = vec![];
        flatten_traces_into(&request, &mut legacy).unwrap();
        // 2 bare spans + 2 events + 2 links = 6 rows
        assert_eq!(legacy.len(), 6);

        let now = chrono::Utc::now();
        let headers = HashMap::from([
            ("collector".into(), "east".into()),
            ("span_name".into(), "ignored".into()),
        ]);

        for (version, infer_time) in [
            (SchemaVersion::V0, false),
            (SchemaVersion::V1, false),
            (SchemaVersion::V1, true),
        ] {
            let convert = |rows: Vec<Value>, schema: &HashMap<_, _>, fixed: bool| {
                Event {
                    json: Value::Array(rows),
                    p_timestamp: now,
                }
                .into_recordbatch(schema, fixed, None, version, &headers, infer_time)
                .unwrap()
                .0
            };
            let schema: HashMap<_, _> = convert(legacy.clone(), &HashMap::new(), false)
                .schema()
                .fields
                .iter()
                .map(|f| (f.name().clone(), f.clone()))
                .collect();

            // Unseen or conflicting column must return None and replay identically
            for conflict in [false, true] {
                let mut changed = schema.clone();
                if conflict {
                    changed.insert(
                        "region".into(),
                        Arc::new(Field::new("region", DataType::Boolean, true)),
                    );
                } else {
                    changed.remove("region");
                }
                let (mut chunks, _) = trace_chunks(&request, CHUNK_LIMITS);
                let (rows, _) = chunks.pop().unwrap();
                assert!(trace_record_batch(&rows, &changed, version).is_none());
                let replay = rows.into_iter().map(TraceRow::into_json).collect();
                assert_eq!(
                    convert(replay, &changed, false),
                    convert(legacy.clone(), &changed, false)
                );
            }

            let first_bytes = row_bytes(legacy[0].as_object().unwrap());
            for limits in [
                CHUNK_LIMITS,
                ChunkLimits {
                    rows: 2,
                    bytes: usize::MAX,
                },
                ChunkLimits {
                    rows: usize::MAX,
                    bytes: first_bytes,
                },
                ChunkLimits {
                    rows: usize::MAX,
                    bytes: first_bytes + 1,
                },
            ] {
                let mut expected = vec![];
                let mut old = Chunker::new(limits, |rows, bytes| {
                    expected.push((rows, bytes));
                    Ok::<_, JsonFlattenError>(())
                });
                flatten_traces_into(&request, &mut old).unwrap();
                old.finish().unwrap();
                let old_staged = old.staged();

                let (chunks, staged) = trace_chunks(&request, limits);
                assert_eq!(staged, old_staged);
                assert_eq!(chunks.len(), expected.len());
                for ((rows, bytes), (old_rows, old_bytes)) in chunks.into_iter().zip(expected) {
                    assert_eq!(bytes, old_bytes);
                    let (batch, origin) = trace_record_batch(&rows, &schema, version)
                        .expect("all trace fields known");
                    let batch = add_parseable_fields(batch, now, &headers, &schema).unwrap();
                    let serialized = serde_json::to_vec(&old_rows).unwrap();
                    assert_eq!(origin, serialized.len() as u64);
                    assert_eq!(batch, convert(old_rows.clone(), &schema, false));
                    assert_eq!(batch, convert(old_rows, &schema, true));
                    assert_eq!(
                        serde_json::to_vec(
                            &rows
                                .into_iter()
                                .map(TraceRow::into_json)
                                .collect::<Vec<_>>()
                        )
                        .unwrap(),
                        serialized
                    );
                }
            }

            // Also verify direct `span_rows` calls without `trace_scope()` (as protobuf_stream calls it)
            let mut direct_chunks = vec![];
            let mut direct_sink = TraceChunker::new(CHUNK_LIMITS, |rows, bytes| {
                direct_chunks.push((rows, bytes));
                Ok::<_, JsonFlattenError>(())
            });
            for rs in &request {
                let r_fields = resource_span_fields(rs.resource.as_ref(), &rs.schema_url);
                for ss in &rs.scope_spans {
                    let s_fields = scope_span_fields(ss.scope.as_ref());
                    let parents = SpanParents {
                        scope_fields: &s_fields,
                        scope_schema_url: &ss.schema_url,
                        resource_fields: &r_fields,
                    };
                    for span in &ss.spans {
                        span_rows(span, &parents, &mut direct_sink).unwrap();
                    }
                }
            }
            direct_sink.chunks.finish().unwrap();
            let (direct_rows, _) = direct_chunks.pop().unwrap();
            let (batch, origin) = trace_record_batch(&direct_rows, &schema, version)
                .expect("direct span_rows fast path");
            let batch = add_parseable_fields(batch, now, &headers, &schema).unwrap();
            assert_eq!(origin, serde_json::to_vec(&legacy).unwrap().len() as u64);
            assert_eq!(batch, convert(legacy.clone(), &schema, false));
        }
    }
}

mod metrics_hooks {
    use opentelemetry_proto::tonic::{
        common::v1::{AnyValue, KeyValue, KeyValueList, any_value},
        logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
    };

    use crate::otel::logs::flatten_otel_logs;
    use crate::utils::json::flatten::{FlattenBudget, FlattenLimits, JsonFlattenError};

    fn byte_limit(bytes: usize) -> FlattenBudget {
        FlattenBudget::new(FlattenLimits {
            max_rows_per_event: 1000,
            max_rows_per_request: 10_000,
            max_bytes_per_request: bytes,
        })
    }

    fn kv_body(entries: &[(&str, &str)]) -> Option<AnyValue> {
        Some(AnyValue {
            value: Some(any_value::Value::KvlistValue(KeyValueList {
                values: entries
                    .iter()
                    .map(|(key, body)| KeyValue {
                        key: (*key).to_string(),
                        value: string_body(body),
                        ..Default::default()
                    })
                    .collect(),
            })),
        })
    }

    const SIX_ROW_BODY: &str = r#"{"a": [1, 2, 3], "b": [true, false]}"#;

    fn string_body(body: &str) -> Option<AnyValue> {
        Some(AnyValue {
            value: Some(any_value::Value::StringValue(body.to_string())),
        })
    }

    fn record(body: Option<AnyValue>) -> LogRecord {
        LogRecord {
            body,
            ..Default::default()
        }
    }

    fn wide_body() -> String {
        let fields: serde_json::Map<String, serde_json::Value> = (0..32)
            .map(|i| (format!("f{i}"), serde_json::json!(i)))
            .collect();
        serde_json::Value::Object(fields).to_string()
    }

    fn logs(body: &str) -> LogsData {
        LogsData {
            resource_logs: vec![
                ResourceLogs {
                    scope_logs: vec![
                        ScopeLogs {
                            log_records: vec![LogRecord {
                                body: string_body(body),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        ScopeLogs {
                            log_records: vec![LogRecord {
                                body: string_body(body),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord {
                            body: string_body(body),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
        }
    }

    fn limits(max_rows_per_event: usize, max_rows_per_request: usize) -> FlattenBudget {
        FlattenBudget::new(FlattenLimits {
            max_rows_per_event,
            max_rows_per_request,
            max_bytes_per_request: usize::MAX,
        })
    }

    // Logs collected for `tenant` over all dates, so that a test running across midnight (UTC)
    // still counts what it collected. Each test uses a tenant of its own, as the counter is
    // global.
    fn logs_collected(tenant: &str) -> u64 {
        use prometheus::core::Collector;

        crate::metrics::TOTAL_LOGS_COLLECTED_BY_DATE
            .collect()
            .iter()
            .flat_map(|family| family.get_metric())
            .filter(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.get_name() == "tenant_id" && label.get_value() == tenant)
            })
            .map(|metric| metric.get_counter().get_value() as u64)
            .sum()
    }

    #[test]
    fn logs_collected_metric_counts_only_converted_requests() {
        crate::parseable::register_ingest_metrics_hooks();
        let tenant = "flatten-limit-metric-tenant";
        let before = logs_collected(tenant);
        // Fails on the third record, after the scopes of the first resource were converted
        assert!(flatten_otel_logs(&logs(SIX_ROW_BODY), tenant, &mut limits(6, 17)).is_err());
        assert_eq!(logs_collected(tenant), before);

        flatten_otel_logs(&logs(SIX_ROW_BODY), tenant, &mut limits(6, 18)).unwrap();
        assert_eq!(logs_collected(tenant), before + 3);
    }

    #[test]
    fn logs_collected_metric_is_unchanged_when_a_body_key_is_over_the_budget() {
        let tenant = "flatten-limit-prefix-metric-tenant";
        let body = wide_body();
        let long_key = "k".repeat(128);
        let scope = |key: &str| ScopeLogs {
            log_records: vec![record(kv_body(&[(key, body.as_str())]))],
            ..Default::default()
        };
        // The first resource fits, the long key in the second one does not
        let logs = LogsData {
            resource_logs: vec![
                ResourceLogs {
                    scope_logs: vec![scope("k")],
                    ..Default::default()
                },
                ResourceLogs {
                    scope_logs: vec![scope(&long_key)],
                    ..Default::default()
                },
            ],
        };

        crate::parseable::register_ingest_metrics_hooks();
        let before = logs_collected(tenant);
        assert!(matches!(
            flatten_otel_logs(&logs, tenant, &mut byte_limit(4096)),
            Err(JsonFlattenError::BytesPerRequestLimitExceeded(4096))
        ));
        assert_eq!(logs_collected(tenant), before);

        // Without the second resource, the request is converted and counted
        let fitting = LogsData {
            resource_logs: logs.resource_logs[..1].to_vec(),
        };
        flatten_otel_logs(&fitting, tenant, &mut byte_limit(4096)).unwrap();
        assert_eq!(logs_collected(tenant), before + 1);
    }
}
