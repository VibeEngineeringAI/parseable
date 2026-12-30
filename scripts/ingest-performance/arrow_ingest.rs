//! Measure direct Arrow construction for single rows and 2,000-row batches. Run with
//! `./dev run --release --locked -p parseable-event-format --features parseable-otel/test-support --example arrow_ingest`.
//! JSON includes parsing, OTLP starts from decoded log rows. Neither includes
//! transport, IPC serialization or storage. Fixture setup is outside the timer.

use arrow_schema::{DataType, Field, TimeUnit};
use parseable_common::SchemaVersion;
use parseable_event_format::format::json::try_parse_flat_json_bytes_to_recordbatch;
use parseable_json::flatten::{FlattenBudget, FlattenLimits};
use parseable_otel::sink::{
    ChunkLimits, LogRow, log_record_batch,
    test_fixtures::{log_chunks, scalar_request},
};
use serde_json::{Value, json};
use std::{collections::HashMap, hint::black_box, sync::Arc, time::Instant};

parseable_test_util::install_global_allocator!();

const MILLIS: DataType = DataType::Timestamp(TimeUnit::Millisecond, None);

fn measure<T>(label: &str, run: impl Fn() -> T) {
    for _ in 0..if label == "single" { 5000 } else { 30 } {
        black_box(run());
    }
    let (_, alloc) = parseable_test_util::measure(|| drop(black_box(run())));
    const SAMPLES: usize = 500;
    let mut times = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = Instant::now();
        drop(black_box(run()));
        times.push(start.elapsed().as_nanos());
    }
    times.sort_unstable();
    println!(
        "{label} p50_ns={} p99_ns={} peak={} retained={}",
        times[SAMPLES / 2 - 1],
        times[SAMPLES * 99 / 100 - 1],
        alloc.peak,
        alloc.retained
    );
}

fn main() {
    bench_json();
    bench_otel(0);
    bench_otel(1024);
}

fn bench_json() {
    // Match bench_flat_json_body, then extend just the unescaped message.
    for (label, count, extra) in [
        ("single", 1, 0),
        ("reordered", 2000, 0),
        ("json-0", 2000, 0),
        ("json-256", 2000, 256),
        ("json-1024", 2000, 1024),
        ("json-4096", 2000, 4096),
    ] {
        let padding = "x".repeat(extra);
        let schema: HashMap<String, Arc<Field>> = [
            ("timestamp", MILLIS),
            ("level", DataType::Utf8),
            ("message", DataType::Utf8),
            ("service", DataType::Utf8),
            ("host", DataType::Utf8),
            ("trace_id", DataType::Utf8),
            ("path", DataType::Utf8),
            ("method", DataType::Utf8),
            ("status", DataType::Float64),
            ("duration_ms", DataType::Float64),
            ("bytes", DataType::Float64),
            ("cached", DataType::Boolean),
        ]
        .into_iter()
        .map(|(name, data_type)| (name.to_owned(), Arc::new(Field::new(name, data_type, true))))
        .collect();
        const LEVELS: [&str; 3] = ["info", "warn", "error"];
        let mut rows: Vec<Value> = (0..count as u32)
            .map(|row| {
                json!({
                    "timestamp": format!("2025-01-02T03:{:02}:{:02}.{:03}Z", row / 60 % 60, row % 60, row % 1000),
                    "level": LEVELS[row as usize % 3],
                    "message": format!("request {row} served from the upstream pool without retries{padding}"),
                    "service": "checkout",
                    "host": format!("node-{}.internal", row % 17),
                    "trace_id": format!("{:032x}", u128::from(row) * 0x9E37_79B9_7F4A_7C15),
                    "path": format!("/api/v1/orders/{row}"),
                    "method": "GET",
                    "status": 200 + row % 5,
                    "duration_ms": f64::from(row) * 0.37,
                    "bytes": row * 13,
                    "cached": row % 2 == 0,
                })
            })
            .collect();

        if label == "reordered" {
            for row in rows.iter_mut().step_by(2) {
                let fields = row.as_object_mut().unwrap();
                fields.shift_remove("level");
                fields.shift_remove("host");
                fields.swap_remove("service");
            }
        }
        let body = serde_json::to_vec(&rows).unwrap();
        drop(rows);
        let run = || {
            try_parse_flat_json_bytes_to_recordbatch(
                black_box(&body),
                &schema,
                SchemaVersion::V1,
                false,
                &mut FlattenBudget::new(FlattenLimits::DEFAULT),
            )
            .unwrap()
        };
        let check = run();
        assert_eq!(check.rb.num_rows(), count);
        println!("{label} bytes={} origin={}", body.len(), check.origin_size);
        drop(check);
        measure(label, run);
    }
}

fn bench_otel(extra: usize) {
    let limits = ChunkLimits {
        rows: 10000,
        bytes: usize::MAX,
    };
    let mut req = scalar_request();
    for scope in &mut req[0].scope_logs {
        for r in &mut scope.log_records {
            r.span_id = vec![0xaf; 8];
        }
    }
    // Infer the known schema once from the small fixture, before repeating it.
    let mut schema = HashMap::new();
    for row in log_chunks(&req, limits).pop().unwrap().0 {
        for (name, value) in row.into_json().as_object().unwrap() {
            let t = match name.as_str() {
                "time_unix_nano" | "observed_time_unix_nano" => MILLIS,
                _ if value.is_string() => DataType::Utf8,
                _ if value.is_number() => DataType::Float64,
                _ if value.is_boolean() => DataType::Boolean,
                _ => panic!("unexpected non-scalar field {name}"),
            };
            schema.insert(name.to_owned(), Arc::new(Field::new(name, t, true)));
        }
    }
    for scope in &mut req[0].scope_logs {
        scope.log_records = scope
            .log_records
            .iter()
            .cycle()
            .take(1000)
            .cloned()
            .collect();
    }
    let mut rows = log_chunks(&req, limits).pop().unwrap().0;
    // Keep the existing tab near the start of the body so this also
    // measures JSON escape accounting for long decoded strings.
    let padding = "x".repeat(extra);
    for row in &mut rows {
        let LogRow::Scalar(log) = row else {
            panic!("expected a scalar log")
        };
        let (_, Value::String(body)) = log
            .fields
            .iter_mut()
            .find(|(name, _)| name == "body")
            .unwrap()
        else {
            panic!("expected a log body")
        };
        body.push_str(&padding);
    }
    assert_eq!(rows.len(), 2000);
    let run = || log_record_batch(black_box(&rows), &schema, SchemaVersion::V1).unwrap();
    let (batch, origin) = run();
    assert_eq!(batch.num_rows(), rows.len());
    drop(batch);
    println!("otel-{extra} origin={origin}");
    measure(&format!("otel-{extra}"), run);
}
