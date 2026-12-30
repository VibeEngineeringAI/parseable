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

//! Rows of an OTLP request, handed over one at a time.
//!
//! The flatteners build one row per log record, span event or link (or span), and
//! metric data point, and hand each to a [`RowSink`] as soon as it is built. A
//! [`Chunker`] collects them into chunks limited by rows and by an estimate of the
//! memory the rows hold ([`row_bytes`]), and passes every full chunk on before the
//! next is built. So the rows of a request are never all held at once.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::Arc;

use arrow_array::builder::{
    ArrayBuilder, BooleanBuilder, Float64Builder, Int64Builder, ListBuilder, StringBuilder,
    TimestampMillisecondBuilder, UInt64Builder,
};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, Datelike, Timelike};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use opentelemetry_proto::tonic::metrics::v1::Metric;
use opentelemetry_proto::tonic::trace::v1::Span;
use serde_json::{Map, Value};

use super::logs::{ID_KEYS, LogEnvelope, LogTime, ScalarLog, TIME_KEYS, log_record_row};
use super::metrics::{
    ColumnarExemplars, ColumnarMetricKind, ColumnarMetricPoint, MetricNumberValue,
    SERIES_HASH_COLUMN, SharedMetricEnvelope, SimpleExemplar, emit_columnar_metric,
    metric_rows_fallback,
};
use super::otel_utils::{TIMESTAMP_LEN, convert_epoch_nano_to_timestamp};
use super::traces::{
    LINK_ID_KEYS, SPAN_ID_KEYS, SPAN_TIME_KEYS, ScalarSpan, ScalarSpanEvent, ScalarSpanLink,
    SpanParents, TraceEnvelope, event_row_with_span, link_row_with_span, span_rows_fallback,
};
use parseable_common::SchemaVersion;
use parseable_json::flatten::{FlattenBudget, JsonFlattenError, json_compact_len, string_json_len};

/// Two-digit decimal pairs `00`..`99` for zero-allocation RFC3339 timestamp formatting.
const DIGIT_PAIRS: [u8; 200] = {
    let mut pairs = [0u8; 200];
    let mut value = 0;
    while value < 100 {
        pairs[value * 2] = b'0' + (value / 10) as u8;
        pairs[value * 2 + 1] = b'0' + (value % 10) as u8;
        value += 1;
    }
    pairs
};

#[inline]
fn write_two_digits(buf: &mut [u8; TIMESTAMP_LEN], pos: &mut usize, value: u32) {
    let pair = value as usize * 2;
    buf[*pos] = DIGIT_PAIRS[pair];
    buf[*pos + 1] = DIGIT_PAIRS[pair + 1];
    *pos += 2;
}

/// Formats a nonzero `i64` epoch-nanosecond timestamp into a stack buffer as
/// `%Y-%m-%dT%H:%M:%S%.9fZ`, matching `convert_epoch_nano_to_timestamp` identically
/// without allocating a `String`.
fn format_epoch_nano_buf(epoch_ns: i64, buf: &mut [u8; TIMESTAMP_LEN]) -> &str {
    let timestamp = DateTime::from_timestamp_nanos(epoch_ns).naive_utc();
    let mut pos = 0;
    let year = timestamp.year() as u32;
    write_two_digits(buf, &mut pos, year / 100);
    write_two_digits(buf, &mut pos, year % 100);
    buf[pos] = b'-';
    pos += 1;
    write_two_digits(buf, &mut pos, timestamp.month());
    buf[pos] = b'-';
    pos += 1;
    write_two_digits(buf, &mut pos, timestamp.day());
    buf[pos] = b'T';
    pos += 1;
    write_two_digits(buf, &mut pos, timestamp.hour());
    buf[pos] = b':';
    pos += 1;
    write_two_digits(buf, &mut pos, timestamp.minute());
    buf[pos] = b':';
    pos += 1;
    write_two_digits(buf, &mut pos, timestamp.second());
    buf[pos] = b'.';
    pos += 1;
    let nanos = timestamp.nanosecond();
    buf[pos] = b'0' + (nanos / 100_000_000) as u8;
    pos += 1;
    write_two_digits(buf, &mut pos, (nanos / 1_000_000) % 100);
    write_two_digits(buf, &mut pos, (nanos / 10_000) % 100);
    write_two_digits(buf, &mut pos, (nanos / 100) % 100);
    write_two_digits(buf, &mut pos, nanos % 100);
    buf[pos] = b'Z';
    pos += 1;
    debug_assert_eq!(pos, TIMESTAMP_LEN);
    std::str::from_utf8(buf).expect("timestamp is ASCII")
}

/// An OTLP nanosecond timestamp retained in compact form until the chunk schema
/// is known. Zero captures `Utc::now()` once at receipt so any fallback uses the
/// exact same instant and chunk boundary.
pub enum OtelTime {
    Epoch(i64),
    Now(String),
}

impl OtelTime {
    #[inline]
    pub fn new(ns: u64) -> Self {
        if ns == 0 {
            Self::Now(convert_epoch_nano_to_timestamp(0))
        } else {
            Self::Epoch(ns as i64)
        }
    }

    #[inline]
    pub fn with_text<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        match self {
            Self::Epoch(ns) => {
                let mut buf = [0u8; TIMESTAMP_LEN];
                f(format_epoch_nano_buf(*ns, &mut buf))
            }
            Self::Now(s) => f(s.as_str()),
        }
    }

    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Epoch(ns) => Cow::Owned(convert_epoch_nano_to_timestamp(*ns)),
            Self::Now(s) => Cow::Borrowed(s.as_str()),
        }
    }

    pub fn into_string(self) -> String {
        match self {
            Self::Epoch(ns) => convert_epoch_nano_to_timestamp(ns),
            Self::Now(s) => s,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        match self {
            Self::Epoch(_) => TIMESTAMP_LEN,
            Self::Now(s) => s.capacity(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Epoch(_) => TIMESTAMP_LEN,
            Self::Now(s) => s.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn millis(&self) -> Option<i64> {
        match self {
            Self::Epoch(ns) => Some(ns.div_euclid(1_000_000)),
            Self::Now(s) => {
                crate::timestamp::parse_compatible_timestamp(s).map(|dt| dt.timestamp_millis())
            }
        }
    }
}

/// Receives the rows of one request, in order, as they are built
pub trait RowSink {
    type Error: From<JsonFlattenError>;

    /// Takes one finished row
    fn row(&mut self, row: Map<String, Value>) -> Result<(), Self::Error>;

    /// Starts a new envelope. Materialize shared fields on the first record,
    /// since a resource can also contain many empty scopes.
    fn log_scope(&mut self, _scalar: bool) {}

    fn log_record(
        &mut self,
        record: &LogRecord,
        scope: &Map<String, Value>,
        resource: &Map<String, Value>,
        budget: &mut FlattenBudget,
    ) -> Result<(), Self::Error> {
        self.row(log_record_row(record, scope, resource, budget)?)
    }

    /// Takes one metric with its prebuilt scope/resource envelope
    fn metric(
        &mut self,
        metric: &Metric,
        envelope: &Arc<SharedMetricEnvelope>,
        flatten_exemplars: bool,
        latest: &mut Option<String>,
    ) -> Result<(), Self::Error> {
        metric_rows_fallback(metric, envelope, flatten_exemplars, latest, self)
    }

    /// Starts a new trace scope envelope. Materialize shared fields on the first span.
    fn trace_scope(&mut self) {}

    /// Takes one span with its scope and resource fields
    fn trace_span(&mut self, span: &Span, parents: &SpanParents<'_>) -> Result<(), Self::Error> {
        span_rows_fallback(span, parents, self)
    }

    /// Takes one finished row that is one metric data point
    fn point(&mut self, row: Map<String, Value>) -> Result<(), Self::Error> {
        self.row(row)
    }

    /// Every row of one leaf record (a log record, a span or a metric) was handed over
    fn record_end(&mut self) {}
}

/// Collects every row, for callers that want them all at once (tests, benchmarks)
impl RowSink for Vec<Value> {
    type Error = JsonFlattenError;

    fn row(&mut self, row: Map<String, Value>) -> Result<(), Self::Error> {
        self.push(Value::Object(row));
        Ok(())
    }
}

/// `size_of::<Value>()`: every value in a map or array takes this much in place
pub const VALUE_BYTES: usize = size_of::<Value>();

/// One entry of a row map (`serde_json::Map` is an `IndexMap`): its bucket holds the
/// hash, the key `String` and the `Value` (104 B), the hash table one index and one
/// control byte, and both grow by doubling, so on average about a third more
/// capacity is held than used
pub const ENTRY_BYTES: usize = 128;

/// What the system allocator adds to one heap block (header and rounding), counted
/// so that rows of many tiny strings are not underestimated
pub const HEAP_BLOCK_BYTES: usize = 16;

/// Estimated bytes of the heap block of a string with this capacity
#[inline]
pub fn heap_bytes(capacity: usize) -> usize {
    if capacity == 0 {
        0
    } else {
        capacity + HEAP_BLOCK_BYTES
    }
}

/// Estimate of the memory one row holds, including the cells of the column tables
/// that structural flattening later builds from its arrays of objects (one `Value`
/// per distinct key and element, see `flatten_array_objects`). It tracks the real
/// `Value` memory, not the length of the row as JSON: a field `"a":0` is 6 bytes of
/// JSON and about 150 bytes of memory.
pub fn row_bytes(row: &Map<String, Value>) -> usize {
    VALUE_BYTES + map_bytes(row)
}

pub fn map_bytes(map: &Map<String, Value>) -> usize {
    let mut bytes = 0;
    for (key, value) in map {
        bytes += ENTRY_BYTES + heap_bytes(key.capacity()) + value_heap_bytes(value);
    }
    bytes
}

/// Heap bytes owned by `value` (its own `VALUE_BYTES` are counted by its container)
pub fn value_heap_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => heap_bytes(s.capacity()),
        Value::Object(map) => map_bytes(map),
        Value::Array(values) => array_bytes(values),
    }
}

/// Heap bytes owned by a `value.clone()` (cloning shrinks string capacity to `len`).
pub fn value_cloned_heap_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => heap_bytes(s.len()),
        Value::Object(map) => map_cloned_bytes(map),
        Value::Array(values) => array_bytes(values),
    }
}

/// Bytes of `map` after cloning its entries into a row map.
pub fn map_cloned_bytes(map: &Map<String, Value>) -> usize {
    let mut bytes = 0;
    for (key, value) in map {
        bytes += ENTRY_BYTES + heap_bytes(key.len()) + value_cloned_heap_bytes(value);
    }
    bytes
}

fn array_bytes(values: &Vec<Value>) -> usize {
    let mut bytes = heap_bytes(values.capacity() * VALUE_BYTES);
    let mut objects = false;
    for value in values {
        objects |= value.is_object();
        bytes += value_heap_bytes(value);
    }
    if objects {
        // Structural flattening turns the elements into one column per distinct key,
        // with a cell for every element
        let keys: HashSet<&str> = values
            .iter()
            .filter_map(Value::as_object)
            .flat_map(|object| object.keys().map(String::as_str))
            .collect();
        bytes += keys.len() * (ENTRY_BYTES + values.len() * VALUE_BYTES);
    }
    bytes
}

/// Limits of one chunk of rows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLimits {
    /// Rows of one chunk
    pub rows: usize,
    /// Estimated memory of the rows of one chunk, see [`row_bytes`]
    pub bytes: usize,
}

/// Default chunk limits. A chunk is full at 8192 rows (the default batch size of the
/// OpenTelemetry collector) or 16 MiB of estimated row memory, whichever comes first.
/// Rows of realistic requests hold 1-10 KiB each, so the memory limit usually decides.
pub const CHUNK_LIMITS: ChunkLimits = ChunkLimits {
    rows: 8192,
    bytes: 16 * 1024 * 1024,
};

/// What a [`Chunker`] passed on
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Staged {
    /// Chunks passed on
    pub chunks: u64,
    /// Rows passed on
    pub rows: u64,
    /// Leaf records all of whose rows were passed on
    pub records: u64,
    /// Data point rows passed on
    pub points: u64,
}

/// Row bytes per body byte one request may expand to: the rows of a request may
/// hold at most `EXPANSION_FACTOR` times the length of its body (decompressed) of
/// estimated memory ([`row_bytes`]) in all, counted while they are staged, at
/// least [`MIN_EXPANDED_BYTES`] and at most [`EXPANSION_CEILING_FACTOR`] times
/// the payload limit.
///
/// Every row carries its own copy of the resource, scope, span and metric fields,
/// so a small request can expand to a very large number of row bytes: 15 KB of
/// resource attributes copied into each of 5 million two-byte log records is tens
/// of GiB. Chunking bounds the memory this takes at once, not what is written to
/// staging. The most measured for a request shaped like collector traffic is
/// below 500 row bytes per body byte (short log records or bare gauge points under
/// 30 Kubernetes resource attributes; ordinary k8s logs, spans and metrics expand
/// 40-110x, see `realistic_tests`), and a request of such records expands less the
/// fewer records share its resource, so 4096 leaves at least 8x headroom wherever
/// the ceiling does not decide, and stops the requests that copy kilobytes of
/// shared fields into millions of records of a few bytes.
pub const EXPANSION_FACTOR: u64 = 4096;

/// Estimated bytes of rows any request may expand to, whatever the length of its
/// body: one chunk. Below it the cap would only cut requests whose rows fit in one
/// chunk, whose memory the chunk limit bounds anyway. The bodies it decides for are
/// under 4 KiB, which realistic records expand to at most 2 MiB of rows (500 bytes
/// per body byte), 8x under it.
pub const MIN_EXPANDED_BYTES: u64 = CHUNK_LIMITS.bytes as u64;

/// Estimated row bytes per byte of the payload limit (`P_MAX_EVENT_PAYLOAD_SIZE`)
/// that no request may pass, however long its body: 10 GiB at the default limit
/// of 10 MiB.
///
/// What a request stages stays in the staging buffers until they are converted, as
/// record batches of about a sixth of the estimate (1.6 GiB measured for 10 GiB of
/// rows), so `EXPANSION_FACTOR` alone would let one body of the full payload limit
/// add 40 GiB of rows, 6 GiB of record batches. The ceiling decides for bodies
/// over a quarter of the payload limit. The largest realistic request measured,
/// short log records under 30 Kubernetes resource attributes filling the payload
/// limit, takes 4.1 GiB, so the ceiling leaves 2.4x headroom there, and the 8x of
/// `EXPANSION_FACTOR` up to a quarter of the limit: 138,000 such records, 16 times
/// the 8192 records of a collector's default batch.
pub const EXPANSION_CEILING_FACTOR: u64 = 1024;

/// Estimated bytes of rows one request may expand to, for a body of `body_len`
/// bytes (decompressed) under a payload limit of `max_payload` bytes
pub fn max_expanded_bytes(body_len: usize, max_payload: usize) -> u64 {
    let ceiling = (max_payload as u64)
        .saturating_mul(EXPANSION_CEILING_FACTOR)
        .max(MIN_EXPANDED_BYTES);
    (body_len as u64)
        .saturating_mul(EXPANSION_FACTOR)
        .clamp(MIN_EXPANDED_BYTES, ceiling)
}

/// Collects rows into chunks and passes every full chunk to `stage`, with the
/// estimated bytes of its rows, dropping it before the next row is taken. Call
/// [`Chunker::finish`] to pass on the rest.
pub struct Chunker<F, R = Value> {
    limits: ChunkLimits,
    stage: F,
    rows: Vec<R>,
    bytes: usize,
    /// Records and data points whose rows are all in `rows`, not yet passed on
    pending_records: u64,
    pending_points: u64,
    staged: Staged,
}

impl<F, E, R> Chunker<F, R>
where
    F: FnMut(Vec<R>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    pub fn new(limits: ChunkLimits, stage: F) -> Self {
        Self {
            limits,
            stage,
            rows: Vec::new(),
            bytes: 0,
            pending_records: 0,
            pending_points: 0,
            staged: Staged::default(),
        }
    }

    /// What was passed on so far
    pub fn staged(&self) -> Staged {
        self.staged
    }

    fn push(&mut self, row: R, bytes: usize) -> Result<(), E> {
        self.bytes += bytes;
        self.rows.push(row);
        if self.rows.len() >= self.limits.rows || self.bytes >= self.limits.bytes {
            self.flush()?;
        }
        Ok(())
    }

    fn count_record(&mut self) {
        if self.rows.is_empty() {
            // Its last row (if it had any) filled a chunk that was passed on
            self.staged.records += 1;
        } else {
            self.pending_records += 1;
        }
    }

    fn flush(&mut self) -> Result<(), E> {
        let rows = std::mem::take(&mut self.rows);
        let count = rows.len() as u64;
        let bytes = std::mem::take(&mut self.bytes);
        (self.stage)(rows, bytes)?;
        self.staged.chunks += 1;
        self.staged.rows += count;
        self.staged.records += std::mem::take(&mut self.pending_records);
        self.staged.points += std::mem::take(&mut self.pending_points);
        Ok(())
    }

    /// Passes on the rows taken since the last full chunk, if any
    pub fn finish(&mut self) -> Result<(), E> {
        if !self.rows.is_empty() {
            self.flush()?;
        }
        Ok(())
    }
}

impl<F, E> RowSink for Chunker<F>
where
    F: FnMut(Vec<Value>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    type Error = E;

    fn row(&mut self, row: Map<String, Value>) -> Result<(), E> {
        let bytes = row_bytes(&row);
        self.push(Value::Object(row), bytes)
    }

    fn point(&mut self, row: Map<String, Value>) -> Result<(), E> {
        // Counted with the chunk it is in, which `row` may already have passed on
        let flushed_before = self.staged.chunks;
        self.row(row)?;
        if self.staged.chunks == flushed_before {
            self.pending_points += 1;
        } else {
            self.staged.points += 1;
        }
        Ok(())
    }

    fn record_end(&mut self) {
        self.count_record()
    }
}

/// Log ingestion retains the record-local data until the chunk boundary. If a
/// chunk needs schema inference, *all* its rows take that path together.
pub enum LogRow {
    Scalar(ScalarLog),
    Json(Value),
}

impl LogRow {
    pub fn into_json(self) -> Value {
        match self {
            Self::Scalar(log) => log.into_json(),
            Self::Json(row) => row,
        }
    }
}

pub struct LogChunker<F> {
    pub chunks: Chunker<F, LogRow>,
    scope: LogScope,
    tracker: ChunkMemoryTracker,
}

enum LogScope {
    Unresolved,
    Shared(Arc<LogEnvelope>),
    Rows,
}

impl<F, E> LogChunker<F>
where
    F: FnMut(Vec<LogRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    pub fn new(limits: ChunkLimits, stage: F) -> Self {
        Self {
            chunks: Chunker::new(limits, stage),
            scope: LogScope::Rows,
            tracker: ChunkMemoryTracker::default(),
        }
    }

    fn push_tracked(&mut self, row: LogRow, effective_bytes: usize) -> Result<(), E> {
        let delta = effective_bytes.saturating_sub(self.chunks.bytes);
        let res = self.chunks.push(row, delta);
        if self.chunks.rows.is_empty() {
            self.tracker.reset();
        }
        res
    }

    fn push_scalar_log(&mut self, log: ScalarLog) -> Result<(), E> {
        // 9 always-present fixed log fields:
        // time_unix_nano, observed_time_unix_nano, severity_number, severity_text,
        // p_log_category, log_record_dropped_attributes_count, flags, span_id, trace_id
        const BASE_LOG_MASK: u64 = (1u64 << 9) - 1;
        let mut mask = BASE_LOG_MASK;
        let env_ptr = Arc::as_ptr(&log.envelope) as usize;
        if env_ptr != self.tracker.last_envelope_ptr {
            self.tracker.last_envelope_ptr = env_ptr;
            for k in log.envelope.fields.keys() {
                self.tracker.see_key(k);
            }
        }
        for (k, _) in &log.fields {
            match k {
                Cow::Borrowed("body") => mask |= 1 << 9,
                Cow::Borrowed(_) => {}
                Cow::Owned(attr_key) => self.tracker.see_key(attr_key),
            }
        }
        let row_b = log.row_bytes();
        let data_b = log.arrow_data_bytes() + log.envelope.arrow_data_bytes;
        self.tracker.rows += 1;
        self.tracker.fixed_mask |= mask;
        self.tracker.row_bytes = self.tracker.row_bytes.saturating_add(row_b);
        self.tracker.arrow_data_bytes = self.tracker.arrow_data_bytes.saturating_add(data_b);
        let effective = self.tracker.effective_bytes();
        self.push_tracked(LogRow::Scalar(log), effective)
    }
}

impl<F, E> RowSink for LogChunker<F>
where
    F: FnMut(Vec<LogRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    type Error = E;

    fn row(&mut self, row: Map<String, Value>) -> Result<(), E> {
        let bytes = row_bytes(&row);
        let effective = self.tracker.record_json_row(&row, bytes);
        self.push_tracked(LogRow::Json(Value::Object(row)), effective)
    }

    fn log_scope(&mut self, scalar: bool) {
        self.scope = if scalar {
            LogScope::Unresolved
        } else {
            LogScope::Rows
        };
    }

    fn log_record(
        &mut self,
        record: &LogRecord,
        scope: &Map<String, Value>,
        resource: &Map<String, Value>,
        budget: &mut FlattenBudget,
    ) -> Result<(), E> {
        if matches!(self.scope, LogScope::Unresolved) {
            self.scope = match LogEnvelope::new(scope, resource) {
                Some(env) => LogScope::Shared(Arc::new(env)),
                None => LogScope::Rows,
            };
        }
        if let LogScope::Shared(env) = &self.scope
            && let Some(log) = ScalarLog::try_new(record, env, budget)?
        {
            self.push_scalar_log(log)
        } else {
            self.row(log_record_row(record, scope, resource, budget)?)
        }
    }

    fn record_end(&mut self) {
        self.chunks.count_record();
    }
}

/// Conservative per-cell Arrow builder memory (8 B value/offset slot + 1 B validity margin)
/// used to ensure sparse-column null padding counts toward chunk byte limits and `bounded_stage`.
const ARROW_NULL_SLOT_BYTES: usize = 9;

#[derive(Default)]
struct ChunkMemoryTracker {
    row_bytes: usize,
    arrow_data_bytes: usize,
    rows: usize,
    fixed_mask: u64,
    seen_cols: rustc_hash::FxHashSet<String>,
    last_envelope_ptr: usize,
    last_meta_ptr: usize,
    last_span_ptr: usize,
}

impl ChunkMemoryTracker {
    fn reset(&mut self) {
        self.row_bytes = 0;
        self.arrow_data_bytes = 0;
        self.rows = 0;
        self.fixed_mask = 0;
        self.seen_cols.clear();
        self.last_envelope_ptr = 0;
        self.last_meta_ptr = 0;
        self.last_span_ptr = 0;
    }

    #[inline]
    fn see_key(&mut self, key: &str) {
        if !self.seen_cols.contains(key) {
            self.seen_cols.insert(key.to_owned());
        }
    }

    #[inline]
    fn effective_bytes(&self) -> usize {
        let unique_cols = self.fixed_mask.count_ones() as usize + self.seen_cols.len();
        let arrow_bytes = self
            .rows
            .saturating_mul(unique_cols)
            .saturating_mul(ARROW_NULL_SLOT_BYTES)
            .saturating_add(self.arrow_data_bytes);
        self.row_bytes.max(arrow_bytes)
    }

    fn record_json_row(&mut self, map: &Map<String, Value>, row_bytes: usize) -> usize {
        self.rows += 1;
        self.row_bytes = self.row_bytes.saturating_add(row_bytes);
        for (k, v) in map {
            self.see_key(k);
            self.arrow_data_bytes = self
                .arrow_data_bytes
                .saturating_add(json_arrow_data_bytes(v));
        }
        self.effective_bytes()
    }
}

fn json_arrow_data_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => {
            items.iter().map(json_arrow_data_bytes).sum::<usize>() + items.len() * 8
        }
        Value::Object(map) => map.values().map(json_arrow_data_bytes).sum(),
        _ => 0,
    }
}

/// Metric ingestion retains point-local data until the chunk boundary. If a chunk
/// needs schema inference or hits an unsupported shape, *all* its rows replay together.
#[allow(dead_code, clippy::large_enum_variant)]
pub enum MetricChunkRow {
    Columnar(ColumnarMetricPoint),
    Json(Value),
}

// Compile-time ceiling for large_enum_variant allowance.
const _: () = assert!(std::mem::size_of::<MetricChunkRow>() <= 512);

#[allow(dead_code)]
impl MetricChunkRow {
    pub fn into_json(self) -> Value {
        match self {
            Self::Columnar(point) => point.into_json(),
            Self::Json(row) => row,
        }
    }
}

#[allow(dead_code)]
pub struct MetricChunker<F> {
    pub chunks: Chunker<F, MetricChunkRow>,
    tracker: ChunkMemoryTracker,
}

#[allow(dead_code)]
impl<F, E> MetricChunker<F>
where
    F: FnMut(Vec<MetricChunkRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    pub fn new(limits: ChunkLimits, stage: F) -> Self {
        Self {
            chunks: Chunker::new(limits, stage),
            tracker: ChunkMemoryTracker::default(),
        }
    }

    fn push_tracked(&mut self, row: MetricChunkRow, effective_bytes: usize) -> Result<(), E> {
        let delta = effective_bytes.saturating_sub(self.chunks.bytes);
        let res = self.chunks.push(row, delta);
        if self.chunks.rows.is_empty() {
            self.tracker.reset();
        }
        res
    }

    fn push_columnar_point(&mut self, point: ColumnarMetricPoint) -> Result<(), E> {
        const BASE_METRIC_MASK: u64 = (1 << 0) // start_time_unix_nano
            | (1 << 1) // time_unix_nano
            | (1 << 2) // data_point_flags
            | (1 << 3) // data_point_flags_description
            | (1 << 4) // __series_hash_u64
            | (1 << 5) // metric_name
            | (1 << 6) // metric_description
            | (1 << 7) // metric_unit
            | (1 << 8); // metric_type
        let mut mask = BASE_METRIC_MASK;
        if point.meta.temporality.is_some() {
            mask |= (1 << 9) | (1 << 10);
        }
        if point.meta.is_monotonic.is_some() {
            mask |= 1 << 11;
        }
        match &point.kind {
            ColumnarMetricKind::Number { value } => {
                if value.is_some() {
                    mask |= 1 << 12;
                }
            }
            ColumnarMetricKind::Histogram { sum, min, max, .. } => {
                mask |= (1 << 13) | (1 << 14) | (1 << 15);
                if sum.is_some() {
                    mask |= 1 << 16;
                }
                if min.is_some() {
                    mask |= 1 << 17;
                }
                if max.is_some() {
                    mask |= 1 << 18;
                }
            }
            ColumnarMetricKind::ExpHistogram {
                sum,
                positive,
                negative,
                ..
            } => {
                mask |= (1 << 13) | (1 << 19) | (1 << 20) | (1 << 35);
                if sum.is_some() {
                    mask |= 1 << 16;
                }
                if positive.is_some() {
                    mask |= (1 << 21) | (1 << 22);
                }
                if negative.is_some() {
                    mask |= (1 << 23) | (1 << 24);
                }
            }
            ColumnarMetricKind::Summary { .. } => {
                mask |= (1 << 13) | (1 << 16) | (1 << 25) | (1 << 26);
            }
        }
        match &point.exemplars {
            ColumnarExemplars::None => {}
            ColumnarExemplars::Flat(_) => {
                mask |= (1 << 27) | (1 << 28) | (1 << 29) | (1 << 30);
            }
            ColumnarExemplars::Nested(_) => {
                mask |= (1 << 31) | (1 << 32) | (1 << 33) | (1 << 34);
            }
        }

        let env_ptr = Arc::as_ptr(&point.meta.envelope) as usize;
        if env_ptr != self.tracker.last_envelope_ptr {
            self.tracker.last_envelope_ptr = env_ptr;
            for k in point.meta.envelope.fields.keys() {
                self.tracker.see_key(k);
            }
        }
        let meta_ptr = Arc::as_ptr(&point.meta) as usize;
        if meta_ptr != self.tracker.last_meta_ptr {
            self.tracker.last_meta_ptr = meta_ptr;
            for (k, _) in &point.meta.metadata {
                self.tracker.see_key(k);
            }
        }
        for (k, _) in &point.attrs {
            self.tracker.see_key(k);
        }
        self.tracker.rows += 1;
        self.tracker.fixed_mask |= mask;
        self.tracker.row_bytes = self.tracker.row_bytes.saturating_add(point.row_bytes());
        self.tracker.arrow_data_bytes = self
            .tracker
            .arrow_data_bytes
            .saturating_add(point.arrow_data_bytes());
        let effective = self.tracker.effective_bytes();

        let flushed_before = self.chunks.staged.chunks;
        self.push_tracked(MetricChunkRow::Columnar(point), effective)?;
        if self.chunks.staged.chunks == flushed_before {
            self.chunks.pending_points += 1;
        } else {
            self.chunks.staged.points += 1;
        }
        Ok(())
    }
}

impl<F, E> RowSink for MetricChunker<F>
where
    F: FnMut(Vec<MetricChunkRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    type Error = E;

    fn row(&mut self, row: Map<String, Value>) -> Result<(), E> {
        let bytes = row_bytes(&row);
        let effective = self.tracker.record_json_row(&row, bytes);
        self.push_tracked(MetricChunkRow::Json(Value::Object(row)), effective)
    }

    fn point(&mut self, row: Map<String, Value>) -> Result<(), E> {
        let flushed_before = self.chunks.staged.chunks;
        self.row(row)?;
        if self.chunks.staged.chunks == flushed_before {
            self.chunks.pending_points += 1;
        } else {
            self.chunks.staged.points += 1;
        }
        Ok(())
    }

    fn metric(
        &mut self,
        metric: &Metric,
        envelope: &Arc<SharedMetricEnvelope>,
        flatten_exemplars: bool,
        latest: &mut Option<String>,
    ) -> Result<(), E> {
        emit_columnar_metric(
            metric,
            envelope,
            flatten_exemplars,
            latest,
            self,
            |chunker, point| chunker.push_columnar_point(point),
        )
    }

    fn record_end(&mut self) {
        self.chunks.count_record();
    }
}

/// Trace ingestion retains span/event/link-local data until the chunk boundary.
#[allow(dead_code, clippy::large_enum_variant)]
pub enum TraceRow {
    Span(ScalarSpan),
    Event(ScalarSpanEvent),
    Link(ScalarSpanLink),
    Json(Value),
}

// Compile-time ceiling for large_enum_variant allowance.
const _: () = assert!(std::mem::size_of::<TraceRow>() <= 512);

#[allow(dead_code)]
impl TraceRow {
    pub fn into_json(self) -> Value {
        match self {
            Self::Span(span) => span.into_json(),
            Self::Event(event) => event.into_json(),
            Self::Link(link) => link.into_json(),
            Self::Json(row) => row,
        }
    }

    fn envelope(&self) -> Option<&Arc<TraceEnvelope>> {
        match self {
            Self::Span(span) => Some(&span.envelope),
            Self::Event(event) => Some(&event.span.envelope),
            Self::Link(link) => Some(&link.span.envelope),
            Self::Json(_) => None,
        }
    }
}

enum TraceScope {
    Dynamic(Option<Arc<TraceEnvelope>>),
    Unresolved,
    Shared(Arc<TraceEnvelope>),
    Rows,
}

#[allow(dead_code)]
pub struct TraceChunker<F> {
    pub chunks: Chunker<F, TraceRow>,
    scope: TraceScope,
    tracker: ChunkMemoryTracker,
}

#[allow(dead_code)]
impl<F, E> TraceChunker<F>
where
    F: FnMut(Vec<TraceRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    pub fn new(limits: ChunkLimits, stage: F) -> Self {
        Self {
            chunks: Chunker::new(limits, stage),
            scope: TraceScope::Dynamic(None),
            tracker: ChunkMemoryTracker::default(),
        }
    }

    fn resolve_envelope(&mut self, parents: &SpanParents<'_>) -> Option<Arc<TraceEnvelope>> {
        match &mut self.scope {
            TraceScope::Dynamic(cached) => {
                if let Some(env) = cached
                    && env.matches_parents(parents)
                {
                    return Some(Arc::clone(env));
                }
                let env = TraceEnvelope::new(parents).map(Arc::new);
                *cached = env.clone();
                env
            }
            TraceScope::Unresolved => match TraceEnvelope::new(parents) {
                Some(env) => {
                    let env = Arc::new(env);
                    self.scope = TraceScope::Shared(Arc::clone(&env));
                    Some(env)
                }
                None => {
                    self.scope = TraceScope::Rows;
                    None
                }
            },
            TraceScope::Shared(env) => Some(Arc::clone(env)),
            TraceScope::Rows => None,
        }
    }

    fn push_tracked(&mut self, row: TraceRow, effective_bytes: usize) -> Result<(), E> {
        let delta = effective_bytes.saturating_sub(self.chunks.bytes);
        let res = self.chunks.push(row, delta);
        if self.chunks.rows.is_empty() {
            self.tracker.reset();
        }
        res
    }

    fn track_span_keys(&mut self, span: &ScalarSpan, span_ptr: usize) -> u64 {
        const BASE_SPAN_MASK: u64 = (1u64 << 17) - 1;
        let mut mask = BASE_SPAN_MASK;
        if span.status.is_some() {
            mask |= (1 << 17) | (1 << 18) | (1 << 19);
        }
        let env_ptr = Arc::as_ptr(&span.envelope) as usize;
        if env_ptr != self.tracker.last_envelope_ptr {
            self.tracker.last_envelope_ptr = env_ptr;
            for k in span.envelope.fields.keys() {
                self.tracker.see_key(k);
            }
        }
        if span_ptr == 0 || span_ptr != self.tracker.last_span_ptr {
            self.tracker.last_span_ptr = span_ptr;
            for (k, _) in &span.attrs {
                self.tracker.see_key(k);
            }
        }
        mask
    }

    fn push_bare_span(&mut self, span: ScalarSpan) -> Result<(), E> {
        let mask = self.track_span_keys(&span, 0);
        let row_b = span.bare_row_bytes();
        let data_b = span.arrow_data_bytes() + span.envelope.arrow_data_bytes;
        self.tracker.rows += 1;
        self.tracker.fixed_mask |= mask;
        self.tracker.row_bytes = self.tracker.row_bytes.saturating_add(row_b);
        self.tracker.arrow_data_bytes = self.tracker.arrow_data_bytes.saturating_add(data_b);
        let effective = self.tracker.effective_bytes();
        self.push_tracked(TraceRow::Span(span), effective)
    }

    fn push_event(&mut self, event: ScalarSpanEvent) -> Result<(), E> {
        const EVENT_MASK: u64 = (1 << 20) | (1 << 21) | (1 << 22) | (1 << 23) | (1 << 24);
        let span_ptr = Arc::as_ptr(&event.span) as usize;
        let mask = self.track_span_keys(&event.span, span_ptr) | EVENT_MASK;
        for (k, _) in &event.attrs {
            self.tracker.see_key(k);
        }
        let row_b = event.row_bytes();
        let data_b = event.arrow_data_bytes()
            + event.span.arrow_data_bytes()
            + event.span.envelope.arrow_data_bytes;
        self.tracker.rows += 1;
        self.tracker.fixed_mask |= mask;
        self.tracker.row_bytes = self.tracker.row_bytes.saturating_add(row_b);
        self.tracker.arrow_data_bytes = self.tracker.arrow_data_bytes.saturating_add(data_b);
        let effective = self.tracker.effective_bytes();
        self.push_tracked(TraceRow::Event(event), effective)
    }

    fn push_link(&mut self, link: ScalarSpanLink) -> Result<(), E> {
        const LINK_MASK: u64 = (1 << 25) | (1 << 26) | (1 << 27);
        let span_ptr = Arc::as_ptr(&link.span) as usize;
        let mask = self.track_span_keys(&link.span, span_ptr) | LINK_MASK;
        for (k, _) in &link.attrs {
            self.tracker.see_key(k);
        }
        let row_b = link.row_bytes();
        let data_b = link.arrow_data_bytes()
            + link.span.arrow_data_bytes()
            + link.span.envelope.arrow_data_bytes;
        self.tracker.rows += 1;
        self.tracker.fixed_mask |= mask;
        self.tracker.row_bytes = self.tracker.row_bytes.saturating_add(row_b);
        self.tracker.arrow_data_bytes = self.tracker.arrow_data_bytes.saturating_add(data_b);
        let effective = self.tracker.effective_bytes();
        self.push_tracked(TraceRow::Link(link), effective)
    }
}

impl<F, E> RowSink for TraceChunker<F>
where
    F: FnMut(Vec<TraceRow>, usize) -> Result<(), E>,
    E: From<JsonFlattenError>,
{
    type Error = E;

    fn row(&mut self, row: Map<String, Value>) -> Result<(), E> {
        let bytes = row_bytes(&row);
        let effective = self.tracker.record_json_row(&row, bytes);
        self.push_tracked(TraceRow::Json(Value::Object(row)), effective)
    }

    fn trace_scope(&mut self) {
        self.scope = TraceScope::Unresolved;
    }

    fn trace_span(&mut self, span: &Span, parents: &SpanParents<'_>) -> Result<(), E> {
        let Some(env) = self.resolve_envelope(parents) else {
            return span_rows_fallback(span, parents, self);
        };
        let Some(scalar_span) = ScalarSpan::try_new(span, &env) else {
            return span_rows_fallback(span, parents, self);
        };
        if span.events.is_empty() && span.links.is_empty() {
            self.push_bare_span(scalar_span)?;
        } else {
            let shared_span = Arc::new(scalar_span);
            for event in &span.events {
                if let Some(ev) =
                    ScalarSpanEvent::try_new(event, span.start_time_unix_nano, &shared_span)
                {
                    self.push_event(ev)?;
                } else {
                    self.row(event_row_with_span(
                        event,
                        span.start_time_unix_nano,
                        &shared_span,
                    ))?;
                }
            }
            for link in &span.links {
                if let Some(lk) = ScalarSpanLink::try_new(link, &shared_span) {
                    self.push_link(lk)?;
                } else {
                    self.row(link_row_with_span(link, &shared_span))?;
                }
            }
        }
        self.record_end();
        Ok(())
    }

    fn record_end(&mut self) {
        self.chunks.count_record();
    }
}

#[inline]
fn u64_json_len(v: u64) -> u64 {
    if v == 0 { 1 } else { v.ilog10() as u64 + 1 }
}

#[inline]
fn i64_json_len(v: i64) -> u64 {
    if v < 0 {
        1 + u64_json_len(v.unsigned_abs())
    } else {
        u64_json_len(v as u64)
    }
}

#[inline]
fn f64_json_len(v: f64) -> u64 {
    serde_json::Number::from_f64(v).map_or(4, |n| json_compact_len(&Value::Number(n)))
}

enum ColumnBuilder {
    Text(StringBuilder),
    Time(TimestampMillisecondBuilder),
    Int(Int64Builder),
    UInt(UInt64Builder),
    Float(Float64Builder),
    Bool(BooleanBuilder),
    ListInt {
        builder: ListBuilder<Int64Builder>,
        has_item: bool,
    },
    ListFloat {
        builder: ListBuilder<Float64Builder>,
        has_item: bool,
    },
    ListText {
        builder: ListBuilder<StringBuilder>,
        has_item: bool,
    },
}

impl ColumnBuilder {
    fn new(field: &Field, allow_lists: bool) -> Option<Self> {
        Some(match field.data_type() {
            DataType::Utf8 => Self::Text(StringBuilder::with_capacity(8, 64)),
            DataType::Timestamp(TimeUnit::Millisecond, None) => {
                Self::Time(TimestampMillisecondBuilder::with_capacity(8))
            }
            DataType::Int64 => Self::Int(Int64Builder::with_capacity(8)),
            DataType::UInt64 => Self::UInt(UInt64Builder::with_capacity(8)),
            DataType::Float64 => Self::Float(Float64Builder::with_capacity(8)),
            DataType::Boolean => Self::Bool(BooleanBuilder::with_capacity(8)),
            DataType::List(item)
                if allow_lists
                    && item.name() == "item"
                    && item.is_nullable()
                    && item.metadata().is_empty() =>
            {
                match item.data_type() {
                    DataType::Int64 => Self::ListInt {
                        builder: ListBuilder::new(Int64Builder::with_capacity(16))
                            .with_field(Arc::clone(item)),
                        has_item: false,
                    },
                    DataType::Float64 => Self::ListFloat {
                        builder: ListBuilder::new(Float64Builder::with_capacity(16))
                            .with_field(Arc::clone(item)),
                        has_item: false,
                    },
                    DataType::Utf8 => Self::ListText {
                        builder: ListBuilder::new(StringBuilder::with_capacity(16, 128))
                            .with_field(Arc::clone(item)),
                        has_item: false,
                    },
                    _ => return None,
                }
            }
            _ => return None,
        })
    }

    fn has_valid_list_items(&self) -> bool {
        match self {
            Self::ListInt { has_item, .. }
            | Self::ListFloat { has_item, .. }
            | Self::ListText { has_item, .. } => *has_item,
            _ => true,
        }
    }

    fn pad_to(&mut self, row: usize) -> &mut dyn ArrayBuilder {
        macro_rules! pad {
            ($b:expr) => {{
                let len = $b.len();
                debug_assert!(len <= row);
                if len < row {
                    $b.append_nulls(row - len);
                }
                $b
            }};
        }
        macro_rules! pad_list {
            ($b:expr) => {{
                let len = $b.len();
                debug_assert!(len <= row);
                for _ in len..row {
                    $b.append_null();
                }
                $b
            }};
        }
        match self {
            Self::Text(b) => pad!(b),
            Self::Time(b) => pad!(b),
            Self::Int(b) => pad!(b),
            Self::UInt(b) => pad!(b),
            Self::Float(b) => pad!(b),
            Self::Bool(b) => pad!(b),
            Self::ListInt { builder, .. } => pad_list!(builder),
            Self::ListFloat { builder, .. } => pad_list!(builder),
            Self::ListText { builder, .. } => pad_list!(builder),
        }
    }

    fn append_null(&mut self) -> Option<()> {
        match self {
            Self::Text(b) => b.append_null(),
            Self::Time(b) => b.append_null(),
            Self::Int(b) => b.append_null(),
            Self::UInt(b) => b.append_null(),
            Self::Float(b) => b.append_null(),
            Self::Bool(b) => b.append_null(),
            Self::ListInt { .. } | Self::ListFloat { .. } | Self::ListText { .. } => return None,
        }
        Some(())
    }

    fn append_json(&mut self, value: &Value, count: usize, version: SchemaVersion) -> Option<()> {
        match self {
            Self::Text(b) => b.append_value_n(value.as_str()?, count),
            Self::Time(b) => b.append_value_n(
                crate::timestamp::parse_compatible_timestamp(value.as_str()?)?.timestamp_millis(),
                count,
            ),
            Self::Int(b) => b.append_value_n(value.as_i64()?, count),
            Self::UInt(b) => b.append_value_n(value.as_u64()?, count),
            Self::Float(b) => {
                // Dynamic V0 streams distinguish an integer from a float.
                if version != SchemaVersion::V1 && !value.is_f64() {
                    return None;
                }
                b.append_value_n(value.as_f64()?, count)
            }
            Self::Bool(b) => {
                let v = value.as_bool()?;
                for _ in 0..count {
                    b.append_value(v);
                }
            }
            Self::ListInt { .. } | Self::ListFloat { .. } | Self::ListText { .. } => return None,
        }
        Some(())
    }

    fn append_str_n(&mut self, value: &str, count: usize) -> Option<()> {
        let Self::Text(b) = self else {
            return None;
        };
        b.append_value_n(value, count);
        Some(())
    }

    fn append_u64_n(&mut self, value: u64, count: usize, version: SchemaVersion) -> Option<()> {
        match self {
            Self::UInt(b) => b.append_value_n(value, count),
            Self::Int(b) => b.append_value_n(i64::try_from(value).ok()?, count),
            Self::Float(b) if version == SchemaVersion::V1 => {
                b.append_value_n(value as f64, count);
            }
            _ => return None,
        }
        Some(())
    }

    fn append_i64_n(&mut self, value: i64, count: usize, version: SchemaVersion) -> Option<()> {
        match self {
            Self::Int(b) => b.append_value_n(value, count),
            Self::UInt(b) => b.append_value_n(u64::try_from(value).ok()?, count),
            Self::Float(b) if version == SchemaVersion::V1 => {
                b.append_value_n(value as f64, count);
            }
            _ => return None,
        }
        Some(())
    }

    fn append_f64_n(&mut self, value: f64, count: usize) -> Option<()> {
        let Self::Float(b) = self else {
            return None;
        };
        b.append_value_n(value, count);
        Some(())
    }

    fn append_bool_n(&mut self, value: bool, count: usize) -> Option<()> {
        let Self::Bool(b) = self else {
            return None;
        };
        for _ in 0..count {
            b.append_value(value);
        }
        Some(())
    }

    fn append_time(&mut self, time: &LogTime) -> Option<()> {
        match self {
            Self::Time(b) => b.append_value(match time {
                // i64 nanoseconds span 1677..=2262. Euclidean division agrees
                // with chrono's timestamp_millis before 1970 as well.
                LogTime::Epoch(ns) => ns.div_euclid(1_000_000),
                LogTime::Now(s) => {
                    crate::timestamp::parse_compatible_timestamp(s)?.timestamp_millis()
                }
            }),
            Self::Text(b) => b.append_value(time.text()),
            _ => return None,
        }
        Some(())
    }

    fn append_otel_time_n(&mut self, time: &OtelTime, count: usize) -> Option<()> {
        match self {
            Self::Time(b) => b.append_value_n(time.millis()?, count),
            Self::Text(b) => time.with_text(|text| b.append_value_n(text, count)),
            _ => return None,
        }
        Some(())
    }

    fn append_id(&mut self, id: &[u8]) -> Option<()> {
        let Self::Text(builder) = self else {
            return None;
        };
        write_hex_id(builder, id)
    }

    fn append_id_n(&mut self, id: &[u8], count: usize) -> Option<()> {
        let Self::Text(builder) = self else {
            return None;
        };
        if count == 1 {
            return write_hex_id(builder, id);
        }
        if id.len() <= 16 {
            let mut buf = [[0; 2]; 16];
            builder.append_value_n(hex_id(id, &mut buf)?, count);
            return Some(());
        }
        for _ in 0..count {
            write_hex_id(builder, id)?;
        }
        Some(())
    }

    fn append_u64_list(&mut self, values: &[u64]) -> Option<u64> {
        let Self::ListInt { builder, has_item } = self else {
            return None;
        };
        let inner = builder.values();
        let mut json_len = 2u64 + values.len().saturating_sub(1) as u64;
        for &v in values {
            inner.append_value(i64::try_from(v).ok()?);
            *has_item = true;
            json_len += u64_json_len(v);
        }
        builder.append(true);
        Some(json_len)
    }

    fn append_f64_list(&mut self, values: &[f64]) -> Option<u64> {
        let Self::ListFloat { builder, has_item } = self else {
            return None;
        };
        let inner = builder.values();
        let mut json_len = 2u64 + values.len().saturating_sub(1) as u64;
        for &v in values {
            if let Some(n) = serde_json::Number::from_f64(v) {
                inner.append_value(v);
                *has_item = true;
                json_len += json_compact_len(&Value::Number(n));
            } else {
                inner.append_null();
                json_len += 4;
            }
        }
        builder.append(true);
        Some(json_len)
    }

    fn append_exemplar_id_list(
        &mut self,
        exemplars: &[SimpleExemplar],
        trace: bool,
    ) -> Option<u64> {
        let Self::ListText { builder, has_item } = self else {
            return None;
        };
        let inner = builder.values();
        let mut json_len = 2u64 + exemplars.len().saturating_sub(1) as u64;
        for ex in exemplars {
            let id = if trace { &ex.trace_id } else { &ex.span_id };
            write_hex_id(inner, id)?;
            *has_item = true;
            json_len += 2 + 2 * id.len() as u64;
        }
        builder.append(true);
        Some(json_len)
    }

    fn append_exemplar_time_list(&mut self, exemplars: &[SimpleExemplar]) -> Option<u64> {
        let Self::ListText { builder, has_item } = self else {
            return None;
        };
        let inner = builder.values();
        let mut json_len = 2u64 + exemplars.len().saturating_sub(1) as u64;
        for ex in exemplars {
            ex.time.with_text(|text| inner.append_value(text));
            *has_item = true;
            json_len += 2 + ex.time.len() as u64;
        }
        builder.append(true);
        Some(json_len)
    }

    fn append_exemplar_value_list(&mut self, exemplars: &[SimpleExemplar]) -> Option<u64> {
        let Self::ListFloat { builder, has_item } = self else {
            return None;
        };
        let inner = builder.values();
        let mut json_len = 2u64 + exemplars.len().saturating_sub(1) as u64;
        for ex in exemplars {
            let n = serde_json::Number::from_f64(ex.value)?;
            inner.append_value(ex.value);
            *has_item = true;
            json_len += json_compact_len(&Value::Number(n));
        }
        builder.append(true);
        Some(json_len)
    }
}

/// Encode a span or trace ID on the stack so Arrow only has to extend its
/// value buffer once per ID. Short or empty IDs keep their original length.
#[inline]
fn hex_id<'a>(id: &[u8], buf: &'a mut [[u8; 2]; 16]) -> Option<&'a str> {
    const HEX_PAIRS: [[u8; 2]; 256] = {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut pairs = [[0; 2]; 256];
        let mut i = 0;
        while i < 256 {
            pairs[i] = [DIGITS[i >> 4], DIGITS[i & 15]];
            i += 1;
        }
        pairs
    };
    let pairs = buf.get_mut(..id.len())?;
    for (pair, &byte) in pairs.iter_mut().zip(id) {
        *pair = HEX_PAIRS[usize::from(byte)];
    }
    std::str::from_utf8(pairs.as_flattened()).ok()
}

#[inline]
fn write_hex_id(builder: &mut StringBuilder, id: &[u8]) -> Option<()> {
    use std::fmt::Write;
    let mut buf = [[0; 2]; 16];
    // Preserve non-standard, oversized IDs without allocating or splitting
    // one ID into multiple Arrow values.
    let mut rest = id;
    while rest.len() > 16 {
        let (chunk, tail) = rest.split_at(16);
        builder.write_str(hex_id(chunk, &mut buf)?).ok()?;
        rest = tail;
    }
    builder.append_value(hex_id(rest, &mut buf)?);
    Some(())
}

struct Column<'a> {
    field: &'a Arc<Field>,
    builder: ColumnBuilder,
    /// Quoted key, colon and comma in compact JSON.
    key_len: u64,
    /// Slot that followed this one the last time [`Columns::slot_after`] looked.
    /// Only a guess: it is checked by name before use.
    next: usize,
}

struct Columns<'a> {
    schema: &'a HashMap<String, Arc<Field>>,
    columns: Vec<Column<'a>>,
    slots: rustc_hash::FxHashMap<&'a str, usize>,
    allow_lists: bool,
}

impl<'a> Columns<'a> {
    fn new(schema: &'a HashMap<String, Arc<Field>>, allow_lists: bool) -> Self {
        Self {
            schema,
            columns: Vec::new(),
            slots: Default::default(),
            allow_lists,
        }
    }

    /// Resolves `key` strictly against the known stream schema (never dynamically
    /// creating columns for unseen keys). Slots stay valid until `finish`.
    #[inline]
    fn slot(&mut self, key: &'a str) -> Option<usize> {
        use std::collections::hash_map::Entry;
        match self.slots.entry(key) {
            Entry::Occupied(entry) => Some(*entry.get()),
            Entry::Vacant(entry) => {
                if key.starts_with('@') || key == parseable_common::DEFAULT_TIMESTAMP_KEY {
                    return None;
                }
                let field = self.schema.get(key)?;
                if field.name() != key || !field.is_nullable() {
                    return None;
                }
                let slot = self.columns.len();
                self.columns.push(Column {
                    field,
                    builder: ColumnBuilder::new(field, self.allow_lists)?,
                    key_len: string_json_len(key)? as u64 + 2,
                    next: slot,
                });
                Some(*entry.insert(slot))
            }
        }
    }

    /// `slot`, without hashing when `key` follows the same column as last time.
    /// Rows of a scope mostly repeat their key order; where a sparse field breaks
    /// it, only the keys at the break are looked up again.
    #[inline]
    fn slot_after(&mut self, prev: usize, key: &'a str) -> Option<usize> {
        let next = self.columns.get(prev)?.next;
        if self.columns.get(next)?.field.name() == key {
            return Some(next);
        }
        let slot = self.slot(key)?;
        self.columns.get_mut(prev)?.next = slot;
        Some(slot)
    }

    /// The column in `slot`, its sparse gap before `row` padded with nulls.
    #[inline]
    fn at_slot(&mut self, slot: usize, row: usize) -> Option<(&mut ColumnBuilder, u64)> {
        let column = self.columns.get_mut(slot)?;
        column.builder.pad_to(row);
        Some((&mut column.builder, column.key_len))
    }

    #[inline]
    fn at(&mut self, key: &'a str, row: usize) -> Option<(&mut ColumnBuilder, u64)> {
        let slot = self.slot(key)?;
        self.at_slot(slot, row)
    }

    fn finish(self, rows_len: usize) -> Option<RecordBatch> {
        drop(self.slots);
        let mut built = self.columns;
        if built.iter().any(|c| !c.builder.has_valid_list_items()) {
            return None;
        }
        built.sort_unstable_by(|a, b| a.field.name().cmp(b.field.name()));
        let (fields, arrays): (Vec<_>, Vec<ArrayRef>) = built
            .into_iter()
            .map(|mut c| (c.field.clone(), c.builder.pad_to(rows_len).finish()))
            .unzip();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).ok()
    }
}

/// Exact scalar matches against the current stream schema. Each run of a scope resolves and appends
/// every constant column once, and appends the times and IDs every record has one
/// column at a time. Gaps in sparse columns are backfilled as nulls.
pub fn log_record_batch(
    rows: &[LogRow],
    schema: &HashMap<String, Arc<Field>>,
    version: SchemaVersion,
) -> Option<(RecordBatch, u64)> {
    if rows.is_empty() {
        return None;
    }
    let mut columns = Columns::new(schema, false);
    // Bound the initial allocation even for a very wide stream schema.
    let capacity = schema.len().min(32);
    columns.columns.reserve_exact(capacity);
    columns.slots.reserve(capacity);
    // These four fields exist on every scalar log, including when an ID
    // is empty. Resolve their slots once for the whole batch.
    let [time, observed] = TIME_KEYS.map(|key| columns.slot(key));
    let times = [time?, observed?];
    let [span, trace] = ID_KEYS.map(|key| columns.slot(key));
    let ids = [span?, trace?];
    // Array brackets. Each row contributes its preceding comma, two braces,
    // and one fewer comma than fields, so (2 + key/value totals) per row,
    // less the very first row's preceding comma.
    let mut origin_size = 1;
    let mut start = 0;
    while start < rows.len() {
        let LogRow::Scalar(first) = &rows[start] else {
            return None;
        };
        let count = rows[start..]
            .iter()
            .take_while(
                |r| matches!(r, LogRow::Scalar(log) if Arc::ptr_eq(&log.envelope, &first.envelope)),
            )
            .count();
        for (key, value) in &first.envelope.fields {
            columns
                .at(key, start)?
                .0
                .append_json(value, count, version)?;
        }
        origin_size += count as u64 * (2 + first.envelope.json_fields_len);
        let run = rows[start..start + count].iter().map(|row| {
            let LogRow::Scalar(log) = row else {
                unreachable!()
            };
            log
        });
        for (pos, log) in (start..).zip(run.clone()) {
            let mut slot = times[1];
            for (key, value) in &log.fields {
                slot = columns.slot_after(slot, key)?;
                let (builder, key_len) = columns.at_slot(slot, pos)?;
                builder.append_json(value, 1, version)?;
                origin_size += key_len + json_compact_len(value);
            }
        }
        // Every row of the run has these, so each column is padded only once.
        for (i, slot) in times.into_iter().enumerate() {
            let (builder, key_len) = columns.at_slot(slot, start)?;
            origin_size += count as u64 * (key_len + 2);
            for log in run.clone() {
                let time = &log.times[i];
                builder.append_time(time)?;
                origin_size += match time {
                    LogTime::Epoch(_) => TIMESTAMP_LEN,
                    LogTime::Now(s) => s.len(),
                } as u64;
            }
        }
        for (i, slot) in ids.into_iter().enumerate() {
            let (builder, key_len) = columns.at_slot(slot, start)?;
            origin_size += count as u64 * (key_len + 2);
            for log in run.clone() {
                let id = &log.ids[i];
                builder.append_id(id)?;
                origin_size += 2 * id.len() as u64;
            }
        }
        start += count;
    }
    let batch = columns.finish(rows.len())?;
    Some((batch, origin_size))
}

/// Builds a `RecordBatch` and exact compact JSON `origin_size` directly for a
/// chunk of OTLP metric rows (gauges, sums, histograms, exponential histograms,
/// summaries, `target_info`, `NoPoints`) when every column is already present in
/// `schema` with a matching type. Returns `None` on any unseen/conflicting column
/// or unsupported shape, dropping all builders cleanly without `finish()`.
#[allow(dead_code)]
pub fn metric_record_batch(
    rows: &[MetricChunkRow],
    schema: &HashMap<String, Arc<Field>>,
    version: SchemaVersion,
) -> Option<(RecordBatch, u64)> {
    if rows.is_empty() {
        return None;
    }
    let mut columns = Columns::new(schema, true);
    let mut origin_size = 1u64;
    let mut start = 0;

    while start < rows.len() {
        match &rows[start] {
            MetricChunkRow::Json(value) => {
                let Value::Object(map) = value else {
                    return None;
                };
                if map.is_empty() {
                    return None;
                }
                for (key, val) in map {
                    if val.is_object() || val.is_array() {
                        return None;
                    }
                    let (builder, key_len) = columns.at(key, start)?;
                    if val.is_null() {
                        builder.append_null()?;
                    } else {
                        builder.append_json(val, 1, version)?;
                    }
                    origin_size += key_len + json_compact_len(val);
                }
                origin_size += 2;
                start += 1;
            }
            MetricChunkRow::Columnar(first) => {
                let env = &first.meta.envelope;
                let env_count = rows[start..]
                    .iter()
                    .take_while(|r| {
                        matches!(r, MetricChunkRow::Columnar(p) if Arc::ptr_eq(&p.meta.envelope, env))
                    })
                    .count();
                for (key, value) in &env.fields {
                    columns
                        .at(key, start)?
                        .0
                        .append_json(value, env_count, version)?;
                }
                origin_size += env_count as u64 * (2 + env.json_fields_len);

                let mut pos = start;
                let env_end = start + env_count;
                while pos < env_end {
                    let MetricChunkRow::Columnar(cur) = &rows[pos] else {
                        unreachable!()
                    };
                    let meta = &cur.meta;
                    let meta_count = rows[pos..env_end]
                        .iter()
                        .take_while(|r| {
                            matches!(r, MetricChunkRow::Columnar(p) if Arc::ptr_eq(&p.meta, meta))
                        })
                        .count();

                    columns
                        .at("metric_name", pos)?
                        .0
                        .append_str_n(&meta.name, meta_count)?;
                    columns
                        .at("metric_description", pos)?
                        .0
                        .append_str_n(&meta.description, meta_count)?;
                    columns
                        .at("metric_unit", pos)?
                        .0
                        .append_str_n(&meta.unit, meta_count)?;
                    columns
                        .at("metric_type", pos)?
                        .0
                        .append_str_n(meta.metric_type, meta_count)?;
                    if let Some((temp, desc)) = meta.temporality {
                        columns.at("aggregation_temporality", pos)?.0.append_i64_n(
                            i64::from(temp),
                            meta_count,
                            version,
                        )?;
                        columns
                            .at("aggregation_temporality_description", pos)?
                            .0
                            .append_str_n(desc, meta_count)?;
                    }
                    if let Some(mono) = meta.is_monotonic {
                        columns
                            .at("is_monotonic", pos)?
                            .0
                            .append_bool_n(mono, meta_count)?;
                    }
                    for (key, value) in &meta.metadata {
                        columns
                            .at(key, pos)?
                            .0
                            .append_json(value, meta_count, version)?;
                    }
                    origin_size += meta_count as u64 * meta.json_fields_len;

                    for (offset, row) in rows[pos..pos + meta_count].iter().enumerate() {
                        let MetricChunkRow::Columnar(point) = row else {
                            unreachable!()
                        };
                        let r = pos + offset;

                        let (b, klen) = columns.at("start_time_unix_nano", r)?;
                        b.append_otel_time_n(&point.start_time, 1)?;
                        origin_size += klen + 2 + point.start_time.len() as u64;

                        let (b, klen) = columns.at("time_unix_nano", r)?;
                        b.append_otel_time_n(&point.time, 1)?;
                        origin_size += klen + 2 + point.time.len() as u64;

                        let (b, klen) = columns.at("data_point_flags", r)?;
                        b.append_u64_n(u64::from(point.flags), 1, version)?;
                        origin_size += klen + u64_json_len(u64::from(point.flags));

                        let (b, klen) = columns.at("data_point_flags_description", r)?;
                        b.append_str_n(point.flags_description, 1)?;
                        origin_size += klen + 2 + point.flags_description.len() as u64;

                        let (b, klen) = columns.at(SERIES_HASH_COLUMN, r)?;
                        b.append_u64_n(point.series_hash, 1, version)?;
                        origin_size += klen + u64_json_len(point.series_hash);

                        for (key, value) in &point.attrs {
                            let (b, klen) = columns.at(key, r)?;
                            b.append_json(value, 1, version)?;
                            origin_size += klen + json_compact_len(value);
                        }

                        match &point.kind {
                            ColumnarMetricKind::Number { value } => {
                                if let Some(val) = value {
                                    let (b, klen) = columns.at("data_point_value", r)?;
                                    match *val {
                                        MetricNumberValue::Float(f) => {
                                            b.append_f64_n(f, 1)?;
                                            origin_size += klen + f64_json_len(f);
                                        }
                                        MetricNumberValue::Int(i) => {
                                            b.append_i64_n(i, 1, version)?;
                                            origin_size += klen + i64_json_len(i);
                                        }
                                        MetricNumberValue::Null => {
                                            b.append_null()?;
                                            origin_size += klen + 4;
                                        }
                                    }
                                }
                            }
                            ColumnarMetricKind::Histogram {
                                count,
                                sum,
                                bucket_counts,
                                explicit_bounds,
                                min,
                                max,
                            } => {
                                let (b, klen) = columns.at("data_point_count", r)?;
                                b.append_u64_n(*count, 1, version)?;
                                origin_size += klen + u64_json_len(*count);

                                if let Some(sum) = *sum {
                                    let (b, klen) = columns.at("data_point_sum", r)?;
                                    b.append_f64_n(sum, 1)?;
                                    origin_size += klen + f64_json_len(sum);
                                }

                                let (b, klen) = columns.at("data_point_bucket_counts", r)?;
                                origin_size += klen + b.append_u64_list(bucket_counts)?;

                                let (b, klen) = columns.at("data_point_explicit_bounds", r)?;
                                origin_size += klen + b.append_f64_list(explicit_bounds)?;

                                if let Some(min) = *min {
                                    let (b, klen) = columns.at("data_point_min", r)?;
                                    b.append_f64_n(min, 1)?;
                                    origin_size += klen + f64_json_len(min);
                                }

                                if let Some(max) = *max {
                                    let (b, klen) = columns.at("data_point_max", r)?;
                                    b.append_f64_n(max, 1)?;
                                    origin_size += klen + f64_json_len(max);
                                }
                            }
                            ColumnarMetricKind::ExpHistogram {
                                count,
                                sum,
                                scale,
                                zero_count,
                                zero_threshold,
                                positive,
                                negative,
                            } => {
                                let (b, klen) = columns.at("data_point_count", r)?;
                                b.append_u64_n(*count, 1, version)?;
                                origin_size += klen + u64_json_len(*count);

                                if let Some(sum) = *sum {
                                    let (b, klen) = columns.at("data_point_sum", r)?;
                                    b.append_f64_n(sum, 1)?;
                                    origin_size += klen + f64_json_len(sum);
                                }

                                let (b, klen) = columns.at("data_point_scale", r)?;
                                b.append_i64_n(i64::from(*scale), 1, version)?;
                                origin_size += klen + i64_json_len(i64::from(*scale));

                                let (b, klen) = columns.at("data_point_zero_count", r)?;
                                b.append_u64_n(*zero_count, 1, version)?;
                                origin_size += klen + u64_json_len(*zero_count);
                                if zero_threshold.is_finite() {
                                    let (b, klen) = columns.at("data_point_zero_threshold", r)?;
                                    b.append_f64_n(*zero_threshold, 1)?;
                                    origin_size += klen + f64_json_len(*zero_threshold);
                                }

                                if let Some((offset, counts)) = positive {
                                    let (b, klen) = columns.at("positive_offset", r)?;
                                    b.append_i64_n(i64::from(*offset), 1, version)?;
                                    origin_size += klen + i64_json_len(i64::from(*offset));

                                    let (b, klen) = columns.at("positive_bucket_count", r)?;
                                    origin_size += klen + b.append_u64_list(counts)?;
                                }

                                if let Some((offset, counts)) = negative {
                                    let (b, klen) = columns.at("negative_offset", r)?;
                                    b.append_i64_n(i64::from(*offset), 1, version)?;
                                    origin_size += klen + i64_json_len(i64::from(*offset));

                                    let (b, klen) = columns.at("negative_bucket_count", r)?;
                                    origin_size += klen + b.append_u64_list(counts)?;
                                }
                            }
                            ColumnarMetricKind::Summary {
                                count,
                                sum,
                                quantiles,
                                values,
                            } => {
                                let (b, klen) = columns.at("data_point_count", r)?;
                                b.append_u64_n(*count, 1, version)?;
                                origin_size += klen + u64_json_len(*count);

                                let (b, klen) = columns.at("data_point_sum", r)?;
                                if let Some(sum) = *sum {
                                    b.append_f64_n(sum, 1)?;
                                    origin_size += klen + f64_json_len(sum);
                                } else {
                                    b.append_null()?;
                                    origin_size += klen + 4;
                                }

                                let (b, klen) =
                                    columns.at("data_point_quantile_values_quantile", r)?;
                                origin_size += klen + b.append_f64_list(quantiles)?;

                                let (b, klen) =
                                    columns.at("data_point_quantile_values_value", r)?;
                                origin_size += klen + b.append_f64_list(values)?;
                            }
                        }

                        match &point.exemplars {
                            ColumnarExemplars::None => {}
                            ColumnarExemplars::Flat(ex) => {
                                let (b, klen) = columns.at("exemplar_time_unix_nano", r)?;
                                b.append_otel_time_n(&ex.time, 1)?;
                                origin_size += klen + 2 + ex.time.len() as u64;

                                let (b, klen) = columns.at("exemplar_span_id", r)?;
                                b.append_id(&ex.span_id)?;
                                origin_size += klen + 2 + 2 * ex.span_id.len() as u64;

                                let (b, klen) = columns.at("exemplar_trace_id", r)?;
                                b.append_id(&ex.trace_id)?;
                                origin_size += klen + 2 + 2 * ex.trace_id.len() as u64;

                                let (b, klen) = columns.at("exemplar_value", r)?;
                                b.append_f64_n(ex.value, 1)?;
                                origin_size += klen + f64_json_len(ex.value);
                            }
                            ColumnarExemplars::Nested(list) => {
                                let (b, klen) = columns.at("exemplars_exemplar_span_id", r)?;
                                origin_size += klen + b.append_exemplar_id_list(list, false)?;

                                let (b, klen) =
                                    columns.at("exemplars_exemplar_time_unix_nano", r)?;
                                origin_size += klen + b.append_exemplar_time_list(list)?;

                                let (b, klen) = columns.at("exemplars_exemplar_trace_id", r)?;
                                origin_size += klen + b.append_exemplar_id_list(list, true)?;

                                let (b, klen) = columns.at("exemplars_exemplar_value", r)?;
                                origin_size += klen + b.append_exemplar_value_list(list)?;
                            }
                        }
                    }
                    pos += meta_count;
                }
                start = env_end;
            }
        }
    }

    let batch = columns.finish(rows.len())?;
    Some((batch, origin_size))
}

fn append_scalar_span_columns<'a>(
    columns: &mut Columns<'a>,
    span: &'a ScalarSpan,
    row: usize,
    count: usize,
    version: SchemaVersion,
) -> Option<u64> {
    let mut per_row_json = 0u64;

    for (key, id) in SPAN_ID_KEYS.into_iter().zip(&span.ids) {
        let (b, klen) = columns.at(key, row)?;
        b.append_id_n(id, count)?;
        per_row_json += klen + 2 + 2 * id.len() as u64;
    }

    let (b, klen) = columns.at("span_trace_state", row)?;
    b.append_str_n(&span.trace_state, count)?;
    per_row_json += klen + string_json_len(&span.trace_state)? as u64;

    let (b, klen) = columns.at("span_flags", row)?;
    b.append_u64_n(u64::from(span.flags), count, version)?;
    per_row_json += klen + u64_json_len(u64::from(span.flags));

    let (b, klen) = columns.at("span_flags_description", row)?;
    b.append_str_n(span.flags_description, count)?;
    per_row_json += klen + 2 + span.flags_description.len() as u64;

    let (b, klen) = columns.at("span_name", row)?;
    b.append_str_n(&span.name, count)?;
    per_row_json += klen + string_json_len(&span.name)? as u64;

    let (b, klen) = columns.at("span_kind", row)?;
    b.append_i64_n(i64::from(span.kind), count, version)?;
    per_row_json += klen + i64_json_len(i64::from(span.kind));

    let (b, klen) = columns.at("span_kind_description", row)?;
    b.append_str_n(span.kind_description, count)?;
    per_row_json += klen + 2 + span.kind_description.len() as u64;

    for (key, time) in SPAN_TIME_KEYS.into_iter().zip(&span.times) {
        let (b, klen) = columns.at(key, row)?;
        b.append_otel_time_n(time, count)?;
        per_row_json += klen + 2 + time.len() as u64;
    }

    let (b, klen) = columns.at("span_start_time_unix_nano_epoch", row)?;
    b.append_u64_n(span.start_epoch, count, version)?;
    per_row_json += klen + u64_json_len(span.start_epoch);

    let (b, klen) = columns.at("span_end_time_unix_nano_epoch", row)?;
    b.append_u64_n(span.end_epoch, count, version)?;
    per_row_json += klen + u64_json_len(span.end_epoch);

    let (b, klen) = columns.at("span_duration_ns", row)?;
    b.append_u64_n(span.duration_ns, count, version)?;
    per_row_json += klen + u64_json_len(span.duration_ns);

    for (key, value) in &span.attrs {
        let (b, klen) = columns.at(key, row)?;
        b.append_json(value, count, version)?;
        per_row_json += klen + json_compact_len(value);
    }

    let (b, klen) = columns.at("span_dropped_attributes_count", row)?;
    b.append_u64_n(u64::from(span.dropped_attributes_count), count, version)?;
    per_row_json += klen + u64_json_len(u64::from(span.dropped_attributes_count));

    let (b, klen) = columns.at("span_dropped_events_count", row)?;
    b.append_u64_n(u64::from(span.dropped_events_count), count, version)?;
    per_row_json += klen + u64_json_len(u64::from(span.dropped_events_count));

    let (b, klen) = columns.at("span_dropped_links_count", row)?;
    b.append_u64_n(u64::from(span.dropped_links_count), count, version)?;
    per_row_json += klen + u64_json_len(u64::from(span.dropped_links_count));

    if let Some((msg, code, desc)) = &span.status {
        let (b, klen) = columns.at("span_status_message", row)?;
        b.append_str_n(msg, count)?;
        per_row_json += klen + string_json_len(msg)? as u64;

        let (b, klen) = columns.at("span_status_code", row)?;
        b.append_i64_n(i64::from(*code), count, version)?;
        per_row_json += klen + i64_json_len(i64::from(*code));

        let (b, klen) = columns.at("span_status_description", row)?;
        b.append_str_n(desc, count)?;
        per_row_json += klen + 2 + desc.len() as u64;
    }

    Some(per_row_json * count as u64)
}

/// Builds a `RecordBatch` and exact compact JSON `origin_size` directly for a
/// chunk of OTLP trace rows (spans, events, links), sharing scope/resource
/// envelopes and parent spans without per-row map cloning, and writing hex IDs
/// directly into Arrow `StringBuilder`s. Returns `None` on any unseen/conflicting
/// column or fallback row, dropping builders cleanly without `finish()`.
#[allow(dead_code)]
pub fn trace_record_batch(
    rows: &[TraceRow],
    schema: &HashMap<String, Arc<Field>>,
    version: SchemaVersion,
) -> Option<(RecordBatch, u64)> {
    if rows.is_empty() {
        return None;
    }
    let mut columns = Columns::new(schema, false);
    let mut origin_size = 1u64;
    let mut start = 0;

    while start < rows.len() {
        let env = rows[start].envelope()?;
        let env_count = rows[start..]
            .iter()
            .take_while(|r| r.envelope().is_some_and(|e| Arc::ptr_eq(e, env)))
            .count();

        for (key, value) in &env.fields {
            columns
                .at(key, start)?
                .0
                .append_json(value, env_count, version)?;
        }
        origin_size += env_count as u64 * (2 + env.json_fields_len);

        let mut pos = start;
        let env_end = start + env_count;
        while pos < env_end {
            match &rows[pos] {
                TraceRow::Span(span) => {
                    origin_size += append_scalar_span_columns(&mut columns, span, pos, 1, version)?;
                    pos += 1;
                }
                TraceRow::Event(first_ev) => {
                    let shared_span = &first_ev.span;
                    let span_count = rows[pos..env_end]
                        .iter()
                        .take_while(|r| match r {
                            TraceRow::Event(e) => Arc::ptr_eq(&e.span, shared_span),
                            TraceRow::Link(l) => Arc::ptr_eq(&l.span, shared_span),
                            _ => false,
                        })
                        .count();
                    origin_size += append_scalar_span_columns(
                        &mut columns,
                        shared_span,
                        pos,
                        span_count,
                        version,
                    )?;
                    for (offset, row) in rows[pos..pos + span_count].iter().enumerate() {
                        let r = pos + offset;
                        match row {
                            TraceRow::Event(ev) => {
                                origin_size += append_event_columns(&mut columns, ev, r, version)?;
                            }
                            TraceRow::Link(lk) => {
                                origin_size += append_link_columns(&mut columns, lk, r, version)?;
                            }
                            _ => unreachable!(),
                        }
                    }
                    pos += span_count;
                }
                TraceRow::Link(first_lk) => {
                    let shared_span = &first_lk.span;
                    let span_count = rows[pos..env_end]
                        .iter()
                        .take_while(|r| match r {
                            TraceRow::Event(e) => Arc::ptr_eq(&e.span, shared_span),
                            TraceRow::Link(l) => Arc::ptr_eq(&l.span, shared_span),
                            _ => false,
                        })
                        .count();
                    origin_size += append_scalar_span_columns(
                        &mut columns,
                        shared_span,
                        pos,
                        span_count,
                        version,
                    )?;
                    for (offset, row) in rows[pos..pos + span_count].iter().enumerate() {
                        let r = pos + offset;
                        match row {
                            TraceRow::Event(ev) => {
                                origin_size += append_event_columns(&mut columns, ev, r, version)?;
                            }
                            TraceRow::Link(lk) => {
                                origin_size += append_link_columns(&mut columns, lk, r, version)?;
                            }
                            _ => unreachable!(),
                        }
                    }
                    pos += span_count;
                }
                TraceRow::Json(_) => return None,
            }
        }
        start = env_end;
    }

    let batch = columns.finish(rows.len())?;
    Some((batch, origin_size))
}

fn append_event_columns<'a>(
    columns: &mut Columns<'a>,
    ev: &'a ScalarSpanEvent,
    row: usize,
    version: SchemaVersion,
) -> Option<u64> {
    let mut json_len = 0u64;

    let (b, klen) = columns.at("event_time_unix_nano", row)?;
    b.append_otel_time_n(&ev.time, 1)?;
    json_len += klen + 2 + ev.time.len() as u64;

    let (b, klen) = columns.at("event_time_unix_nano_epoch", row)?;
    b.append_u64_n(ev.time_epoch, 1, version)?;
    json_len += klen + u64_json_len(ev.time_epoch);

    let (b, klen) = columns.at("event_name", row)?;
    b.append_str_n(&ev.name, 1)?;
    json_len += klen + string_json_len(&ev.name)? as u64;

    let (b, klen) = columns.at("event_duration_ns", row)?;
    b.append_u64_n(ev.duration_ns, 1, version)?;
    json_len += klen + u64_json_len(ev.duration_ns);

    for (key, value) in &ev.attrs {
        let (b, klen) = columns.at(key, row)?;
        b.append_json(value, 1, version)?;
        json_len += klen + json_compact_len(value);
    }

    let (b, klen) = columns.at("event_dropped_attributes_count", row)?;
    b.append_u64_n(u64::from(ev.dropped_attributes_count), 1, version)?;
    json_len += klen + u64_json_len(u64::from(ev.dropped_attributes_count));

    Some(json_len)
}

fn append_link_columns<'a>(
    columns: &mut Columns<'a>,
    lk: &'a ScalarSpanLink,
    row: usize,
    version: SchemaVersion,
) -> Option<u64> {
    let mut json_len = 0u64;

    for (key, id) in LINK_ID_KEYS.into_iter().zip(&lk.ids) {
        let (b, klen) = columns.at(key, row)?;
        b.append_id(id)?;
        json_len += klen + 2 + 2 * id.len() as u64;
    }

    for (key, value) in &lk.attrs {
        let (b, klen) = columns.at(key, row)?;
        b.append_json(value, 1, version)?;
        json_len += klen + json_compact_len(value);
    }

    let (b, klen) = columns.at("link_dropped_attributes_count", row)?;
    b.append_u64_n(u64::from(lk.dropped_attributes_count), 1, version)?;
    json_len += klen + u64_json_len(u64::from(lk.dropped_attributes_count));

    Some(json_len)
}

#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::unwrap_used)]
pub mod test_fixtures {
    use super::*;
    use crate::logs::flatten_logs_into;
    use opentelemetry_proto::tonic::{
        common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value as OtelValue},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
        resource::v1::Resource,
    };
    use parseable_json::flatten::FlattenLimits;

    pub fn attr(key: &str, value: OtelValue) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    pub fn scalar_request() -> Vec<ResourceLogs> {
        let records: Vec<_> = [1, u64::MAX, i64::MAX as u64, 1 << 63]
            .into_iter()
            .enumerate()
            .map(|(i, ns)| LogRecord {
                time_unix_nano: ns,
                observed_time_unix_nano: ns,
                body: Some(AnyValue {
                    value: Some(OtelValue::StringValue("trace\tERRor café CRITICAL".into())),
                }),
                severity_number: if i == 0 { 9 } else { 0 },
                attributes: if i % 2 == 0 {
                    vec![
                        attr("line\n\"", OtelValue::DoubleValue(-0.125)),
                        attr("attempt", OtelValue::IntValue(-7)),
                        attr("binary", OtelValue::BytesValue(vec![255, 10, 34])),
                    ]
                } else {
                    vec![]
                },
                span_id: if i == 1 { vec![] } else { vec![0xaf; 8] },
                trace_id: (0..16).collect(),
                ..Default::default()
            })
            .collect();
        vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    attr("service.name", OtelValue::StringValue("api\r\n".into())),
                    attr("on", OtelValue::BoolValue(true)),
                ],
                ..Default::default()
            }),
            scope_logs: (0..2)
                .map(|i| ScopeLogs {
                    scope: Some(InstrumentationScope {
                        name: format!("lib{i}"),
                        attributes: vec![attr(
                            if i == 0 { "tenant" } else { "region" },
                            OtelValue::IntValue(i),
                        )],
                        ..Default::default()
                    }),
                    log_records: records.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }]
    }

    pub fn log_chunks(req: &[ResourceLogs], limits: ChunkLimits) -> Vec<(Vec<LogRow>, usize)> {
        let mut chunks = vec![];
        let mut sink = LogChunker::new(limits, |rows, bytes| {
            chunks.push((rows, bytes));
            Ok::<_, JsonFlattenError>(())
        });
        flatten_logs_into(
            req,
            &mut FlattenBudget::new(FlattenLimits::DEFAULT),
            &mut sink,
        )
        .unwrap();
        sink.chunks.finish().unwrap();
        chunks
    }

    pub fn metric_request() -> Vec<opentelemetry_proto::tonic::metrics::v1::ResourceMetrics> {
        use opentelemetry_proto::tonic::metrics::v1::{
            Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
            HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
            Summary, SummaryDataPoint, exemplar::Value as ExemplarValue,
            exponential_histogram_data_point::Buckets, metric,
            number_data_point::Value as NumberDataPointValue, summary_data_point::ValueAtQuantile,
        };

        let exemplar_a = Exemplar {
            time_unix_nano: 1_700_000_000_000_000_123,
            span_id: vec![0xab; 8],
            trace_id: (0..16).collect(),
            value: Some(ExemplarValue::AsDouble(3.25)),
            ..Default::default()
        };
        let exemplar_b = Exemplar {
            time_unix_nano: 1_700_000_001_000_000_456,
            span_id: vec![],
            trace_id: vec![0xcd; 16],
            value: Some(ExemplarValue::AsInt(42)),
            ..Default::default()
        };

        let gauge_metric = Metric {
            name: "cpu.usage".into(),
            description: "CPU usage\nratio".into(),
            unit: "1".into(),
            metadata: vec![attr("meta.owner", OtelValue::StringValue("core".into()))],
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![
                    NumberDataPoint {
                        start_time_unix_nano: 1,
                        time_unix_nano: 1_700_000_000_000_000_000,
                        attributes: vec![
                            attr("host", OtelValue::StringValue("node-1".into())),
                            attr("attempt", OtelValue::IntValue(-7)),
                            attr("ratio", OtelValue::DoubleValue(-0.125)),
                            attr("ok", OtelValue::BoolValue(true)),
                            attr("raw", OtelValue::BytesValue(vec![255, 10, 34])),
                            attr("ignored_nan", OtelValue::DoubleValue(f64::NAN)),
                            attr("dup", OtelValue::StringValue("first".into())),
                            attr("dup", OtelValue::StringValue("second".into())),
                        ],
                        value: Some(NumberDataPointValue::AsDouble(42.0)),
                        exemplars: vec![exemplar_a.clone(), exemplar_b.clone()],
                        flags: 0,
                    },
                    NumberDataPoint {
                        start_time_unix_nano: i64::MAX as u64,
                        time_unix_nano: u64::MAX,
                        attributes: vec![],
                        value: Some(NumberDataPointValue::AsDouble(f64::NAN)),
                        exemplars: vec![],
                        flags: 1,
                    },
                    NumberDataPoint {
                        start_time_unix_nano: 1 << 63,
                        time_unix_nano: 1_700_000_002_000_000_000,
                        attributes: vec![attr("host", OtelValue::StringValue("node-2".into()))],
                        value: Some(NumberDataPointValue::AsDouble(-0.0)),
                        exemplars: vec![],
                        flags: 0,
                    },
                    NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_003_000_000_000,
                        attributes: vec![],
                        value: None,
                        exemplars: vec![],
                        flags: 0,
                    },
                ],
            })),
        };

        let sum_metric = Metric {
            name: "http.requests".into(),
            description: "Total requests".into(),
            unit: "{req}".into(),
            data: Some(metric::Data::Sum(Sum {
                aggregation_temporality: 2,
                is_monotonic: true,
                data_points: vec![
                    NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_004_000_000_000,
                        attributes: vec![attr("method", OtelValue::StringValue("GET".into()))],
                        value: Some(NumberDataPointValue::AsInt(42)),
                        exemplars: vec![exemplar_a.clone()],
                        flags: 0,
                    },
                    NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_005_000_000_000,
                        attributes: vec![attr("method", OtelValue::StringValue("POST".into()))],
                        value: Some(NumberDataPointValue::AsInt(-9)),
                        exemplars: vec![],
                        flags: 0,
                    },
                ],
            })),
            ..Default::default()
        };

        let hist_metric = Metric {
            name: "http.latency".into(),
            description: "Latency".into(),
            unit: "ms".into(),
            data: Some(metric::Data::Histogram(Histogram {
                aggregation_temporality: 1,
                data_points: vec![HistogramDataPoint {
                    start_time_unix_nano: 1_700_000_000_000_000_000,
                    time_unix_nano: 1_700_000_006_000_000_000,
                    attributes: vec![attr("route", OtelValue::StringValue("/api".into()))],
                    count: 5,
                    sum: Some(12.5),
                    bucket_counts: vec![1, 3, 1],
                    explicit_bounds: vec![0.5, 5.0, f64::INFINITY],
                    exemplars: vec![exemplar_b],
                    flags: 0,
                    min: Some(0.25),
                    max: Some(8.75),
                }],
            })),
            ..Default::default()
        };

        let exp_hist_metric = Metric {
            name: "rpc.size".into(),
            description: "RPC payload size".into(),
            unit: "By".into(),
            data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                aggregation_temporality: 2,
                data_points: vec![ExponentialHistogramDataPoint {
                    start_time_unix_nano: 1_700_000_000_000_000_000,
                    time_unix_nano: 1_700_000_007_000_000_000,
                    attributes: vec![],
                    count: 4,
                    sum: Some(100.5),
                    scale: -1,
                    zero_count: 1,
                    positive: Some(Buckets {
                        offset: 2,
                        bucket_counts: vec![1, 2],
                    }),
                    negative: Some(Buckets {
                        offset: -3,
                        bucket_counts: vec![1],
                    }),
                    flags: 1,
                    exemplars: vec![],
                    min: None,
                    max: None,
                    zero_threshold: 0.125,
                }],
            })),
            ..Default::default()
        };

        let summary_metric = Metric {
            name: "gc.pause".into(),
            description: "GC pause".into(),
            unit: "s".into(),
            data: Some(metric::Data::Summary(Summary {
                data_points: vec![SummaryDataPoint {
                    start_time_unix_nano: 1_700_000_000_000_000_000,
                    time_unix_nano: 1_700_000_008_000_000_000,
                    attributes: vec![],
                    count: 10,
                    sum: 1.5,
                    quantile_values: vec![
                        ValueAtQuantile {
                            quantile: 0.5,
                            value: 0.1,
                        },
                        ValueAtQuantile {
                            quantile: 0.99,
                            value: f64::NAN,
                        },
                    ],
                    flags: 0,
                }],
            })),
            ..Default::default()
        };

        let no_points_metric = Metric {
            name: "empty.counter".into(),
            description: "No points".into(),
            unit: "1".into(),
            data: Some(metric::Data::Sum(Sum {
                aggregation_temporality: 2,
                is_monotonic: false,
                data_points: vec![],
            })),
            ..Default::default()
        };

        let no_data_metric = Metric {
            name: "no.data".into(),
            data: None,
            ..Default::default()
        };

        vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![
                    attr("service.name", OtelValue::StringValue("checkout".into())),
                    attr("service.namespace", OtelValue::StringValue("prod".into())),
                    attr(
                        "service.instance.id",
                        OtelValue::StringValue("pod-1".into()),
                    ),
                    attr("env", OtelValue::StringValue("us-west\r\n".into())),
                ],
                dropped_attributes_count: 1,
                ..Default::default()
            }),
            schema_url: "https://opentelemetry.io/schemas/1.24.0".into(),
            scope_metrics: vec![
                ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "meter0".into(),
                        version: "1.0".into(),
                        attributes: vec![attr("tenant", OtelValue::IntValue(1))],
                        dropped_attributes_count: 0,
                    }),
                    schema_url: "https://opentelemetry.io/schemas/1.24.0".into(),
                    metrics: vec![gauge_metric, sum_metric, no_data_metric],
                },
                ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "meter1".into(),
                        version: "2.0".into(),
                        attributes: vec![attr("region", OtelValue::StringValue("eu".into()))],
                        dropped_attributes_count: 2,
                    }),
                    schema_url: "".into(),
                    metrics: vec![
                        hist_metric,
                        exp_hist_metric,
                        summary_metric,
                        no_points_metric,
                    ],
                },
            ],
        }]
    }

    pub fn metric_chunks(
        req: &[opentelemetry_proto::tonic::metrics::v1::ResourceMetrics],
        flatten_exemplars: bool,
        limits: ChunkLimits,
    ) -> (Vec<(Vec<MetricChunkRow>, usize)>, Staged) {
        let mut chunks = vec![];
        let mut sink = MetricChunker::new(limits, |rows, bytes| {
            chunks.push((rows, bytes));
            Ok::<_, JsonFlattenError>(())
        });
        crate::metrics::flatten_metrics_into(req, flatten_exemplars, &mut sink).unwrap();
        sink.chunks.finish().unwrap();
        let staged = sink.chunks.staged();
        (chunks, staged)
    }

    pub fn trace_request() -> Vec<opentelemetry_proto::tonic::trace::v1::ResourceSpans> {
        use opentelemetry_proto::tonic::trace::v1::{
            ResourceSpans, ScopeSpans, Span, Status, span::Event, span::Link,
        };

        let bare_spans = vec![
            Span {
                trace_id: (0..16).collect(),
                span_id: vec![0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef],
                parent_span_id: vec![],
                trace_state: "vendor=1".into(),
                flags: 256,
                name: "GET /items\n\"quoted\"".into(),
                kind: 2,
                start_time_unix_nano: 1_700_000_000_000_000_000,
                end_time_unix_nano: 1_700_000_000_500_000_000,
                attributes: vec![
                    attr("http.method", OtelValue::StringValue("GET".into())),
                    attr("http.status", OtelValue::IntValue(200)),
                    attr("latency.ratio", OtelValue::DoubleValue(0.125)),
                    attr("cached", OtelValue::BoolValue(false)),
                    attr("raw", OtelValue::BytesValue(vec![0xff, b'\n', b'"'])),
                    attr("skip_nan", OtelValue::DoubleValue(f64::NAN)),
                    attr("dup", OtelValue::StringValue("old".into())),
                    attr("dup", OtelValue::StringValue("new".into())),
                ],
                dropped_attributes_count: 1,
                dropped_events_count: 0,
                dropped_links_count: 0,
                status: Some(Status {
                    message: "all good".into(),
                    code: 1,
                }),
                ..Default::default()
            },
            Span {
                trace_id: vec![0xff; 16],
                span_id: vec![0xaa; 8],
                parent_span_id: vec![0xbb; 8],
                trace_state: "".into(),
                flags: 0,
                name: "bare-no-status".into(),
                kind: 3,
                start_time_unix_nano: 1,
                end_time_unix_nano: i64::MAX as u64,
                attributes: vec![],
                status: None,
                ..Default::default()
            },
        ];

        let rich_span = Span {
            trace_id: (16..32).collect(),
            span_id: vec![0x10; 8],
            parent_span_id: vec![0x20; 8],
            trace_state: "k=v".into(),
            flags: 512,
            name: "checkout.process".into(),
            kind: 1,
            start_time_unix_nano: 1_700_000_001_000_000_000,
            end_time_unix_nano: 1_700_000_002_000_000_000,
            attributes: vec![attr("order.id", OtelValue::StringValue("ord-9".into()))],
            dropped_attributes_count: 0,
            dropped_events_count: 1,
            dropped_links_count: 2,
            status: Some(Status {
                message: "timeout".into(),
                code: 2,
            }),
            events: vec![
                Event {
                    time_unix_nano: 1_700_000_001_250_000_000,
                    name: "db.query".into(),
                    attributes: vec![
                        attr("rows", OtelValue::IntValue(12)),
                        attr("table", OtelValue::StringValue("orders".into())),
                    ],
                    dropped_attributes_count: 1,
                },
                Event {
                    time_unix_nano: 1_700_000_001_750_000_000,
                    name: "cache.miss".into(),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                },
            ],
            links: vec![
                Link {
                    trace_id: vec![0xde; 16],
                    span_id: vec![0xad; 8],
                    attributes: vec![attr("reason", OtelValue::StringValue("retry".into()))],
                    dropped_attributes_count: 3,
                    ..Default::default()
                },
                Link {
                    trace_id: vec![],
                    span_id: vec![],
                    attributes: vec![],
                    dropped_attributes_count: 0,
                    ..Default::default()
                },
            ],
        };

        vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    attr("service.name", OtelValue::StringValue("api\r\n".into())),
                    attr("on", OtelValue::BoolValue(true)),
                ],
                dropped_attributes_count: 2,
                ..Default::default()
            }),
            schema_url: "https://opentelemetry.io/schemas/1.24.0".into(),
            scope_spans: vec![
                ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "tracer0".into(),
                        version: "0.1".into(),
                        attributes: vec![attr("tenant", OtelValue::IntValue(0))],
                        dropped_attributes_count: 1,
                    }),
                    schema_url: "scope-0".into(),
                    spans: bare_spans,
                },
                ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "tracer1".into(),
                        version: "0.2".into(),
                        attributes: vec![attr("region", OtelValue::StringValue("ap".into()))],
                        dropped_attributes_count: 0,
                    }),
                    schema_url: "scope-1".into(),
                    spans: vec![rich_span],
                },
            ],
        }]
    }

    pub fn trace_chunks(
        req: &[opentelemetry_proto::tonic::trace::v1::ResourceSpans],
        limits: ChunkLimits,
    ) -> (Vec<(Vec<TraceRow>, usize)>, Staged) {
        let mut chunks = vec![];
        let mut sink = TraceChunker::new(limits, |rows, bytes| {
            chunks.push((rows, bytes));
            Ok::<_, JsonFlattenError>(())
        });
        crate::traces::flatten_traces_into(req, &mut sink).unwrap();
        sink.chunks.finish().unwrap();
        let staged = sink.chunks.staged();
        (chunks, staged)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::*;
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    use crate::logs::flatten_logs_into;
    use opentelemetry_proto::tonic::{
        common::v1::{AnyValue, any_value::Value as OtelValue},
        logs::v1::{ResourceLogs, ScopeLogs},
        resource::v1::Resource,
    };
    use parseable_json::flatten::FlattenLimits;

    #[test]
    fn hex_ids_match_lowercase_encoding_and_arrow_offsets() {
        let bytes: Vec<u8> = (0..=255).collect();
        let mut column = ColumnBuilder::Text(StringBuilder::new());
        let mut expected = vec![];
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 32, 33, 256] {
            let id = &bytes[..len];
            column.append_id(id).expect("single ID");
            expected.push(Some(hex::encode(id)));
            column.append_null().expect("null ID");
            expected.push(None);
            for count in [0, 1, 3] {
                column.append_id_n(id, count).expect("repeated ID");
                expected.extend(std::iter::repeat_n(Some(hex::encode(id)), count));
            }
        }
        let ColumnBuilder::Text(mut builder) = column else {
            unreachable!()
        };
        assert_eq!(builder.finish(), arrow_array::StringArray::from(expected));
    }

    /// Scopes of different fields, and records whose keys come and go and change
    /// order, so that column predictions miss as well as hit.
    fn irregular_logs() -> Vec<ResourceLogs> {
        let mut req = scalar_request();
        for scope in &mut req[0].scope_logs {
            let mut records = vec![scope.log_records.clone(); 3].concat();
            records[1].body = None;
            records[2].attributes.reverse();
            records[4].time_unix_nano = 0;
            records[5].trace_id.clear();
            records[6].attributes.remove(0);
            scope.log_records = records;
        }
        req[0].scope_logs[1].log_records[7]
            .attributes
            .push(attr("late", OtelValue::StringValue("only here".into())));
        // A run of a single row between longer ones.
        let mut single = req[0].scope_logs[0].clone();
        single.log_records.truncate(1);
        req[0].scope_logs.insert(1, single);
        req
    }

    fn one_log_chunk(req: &[ResourceLogs]) -> Vec<LogRow> {
        let mut chunks = log_chunks(req, CHUNK_LIMITS);
        assert_eq!(chunks.len(), 1);
        chunks.remove(0).0
    }

    /// The type of every key, with one of the two times as a timestamp.
    fn log_schema(req: &[ResourceLogs]) -> HashMap<String, Arc<Field>> {
        let mut schema = HashMap::new();
        for row in one_log_chunk(req) {
            for (key, value) in object(row.into_json()) {
                let data_type = match &value {
                    _ if key == "time_unix_nano" => {
                        DataType::Timestamp(TimeUnit::Millisecond, None)
                    }
                    Value::String(_) => DataType::Utf8,
                    Value::Bool(_) => DataType::Boolean,
                    Value::Number(n) if n.is_f64() => DataType::Float64,
                    Value::Number(_) => DataType::Int64,
                    other => panic!("unexpected value of {key}: {other}"),
                };
                let field = Arc::new(Field::new(&key, data_type, true));
                schema.insert(key, field);
            }
        }
        schema
    }

    #[test]
    fn log_batch_matches_the_replayed_rows() {
        use arrow_array::Array;
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, Int64Type, TimestampMillisecondType};

        let req = irregular_logs();
        let schema = log_schema(&req);
        let rows = one_log_chunk(&req);
        assert!(rows.iter().all(|r| matches!(r, LogRow::Scalar(_))));
        let (batch, origin_size) =
            log_record_batch(&rows, &schema, SchemaVersion::V1).expect("all fields known");
        let replay: Vec<_> = rows.into_iter().map(LogRow::into_json).collect();

        assert_eq!(
            origin_size,
            serde_json::to_vec(&replay).unwrap().len() as u64
        );
        assert_eq!(batch.num_rows(), replay.len());
        let mut names: Vec<_> = schema.keys().collect();
        names.sort_unstable();
        let batch_schema = batch.schema();
        assert!(batch_schema.fields().iter().map(|f| f.name()).eq(names));
        for (field, column) in batch_schema.fields().iter().zip(batch.columns()) {
            for (i, row) in replay.iter().enumerate() {
                let name = field.name();
                let expected = row.get(name);
                let actual = (!column.is_null(i)).then(|| match field.data_type() {
                    DataType::Utf8 => json!(column.as_string::<i32>().value(i)),
                    DataType::Boolean => json!(column.as_boolean().value(i)),
                    DataType::Float64 => json!(column.as_primitive::<Float64Type>().value(i)),
                    DataType::Int64 => json!(column.as_primitive::<Int64Type>().value(i)),
                    _ => json!(column.as_primitive::<TimestampMillisecondType>().value(i)),
                });
                let expected = if name == "time_unix_nano" {
                    let text = expected
                        .and_then(Value::as_str)
                        .expect("a time in every row");
                    let time = crate::timestamp::parse_compatible_timestamp(text).unwrap();
                    Some(json!(time.timestamp_millis()))
                } else {
                    expected.cloned()
                };
                assert_eq!(actual, expected, "{name} of row {i}");
            }
        }
    }

    #[test]
    fn log_batch_falls_back_on_any_unknown_or_conflicting_column() {
        let req = irregular_logs();
        let schema = log_schema(&req);
        let mut rows = one_log_chunk(&req);
        for (key, field) in &schema {
            let mut changed = schema.clone();
            changed.remove(key);
            assert!(
                log_record_batch(&rows, &changed, SchemaVersion::V1).is_none(),
                "{key} is unknown"
            );
            let conflict = match field.data_type() {
                DataType::Boolean => DataType::Int64,
                _ => DataType::Boolean,
            };
            for field in [
                Field::new(key, conflict, true),
                Field::new(key, field.data_type().clone(), false),
            ] {
                changed.insert(key.clone(), Arc::new(field));
                assert!(
                    log_record_batch(&rows, &changed, SchemaVersion::V1).is_none(),
                    "{key} conflicts"
                );
            }
        }
        rows.push(LogRow::Json(json!({"body": "late"})));
        assert!(log_record_batch(&rows, &schema, SchemaVersion::V1).is_none());
    }

    #[test]
    fn zero_log_timestamps_survive_replay_at_the_captured_instant() {
        let mut req = scalar_request();
        let record = &mut req[0].scope_logs[0].log_records[0];
        record.time_unix_nano = 0;
        record.observed_time_unix_nano = 0;
        let (rows, bytes) = log_chunks(&req, CHUNK_LIMITS).pop().unwrap();
        let LogRow::Scalar(log) = &rows[0] else {
            panic!("expected a scalar log")
        };
        let times: Vec<_> = log.times.iter().map(|t| t.text().into_owned()).collect();
        let replay: Vec<_> = rows.into_iter().map(LogRow::into_json).collect();
        for (key, timestamp) in TIME_KEYS.into_iter().zip(times) {
            assert_eq!(replay[0][key], timestamp);
        }
        assert_eq!(
            bytes,
            replay
                .iter()
                .map(|r| row_bytes(r.as_object().unwrap()))
                .sum::<usize>()
        );
    }

    #[test]
    fn a_late_log_fallback_replays_the_whole_chunk() {
        use opentelemetry_proto::tonic::common::v1::KeyValueList;
        for (body, attrs) in [
            (
                Some(OtelValue::StringValue(" {\"message\":{\"k\":42}}".into())),
                vec![],
            ),
            (
                Some(OtelValue::BytesValue(br#"{"message":{"k":42}}"#.to_vec())),
                vec![],
            ),
            (
                Some(OtelValue::KvlistValue(KeyValueList::default())),
                vec![],
            ),
            (
                None,
                vec![attr(
                    "nested",
                    OtelValue::KvlistValue(KeyValueList {
                        values: vec![attr("k", OtelValue::StringValue("v".into()))],
                    }),
                )],
            ),
            (
                None,
                vec![attr(
                    "scope_name",
                    OtelValue::StringValue("override".into()),
                )],
            ),
        ] {
            let mut req = scalar_request();
            let last = req[0]
                .scope_logs
                .last_mut()
                .unwrap()
                .log_records
                .last_mut()
                .unwrap();
            last.body = body.map(|v| AnyValue { value: Some(v) });
            last.attributes = attrs;
            let mut expected = vec![];
            flatten_logs_into(
                &req,
                &mut FlattenBudget::new(FlattenLimits::DEFAULT),
                &mut expected,
            )
            .unwrap();
            let (rows, bytes) = log_chunks(&req, CHUNK_LIMITS).pop().unwrap();
            assert!(matches!(rows.first(), Some(LogRow::Scalar(_))));
            assert!(matches!(rows.last(), Some(LogRow::Json(_))));
            assert_eq!(
                bytes,
                expected
                    .iter()
                    .map(|v| row_bytes(v.as_object().unwrap()))
                    .sum::<usize>()
            );
            let replay: Vec<_> = rows.into_iter().map(LogRow::into_json).collect();
            assert_eq!(
                serde_json::to_vec(&replay).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[test]
    fn value_is_72_bytes() {
        assert_eq!(VALUE_BYTES, 72);
    }

    #[test]
    fn chunks_are_cut_by_rows_and_by_bytes() {
        let mut chunks: Vec<usize> = Vec::new();
        let mut chunker = Chunker::new(
            ChunkLimits {
                rows: 3,
                bytes: usize::MAX,
            },
            |rows, _| {
                chunks.push(rows.len());
                Ok::<_, JsonFlattenError>(())
            },
        );
        for i in 0..7 {
            chunker.row(object(json!({ "i": i }))).unwrap();
            chunker.record_end();
        }
        chunker.finish().unwrap();
        let staged = chunker.staged();
        drop(chunker);
        assert_eq!(chunks, [3, 3, 1]);
        assert_eq!(staged.rows, 7);
        assert_eq!(staged.records, 7);
        assert_eq!(staged.chunks, 3);

        let row = object(json!({ "a": "x" }));
        let one = row_bytes(&row);
        let mut chunks: Vec<usize> = Vec::new();
        let mut chunker = Chunker::new(
            ChunkLimits {
                rows: usize::MAX,
                bytes: 2 * one,
            },
            |rows, _| {
                chunks.push(rows.len());
                Ok::<_, JsonFlattenError>(())
            },
        );
        for _ in 0..5 {
            chunker.row(row.clone()).unwrap();
        }
        chunker.finish().unwrap();
        drop(chunker);
        assert_eq!(chunks, [2, 2, 1]);
    }

    #[test]
    fn a_record_counts_once_all_its_rows_are_passed_on() {
        let mut fail_at = 2;
        let mut chunker = Chunker::new(
            ChunkLimits {
                rows: 2,
                bytes: usize::MAX,
            },
            |_, _| {
                fail_at -= 1;
                if fail_at == 0 {
                    Err(JsonFlattenError::CannotFlatten)
                } else {
                    Ok(())
                }
            },
        );
        // Record 1: rows 1-3 (second chunk fails); record 0: row 0
        chunker.point(object(json!({ "r": 0 }))).unwrap();
        chunker.record_end();
        chunker.point(object(json!({ "r": 1 }))).unwrap();
        assert_eq!(chunker.staged().records, 1);
        assert_eq!(chunker.staged().points, 2);
        chunker.point(object(json!({ "r": 2 }))).unwrap();
        assert!(chunker.point(object(json!({ "r": 3 }))).is_err());
        assert_eq!(chunker.staged().records, 1);
        assert_eq!(chunker.staged().points, 2);
        assert_eq!(chunker.staged().rows, 2);
    }

    #[test]
    fn records_without_rows_count_when_finished() {
        let mut chunker = Chunker::new(CHUNK_LIMITS, |_, _| Ok::<_, JsonFlattenError>(()));
        chunker.record_end();
        chunker.finish().unwrap();
        let staged = chunker.staged();
        assert_eq!(staged.records, 1);
        assert_eq!(staged.chunks, 0);
    }

    #[test]
    fn row_bytes_counts_the_column_table_of_arrays_of_objects() {
        let objects: Vec<Value> = (0..100).map(|i| json!({ format!("k{i}"): 1 })).collect();
        let row = object(json!({ "exemplars": objects }));
        // 100 distinct keys x 100 elements
        assert!(row_bytes(&row) > 100 * 100 * VALUE_BYTES);
        let same: Vec<Value> = (0..100).map(|_| json!({ "k": 1 })).collect();
        let row = object(json!({ "exemplars": same }));
        assert!(row_bytes(&row) < 100 * 3 * ENTRY_BYTES);
    }

    #[test]
    fn format_epoch_nano_buf_matches_convert_epoch_nano_to_timestamp() {
        for ns in [
            1i64,
            -1,
            i64::MAX,
            i64::MIN,
            1_000_000_000,
            1_700_000_000_123_456_789,
            -86_400_000_000_000,
        ] {
            let mut buf = [0u8; TIMESTAMP_LEN];
            assert_eq!(
                format_epoch_nano_buf(ns, &mut buf),
                convert_epoch_nano_to_timestamp(ns)
            );
        }
    }

    #[test]
    fn bloodcracker_sparse_worker_gauge_keeps_nulls_and_series_across_fallbacks() {
        use arrow_array::{Float64Array, StringArray, UInt64Array};
        use opentelemetry_proto::tonic::metrics::v1::{
            Gauge, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point::Value::{AsDouble, AsInt},
        };

        let point = |worker: Option<&str>, time, flags, value, fallback: bool| {
            let mut attributes: Vec<_> = worker
                .into_iter()
                .map(|id| attr("worker_id", OtelValue::StringValue(id.into())))
                .collect();
            if fallback {
                // A collision with the scope forces only this point through JSON.
                attributes.push(attr(
                    "scope_schema_url",
                    OtelValue::StringValue("ignored".into()),
                ));
            }
            NumberDataPoint {
                attributes,
                // Zero start times are regenerated from the clock on every flatten.
                start_time_unix_nano: 1,
                time_unix_nano: time,
                flags,
                value,
                ..Default::default()
            }
        };
        let gauge = Gauge {
            data_points: vec![
                point(Some("alpha"), 1, 0, Some(AsInt(0)), false),
                point(Some("beta"), 2, 0, Some(AsInt(7)), true),
                point(Some("alpha"), 3, 1, None, false),
                point(None, 4, 0, Some(AsDouble(f64::NAN)), false),
                point(Some("alpha"), 5, 0, Some(AsInt(9)), true),
            ],
        };
        let req = [ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "worker_rate".into(),
                    data: Some(metric::Data::Gauge(gauge)),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let (chunks, staged) = metric_chunks(&req, false, CHUNK_LIMITS);
        assert_eq!(staged.points, 5);
        assert_eq!(chunks.len(), 1);
        let (rows, _) = chunks.into_iter().next().unwrap();
        use MetricChunkRow::{Columnar, Json};
        assert!(matches!(
            rows.as_slice(),
            [Columnar(_), Json(_), Columnar(_), Columnar(_), Json(_)]
        ));

        let mut schema = HashMap::new();
        for key in [
            "resource_schema_url",
            "scope_schema_url",
            "metric_name",
            "metric_description",
            "metric_unit",
            "metric_type",
            "start_time_unix_nano",
            "time_unix_nano",
            "data_point_flags_description",
            "data_point_flags",
            "data_point_value",
            "worker_id",
            SERIES_HASH_COLUMN,
        ] {
            let ty = match key {
                SERIES_HASH_COLUMN => DataType::UInt64,
                "data_point_value" | "data_point_flags" => DataType::Float64,
                _ => DataType::Utf8,
            };
            schema.insert(key.to_owned(), Arc::new(Field::new(key, ty, true)));
        }
        let (batch, _) = metric_record_batch(&rows, &schema, SchemaVersion::V1).unwrap();
        let column = |key: &str| batch.column_by_name(key).unwrap().as_any();
        let values = column("data_point_value")
            .downcast_ref::<Float64Array>()
            .unwrap();
        let workers = column("worker_id").downcast_ref::<StringArray>().unwrap();
        let flags = column("data_point_flags")
            .downcast_ref::<Float64Array>()
            .unwrap();
        let hashes = column(SERIES_HASH_COLUMN)
            .downcast_ref::<UInt64Array>()
            .unwrap();
        assert_eq!(
            values.iter().collect::<Vec<_>>(),
            [Some(0.), Some(7.), None, None, Some(9.)]
        );
        assert_eq!(
            workers.iter().collect::<Vec<_>>(),
            [
                Some("alpha"),
                Some("beta"),
                Some("alpha"),
                None,
                Some("alpha")
            ]
        );
        assert_eq!(
            flags.iter().collect::<Vec<_>>(),
            [Some(0.), Some(0.), Some(1.), Some(0.), Some(0.)]
        );
        let ids: Vec<_> = hashes.iter().map(Option::unwrap).collect();
        assert_eq!(ids[0], ids[2]);
        assert_eq!(ids[0], ids[4]);
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);

        // Both map to Arrow nulls, but replay must retain absent vs explicit null.
        let replay: Vec<_> = rows.into_iter().map(MetricChunkRow::into_json).collect();
        assert!(replay[2].get("data_point_value").is_none());
        assert_eq!(
            replay[2]["data_point_flags_description"],
            "NO_RECORDED_VALUE_MASK"
        );
        assert_eq!(replay[3].get("data_point_value"), Some(&Value::Null));
        assert!(replay[3].get("worker_id").is_none());
        for (row, id) in replay.iter().zip(ids) {
            assert_eq!(row[SERIES_HASH_COLUMN], id);
            assert_eq!(row["scope_schema_url"], "");
        }

        // Replaying a flush must charge exactly one JSON array, including sparse
        // fields, even if the chunk begins or ends on a fallback point.
        for limit in 1..replay.len() {
            let (parts, totals) = metric_chunks(
                &req,
                false,
                ChunkLimits {
                    rows: limit,
                    ..CHUNK_LIMITS
                },
            );
            assert_eq!(parts.len(), replay.len().div_ceil(limit));
            assert_eq!(
                totals,
                Staged {
                    chunks: parts.len() as u64,
                    rows: 5,
                    records: 1,
                    points: 5
                }
            );
            if limit == 2 {
                // The memory budget is distinct from serialized origin_size.
                let budget = parts[0].1;
                for (bytes, first_len) in [(budget, 2), (budget + 1, 3)] {
                    let (cut, _) = metric_chunks(
                        &req,
                        false,
                        ChunkLimits {
                            bytes,
                            ..CHUNK_LIMITS
                        },
                    );
                    assert_eq!(cut[0].0.len(), first_len);
                }
            }
            for (index, ((part, _), expected)) in
                parts.into_iter().zip(replay.chunks(limit)).enumerate()
            {
                let (split, size) = metric_record_batch(&part, &schema, SchemaVersion::V1).unwrap();
                assert_eq!(split.num_rows(), expected.len());
                assert_eq!(size, serde_json::to_vec(expected).unwrap().len() as u64);
                let original = batch.slice(index * limit, expected.len());
                for (field, values) in original.schema().fields().iter().zip(original.columns()) {
                    match split.column_by_name(field.name()) {
                        Some(actual) => assert_eq!(actual.as_ref(), values.as_ref()),
                        None => assert_eq!(values.null_count(), expected.len(), "{}", field.name()),
                    }
                }
                assert_eq!(
                    part.into_iter()
                        .map(MetricChunkRow::into_json)
                        .collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn metric_zero_timestamps_and_complex_fallbacks_preserve_parity() {
        use crate::metrics::flatten_metrics_into;
        use opentelemetry_proto::tonic::common::v1::{ArrayValue, KeyValueList};
        use opentelemetry_proto::tonic::metrics::v1::{
            Exemplar, Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint,
            ResourceMetrics, ScopeMetrics, Summary, SummaryDataPoint,
            exemplar::Value as ExemplarValue, metric,
            number_data_point::Value as NumberDataPointValue,
        };

        // Zero timestamps survive replay at the captured instant and match target_info
        let zero_req = vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![attr(
                    "service.name",
                    OtelValue::StringValue("zero-svc".into()),
                )],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "zero.ts".into(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint {
                            start_time_unix_nano: 0,
                            time_unix_nano: 0,
                            value: Some(NumberDataPointValue::AsDouble(1.0)),
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let (mut chunks, staged) = metric_chunks(&zero_req, false, CHUNK_LIMITS);
        assert_eq!(staged.points, 1);
        assert_eq!(staged.rows, 2); // 1 point + 1 target_info
        assert_eq!(staged.records, 1);
        let (rows, bytes) = chunks.pop().unwrap();
        let MetricChunkRow::Columnar(point) = &rows[0] else {
            panic!("expected columnar metric point");
        };
        let captured_time = point.time.text().into_owned();
        let replay: Vec<_> = rows.into_iter().map(MetricChunkRow::into_json).collect();
        assert_eq!(replay[0]["time_unix_nano"], captured_time);
        assert_eq!(replay[1]["metric_name"], "target_info");
        assert_eq!(replay[1]["time_unix_nano"], captured_time);
        assert_eq!(
            bytes,
            replay
                .iter()
                .map(|r| row_bytes(r.as_object().unwrap()))
                .sum::<usize>()
        );

        // Complex shapes fall back cleanly per point and replay byte-identically
        for extra_metric in [
            // Nested Kvlist attribute
            Metric {
                name: "kv.metric".into(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        attributes: vec![attr(
                            "nested",
                            OtelValue::KvlistValue(KeyValueList {
                                values: vec![attr("k", OtelValue::StringValue("v".into()))],
                            }),
                        )],
                        value: Some(NumberDataPointValue::AsDouble(1.0)),
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
            // ArrayValue attribute
            Metric {
                name: "arr.metric".into(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        attributes: vec![attr(
                            "arr",
                            OtelValue::ArrayValue(ArrayValue {
                                values: vec![AnyValue {
                                    value: Some(OtelValue::IntValue(7)),
                                }],
                            }),
                        )],
                        value: Some(NumberDataPointValue::AsDouble(1.0)),
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
            // Exemplar with filtered_attributes
            Metric {
                name: "ex.metric".into(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        value: Some(NumberDataPointValue::AsDouble(1.0)),
                        exemplars: vec![Exemplar {
                            time_unix_nano: 1_700_000_010_000_000_000,
                            span_id: vec![1; 8],
                            trace_id: vec![2; 16],
                            filtered_attributes: vec![attr(
                                "trace.tag",
                                OtelValue::StringValue("yes".into()),
                            )],
                            value: Some(ExemplarValue::AsDouble(2.0)),
                        }],
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
            // Attribute colliding with Prometheus job label
            Metric {
                name: "job.collide".into(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        attributes: vec![attr(
                            "job",
                            OtelValue::StringValue("must-not-win".into()),
                        )],
                        value: Some(NumberDataPointValue::AsDouble(1.0)),
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
            // Summary with empty quantile_values
            Metric {
                name: "empty.summary".into(),
                data: Some(metric::Data::Summary(Summary {
                    data_points: vec![SummaryDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        count: 1,
                        sum: 2.0,
                        quantile_values: vec![],
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
            // Histogram with empty bucket_counts (triggers List(Null) conflict fallback)
            Metric {
                name: "empty.hist".into(),
                data: Some(metric::Data::Histogram(Histogram {
                    aggregation_temporality: 2,
                    data_points: vec![HistogramDataPoint {
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        time_unix_nano: 1_700_000_010_000_000_000,
                        count: 0,
                        bucket_counts: vec![],
                        explicit_bounds: vec![],
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            },
        ] {
            let mut req = metric_request();
            req[0].scope_metrics[0].metrics.push(extra_metric);
            let mut expected = vec![];
            flatten_metrics_into(&req, false, &mut expected).unwrap();
            let (mut chunks, _) = metric_chunks(&req, false, CHUNK_LIMITS);
            let (rows, bytes) = chunks.pop().unwrap();
            assert_eq!(
                bytes,
                expected
                    .iter()
                    .map(|v| row_bytes(v.as_object().unwrap()))
                    .sum::<usize>()
            );
            let replay: Vec<_> = rows.into_iter().map(MetricChunkRow::into_json).collect();
            assert_eq!(
                serde_json::to_vec(&replay).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }

        // Empty bucket_counts alone in a chunk must return None from metric_record_batch
        let empty_hist_req = vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "empty.hist".into(),
                    data: Some(metric::Data::Histogram(Histogram {
                        aggregation_temporality: 2,
                        data_points: vec![HistogramDataPoint {
                            start_time_unix_nano: 1_700_000_000_000_000_000,
                            time_unix_nano: 1_700_000_010_000_000_000,
                            count: 0,
                            bucket_counts: vec![],
                            explicit_bounds: vec![],
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let (mut chunks, _) = metric_chunks(&empty_hist_req, false, CHUNK_LIMITS);
        let (rows, _) = chunks.pop().unwrap();
        let mut hist_schema = HashMap::new();
        for f in [
            Field::new("metric_name", DataType::Utf8, true),
            Field::new("metric_description", DataType::Utf8, true),
            Field::new("metric_unit", DataType::Utf8, true),
            Field::new("metric_type", DataType::Utf8, true),
            Field::new("aggregation_temporality", DataType::Float64, true),
            Field::new("aggregation_temporality_description", DataType::Utf8, true),
            Field::new("start_time_unix_nano", DataType::Utf8, true),
            Field::new("time_unix_nano", DataType::Utf8, true),
            Field::new("data_point_flags", DataType::Float64, true),
            Field::new("data_point_flags_description", DataType::Utf8, true),
            Field::new("data_point_count", DataType::Float64, true),
            Field::new(
                "data_point_bucket_counts",
                DataType::List(Arc::new(Field::new("item", DataType::Int64, true))),
                true,
            ),
            Field::new(
                "data_point_explicit_bounds",
                DataType::List(Arc::new(Field::new("item", DataType::Float64, true))),
                true,
            ),
            Field::new("resource_schema_url", DataType::Utf8, true),
            Field::new("scope_schema_url", DataType::Utf8, true),
            Field::new(SERIES_HASH_COLUMN, DataType::UInt64, true),
        ] {
            hist_schema.insert(f.name().clone(), Arc::new(f));
        }
        assert!(metric_record_batch(&rows, &hist_schema, SchemaVersion::V1).is_none());
    }

    #[test]
    fn trace_zero_timestamps_and_late_fallbacks_preserve_parity() {
        use crate::traces::flatten_traces_into;
        use opentelemetry_proto::tonic::common::v1::{ArrayValue, KeyValueList};
        use opentelemetry_proto::tonic::trace::v1::span::Event;

        // Zero timestamps on span + mixed scalar/fallback events share exact captured instant
        let mut zero_req = trace_request();
        let rich = &mut zero_req[0].scope_spans[1].spans[0];
        rich.start_time_unix_nano = 0;
        rich.end_time_unix_nano = 0;
        rich.events[0].time_unix_nano = 0;
        rich.events[1].attributes.push(attr(
            "nested",
            OtelValue::KvlistValue(KeyValueList {
                values: vec![attr("x", OtelValue::IntValue(1))],
            }),
        ));
        let (mut chunks, _) = trace_chunks(&zero_req, CHUNK_LIMITS);
        let (rows, bytes) = chunks.pop().unwrap();
        let replay: Vec<_> = rows.into_iter().map(TraceRow::into_json).collect();
        // Both event rows (index 2 = scalar, index 3 = fallback Json) share identical span timestamps
        assert_eq!(
            replay[2]["span_start_time_unix_nano"],
            replay[3]["span_start_time_unix_nano"]
        );
        assert_eq!(
            replay[2]["span_end_time_unix_nano"],
            replay[3]["span_end_time_unix_nano"]
        );
        assert_eq!(
            bytes,
            replay
                .iter()
                .map(|r| row_bytes(r.as_object().unwrap()))
                .sum::<usize>()
        );

        // Late fallback on span attributes, event attributes, link attributes, or non-standard ID
        for mutate in [
            Box::new(
                |req: &mut Vec<opentelemetry_proto::tonic::trace::v1::ResourceSpans>| {
                    req[0].scope_spans[1].spans[0].attributes.push(attr(
                        "kv",
                        OtelValue::KvlistValue(KeyValueList {
                            values: vec![attr("inner", OtelValue::StringValue("val".into()))],
                        }),
                    ));
                },
            )
                as Box<dyn FnOnce(&mut Vec<opentelemetry_proto::tonic::trace::v1::ResourceSpans>)>,
            Box::new(|req| {
                req[0].scope_spans[1].spans[0].attributes.push(attr(
                    "arr",
                    OtelValue::ArrayValue(ArrayValue {
                        values: vec![AnyValue {
                            value: Some(OtelValue::StringValue("a".into())),
                        }],
                    }),
                ));
            }),
            Box::new(|req| {
                req[0].scope_spans[1].spans[0].attributes.push(attr(
                    "scope_name",
                    OtelValue::StringValue("override".into()),
                ));
            }),
            Box::new(|req| {
                req[0].scope_spans[1].spans[0].events.push(Event {
                    time_unix_nano: 1_700_000_001_800_000_000,
                    name: "ev-collide".into(),
                    attributes: vec![attr("name", OtelValue::StringValue("override".into()))],
                    dropped_attributes_count: 0,
                });
            }),
            Box::new(|req| {
                req[0].scope_spans[1].spans[0].links[0].trace_id = vec![1, 2, 3, 4];
            }),
        ] {
            let mut req = trace_request();
            mutate(&mut req);
            let mut expected = vec![];
            flatten_traces_into(&req, &mut expected).unwrap();
            let (mut chunks, _) = trace_chunks(&req, CHUNK_LIMITS);
            let (rows, bytes) = chunks.pop().unwrap();
            assert!(matches!(rows.first(), Some(TraceRow::Span(_))));
            assert_eq!(
                bytes,
                expected
                    .iter()
                    .map(|v| row_bytes(v.as_object().unwrap()))
                    .sum::<usize>()
            );
            let replay: Vec<_> = rows.into_iter().map(TraceRow::into_json).collect();
            assert_eq!(
                serde_json::to_vec(&replay).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[test]
    fn sparse_columns_count_arrow_null_padding_toward_chunk_bytes() {
        use opentelemetry_proto::tonic::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point::Value as NumberDataPointValue,
        };
        use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

        // 1000 rows each introducing a distinct sparse attribute key -> 1000+ unique columns.
        // At 2 MiB, legacy row_bytes holds ~850 rows, whereas Arrow null-padding
        // (rows * unique_cols * ARROW_NULL_SLOT_BYTES) reaches 2 MiB at ~470 rows.
        let byte_limit = 2 * 1024 * 1024;
        let limits = ChunkLimits {
            rows: 8192,
            bytes: byte_limit,
        };

        let sparse_metrics = vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "sparse.metric".into(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: (0..1000u64)
                            .map(|i| NumberDataPoint {
                                start_time_unix_nano: 1_700_000_000_000_000_000,
                                time_unix_nano: 1_700_000_000_000_000_000 + i,
                                attributes: vec![attr(
                                    &format!("k{i}"),
                                    OtelValue::StringValue("x".into()),
                                )],
                                value: Some(NumberDataPointValue::AsDouble(1.0)),
                                ..Default::default()
                            })
                            .collect(),
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut legacy_metric_chunks = vec![];
        let mut old_m = Chunker::new(limits, |rows, bytes| {
            legacy_metric_chunks.push((rows.len(), bytes));
            Ok::<_, JsonFlattenError>(())
        });
        crate::metrics::flatten_metrics_into(&sparse_metrics, false, &mut old_m).unwrap();
        old_m.finish().unwrap();

        let (m_chunks, m_staged) = metric_chunks(&sparse_metrics, false, limits);
        assert_eq!(m_staged.points, 1000);
        assert!(
            m_chunks[0].0.len() < legacy_metric_chunks[0].0
                && m_chunks.len() > legacy_metric_chunks.len(),
            "sparse null-padding must split chunks earlier (first chunk {} vs {}, chunks {} vs {})",
            m_chunks[0].0.len(),
            legacy_metric_chunks[0].0,
            m_chunks.len(),
            legacy_metric_chunks.len()
        );
        assert!(m_chunks[0].1 >= byte_limit);

        let sparse_traces = vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: (0..1000u64)
                    .map(|i| Span {
                        trace_id: (0..16).collect(),
                        span_id: vec![1; 8],
                        name: "s".into(),
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        end_time_unix_nano: 1_700_000_000_000_000_001,
                        attributes: vec![attr(
                            &format!("k{i}"),
                            OtelValue::StringValue("x".into()),
                        )],
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut legacy_trace_chunks = vec![];
        let mut old_t = Chunker::new(limits, |rows, bytes| {
            legacy_trace_chunks.push((rows.len(), bytes));
            Ok::<_, JsonFlattenError>(())
        });
        crate::traces::flatten_traces_into(&sparse_traces, &mut old_t).unwrap();
        old_t.finish().unwrap();

        let (t_chunks, t_staged) = trace_chunks(&sparse_traces, limits);
        assert_eq!(t_staged.records, 1000);
        assert!(
            t_chunks[0].0.len() < legacy_trace_chunks[0].0
                && t_chunks.len() > legacy_trace_chunks.len(),
            "sparse null-padding must split trace chunks earlier (first chunk {} vs {}, chunks {} vs {})",
            t_chunks[0].0.len(),
            legacy_trace_chunks[0].0,
            t_chunks.len(),
            legacy_trace_chunks.len()
        );
        assert!(t_chunks[0].1 >= byte_limit);

        let sparse_logs = vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: (0..1000u64)
                    .map(|i| LogRecord {
                        time_unix_nano: 1_700_000_000_000_000_000 + i,
                        observed_time_unix_nano: 1_700_000_000_000_000_000 + i,
                        severity_number: 9,
                        attributes: vec![attr(
                            &format!("k{i}"),
                            OtelValue::StringValue("x".into()),
                        )],
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut legacy_log_chunks = vec![];
        let mut old_l = Chunker::new(limits, |rows, bytes| {
            legacy_log_chunks.push((rows.len(), bytes));
            Ok::<_, JsonFlattenError>(())
        });
        flatten_logs_into(
            &sparse_logs,
            &mut FlattenBudget::new(FlattenLimits::DEFAULT),
            &mut old_l,
        )
        .unwrap();
        old_l.finish().unwrap();

        let l_chunks = log_chunks(&sparse_logs, limits);
        assert!(
            l_chunks[0].0.len() < legacy_log_chunks[0].0
                && l_chunks.len() > legacy_log_chunks.len(),
            "sparse null-padding must split log chunks earlier (first chunk {} vs {}, chunks {} vs {})",
            l_chunks[0].0.len(),
            legacy_log_chunks[0].0,
            l_chunks.len(),
            legacy_log_chunks.len()
        );
        assert!(l_chunks[0].1 >= byte_limit);
    }

    #[test]
    fn array_value_attributes_stay_on_columnar_fast_path() {
        use opentelemetry_proto::tonic::common::v1::ArrayValue;
        use opentelemetry_proto::tonic::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point::Value as NumberDataPointValue,
        };
        use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

        let array_attr = || {
            attr(
                "tags",
                OtelValue::ArrayValue(ArrayValue {
                    values: vec![
                        AnyValue {
                            value: Some(OtelValue::StringValue("alpha".into())),
                        },
                        AnyValue {
                            value: Some(OtelValue::IntValue(42)),
                        },
                    ],
                }),
            )
        };

        // Logs: ArrayValue attribute and ArrayValue body stay Scalar
        let logs_req = vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![array_attr()],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    time_unix_nano: 1_700_000_000_000_000_000,
                    observed_time_unix_nano: 1_700_000_000_000_000_000,
                    severity_number: 9,
                    body: Some(AnyValue {
                        value: Some(OtelValue::ArrayValue(ArrayValue {
                            values: vec![AnyValue {
                                value: Some(OtelValue::StringValue("msg".into())),
                            }],
                        })),
                    }),
                    attributes: vec![attr(
                        "rec_tags",
                        OtelValue::ArrayValue(ArrayValue {
                            values: vec![AnyValue {
                                value: Some(OtelValue::BoolValue(true)),
                            }],
                        }),
                    )],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut expected_logs = vec![];
        flatten_logs_into(
            &logs_req,
            &mut FlattenBudget::new(FlattenLimits::DEFAULT),
            &mut expected_logs,
        )
        .unwrap();
        let (log_rows, _) = log_chunks(&logs_req, CHUNK_LIMITS).pop().unwrap();
        assert!(log_rows.iter().all(|r| matches!(r, LogRow::Scalar(_))));
        let replay_logs: Vec<_> = log_rows.into_iter().map(LogRow::into_json).collect();
        assert_eq!(
            serde_json::to_vec(&replay_logs).unwrap(),
            serde_json::to_vec(&expected_logs).unwrap()
        );

        // Traces: ArrayValue attribute stays ScalarSpan
        let trace_req = vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: (0..16).collect(),
                    span_id: vec![1; 8],
                    name: "op".into(),
                    start_time_unix_nano: 1_700_000_000_000_000_000,
                    end_time_unix_nano: 1_700_000_000_000_001_000,
                    attributes: vec![array_attr()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut expected_traces = vec![];
        crate::traces::flatten_traces_into(&trace_req, &mut expected_traces).unwrap();
        let (mut t_chunks, _) = trace_chunks(&trace_req, CHUNK_LIMITS);
        let (trace_rows, _) = t_chunks.pop().unwrap();
        assert!(trace_rows.iter().all(|r| matches!(r, TraceRow::Span(_))));
        let replay_traces: Vec<_> = trace_rows.into_iter().map(TraceRow::into_json).collect();
        assert_eq!(
            serde_json::to_vec(&replay_traces).unwrap(),
            serde_json::to_vec(&expected_traces).unwrap()
        );

        // Metrics: ArrayValue attribute stays ColumnarMetricPoint
        let metric_req = vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "req.count".into(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint {
                            start_time_unix_nano: 1_700_000_000_000_000_000,
                            time_unix_nano: 1_700_000_010_000_000_000,
                            attributes: vec![array_attr()],
                            value: Some(NumberDataPointValue::AsDouble(3.5)),
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut expected_metrics = vec![];
        crate::metrics::flatten_metrics_into(&metric_req, false, &mut expected_metrics).unwrap();
        let (mut m_chunks, _) = metric_chunks(&metric_req, false, CHUNK_LIMITS);
        let (metric_rows, _) = m_chunks.pop().unwrap();
        assert!(
            metric_rows
                .iter()
                .all(|r| matches!(r, MetricChunkRow::Columnar(_)))
        );
        let replay_metrics: Vec<_> = metric_rows
            .into_iter()
            .map(MetricChunkRow::into_json)
            .collect();
        assert_eq!(
            serde_json::to_vec(&replay_metrics).unwrap(),
            serde_json::to_vec(&expected_metrics).unwrap()
        );
    }

    #[test]
    fn metric_and_trace_staged_counts_match_on_partial_failure() {
        use opentelemetry_proto::tonic::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point::Value as NumberDataPointValue,
        };
        use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, span::Event};

        // 2 metrics (3 points total) + target_info; fail on chunk 2
        let m_req = vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![attr("service.name", OtelValue::StringValue("svc".into()))],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![
                    Metric {
                        name: "m0".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint {
                                time_unix_nano: 10,
                                value: Some(NumberDataPointValue::AsDouble(1.0)),
                                ..Default::default()
                            }],
                        })),
                        ..Default::default()
                    },
                    Metric {
                        name: "m1".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![
                                NumberDataPoint {
                                    time_unix_nano: 20,
                                    value: Some(NumberDataPointValue::AsDouble(2.0)),
                                    ..Default::default()
                                },
                                NumberDataPoint {
                                    time_unix_nano: 30,
                                    value: Some(NumberDataPointValue::AsDouble(3.0)),
                                    ..Default::default()
                                },
                            ],
                        })),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let limits = ChunkLimits {
            rows: 2,
            bytes: usize::MAX,
        };
        let mut old_fail = 2;
        let mut old_m = Chunker::new(limits, |_, _| {
            old_fail -= 1;
            if old_fail == 0 {
                Err(JsonFlattenError::CannotFlatten)
            } else {
                Ok(())
            }
        });
        assert!(crate::metrics::flatten_metrics_into(&m_req, false, &mut old_m).is_err());

        let mut new_fail = 2;
        let mut new_m = MetricChunker::new(limits, |_, _| {
            new_fail -= 1;
            if new_fail == 0 {
                Err(JsonFlattenError::CannotFlatten)
            } else {
                Ok(())
            }
        });
        assert!(crate::metrics::flatten_metrics_into(&m_req, false, &mut new_m).is_err());
        assert_eq!(new_m.chunks.staged(), old_m.staged());
        assert_eq!(new_m.chunks.staged().records, 1);
        assert_eq!(new_m.chunks.staged().points, 2);

        // Multi-event span split across chunks; fail on chunk 2
        let t_req = vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![
                    Span {
                        trace_id: vec![1; 16],
                        span_id: vec![1; 8],
                        name: "s0".into(),
                        start_time_unix_nano: 10,
                        end_time_unix_nano: 20,
                        ..Default::default()
                    },
                    Span {
                        trace_id: vec![2; 16],
                        span_id: vec![2; 8],
                        name: "s1".into(),
                        start_time_unix_nano: 10,
                        end_time_unix_nano: 50,
                        events: vec![
                            Event {
                                time_unix_nano: 20,
                                name: "e0".into(),
                                ..Default::default()
                            },
                            Event {
                                time_unix_nano: 30,
                                name: "e1".into(),
                                ..Default::default()
                            },
                            Event {
                                time_unix_nano: 40,
                                name: "e2".into(),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let mut old_fail = 2;
        let mut old_t = Chunker::new(limits, |_, _| {
            old_fail -= 1;
            if old_fail == 0 {
                Err(JsonFlattenError::CannotFlatten)
            } else {
                Ok(())
            }
        });
        assert!(crate::traces::flatten_traces_into(&t_req, &mut old_t).is_err());

        let mut new_fail = 2;
        let mut new_t = TraceChunker::new(limits, |_, _| {
            new_fail -= 1;
            if new_fail == 0 {
                Err(JsonFlattenError::CannotFlatten)
            } else {
                Ok(())
            }
        });
        assert!(crate::traces::flatten_traces_into(&t_req, &mut new_t).is_err());
        assert_eq!(new_t.chunks.staged(), old_t.staged());
        assert_eq!(new_t.chunks.staged().records, 1);
        assert_eq!(new_t.chunks.staged().rows, 2);
    }
}
