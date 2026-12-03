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

//! Single-pass decoder for the unambiguous subset of OTLP JSON logs, traces,
//! and metrics, with an enforced decoded-size budget on both the fast path and
//! the `serde_json::Value` fallback path (preventing unbounded decode OOMs).
//!
//! Any non-budget miss (unknown/duplicate key, missing required field, special
//! float strings, normalization needed, etc.) discards this request's typed
//! records and replays the original bytes through a budgeted `serde_json::Value`
//! decoder so duplicate-key semantics, normalization, and exact syntax errors
//! are preserved. Exceeding the decoded-size budget NEVER falls back to an
//! unbounded decoder; it returns `OtelJsonError::BudgetExceeded` (HTTP 413).

use std::{fmt, marker::PhantomData, str::FromStr};

use crate::{
    event::format::LogSource,
    otel::sink::{CHUNK_LIMITS, ENTRY_BYTES},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use opentelemetry_proto::tonic::{
    common::v1::{
        AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value::Value,
    },
    logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
    metrics::v1::{
        Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
        HistogramDataPoint, Metric, MetricsData, NumberDataPoint, ResourceMetrics, ScopeMetrics,
        Sum, Summary, SummaryDataPoint, exemplar, exponential_histogram_data_point, metric,
        number_data_point, summary_data_point,
    },
    resource::v1::Resource,
    trace::v1::{ResourceSpans, ScopeSpans, Span, Status, TracesData, span},
};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};

const SCRATCH_BYTES: usize = CHUNK_LIMITS.bytes;
const ALLOCATION_OVERHEAD: usize = 24;

/// Default decoded-size budget for an OTLP JSON request of `body_len` bytes.
///
/// At least one chunk (16 MiB) for small bodies; scales at 8× `body_len` for
/// larger admitted payloads so legitimate large exports decode while adversarial
/// high-expansion payloads (e.g. millions of `{}` records or nested arrays) are
/// rejected with HTTP 413 before OOM.
pub(crate) fn default_decoded_budget(body_len: usize) -> usize {
    SCRATCH_BYTES.max(body_len.saturating_mul(8))
}

#[derive(Debug)]
pub(crate) enum OtelJsonError {
    BudgetExceeded { limit: usize },
    Json(serde_json::Error),
}

struct Scratch {
    remaining: usize,
    record_limit: usize,
    budget_exceeded: bool,
}

impl Scratch {
    fn charge<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        match self.remaining.checked_sub(bytes) {
            Some(rem) => {
                self.remaining = rem;
                Ok(())
            }
            None => {
                self.budget_exceeded = true;
                Err(E::custom("OTLP scratch limit"))
            }
        }
    }
}

pub(crate) enum OtelJsonBody {
    Logs(LogsData),
    Traces(TracesData),
    Metrics(MetricsData),
    Value(serde_json::Value),
}

impl OtelJsonBody {
    pub(crate) fn parse(body: &[u8], source: &LogSource) -> Result<Self, OtelJsonError> {
        Self::parse_with_limit(body, source, default_decoded_budget(body.len()))
    }

    pub(crate) fn parse_with_limit(
        body: &[u8],
        source: &LogSource,
        limit: usize,
    ) -> Result<Self, OtelJsonError> {
        match source {
            LogSource::OtelLogs => {
                if let Some(logs) = try_decode_with_limit::<LogsData>(body, limit)? {
                    return Ok(Self::Logs(logs));
                }
            }
            LogSource::OtelTraces => {
                if let Some(traces) = try_decode_with_limit::<TracesData>(body, limit)? {
                    return Ok(Self::Traces(traces));
                }
            }
            LogSource::OtelMetrics => {
                if let Some(metrics) = try_decode_with_limit::<MetricsData>(body, limit)? {
                    return Ok(Self::Metrics(metrics));
                }
            }
            _ => {}
        }
        parse_bounded_value(body, limit).map(Self::Value)
    }
}

fn initial_remaining(body_len: usize, limit: usize) -> Result<usize, OtelJsonError> {
    // The reusable unescape buffer can double a non-power-of-two capacity when
    // a long literal prefix is followed by an escape.
    let unescape = body_len
        .checked_mul(2)
        .map(|n| n.max(8))
        .and_then(|n| n.checked_add(ALLOCATION_OVERHEAD));
    unescape
        .and_then(|reserve| limit.checked_sub(reserve))
        .ok_or(OtelJsonError::BudgetExceeded { limit })
}

fn try_decode_with_limit<T: Message>(
    body: &[u8],
    limit: usize,
) -> Result<Option<T>, OtelJsonError> {
    let remaining = initial_remaining(body.len(), limit)?;
    let mut scratch = Scratch {
        remaining,
        record_limit: limit,
        budget_exceeded: false,
    };
    let mut de = serde_json::Deserializer::from_slice(body);
    match Object::<T>::new(&mut scratch).deserialize(&mut de) {
        Ok(value) => {
            if de.end().is_ok() {
                Ok(Some(value))
            } else {
                Ok(None)
            }
        }
        Err(_) if scratch.budget_exceeded => Err(OtelJsonError::BudgetExceeded { limit }),
        Err(_) => Ok(None),
    }
}

fn parse_bounded_value(body: &[u8], limit: usize) -> Result<serde_json::Value, OtelJsonError> {
    let remaining = initial_remaining(body.len(), limit)?;
    let mut scratch = Scratch {
        remaining,
        record_limit: limit,
        budget_exceeded: false,
    };
    let mut de = serde_json::Deserializer::from_slice(body);
    let value = match BoundedValue(&mut scratch).deserialize(&mut de) {
        Ok(val) => val,
        Err(_) if scratch.budget_exceeded => {
            return Err(OtelJsonError::BudgetExceeded { limit });
        }
        Err(err) => return Err(OtelJsonError::Json(err)),
    };
    de.end().map_err(OtelJsonError::Json)?;
    Ok(value)
}

struct BoundedValue<'a>(&'a mut Scratch);

impl<'de> DeserializeSeed<'de> for BoundedValue<'_> {
    type Value = serde_json::Value;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedValue<'_> {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v)
            .map_or(serde_json::Value::Null, serde_json::Value::Number))
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
        if !s.is_empty() {
            self.0.charge(s.len().max(8) + ALLOCATION_OVERHEAD)?;
        }
        Ok(serde_json::Value::String(s.to_owned()))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(BoundedValue(self.0))? {
            if items.len() == items.capacity() {
                let extra = items.capacity().max(4);
                let previous_bytes = items.capacity() * size_of::<serde_json::Value>();
                self.0.charge(
                    previous_bytes + extra * size_of::<serde_json::Value>() + ALLOCATION_OVERHEAD,
                )?;
                items.reserve_exact(extra);
                self.0.remaining += previous_bytes;
            }
            items.push(elem);
        }
        Ok(serde_json::Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut obj = serde_json::Map::new();
        while let Some(key) = map.next_key_seed(BoundedString(self.0))? {
            self.0.charge(ENTRY_BYTES)?;
            let val = map.next_value_seed(BoundedValue(self.0))?;
            obj.insert(key, val);
        }
        Ok(serde_json::Value::Object(obj))
    }
}

struct BoundedString<'a>(&'a mut Scratch);

impl<'de> DeserializeSeed<'de> for BoundedString<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<String, D::Error> {
        de.deserialize_str(self)
    }
}

impl Visitor<'_> for BoundedString<'_> {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<String, E> {
        if !s.is_empty() {
            self.0.charge(s.len().max(8) + ALLOCATION_OVERHEAD)?;
        }
        Ok(s.to_owned())
    }
}

trait Message: Default {
    const LEAF_SIZE: usize = 0;
    fn read<'de, M: MapAccess<'de>>(map: M, scratch: &mut Scratch) -> Result<Self, M::Error>;
}

struct Object<'a, T>(&'a mut Scratch, PhantomData<T>);

impl<'a, T> Object<'a, T> {
    fn new(scratch: &'a mut Scratch) -> Self {
        Self(scratch, PhantomData)
    }
}

impl<'de, T: Message> DeserializeSeed<'de> for Object<'_, T> {
    type Value = T;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<T, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de, T: Message> Visitor<'de> for Object<'_, T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OTLP object")
    }
    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
        if T::LEAF_SIZE == 0 {
            return T::read(map, self.0);
        }
        // The record's inline struct also counts towards its decoded size;
        // the enclosing list pays for that struct in the request budget.
        let Some(rec_avail) = self.0.record_limit.checked_sub(T::LEAF_SIZE) else {
            self.0.budget_exceeded = true;
            return Err(de::Error::custom("OTLP decoded record limit"));
        };
        let available = rec_avail.min(self.0.remaining);
        let mut record = Scratch {
            remaining: available,
            record_limit: self.0.record_limit,
            budget_exceeded: false,
        };
        let value = match T::read(map, &mut record) {
            Ok(v) => v,
            Err(e) => {
                if record.budget_exceeded {
                    self.0.budget_exceeded = true;
                }
                return Err(e);
            }
        };
        self.0.remaining -= available - record.remaining;
        Ok(value)
    }
}

struct Optional<'a, T>(Object<'a, T>);

impl<'de, T: Message> DeserializeSeed<'de> for Optional<'_, T> {
    type Value = Option<T>;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Option<T>, D::Error> {
        de.deserialize_option(self)
    }
}

impl<'de, T: Message> Visitor<'de> for Optional<'_, T> {
    type Value = Option<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OTLP object or null")
    }
    fn visit_none<E>(self) -> Result<Option<T>, E> {
        Ok(None)
    }
    fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Option<T>, D::Error> {
        self.0.deserialize(de).map(Some)
    }
}

struct List<'a, T>(&'a mut Scratch, PhantomData<T>);

impl<'de, T: Message> DeserializeSeed<'de> for List<'_, T> {
    type Value = Vec<T>;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Vec<T>, D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de, T: Message> Visitor<'de> for List<'_, T> {
    type Value = Vec<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OTLP array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Object::<T>::new(self.0))? {
            if items.len() == items.capacity() {
                // Match decoded_size's capacity model for repeated messages.
                let extra = items.capacity().max(4);
                let previous_bytes = items.capacity() * size_of::<T>();
                self.0
                    .charge(previous_bytes + extra * size_of::<T>() + ALLOCATION_OVERHEAD)?;
                items.reserve_exact(extra);
                self.0.remaining += previous_bytes;
            }
            items.push(item);
        }
        Ok(items)
    }
}

fn list<'de, T: Message, M: MapAccess<'de>>(
    map: &mut M,
    scratch: &mut Scratch,
) -> Result<Vec<T>, M::Error> {
    map.next_value_seed(List(scratch, PhantomData))
}

struct U64List<'a>(&'a mut Scratch);

impl<'de> DeserializeSeed<'de> for U64List<'_> {
    type Value = Vec<u64>;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Vec<u64>, D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for U64List<'_> {
    type Value = Vec<u64>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of u64 integers or quoted u64 strings")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u64>, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Integer::<u64>(PhantomData))? {
            if items.len() == items.capacity() {
                let extra = items.capacity().max(4);
                let previous_bytes = items.capacity() * size_of::<u64>();
                self.0
                    .charge(previous_bytes + extra * size_of::<u64>() + ALLOCATION_OVERHEAD)?;
                items.reserve_exact(extra);
                self.0.remaining += previous_bytes;
            }
            items.push(item);
        }
        Ok(items)
    }
}

fn u64_list<'de, M: MapAccess<'de>>(
    map: &mut M,
    scratch: &mut Scratch,
) -> Result<Vec<u64>, M::Error> {
    map.next_value_seed(U64List(scratch))
}

struct F64List<'a>(&'a mut Scratch);

impl<'de> DeserializeSeed<'de> for F64List<'_> {
    type Value = Vec<f64>;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Vec<f64>, D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for F64List<'_> {
    type Value = Vec<f64>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of finite f64 numbers")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<f64>, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<f64>()? {
            if items.len() == items.capacity() {
                let extra = items.capacity().max(4);
                let previous_bytes = items.capacity() * size_of::<f64>();
                self.0
                    .charge(previous_bytes + extra * size_of::<f64>() + ALLOCATION_OVERHEAD)?;
                items.reserve_exact(extra);
                self.0.remaining += previous_bytes;
            }
            items.push(item);
        }
        Ok(items)
    }
}

fn f64_list<'de, M: MapAccess<'de>>(
    map: &mut M,
    scratch: &mut Scratch,
) -> Result<Vec<f64>, M::Error> {
    map.next_value_seed(F64List(scratch))
}

fn set_oneof<T, E: de::Error>(slot: &mut Option<T>, value: T) -> Result<(), E> {
    if slot.is_some() {
        return Err(E::custom("duplicate oneof variant"));
    }
    *slot = Some(value);
    Ok(())
}

// Derive a field identifier for each message so keys can be matched directly
// against the parser's borrowed string. Unknown keys go to the budgeted Value
// decoder: skipping their values here could hide duplicate keys or a syntax error.
macro_rules! message {
    ($ty:ty, |$out:ident, $map:ident, $scratch:ident| {
        $($field:ident => $read:expr),+ $(,)?
    } $(; required [$($required:ident),+ $(,)?])? $(; oneof $oneof:ident)? $(; leaf $leaf:ty)?) => {
        impl Message for $ty {
            $(const LEAF_SIZE: usize = size_of::<$leaf>();)?
            fn read<'de, M: MapAccess<'de>>(mut $map: M, $scratch: &mut Scratch) -> Result<Self, M::Error> {
                #[derive(Clone, Copy, Deserialize)]
                #[serde(field_identifier, rename_all = "camelCase")]
                enum Field { $($field),+, #[serde(other)] Unknown }

                let mut $out = Self::default();
                let mut seen = 0u32;
                while let Some(field) = $map.next_key::<Field>()? {
                    let bit = 1 << (field as u32);
                    if seen & bit != 0 {
                        return Err(de::Error::custom("duplicate OTLP key"));
                    }
                    seen |= bit;
                    match field {
                        $(Field::$field => $read,)+
                        Field::Unknown => return Err(de::Error::custom("unknown OTLP field")),
                    }
                }
                $($(if seen & (1 << Field::$required as u32) == 0 {
                    return Err(de::Error::custom("missing OTLP field"));
                })+)?
                $(if seen.count_ones() != 1 {
                    return Err(de::Error::custom(stringify!($oneof)));
                })?
                Ok($out)
            }
        }
    };
}

// ---- Common OTLP messages ----

message!(InstrumentationScope, |scope, map, scratch| {
    Name => scope.name = string(&mut map, scratch)?,
    Version => scope.version = string(&mut map, scratch)?,
    Attributes => scope.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => scope.dropped_attributes_count = map.next_value()?,
});
message!(Resource, |resource, map, scratch| {
    Attributes => resource.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => resource.dropped_attributes_count = map.next_value()?,
    // The generated serializer emits [] even for ordinary SDK resources.
    // Nonempty entity references take the budgeted Value decoder.
    EntityRefs => { let [] = map.next_value::<[(); 0]>()?; },
});
message!(KeyValue, |kv, map, scratch| {
    Key => kv.key = string(&mut map, scratch)?,
    Value => kv.value = map.next_value_seed(Optional(Object::new(scratch)))?,
    KeyStrindex => kv.key_strindex = map.next_value()?,
}; required [Key]);

message!(AnyValue, |any, map, scratch| {
    StringValue => any.value = Some(Value::StringValue(string(&mut map, scratch)?)),
    BoolValue => any.value = Some(Value::BoolValue(map.next_value()?)),
    DoubleValue => any.value = Some(Value::DoubleValue(map.next_value()?)),
    IntValue => any.value = Some(Value::IntValue(map.next_value_seed(Integer(PhantomData))?)),
    BytesValue => any.value = Some(Value::BytesValue(text(&mut map, scratch, |s| STANDARD.decode(s))?)),
    ArrayValue => any.value = Some(Value::ArrayValue(map.next_value_seed(Object::new(scratch))?)),
    KvlistValue => any.value = Some(Value::KvlistValue(map.next_value_seed(Object::new(scratch))?)),
}; oneof AnyValue);
message!(ArrayValue, |array, map, scratch| {
    Values => array.values = list(&mut map, scratch)?,
}; required [Values]);
message!(KeyValueList, |kvlist, map, scratch| {
    Values => kvlist.values = list(&mut map, scratch)?,
}; required [Values]);

// ---- OTLP Logs messages ----

// The handler also accepts {} as an empty export. With unknown fields sent to
// the Value decoder, an absent resourceLogs field here can only mean {}.
message!(LogsData, |logs, map, scratch| {
    ResourceLogs => logs.resource_logs = list(&mut map, scratch)?,
});
message!(ResourceLogs, |logs, map, scratch| {
    Resource => logs.resource = map.next_value_seed(Optional(Object::new(scratch)))?,
    ScopeLogs => logs.scope_logs = list(&mut map, scratch)?,
    SchemaUrl => logs.schema_url = string(&mut map, scratch)?,
});
message!(ScopeLogs, |logs, map, scratch| {
    Scope => logs.scope = map.next_value_seed(Optional(Object::new(scratch)))?,
    LogRecords => logs.log_records = list(&mut map, scratch)?,
    SchemaUrl => logs.schema_url = string(&mut map, scratch)?,
});
message!(LogRecord, |record, map, scratch| {
    TimeUnixNano => record.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    ObservedTimeUnixNano => record.observed_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    SeverityNumber => record.severity_number = map.next_value()?,
    SeverityText => record.severity_text = string(&mut map, scratch)?,
    Body => record.body = map.next_value_seed(Optional(Object::new(scratch)))?,
    Attributes => record.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => record.dropped_attributes_count = map.next_value()?,
    Flags => record.flags = map.next_value()?,
    TraceId => record.trace_id = text(&mut map, scratch, |s| hex::decode(s))?,
    SpanId => record.span_id = text(&mut map, scratch, |s| hex::decode(s))?,
    EventName => record.event_name = string(&mut map, scratch)?,
}; leaf LogRecord);

// ---- OTLP Traces messages ----

message!(TracesData, |traces, map, scratch| {
    ResourceSpans => traces.resource_spans = list(&mut map, scratch)?,
});
message!(ResourceSpans, |spans, map, scratch| {
    Resource => spans.resource = map.next_value_seed(Optional(Object::new(scratch)))?,
    ScopeSpans => spans.scope_spans = list(&mut map, scratch)?,
    SchemaUrl => spans.schema_url = string(&mut map, scratch)?,
});
message!(ScopeSpans, |spans, map, scratch| {
    Scope => spans.scope = map.next_value_seed(Optional(Object::new(scratch)))?,
    Spans => spans.spans = list(&mut map, scratch)?,
    SchemaUrl => spans.schema_url = string(&mut map, scratch)?,
});
message!(Span, |span, map, scratch| {
    TraceId => span.trace_id = text(&mut map, scratch, |s| hex::decode(s))?,
    SpanId => span.span_id = text(&mut map, scratch, |s| hex::decode(s))?,
    TraceState => span.trace_state = string(&mut map, scratch)?,
    ParentSpanId => span.parent_span_id = text(&mut map, scratch, |s| hex::decode(s))?,
    Flags => span.flags = map.next_value()?,
    Name => span.name = string(&mut map, scratch)?,
    Kind => span.kind = map.next_value()?,
    StartTimeUnixNano => span.start_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    EndTimeUnixNano => span.end_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Attributes => span.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => span.dropped_attributes_count = map.next_value()?,
    Events => span.events = list(&mut map, scratch)?,
    DroppedEventsCount => span.dropped_events_count = map.next_value()?,
    Links => span.links = list(&mut map, scratch)?,
    DroppedLinksCount => span.dropped_links_count = map.next_value()?,
    Status => span.status = map.next_value_seed(Optional(Object::new(scratch)))?,
}; leaf Span);
message!(span::Event, |event, map, scratch| {
    TimeUnixNano => event.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Name => event.name = string(&mut map, scratch)?,
    Attributes => event.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => event.dropped_attributes_count = map.next_value()?,
});
message!(span::Link, |link, map, scratch| {
    TraceId => link.trace_id = text(&mut map, scratch, |s| hex::decode(s))?,
    SpanId => link.span_id = text(&mut map, scratch, |s| hex::decode(s))?,
    TraceState => link.trace_state = string(&mut map, scratch)?,
    Attributes => link.attributes = list(&mut map, scratch)?,
    DroppedAttributesCount => link.dropped_attributes_count = map.next_value()?,
    Flags => link.flags = map.next_value()?,
});
message!(Status, |status, map, scratch| {
    Message => status.message = string(&mut map, scratch)?,
    Code => status.code = map.next_value()?,
});

// ---- OTLP Metrics messages ----

message!(MetricsData, |metrics, map, scratch| {
    ResourceMetrics => metrics.resource_metrics = list(&mut map, scratch)?,
});
message!(ResourceMetrics, |metrics, map, scratch| {
    Resource => metrics.resource = map.next_value_seed(Optional(Object::new(scratch)))?,
    ScopeMetrics => metrics.scope_metrics = list(&mut map, scratch)?,
    SchemaUrl => metrics.schema_url = string(&mut map, scratch)?,
});
message!(ScopeMetrics, |metrics, map, scratch| {
    Scope => metrics.scope = map.next_value_seed(Optional(Object::new(scratch)))?,
    Metrics => metrics.metrics = list(&mut map, scratch)?,
    SchemaUrl => metrics.schema_url = string(&mut map, scratch)?,
});
message!(Metric, |metric, map, scratch| {
    Name => metric.name = string(&mut map, scratch)?,
    Description => metric.description = string(&mut map, scratch)?,
    Unit => metric.unit = string(&mut map, scratch)?,
    Metadata => metric.metadata = list(&mut map, scratch)?,
    Gauge => set_oneof(
        &mut metric.data,
        metric::Data::Gauge(map.next_value_seed(Object::new(scratch))?),
    )?,
    Sum => set_oneof(
        &mut metric.data,
        metric::Data::Sum(map.next_value_seed(Object::new(scratch))?),
    )?,
    Histogram => set_oneof(
        &mut metric.data,
        metric::Data::Histogram(map.next_value_seed(Object::new(scratch))?),
    )?,
    ExponentialHistogram => set_oneof(
        &mut metric.data,
        metric::Data::ExponentialHistogram(map.next_value_seed(Object::new(scratch))?),
    )?,
    Summary => set_oneof(
        &mut metric.data,
        metric::Data::Summary(map.next_value_seed(Object::new(scratch))?),
    )?,
}; leaf Metric);
message!(Gauge, |gauge, map, scratch| {
    DataPoints => gauge.data_points = list(&mut map, scratch)?,
});
message!(Sum, |sum, map, scratch| {
    DataPoints => sum.data_points = list(&mut map, scratch)?,
    AggregationTemporality => sum.aggregation_temporality = map.next_value()?,
    IsMonotonic => sum.is_monotonic = map.next_value()?,
});
message!(Histogram, |hist, map, scratch| {
    DataPoints => hist.data_points = list(&mut map, scratch)?,
    AggregationTemporality => hist.aggregation_temporality = map.next_value()?,
});
message!(ExponentialHistogram, |ehist, map, scratch| {
    DataPoints => ehist.data_points = list(&mut map, scratch)?,
    AggregationTemporality => ehist.aggregation_temporality = map.next_value()?,
});
message!(Summary, |summary, map, scratch| {
    DataPoints => summary.data_points = list(&mut map, scratch)?,
});
message!(NumberDataPoint, |dp, map, scratch| {
    Attributes => dp.attributes = list(&mut map, scratch)?,
    StartTimeUnixNano => dp.start_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    TimeUnixNano => dp.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Exemplars => dp.exemplars = list(&mut map, scratch)?,
    Flags => dp.flags = map.next_value()?,
    AsDouble => set_oneof(&mut dp.value, number_data_point::Value::AsDouble(map.next_value()?))?,
    AsInt => set_oneof(&mut dp.value, number_data_point::Value::AsInt(map.next_value()?))?,
});
message!(HistogramDataPoint, |dp, map, scratch| {
    Attributes => dp.attributes = list(&mut map, scratch)?,
    StartTimeUnixNano => dp.start_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    TimeUnixNano => dp.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Count => dp.count = map.next_value_seed(Integer(PhantomData))?,
    Sum => dp.sum = map.next_value()?,
    BucketCounts => dp.bucket_counts = u64_list(&mut map, scratch)?,
    ExplicitBounds => dp.explicit_bounds = f64_list(&mut map, scratch)?,
    Exemplars => dp.exemplars = list(&mut map, scratch)?,
    Flags => dp.flags = map.next_value()?,
    Min => dp.min = map.next_value()?,
    Max => dp.max = map.next_value()?,
});
// In opentelemetry-proto 0.32, ExponentialHistogramDataPoint, Buckets,
// ValueAtQuantile, and Exemplar do not carry #[serde(default)], so omitting
// non-Option fields must fall back to the generated decoder for exact errors.
message!(ExponentialHistogramDataPoint, |dp, map, scratch| {
    Attributes => dp.attributes = list(&mut map, scratch)?,
    StartTimeUnixNano => dp.start_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    TimeUnixNano => dp.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Count => dp.count = map.next_value_seed(Integer(PhantomData))?,
    Sum => dp.sum = map.next_value()?,
    Scale => dp.scale = map.next_value()?,
    ZeroCount => dp.zero_count = map.next_value_seed(Integer(PhantomData))?,
    Positive => dp.positive = map.next_value_seed(Optional(Object::new(scratch)))?,
    Negative => dp.negative = map.next_value_seed(Optional(Object::new(scratch)))?,
    Flags => dp.flags = map.next_value()?,
    Exemplars => dp.exemplars = list(&mut map, scratch)?,
    Min => dp.min = map.next_value()?,
    Max => dp.max = map.next_value()?,
    ZeroThreshold => dp.zero_threshold = map.next_value()?,
}; required [Attributes, StartTimeUnixNano, TimeUnixNano, Count, Scale, ZeroCount, Flags, Exemplars, ZeroThreshold]);
message!(exponential_histogram_data_point::Buckets, |b, map, scratch| {
    Offset => b.offset = map.next_value()?,
    BucketCounts => b.bucket_counts = u64_list(&mut map, scratch)?,
}; required [Offset, BucketCounts]);
message!(SummaryDataPoint, |dp, map, scratch| {
    Attributes => dp.attributes = list(&mut map, scratch)?,
    StartTimeUnixNano => dp.start_time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    TimeUnixNano => dp.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    Count => dp.count = map.next_value_seed(Integer(PhantomData))?,
    Sum => dp.sum = map.next_value()?,
    QuantileValues => dp.quantile_values = list(&mut map, scratch)?,
    Flags => dp.flags = map.next_value()?,
});
message!(summary_data_point::ValueAtQuantile, |q, map, _scratch| {
    Quantile => q.quantile = map.next_value()?,
    Value => q.value = map.next_value()?,
}; required [Quantile, Value]);

#[derive(Default)]
struct ExemplarValue {
    value: Option<exemplar::Value>,
}

message!(ExemplarValue, |ev, map, _scratch| {
    AsDouble => ev.value = Some(exemplar::Value::AsDouble(map.next_value()?)),
    AsInt => ev.value = Some(exemplar::Value::AsInt(map.next_value()?)),
}; oneof ExemplarValue);

message!(Exemplar, |ex, map, scratch| {
    FilteredAttributes => ex.filtered_attributes = list(&mut map, scratch)?,
    TimeUnixNano => ex.time_unix_nano = map.next_value_seed(Integer(PhantomData))?,
    SpanId => ex.span_id = text(&mut map, scratch, |s| hex::decode(s))?,
    TraceId => ex.trace_id = text(&mut map, scratch, |s| hex::decode(s))?,
    Value => ex.value = map
        .next_value_seed(Optional(Object::<ExemplarValue>::new(scratch)))?
        .and_then(|v| v.value),
}; required [FilteredAttributes, TimeUnixNano, SpanId, TraceId]);

struct Integer<T>(PhantomData<T>);

impl<'de, T> DeserializeSeed<'de> for Integer<T>
where
    Self: Visitor<'de, Value = T>,
{
    type Value = T;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<T, D::Error> {
        de.deserialize_any(self)
    }
}

impl<T: FromStr + TryFrom<u64> + TryFrom<i64>> Visitor<'_> for Integer<T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an integer or quoted integer")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> Result<T, E> {
        T::try_from(n).map_err(|_| E::custom("integer out of range"))
    }
    fn visit_i64<E: de::Error>(self, n: i64) -> Result<T, E> {
        T::try_from(n).map_err(|_| E::custom("integer out of range"))
    }
    fn visit_str<E: de::Error>(self, s: &str) -> Result<T, E> {
        s.parse().map_err(|_| E::custom("invalid integer"))
    }
}

// Serde supplies a slice of the input for ordinary strings and a slice of
// its reusable unescape buffer otherwise. Charge before retaining content.
fn string<'de, M: MapAccess<'de>>(map: &mut M, scratch: &mut Scratch) -> Result<String, M::Error> {
    text(map, scratch, |s| {
        Ok::<_, std::convert::Infallible>(s.to_owned())
    })
}

fn text<'de, M, F, T, E>(map: &mut M, scratch: &mut Scratch, decode: F) -> Result<T, M::Error>
where
    M: MapAccess<'de>,
    F: FnOnce(&str) -> Result<T, E>,
    E: fmt::Display,
{
    map.next_value_seed(Text(scratch, decode))
}

struct Text<'a, F>(&'a mut Scratch, F);

impl<'de, F, T> DeserializeSeed<'de> for Text<'_, F>
where
    Self: Visitor<'de, Value = T>,
{
    type Value = T;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<T, D::Error> {
        de.deserialize_str(self)
    }
}

impl<F, T, E> Visitor<'_> for Text<'_, F>
where
    F: FnOnce(&str) -> Result<T, E>,
    E: fmt::Display,
{
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OTLP string")
    }
    fn visit_str<D: de::Error>(self, s: &str) -> Result<T, D> {
        if !s.is_empty() {
            self.0.charge(s.len().max(8) + ALLOCATION_OVERHEAD)?;
        }
        (self.1)(s).map_err(D::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otel::otel_utils::deserialize_otel_json;
    use serde::de::DeserializeOwned;
    use serde_json::Value as Json;

    fn logs(records: &str) -> String {
        format!(r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{records}]}}]}}]}}"#)
    }

    fn traces(spans: &str) -> String {
        format!(r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{spans}]}}]}}]}}"#)
    }

    fn metrics(items: &str) -> String {
        format!(r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[{items}]}}]}}]}}"#)
    }

    fn from_value<T: Default + DeserializeOwned>(json: Json, normalize: bool) -> Result<T, String> {
        if json.as_object().is_some_and(|o| o.is_empty()) {
            return Ok(T::default());
        }
        deserialize_otel_json(json, normalize).map_err(|e| e.to_string())
    }

    fn legacy<T: Default + DeserializeOwned>(body: &[u8], normalize: bool) -> Result<T, String> {
        let json = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        from_value(json, normalize)
    }

    fn compare_logs(body: &[u8], hit: bool, limit: usize) {
        for normalize in [false, true] {
            let decoded = OtelJsonBody::parse_with_limit(body, &LogSource::OtelLogs, limit);
            assert_eq!(
                matches!(decoded, Ok(OtelJsonBody::Logs(_))),
                hit,
                "{}",
                String::from_utf8_lossy(body)
            );
            let actual = match decoded {
                Ok(OtelJsonBody::Logs(logs)) => Ok(logs),
                Ok(OtelJsonBody::Value(json)) => from_value(json, normalize),
                Ok(_) => panic!("unexpected variant for logs"),
                Err(OtelJsonError::Json(e)) => Err(e.to_string()),
                Err(OtelJsonError::BudgetExceeded { limit }) => {
                    panic!(
                        "unexpected budget exceeded ({limit}) for {}",
                        String::from_utf8_lossy(body)
                    )
                }
            };
            let expected = legacy::<LogsData>(body, normalize);
            assert_eq!(
                format!("{actual:?}"),
                format!("{expected:?}"),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    fn compare_traces(body: &[u8], hit: bool, limit: usize) {
        for normalize in [false, true] {
            let decoded = OtelJsonBody::parse_with_limit(body, &LogSource::OtelTraces, limit);
            assert_eq!(
                matches!(decoded, Ok(OtelJsonBody::Traces(_))),
                hit,
                "{}",
                String::from_utf8_lossy(body)
            );
            let actual = match decoded {
                Ok(OtelJsonBody::Traces(t)) => Ok(t),
                Ok(OtelJsonBody::Value(json)) => from_value(json, normalize),
                Ok(_) => panic!("unexpected variant for traces"),
                Err(OtelJsonError::Json(e)) => Err(e.to_string()),
                Err(OtelJsonError::BudgetExceeded { limit }) => {
                    panic!(
                        "unexpected budget exceeded ({limit}) for {}",
                        String::from_utf8_lossy(body)
                    )
                }
            };
            let expected = legacy::<TracesData>(body, normalize);
            assert_eq!(
                format!("{actual:?}"),
                format!("{expected:?}"),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    fn compare_metrics(body: &[u8], hit: bool, limit: usize) {
        for normalize in [false, true] {
            let decoded = OtelJsonBody::parse_with_limit(body, &LogSource::OtelMetrics, limit);
            assert_eq!(
                matches!(decoded, Ok(OtelJsonBody::Metrics(_))),
                hit,
                "{}",
                String::from_utf8_lossy(body)
            );
            let actual = match decoded {
                Ok(OtelJsonBody::Metrics(m)) => Ok(m),
                Ok(OtelJsonBody::Value(json)) => from_value(json, normalize),
                Ok(_) => panic!("unexpected variant for metrics"),
                Err(OtelJsonError::Json(e)) => Err(e.to_string()),
                Err(OtelJsonError::BudgetExceeded { limit }) => {
                    panic!(
                        "unexpected budget exceeded ({limit}) for {}",
                        String::from_utf8_lossy(body)
                    )
                }
            };
            let expected = legacy::<MetricsData>(body, normalize);
            assert_eq!(
                format!("{actual:?}"),
                format!("{expected:?}"),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn typed_records_match_with_arbitrary_field_order_and_escapes() {
        let body = br#"{
          "resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"18446744073709551615","observedTimeUnixNano":17,
             "severityNumber":-3,"severityText":"warn","eventName":"e\u2603","flags":5,
             "droppedAttributesCount":4,"traceId":"0A10","spanId":"fF",
             "attributes":[{"value":{"intValue":"-9223372036854775808"},"key":"at\ntr"},
                           {"key":"two","keyStrindex":2,"value":{"intValue":9223372036854775807}}],
             "b\u006fdy":{"arrayValue":{"values":[{"bytesValue":"Y\u0051=="},{"boolValue":false},
               {"kvlistValue":{"values":[{"key":"leaf","value":{"stringValue":"a\tb"}}]}}]}}},
            {}
          ],"schemaUrl":"schema","scope":{"version":"1","name":"s","droppedAttributesCount":3,
             "attributes":[{"key":"pi","value":{"doubleValue":3.14159}}]}}],
          "schemaUrl":"rs","resource":{"entityRefs":[],"droppedAttributesCount":1,"attributes":[{"key":"x"}]}}]
        }"#;
        compare_logs(body, true, SCRATCH_BYTES);
        compare_logs(b" {} ", true, SCRATCH_BYTES);
    }

    #[test]
    fn generated_sdk_records_use_the_fast_path() {
        let data = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord::default()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        compare_logs(&serde_json::to_vec(&data).unwrap(), true, SCRATCH_BYTES);
    }

    #[test]
    fn differential_traces_fast_path_matches_serde_across_shapes() {
        let rich = TracesData {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("checkout".into())),
                        }),
                        ..Default::default()
                    }],
                    dropped_attributes_count: 1,
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "otel-rs".into(),
                        version: "0.32".into(),
                        attributes: vec![KeyValue {
                            key: "scope.flag".into(),
                            value: Some(AnyValue {
                                value: Some(Value::BoolValue(true)),
                            }),
                            ..Default::default()
                        }],
                        dropped_attributes_count: 2,
                    }),
                    spans: vec![
                        Span {
                            trace_id: (0..16).collect(),
                            span_id: vec![1, 2, 3, 4, 5, 6, 7, 8],
                            trace_state: "vendor=1".into(),
                            parent_span_id: vec![8, 7, 6, 5, 4, 3, 2, 1],
                            flags: 257,
                            name: "GET /orders".into(),
                            kind: 2,
                            start_time_unix_nano: 1_700_000_000_000_000_000,
                            end_time_unix_nano: 1_700_000_000_050_000_000,
                            attributes: vec![
                                KeyValue {
                                    key: "http.status_code".into(),
                                    value: Some(AnyValue {
                                        value: Some(Value::IntValue(200)),
                                    }),
                                    ..Default::default()
                                },
                                KeyValue {
                                    key: "tags".into(),
                                    value: Some(AnyValue {
                                        value: Some(Value::ArrayValue(ArrayValue {
                                            values: vec![AnyValue {
                                                value: Some(Value::StringValue("fast".into())),
                                            }],
                                        })),
                                    }),
                                    ..Default::default()
                                },
                            ],
                            dropped_attributes_count: 3,
                            events: vec![span::Event {
                                time_unix_nano: 1_700_000_000_010_000_000,
                                name: "cache.hit".into(),
                                attributes: vec![KeyValue {
                                    key: "key".into(),
                                    value: Some(AnyValue {
                                        value: Some(Value::StringValue("item-1".into())),
                                    }),
                                    ..Default::default()
                                }],
                                dropped_attributes_count: 1,
                            }],
                            dropped_events_count: 0,
                            links: vec![span::Link {
                                trace_id: vec![0xaa; 16],
                                span_id: vec![0xbb; 8],
                                trace_state: "other=2".into(),
                                attributes: vec![],
                                dropped_attributes_count: 0,
                                flags: 1,
                            }],
                            dropped_links_count: 2,
                            status: Some(Status {
                                message: "ok".into(),
                                code: 1,
                            }),
                        },
                        Span::default(),
                    ],
                    schema_url: "https://otel.io/schema/1".into(),
                }],
                schema_url: "https://otel.io/resource/1".into(),
            }],
        };
        compare_traces(&serde_json::to_vec(&rich).unwrap(), true, SCRATCH_BYTES);
        compare_traces(b"{}", true, SCRATCH_BYTES);
        compare_traces(traces(r#"{"status":null}"#).as_bytes(), true, SCRATCH_BYTES);
        // Fallback edge cases must still match serde exactly
        for (span_json, hit) in [
            (r#"{"unknownField":1}"#, false),
            (r#"{"name":"a","name":"b"}"#, false),
            (r#"{"traceId":"not-hex"}"#, false),
            (
                r#"{"attributes":[{"key":"a","value":{"arrayValue":{}}}]}"#,
                false,
            ),
        ] {
            compare_traces(traces(span_json).as_bytes(), hit, SCRATCH_BYTES);
        }
    }

    #[test]
    fn differential_metrics_fast_path_matches_serde_across_all_metric_types() {
        let exemplar = Exemplar {
            filtered_attributes: vec![KeyValue {
                key: "ex".into(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue("1".into())),
                }),
                ..Default::default()
            }],
            time_unix_nano: 1_700_000_000_000_000_000,
            span_id: vec![1; 8],
            trace_id: vec![2; 16],
            value: Some(exemplar::Value::AsDouble(4.25)),
        };
        let rich = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("api".into())),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "metrics-sdk".into(),
                        version: "1.0".into(),
                        ..Default::default()
                    }),
                    metrics: vec![
                        Metric {
                            name: "cpu.usage".into(),
                            description: "CPU %".into(),
                            unit: "%".into(),
                            metadata: vec![KeyValue {
                                key: "meta".into(),
                                value: Some(AnyValue {
                                    value: Some(Value::StringValue("v".into())),
                                }),
                                ..Default::default()
                            }],
                            data: Some(metric::Data::Gauge(Gauge {
                                data_points: vec![
                                    NumberDataPoint {
                                        attributes: vec![],
                                        start_time_unix_nano: 100,
                                        time_unix_nano: 200,
                                        exemplars: vec![exemplar.clone()],
                                        flags: 0,
                                        value: Some(number_data_point::Value::AsDouble(42.5)),
                                    },
                                    NumberDataPoint {
                                        time_unix_nano: 300,
                                        value: Some(number_data_point::Value::AsInt(-7)),
                                        ..Default::default()
                                    },
                                ],
                            })),
                        },
                        Metric {
                            name: "http.requests".into(),
                            data: Some(metric::Data::Sum(Sum {
                                data_points: vec![NumberDataPoint {
                                    time_unix_nano: 400,
                                    value: Some(number_data_point::Value::AsInt(100)),
                                    ..Default::default()
                                }],
                                aggregation_temporality: 2,
                                is_monotonic: true,
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "http.latency".into(),
                            data: Some(metric::Data::Histogram(Histogram {
                                data_points: vec![HistogramDataPoint {
                                    attributes: vec![],
                                    start_time_unix_nano: 100,
                                    time_unix_nano: 500,
                                    count: 3,
                                    sum: Some(15.5),
                                    bucket_counts: vec![1, 2, 0],
                                    explicit_bounds: vec![1.0, 10.0],
                                    exemplars: vec![exemplar],
                                    flags: 0,
                                    min: Some(0.5),
                                    max: Some(9.5),
                                }],
                                aggregation_temporality: 2,
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "http.exp_latency".into(),
                            data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                                data_points: vec![ExponentialHistogramDataPoint {
                                    attributes: vec![],
                                    start_time_unix_nano: 100,
                                    time_unix_nano: 600,
                                    count: 5,
                                    sum: Some(25.0),
                                    scale: 2,
                                    zero_count: 1,
                                    positive: Some(exponential_histogram_data_point::Buckets {
                                        offset: 0,
                                        bucket_counts: vec![2, 2],
                                    }),
                                    negative: None,
                                    flags: 0,
                                    exemplars: vec![],
                                    min: Some(0.0),
                                    max: Some(12.0),
                                    zero_threshold: 0.001,
                                }],
                                aggregation_temporality: 1,
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "rpc.summary".into(),
                            data: Some(metric::Data::Summary(Summary {
                                data_points: vec![SummaryDataPoint {
                                    attributes: vec![],
                                    start_time_unix_nano: 100,
                                    time_unix_nano: 700,
                                    count: 10,
                                    sum: 55.0,
                                    quantile_values: vec![
                                        summary_data_point::ValueAtQuantile {
                                            quantile: 0.5,
                                            value: 4.5,
                                        },
                                        summary_data_point::ValueAtQuantile {
                                            quantile: 0.99,
                                            value: 9.8,
                                        },
                                    ],
                                    flags: 0,
                                }],
                            })),
                            ..Default::default()
                        },
                        Metric::default(),
                    ],
                    schema_url: "https://otel.io/metrics/1".into(),
                }],
                schema_url: "https://otel.io/resource/1".into(),
            }],
        };
        compare_metrics(&serde_json::to_vec(&rich).unwrap(), true, SCRATCH_BYTES);
        compare_metrics(b"{}", true, SCRATCH_BYTES);

        // Edge cases that must miss cleanly and match serde
        for (metric_json, hit) in [
            (r#"{"name":"m","gauge":{"dataPoints":false}}"#, false),
            (
                r#"{"name":"m","gauge":{"dataPoints":[]},"sum":{"dataPoints":[]}}"#,
                false,
            ),
            (
                r#"{"name":"m","gauge":{"dataPoints":[{"asDouble":1.0,"asInt":2}]}}"#,
                false,
            ),
            (
                r#"{"name":"m","summary":{"dataPoints":[{"quantileValues":[{"quantile":"NaN","value":1.0}]}]}}"#,
                false,
            ),
            (
                r#"{"name":"m","exponentialHistogram":{"dataPoints":[{}]}}"#,
                false,
            ),
            (r#"{"name":"m","unknown":123}"#, false),
        ] {
            compare_metrics(metrics(metric_json).as_bytes(), hit, SCRATCH_BYTES);
        }
    }

    #[test]
    fn ambiguous_and_malformed_fields_return_to_the_value_decoder() {
        for (record, hit) in [
            (r#"{}"#, true),
            (r#"{"body":null}"#, true),
            (r#"{"attributes":null}"#, false),
            (r#"{"eventName":"first","event\u004eame":"last"}"#, false),
            (
                r#"{"body":{"stringValue":false,"stringValue":"last"}}"#,
                false,
            ),
            (r#"{"body":{"intValue":1,"boolValue":false}}"#, false),
            (r#"{"body":{}}"#, false),
            (r#"{"body":{"kvlistValue":{}}}"#, false),
            (r#"{"body":{"arrayValue":{}}}"#, false),
            (r#"{"attributes":[{"value":null}]}"#, false),
            (r#"{"attributes":[{"key":"x","value":null}]}"#, true),
            (r#"{"unknown":{"duplicate":1,"duplicate":2}}"#, false),
            (r#"{"body":{"unknown":"x","intValue":"4"}}"#, false),
            (r#"{"body":{"intValue":"9223372036854775808"}}"#, false),
            (r#"{"body":{"intValue":1.0}}"#, false),
            (r#"{"spanId":"bad"}"#, false),
            (r#"{"body":{"bytesValue":"!"}}"#, false),
        ] {
            compare_logs(logs(record).as_bytes(), hit, SCRATCH_BYTES);
        }
        compare_logs(
            br#"{"resourceLogs":false,"resourceLogs":[]}"#,
            false,
            SCRATCH_BYTES,
        );
        compare_logs(br#"{"unknown":[]}"#, false, SCRATCH_BYTES);
    }

    #[test]
    fn double_tokens_match_the_value_decoder() {
        for (token, hit) in [
            ("-0", true),
            ("-0.0", true),
            ("1e-300", true),
            ("9007199254740993", true),
            ("1.7976931348623157e308", true),
            ("1e309", false),
            (r#""NaN""#, false),
            (r#""Infinity""#, false),
        ] {
            let raw = logs(&format!(r#"{{"body":{{"doubleValue":{token}}}}}"#));
            compare_logs(raw.as_bytes(), hit, SCRATCH_BYTES);
            if hit {
                let bits = |data: LogsData| {
                    let any = data.resource_logs[0].scope_logs[0].log_records[0]
                        .body
                        .as_ref()
                        .unwrap();
                    let Some(Value::DoubleValue(n)) = any.value else {
                        panic!("expected double")
                    };
                    n.to_bits()
                };
                assert_eq!(
                    bits(
                        try_decode_with_limit::<LogsData>(raw.as_bytes(), SCRATCH_BYTES)
                            .unwrap()
                            .unwrap()
                    ),
                    bits(legacy(raw.as_bytes(), false).unwrap())
                );
            }
        }
    }

    #[test]
    fn budget_exceeded_returns_error_instead_of_falling_back_to_unbounded_value() {
        // Fast path budget exceeded for Logs, Traces, and Metrics
        let five_logs = logs("{},{},{},{},{}");
        let four_log_slots =
            five_logs.len() * 2 + 2 * ALLOCATION_OVERHEAD + 4 * size_of::<LogRecord>();
        assert!(matches!(
            OtelJsonBody::parse_with_limit(
                five_logs.as_bytes(),
                &LogSource::OtelLogs,
                four_log_slots
            ),
            Err(OtelJsonError::BudgetExceeded { limit }) if limit == four_log_slots
        ));

        let five_spans = traces("{},{},{},{},{}");
        let four_span_slots =
            five_spans.len() * 2 + 2 * ALLOCATION_OVERHEAD + 4 * size_of::<Span>();
        assert!(matches!(
            OtelJsonBody::parse_with_limit(
                five_spans.as_bytes(),
                &LogSource::OtelTraces,
                four_span_slots
            ),
            Err(OtelJsonError::BudgetExceeded { limit }) if limit == four_span_slots
        ));

        let five_metrics = metrics("{},{},{},{},{}");
        let four_metric_slots =
            five_metrics.len() * 2 + 2 * ALLOCATION_OVERHEAD + 4 * size_of::<Metric>();
        assert!(matches!(
            OtelJsonBody::parse_with_limit(
                five_metrics.as_bytes(),
                &LogSource::OtelMetrics,
                four_metric_slots
            ),
            Err(OtelJsonError::BudgetExceeded { limit }) if limit == four_metric_slots
        ));

        // Attacker adding an unknown key to force the Value fallback path is ALSO bounded!
        let fallback_bomb = format!(
            r#"{{"unknown":1,"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{}]}}]}}]}}"#,
            vec!["{}"; 50].join(",")
        );
        let tiny_limit = fallback_bomb.len() * 2 + 256;
        assert!(matches!(
            OtelJsonBody::parse_with_limit(
                fallback_bomb.as_bytes(),
                &LogSource::OtelLogs,
                tiny_limit
            ),
            Err(OtelJsonError::BudgetExceeded { limit }) if limit == tiny_limit
        ));
    }

    #[test]
    fn trailing_bytes_discard_the_whole_prefix() {
        let raw = logs(r#"{"body":{"intValue":"11"}},{"body":{"intValue":12}}"#);
        compare_logs(raw.as_bytes(), true, SCRATCH_BYTES);
        compare_logs(format!("{raw} garbage").as_bytes(), false, SCRATCH_BYTES);
        compare_logs(&raw.as_bytes()[..raw.len() - 1], false, SCRATCH_BYTES);
        compare_logs(br#"{"resourceLogs":3} garbage"#, false, SCRATCH_BYTES);
    }

    #[test]
    fn nested_collections_respect_the_json_recursion_limit() {
        let mut value = r#"{"intValue":"1"}"#.to_string();
        for _ in 0..48 {
            value = format!(r#"{{"arrayValue":{{"values":[{value}]}}}}"#);
        }
        let raw = logs(&format!(r#"{{"body":{value}}}"#));
        compare_logs(raw.as_bytes(), false, SCRATCH_BYTES);
        assert!(
            legacy::<LogsData>(raw.as_bytes(), false)
                .unwrap_err()
                .contains("recursion limit")
        );
    }

    #[test]
    fn trailing_unknown_or_duplicate_resource_key_replays_original_bytes() {
        let raw = logs(r#"{"body":{"intValue":"11"}}"#);
        let prefix = raw.strip_suffix('}').unwrap();
        for suffix in [r#","unknown":{"nested":"x"}}"#, r#","resourceLogs":[]}"#] {
            compare_logs(format!("{prefix}{suffix}").as_bytes(), false, SCRATCH_BYTES);
        }
    }

    #[test]
    fn small_separately_allocated_keys_count_towards_decoded_size() {
        let keys = std::iter::repeat_n(r#"{"key":"x"}"#, 65)
            .collect::<Vec<_>>()
            .join(",");
        let raw = logs(&format!(r#"{{"attributes":[{keys}]}}"#));
        // Fit all repeated structs and their vector allocation charges,
        // plus eight bytes per key. Only the individual string allocation
        // overhead exceeds this record limit.
        let mut scratch = Scratch {
            remaining: SCRATCH_BYTES,
            record_limit: size_of::<LogRecord>()
                + (128 + 64) * size_of::<KeyValue>()
                + 6 * ALLOCATION_OVERHEAD
                + 65 * 8,
            budget_exceeded: false,
        };
        let mut de = serde_json::Deserializer::from_str(&raw);
        assert!(
            Object::<LogsData>::new(&mut scratch)
                .deserialize(&mut de)
                .is_err()
        );
        assert!(scratch.budget_exceeded);
        compare_logs(raw.as_bytes(), true, SCRATCH_BYTES);
    }

    #[test]
    fn malformed_metric_data_preserves_the_generated_oneof_result() {
        let body = br#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"m","gauge":{"dataPoints":false}}]}]}]}"#;
        let OtelJsonBody::Value(json) = OtelJsonBody::parse(body, &LogSource::OtelMetrics).unwrap()
        else {
            panic!("expected Value fallback for malformed metric data")
        };
        let expected: MetricsData =
            deserialize_otel_json(serde_json::from_slice(body).unwrap(), false).unwrap();
        let actual: MetricsData = deserialize_otel_json(json, false).unwrap();
        assert_eq!(actual, expected);
        assert!(
            actual.resource_metrics[0].scope_metrics[0].metrics[0]
                .data
                .is_none()
        );
    }
}
