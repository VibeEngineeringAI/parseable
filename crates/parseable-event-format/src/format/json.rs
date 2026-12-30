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
 *
 */

#![allow(deprecated)]

use anyhow::anyhow;
use arrow::compute::kernels::cast_utils::{Parser, string_to_datetime};
use arrow::util::bit_util::round_upto_multiple_of_64;
use arrow_array::builder::{
    BooleanBuilder, Date32Builder, Float32Builder, Float64Builder, Int8Builder, Int16Builder,
    Int32Builder, Int64Builder, StringBuilder, TimestampMillisecondBuilder, UInt8Builder,
    UInt16Builder, UInt32Builder, UInt64Builder,
};
use arrow_array::types::{ArrowPrimitiveType, Date32Type};
use arrow_array::{
    Array, ArrayRef, BooleanArray, PrimitiveArray, RecordBatch, RecordBatchOptions, StringArray,
    TimestampMillisecondArray, cast::AsArray,
};
use arrow_json::reader::{ReaderBuilder, infer_json_schema_from_iterator};
use arrow_schema::{DataType, Field, Fields, Schema, TimeUnit};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use itertools::Itertools;
use rayon::prelude::*;
use serde_json::Value;
use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};
use tracing::{error, info_span};

use super::EventFormat;
use super::{detect_schema_conflicts, rename_conflicting_fields_in_json};
use parseable_common::{SchemaVersion, StreamType, TelemetryType};
use parseable_json::{
    flatten::{
        FlattenBudget, FlattenCost, err_unsafe_character, is_unsafe_in_file_name, string_json_len,
    },
    strict::{CompactKey, FlatRowSink, parse_flat_rows},
};

pub struct Event {
    pub json: Value,
    pub p_timestamp: DateTime<Utc>,
}

/// Staging batches plus input-order row references for event observers.
pub struct PartitionedEvents {
    pub events: Vec<super::Event>,
    // (staging event, row offset, original JSON size, original timestamp)
    rows: Vec<(usize, usize, u64, NaiveDateTime)>,
}

impl std::ops::Deref for PartitionedEvents {
    type Target = [super::Event];
    fn deref(&self) -> &Self::Target {
        &self.events
    }
}

impl PartitionedEvents {
    #[cfg(any(test, feature = "test-support"))]
    pub fn ordered_rows(&self) -> impl Iterator<Item = super::Event> + '_ {
        self.rows.iter().map(|&(index, offset, size, timestamp)| {
            let mut event = self.events[index].clone();
            event.rb = event.rb.slice(offset, 1);
            event.origin_size = size;
            event.parsed_timestamp = timestamp;
            event
        })
    }

    pub fn process_with<'s, E>(
        &'s self,
        mut stage: impl FnMut(&super::Event) -> Result<(), E>,
        mut observe: impl FnMut(&'s super::Event, usize, u64, NaiveDateTime),
    ) -> Result<(), E> {
        let mut completed = 0;
        let mut result = Ok(());
        for event in &self.events {
            if let Err(error) = stage(event) {
                result = Err(error);
                break;
            }
            completed += 1;
        }
        // Account every completed group, including rows beyond a failed group
        // in input order. Never retry staging after an error.
        for &(group, offset, size, timestamp) in &self.rows {
            if group < completed {
                observe(&self.events[group], offset, size, timestamp);
            }
        }
        result
    }
}

/// Per-date accounting totals for one `PartitionedEvents::process` call.
///
/// Stats and billing counters are labelled by stream, origin, tenant,
/// telemetry type and date, and every counter is additive, so one `observe`
/// per distinct label set with the summed size and row count records exactly
/// what one call per row did, without a Prometheus label lookup per row.
/// Events of one request share everything but the date; label sets keep
/// first-seen order and requests almost always hit a single date, so a linear
/// scan is cheapest.
#[derive(Default)]
pub struct DateTotals<'a> {
    // (date, representative event, total size, row count, first timestamp)
    dates: Vec<(NaiveDate, &'a super::Event, u64, usize, NaiveDateTime)>,
}

impl<'a> DateTotals<'a> {
    pub fn add(&mut self, event: &'a super::Event, size: u64, timestamp: NaiveDateTime) {
        let date = timestamp.date();
        if let Some(entry) = self.dates.iter_mut().rev().find(|entry| {
            entry.0 == date
                && entry.1.stream_name == event.stream_name
                && entry.1.origin_format == event.origin_format
                && entry.1.telemetry_type == event.telemetry_type
                && entry.1.tenant_id == event.tenant_id
        }) {
            entry.2 += size;
            entry.3 += 1;
        } else {
            self.dates.push((date, event, size, 1, timestamp));
        }
    }

    #[cfg(test)]
    fn totals(&self) -> Vec<(NaiveDate, u64, usize)> {
        self.dates
            .iter()
            .map(|&(date, _, size, rows, _)| (date, size, rows))
            .collect()
    }

    pub fn into_entries(self) -> Vec<(NaiveDate, &'a super::Event, u64, usize, NaiveDateTime)> {
        self.dates
    }
}

fn decode_rows(
    data: &[impl Borrow<Value> + serde::Serialize],
    schema: Arc<Schema>,
) -> anyhow::Result<RecordBatch> {
    let _span = info_span!("json_to_recordbatch", record_count = data.len()).entered();
    if data.is_empty() {
        return Err(anyhow!("JSON batch must contain at least one event"));
    }
    // Scalar columns are built straight from the values. Anything else, and
    // every batch that does not decode, is left to Arrow's JSON decoder.
    if let Some(rb) = decode_rows_direct(data, &schema) {
        return Ok(rb);
    }
    decode_rows_arrow_json(data, schema)
}

/// Decodes rows with Arrow's JSON decoder, which first copies every row onto
/// its tape. Handles every type and reports the decoding errors.
fn decode_rows_arrow_json(
    data: &[impl serde::Serialize],
    schema: Arc<Schema>,
) -> anyhow::Result<RecordBatch> {
    let mut reader = ReaderBuilder::new(schema)
        .with_batch_size(round_upto_multiple_of_64(data.len()))
        .with_coerce_primitive(false)
        .build_decoder()?;
    reader.serialize(data)?;
    match reader.flush() {
        Ok(Some(rb)) => Ok(rb),
        Err(err) => Err(anyhow!("Failed to create recordbatch due to {:?}", err)),
        Ok(None) => Err(anyhow!("JSON decoder produced no record batch")),
    }
}

/// The Arrow builder of a scalar column that is built without Arrow's JSON
/// decoder.
///
/// Every `append_*` takes a JSON scalar the way the decoder takes it for the
/// column's type (with `coerce_primitive` off), and returns `None` for
/// everything it does not take in exactly that way: a value the decoder
/// rejects, and one it converts by a rule not repeated here, such as a string
/// in a number column or a float in an integer one. The caller then gives the
/// whole batch to the decoder.
enum ColumnBuilder {
    Boolean(BooleanBuilder),
    Int8(Int8Builder),
    Int16(Int16Builder),
    Int32(Int32Builder),
    Int64(Int64Builder),
    UInt8(UInt8Builder),
    UInt16(UInt16Builder),
    UInt32(UInt32Builder),
    UInt64(UInt64Builder),
    Float32(Float32Builder),
    Float64(Float64Builder),
    Utf8(StringBuilder),
    TimestampMillis(TimestampMillisecondBuilder),
    Date32(Date32Builder),
}

/// Runs `$body` with `$builder` bound to the builder of any variant
macro_rules! each_builder {
    ($column:expr, $builder:ident => $body:expr) => {
        match $column {
            ColumnBuilder::Boolean($builder) => $body,
            ColumnBuilder::Int8($builder) => $body,
            ColumnBuilder::Int16($builder) => $body,
            ColumnBuilder::Int32($builder) => $body,
            ColumnBuilder::Int64($builder) => $body,
            ColumnBuilder::UInt8($builder) => $body,
            ColumnBuilder::UInt16($builder) => $body,
            ColumnBuilder::UInt32($builder) => $body,
            ColumnBuilder::UInt64($builder) => $body,
            ColumnBuilder::Float32($builder) => $body,
            ColumnBuilder::Float64($builder) => $body,
            ColumnBuilder::Utf8($builder) => $body,
            ColumnBuilder::TimestampMillis($builder) => $body,
            ColumnBuilder::Date32($builder) => $body,
        }
    };
}

impl ColumnBuilder {
    /// Whether `new` builds a column of the type, without building one
    fn builds(data_type: &DataType) -> bool {
        matches!(
            data_type,
            DataType::Boolean
                | DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Float32
                | DataType::Float64
                | DataType::Utf8
                | DataType::Timestamp(TimeUnit::Millisecond, None)
                | DataType::Date32
        )
    }

    /// `None` for a type that is left to Arrow's JSON decoder: nested types,
    /// `Float16`, and timestamps of another unit or with a time zone.
    fn new(data_type: &DataType, rows: usize) -> Option<Self> {
        Some(match data_type {
            DataType::Boolean => Self::Boolean(BooleanBuilder::with_capacity(rows)),
            DataType::Int8 => Self::Int8(Int8Builder::with_capacity(rows)),
            DataType::Int16 => Self::Int16(Int16Builder::with_capacity(rows)),
            DataType::Int32 => Self::Int32(Int32Builder::with_capacity(rows)),
            DataType::Int64 => Self::Int64(Int64Builder::with_capacity(rows)),
            DataType::UInt8 => Self::UInt8(UInt8Builder::with_capacity(rows)),
            DataType::UInt16 => Self::UInt16(UInt16Builder::with_capacity(rows)),
            DataType::UInt32 => Self::UInt32(UInt32Builder::with_capacity(rows)),
            DataType::UInt64 => Self::UInt64(UInt64Builder::with_capacity(rows)),
            DataType::Float32 => Self::Float32(Float32Builder::with_capacity(rows)),
            DataType::Float64 => Self::Float64(Float64Builder::with_capacity(rows)),
            DataType::Utf8 => Self::Utf8(StringBuilder::with_capacity(rows, rows * 16)),
            DataType::Timestamp(TimeUnit::Millisecond, None) => {
                Self::TimestampMillis(TimestampMillisecondBuilder::with_capacity(rows))
            }
            DataType::Date32 => Self::Date32(Date32Builder::with_capacity(rows)),
            _ => return None,
        })
    }

    fn append_nulls(&mut self, rows: usize) {
        each_builder!(self, builder => builder.append_nulls(rows))
    }

    fn append_bool(&mut self, value: bool) -> Option<()> {
        match self {
            Self::Boolean(builder) => builder.append_value(value),
            _ => return None,
        }
        Some(())
    }

    /// A non-negative integer. An integer column takes it when it is in the
    /// range of the column's type.
    fn append_u64(&mut self, value: u64) -> Option<()> {
        match self {
            Self::Int8(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int16(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int32(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int64(builder) => builder.append_value(value.try_into().ok()?),
            Self::UInt8(builder) => builder.append_value(value.try_into().ok()?),
            Self::UInt16(builder) => builder.append_value(value.try_into().ok()?),
            Self::UInt32(builder) => builder.append_value(value.try_into().ok()?),
            Self::UInt64(builder) => builder.append_value(value),
            Self::Float64(builder) => builder.append_value(value as f64),
            _ => return None,
        }
        Some(())
    }

    /// A negative integer
    fn append_i64(&mut self, value: i64) -> Option<()> {
        match self {
            Self::Int8(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int16(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int32(builder) => builder.append_value(value.try_into().ok()?),
            Self::Int64(builder) => builder.append_value(value),
            Self::Float64(builder) => builder.append_value(value as f64),
            _ => return None,
        }
        Some(())
    }

    /// A number that is not an integer of 64 bits. The decoder truncates it
    /// for an integer column, which is not repeated here.
    fn append_f64(&mut self, value: f64) -> Option<()> {
        match self {
            Self::Float32(builder) => builder.append_value(value as f32),
            Self::Float64(builder) => builder.append_value(value),
            _ => return None,
        }
        Some(())
    }

    /// A string of rows that have been through `to_data`
    fn append_str(&mut self, value: &str) -> Option<()> {
        match self {
            Self::Utf8(builder) => builder.append_value(value),
            Self::TimestampMillis(builder) => {
                builder.append_value(string_to_datetime(&Utc, value).ok()?.timestamp_millis())
            }
            Self::Date32(builder) => builder.append_value(Date32Type::parse(value)?),
            _ => return None,
        }
        Some(())
    }

    /// `append_str` for a string that has not been through `to_data`: taken
    /// only when `known_scalar_schema` accepts it for an existing field of a
    /// dynamic schema. That is narrower for a timestamp, and never holds for
    /// a date.
    fn append_known_str(&mut self, value: &str) -> Option<()> {
        match self {
            Self::Utf8(builder) => builder.append_value(value),
            Self::TimestampMillis(builder) => {
                builder.append_value(super::parse_compatible_timestamp(value)?.timestamp_millis())
            }
            _ => return None,
        }
        Some(())
    }

    fn finish(&mut self) -> ArrayRef {
        each_builder!(self, builder => finish_array(builder.finish()))
    }
}

/// Rows from which a finished column gives back buffer capacity it does not
/// use. This is the row count from which the staging writer compresses a
/// batch whatever its size (`MIN_COMPRESSED_BATCH_ROWS`). Below it the writer
/// goes by the memory the batch holds, capacity included, so the buffers of a
/// smaller batch are left as the builders made them and that choice stays
/// what it was.
const SHRINK_MIN_ROWS: usize = 100;

/// Unused capacity a column keeps on top of a quarter of what it uses.
/// Giving back less than this is not worth a reallocation.
const SHRINK_MIN_SLACK_BYTES: usize = 4096;

/// Bytes of the buffers of a finished column that hold its rows, as opposed
/// to the capacity its builder allocated them with.
trait UsedBufferBytes: Array {
    fn used_buffer_bytes(&self) -> usize;
}

fn null_buffer_bytes(array: &impl Array) -> usize {
    array.nulls().map_or(0, |nulls| nulls.buffer().len())
}

impl<T: ArrowPrimitiveType> UsedBufferBytes for PrimitiveArray<T> {
    fn used_buffer_bytes(&self) -> usize {
        self.values().inner().len() + null_buffer_bytes(self)
    }
}

impl UsedBufferBytes for BooleanArray {
    fn used_buffer_bytes(&self) -> usize {
        self.values().inner().len() + null_buffer_bytes(self)
    }
}

impl UsedBufferBytes for StringArray {
    fn used_buffer_bytes(&self) -> usize {
        self.offsets().inner().inner().len() + self.values().len() + null_buffer_bytes(self)
    }
}

/// The column a builder finished, without the buffer capacity it did not
/// come to use when that is a material part of it.
///
/// A builder is sized for the rows a batch is expected to have and grows by
/// doubling, so a finished column can hold a multiple of its data in
/// capacity, and a staged batch keeps its columns for as long as it is
/// cached. The column's rows are not touched: its buffers, which nothing else
/// refers to yet, are reallocated to the length they already have.
fn finish_array<A: UsedBufferBytes + 'static>(mut array: A) -> ArrayRef {
    if array.len() >= SHRINK_MIN_ROWS {
        let used = array.used_buffer_bytes();
        if array.get_buffer_memory_size() > used + used / 4 + SHRINK_MIN_SLACK_BYTES {
            array.shrink_to_fit();
        }
    }
    Arc::new(array)
}

struct DirectColumn<'a> {
    field: &'a Arc<Field>,
    builder: ColumnBuilder,
    /// Rows the builder holds. A column is only brought up to the current row
    /// when it gets a value, so a row costs nothing for the columns it lacks.
    rows: usize,
    /// Length of the field's name as a JSON string. Not measured for a
    /// column of `add_unnamed`, whose rows are not measured either.
    key_len: usize,
    compact_key: Option<CompactKey>,
}

/// The columns of a batch that is built row by row
struct DirectColumns<'a> {
    columns: Vec<DirectColumn<'a>>,
    by_name: rustc_hash::FxHashMap<&'a str, usize>,
    /// The columns of the previous row's keys, in the order of the keys. Rows
    /// of a batch mostly repeat their keys in order, which then resolves a key
    /// by one comparison instead of a hash lookup.
    order: Vec<usize>,
    /// Keys of the current row resolved so far
    position: usize,
    /// Rows completed
    row: usize,
}

impl<'a> DirectColumns<'a> {
    fn with_capacity(columns: usize) -> Self {
        Self {
            columns: Vec::with_capacity(columns),
            by_name: rustc_hash::FxHashMap::with_capacity_and_hasher(columns, Default::default()),
            order: Vec::with_capacity(columns),
            position: 0,
            row: 0,
        }
    }

    /// Adds a column for `field`, expected to hold `rows` rows. `None` when
    /// its type is not built here or a column of its name exists.
    fn add(&mut self, field: &'a Arc<Field>, rows: usize) -> Option<usize> {
        let builder = ColumnBuilder::new(field.data_type(), rows)?;
        let column = self.columns.len();
        if self.by_name.insert(field.name().as_str(), column).is_some() {
            return None;
        }
        let compact_key = CompactKey::new(field.name());
        let key_len = if compact_key.is_some() {
            // A cached key is short and contains no bytes to escape.
            field.name().len() + 2
        } else {
            string_json_len(field.name())?
        };
        self.columns.push(DirectColumn {
            field,
            builder,
            rows: 0,
            key_len,
            compact_key,
        });
        Some(column)
    }

    /// The columns of a batch whose keys are resolved by the caller, which
    /// adds them with `add_unnamed`: no column is found by its name.
    fn unnamed(columns: usize) -> Self {
        Self {
            columns: Vec::with_capacity(columns),
            by_name: rustc_hash::FxHashMap::default(),
            order: Vec::with_capacity(columns),
            position: 0,
            row: 0,
        }
    }

    /// `add` without the lookup by name: the caller knows the field from its
    /// column. `None` when the type of the field is not built here.
    fn add_unnamed(&mut self, field: &'a Arc<Field>, rows: usize) -> Option<usize> {
        let builder = ColumnBuilder::new(field.data_type(), rows)?;
        self.columns.push(DirectColumn {
            field,
            builder,
            rows: 0,
            key_len: 0,
            compact_key: None,
        });
        Some(self.columns.len() - 1)
    }

    /// The column the previous row had where the current row has its next
    /// key, when that key is its field
    fn predicted(&self, key: &str) -> Option<usize> {
        match self.order.get(self.position) {
            Some(&column) if self.columns[column].field.name() == key => Some(column),
            _ => None,
        }
    }

    /// The column of the next key of the current row, if there is one
    fn find(&self, key: &str) -> Option<usize> {
        self.predicted(key)
            .or_else(|| self.by_name.get(key).copied())
    }

    /// Records that the next key of the current row stands for `column`.
    /// `None` when the row already has that key.
    fn take_key(&mut self, column: usize) -> Option<()> {
        if self.columns[column].rows > self.row {
            return None;
        }
        match self.order.get_mut(self.position) {
            Some(predicted) => *predicted = column,
            None => self.order.push(column),
        }
        self.position += 1;
        Some(())
    }

    /// The builder of `column`, for the value of the current row
    fn value(&mut self, column: usize) -> &mut ColumnBuilder {
        let row = self.row;
        let column = &mut self.columns[column];
        if column.rows < row {
            column.builder.append_nulls(row - column.rows);
        }
        column.rows = row + 1;
        &mut column.builder
    }

    fn end_row(&mut self) {
        self.row += 1;
        self.position = 0;
    }

    /// The array of `column` for the completed rows
    fn finish_column(&mut self, column: usize) -> ArrayRef {
        let rows = self.row;
        let column = &mut self.columns[column];
        if column.rows < rows {
            column.builder.append_nulls(rows - column.rows);
        }
        column.builder.finish()
    }

    /// The batch of the completed rows, with the columns in the order of
    /// `schema`. `None` when Arrow refuses it, as for a null in a field that
    /// is not nullable.
    fn finish(mut self, schema: Arc<Schema>) -> Option<RecordBatch> {
        let mut arrays = Vec::with_capacity(schema.fields().len());
        for field in schema.fields() {
            let column = *self.by_name.get(field.name().as_str())?;
            arrays.push(self.finish_column(column));
        }
        direct_batch(schema, arrays, self.row)
    }
}

/// The batch of `rows` rows of `arrays`. `None` when Arrow refuses it, as for
/// a null in a field that is not nullable.
fn direct_batch(schema: Arc<Schema>, arrays: Vec<ArrayRef>, rows: usize) -> Option<RecordBatch> {
    // The row count is given for a batch without columns, as of `{}`
    let options = RecordBatchOptions::new().with_row_count(Some(rows));
    RecordBatch::try_new_with_options(schema, arrays, &options).ok()
}

/// A field of the schema `decode_rows_direct` decodes rows with
enum DirectField<'a> {
    /// No row has named it so far
    Unseen(&'a Arc<Field>),
    /// Its column in the batch
    Column(usize),
}

/// Builds the batch `decode_rows_arrow_json` decodes from `data`, straight
/// from the values: the decoder first writes every key and value of every row
/// to its tape, and reads the columns from there.
///
/// `None` unless every field of `schema` is of a type `ColumnBuilder` builds
/// and every row is an object of the schema's fields with a scalar the
/// builder takes for each. This covers the batches `known_scalar_schema`
/// accepts, other than those of rare types or with a string that a static
/// schema casts. The decoder also takes over every batch it would reject, to
/// report the error.
///
/// A field gets its column, with room for every row, when a row first names
/// it. A field that no row names holds no builder while the rows are read,
/// and ends up as a column of nulls made in one piece.
fn decode_rows_direct(data: &[impl Borrow<Value>], schema: &Arc<Schema>) -> Option<RecordBatch> {
    if data.is_empty() {
        return None;
    }
    let rows = data.len();
    let fields = schema.fields();
    let mut by_name =
        rustc_hash::FxHashMap::with_capacity_and_hasher(fields.len(), Default::default());
    for field in fields {
        // What adding a column for each of them up front refused
        if !ColumnBuilder::builds(field.data_type())
            || by_name
                .insert(field.name().as_str(), DirectField::Unseen(field))
                .is_some()
        {
            return None;
        }
    }
    let mut columns = DirectColumns::unnamed(fields.len());
    for row in data {
        for (key, value) in row.borrow().as_object()? {
            let column = match columns.predicted(key) {
                Some(column) => column,
                None => {
                    // The decoder skips a key that is not in the schema; it
                    // is rare enough to leave to it
                    let field = by_name.get_mut(key.as_str())?;
                    match *field {
                        DirectField::Column(column) => column,
                        DirectField::Unseen(unseen) => {
                            let column = columns.add_unnamed(unseen, rows)?;
                            *field = DirectField::Column(column);
                            column
                        }
                    }
                }
            };
            columns.take_key(column)?;
            let builder = columns.value(column);
            match value {
                Value::Null => builder.append_nulls(1),
                Value::Bool(value) => builder.append_bool(*value)?,
                Value::Number(number) => {
                    if let Some(value) = number.as_u64() {
                        builder.append_u64(value)?
                    } else if let Some(value) = number.as_i64() {
                        builder.append_i64(value)?
                    } else {
                        builder.append_f64(number.as_f64()?)?
                    }
                }
                Value::String(value) => builder.append_str(value)?,
                Value::Array(_) | Value::Object(_) => return None,
            }
        }
        columns.end_row();
    }
    let mut arrays = Vec::with_capacity(fields.len());
    for field in fields {
        arrays.push(match by_name.get(field.name().as_str())? {
            DirectField::Column(column) => columns.finish_column(*column),
            DirectField::Unseen(_) => {
                // The nulls a column added up front would have been given
                // row by row, without the room for values it never gets
                let mut builder = ColumnBuilder::new(field.data_type(), 0)?;
                builder.append_nulls(rows);
                builder.finish()
            }
        });
    }
    direct_batch(schema.clone(), arrays, rows)
}

/// A batch built from the bytes of a request body, and the length of its
/// rows as a compact JSON array, which is what the request is accounted as.
#[derive(Debug)]
pub struct FlatJsonBatch {
    pub rb: RecordBatch,
    pub origin_size: u64,
}

/// Builds the record batch of a JSON body straight from its bytes, in one
/// pass and without a `serde_json::Value`, for the usual body: an object, or
/// an array of objects, whose keys are all existing scalar fields of the
/// stream with values of their types.
///
/// `Some` is exactly what the general path produces for the body of a stream
/// without partitions, with `LogSource::Json` and a flatten level that leaves
/// flat rows alone, all of which the caller checks:
///
/// - the body parses as a `StrictValue` (valid JSON, no duplicate keys),
/// - `flat_batch_len` takes it and charges `budget` the same, the batch's
///   `origin_size` being the length it returns,
/// - `known_scalar_schema` takes its rows, so no field is added, renamed or
///   retyped, and the batch has the fields the rows name, sorted by name,
/// - Arrow's JSON decoder decodes the rows to the same columns.
///
/// The batch is the one before `add_parseable_fields`. `None`, with `budget`
/// as it was, for every other body, including every body the general path
/// rejects, such as one naming the reserved `p_timestamp`: it then decides.
/// Only streams of schema version 1 with a dynamic schema are taken, as the
/// other ones accept and convert values by rules of their own.
pub fn try_parse_flat_json_bytes_to_recordbatch(
    bytes: &[u8],
    stream_schema: &HashMap<String, Arc<Field>>,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
    budget: &mut FlattenBudget,
) -> Option<FlatJsonBatch> {
    if schema_version != SchemaVersion::V1 || static_schema_flag {
        return None;
    }
    let first_non_ws = bytes
        .iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    let expected_rows = if first_non_ws == Some(b'{') {
        1
    } else {
        // Bound aggregate initial builder capacity across wide schemas so
        // wide arrays do not preallocate tens of megabytes up front.
        let max_for_width = (65_536 / stream_schema.len().max(1)).clamp(1, 4096);
        (bytes.len() / 128).clamp(1, max_for_width)
    };
    let mut sink = FlatBatchSink {
        stream_schema,
        columns: DirectColumns::with_capacity(stream_schema.len().min(16)),
        expected_rows,
        row_len: 0,
        rows_len: 0,
        budget: budget.clone(),
    };
    parse_flat_rows(bytes, &mut sink)?;
    let rows = sink.columns.row;
    if rows == 0 {
        return None;
    }
    // `[`, `]` and the commas between the rows
    let origin_size = (2 + (rows - 1)).checked_add(sink.rows_len)?;
    let mut fields: Vec<Arc<Field>> = sink
        .columns
        .columns
        .iter()
        .map(|column| column.field.clone())
        .collect();
    fields.sort_unstable_by(|a, b| a.name().cmp(b.name()));
    let rb = sink.columns.finish(Arc::new(Schema::new(fields)))?;
    *budget = sink.budget;
    Some(FlatJsonBatch {
        rb,
        origin_size: origin_size as u64,
    })
}

/// Builds the columns of `try_parse_flat_json_bytes_to_recordbatch`, adding
/// one for each field of the stream when a row first names it, and measures
/// the rows as `flat_batch_len` does.
struct FlatBatchSink<'a> {
    stream_schema: &'a HashMap<String, Arc<Field>>,
    columns: DirectColumns<'a>,
    /// Rows to size a new column for
    expected_rows: usize,
    /// Length of the keys and values of the current row so far, as compact
    /// JSON with the `:` of each key
    row_len: usize,
    /// Compact JSON length of all completed rows
    rows_len: usize,
    budget: FlattenBudget,
}

impl FlatBatchSink<'_> {
    /// The builder for the value of `column` in the current row, whose
    /// compact JSON length is `len`
    fn value(&mut self, column: usize, len: usize) -> Option<&mut ColumnBuilder> {
        self.row_len = self.row_len.checked_add(len)?;
        Some(self.columns.value(column))
    }
}

/// Length of an integer written in decimal
fn decimal_len(value: u64) -> usize {
    value.checked_ilog10().map_or(1, |log| log as usize + 1)
}

/// Length of a float as `serde_json` writes it (`zmij` is `serde_json`'s own
/// float formatter, avoiding `Serializer` / `io::Write` dispatch per float).
#[inline]
fn float_json_len(value: f64) -> usize {
    if !value.is_finite() {
        return "null".len();
    }
    let mut buffer = zmij::Buffer::new();
    buffer.format_finite(value).len()
}

impl FlatRowSink for FlatBatchSink<'_> {
    type Column = usize;

    #[inline]
    fn predicted_key(&self) -> Option<(&CompactKey, usize)> {
        let column = *self.columns.order.get(self.columns.position)?;
        Some((self.columns.columns[column].compact_key.as_ref()?, column))
    }

    #[inline]
    fn take_predicted(&mut self, column: usize) -> Option<()> {
        self.columns.take_key(column)?;
        // `"key":`
        self.row_len = self
            .row_len
            .checked_add(self.columns.columns[column].key_len)?
            .checked_add(1)?;
        Some(())
    }

    fn key(&mut self, key: &str) -> Option<usize> {
        let column = match self.columns.find(key) {
            Some(column) => column,
            None => {
                // The checks `known_scalar_schema` makes of a key. A reserved
                // key is left to the general path, which rejects it.
                if key.starts_with('@') || key == crate::DEFAULT_TIMESTAMP_KEY {
                    return None;
                }
                let (name, field) = self.stream_schema.get_key_value(key)?;
                if field.name() != name {
                    return None;
                }
                self.columns.add(field, self.expected_rows)?
            }
        };
        self.take_predicted(column)?;
        Some(column)
    }

    fn null(&mut self, column: usize) -> Option<()> {
        self.value(column, "null".len())?.append_nulls(1);
        Some(())
    }

    fn bool(&mut self, column: usize, value: bool) -> Option<()> {
        let len = if value { "true".len() } else { "false".len() };
        self.value(column, len)?.append_bool(value)
    }

    fn u64(&mut self, column: usize, value: u64) -> Option<()> {
        self.value(column, decimal_len(value))?.append_u64(value)
    }

    fn i64(&mut self, column: usize, value: i64) -> Option<()> {
        let len = 1 + decimal_len(value.unsigned_abs());
        self.value(column, len)?.append_i64(value)
    }

    fn f64(&mut self, column: usize, value: f64) -> Option<()> {
        self.value(column, float_json_len(value))?.append_f64(value)
    }

    fn str(&mut self, column: usize, value: &str) -> Option<()> {
        self.value(column, string_json_len(value)?)?
            .append_known_str(value)
    }

    fn str_raw(&mut self, column: usize, value: &str) -> Option<()> {
        // Borrowed directly from the JSON slice: serde_json only borrows when
        // the string had no `\`, `"`, or unescaped control byte (< 0x20), so
        // its compact JSON representation is always `value.len() + 2` bytes.
        let len = value.len().checked_add(2)?;
        self.value(column, len)?.append_known_str(value)
    }

    fn end_row(&mut self) -> Option<()> {
        // `{`, `}` and the commas between the keys
        let keys = self.columns.position;
        let len = (2 + keys.saturating_sub(1)).checked_add(self.row_len)?;
        // As `flat_batch_len` charges a row
        if len > self.budget.limits().max_bytes_per_request {
            return None;
        }
        self.budget
            .charge_event(FlattenCost {
                rows: 1,
                bytes: len,
            })
            .ok()?;
        self.rows_len = self.rows_len.checked_add(len)?;
        self.row_len = 0;
        self.columns.end_row();
        Some(())
    }
}

impl Event {
    pub fn new(json: Value, p_timestamp: DateTime<Utc>) -> Self {
        Self { json, p_timestamp }
    }
    /// Build staging groups without consuming the input. Failed conversion is
    /// replayed sequentially against the same schema, before any side effects.
    ///
    /// Records with a new field are converted one by one, and given their final
    /// types and custom fields together, see `NewTimeColumns`.
    #[allow(clippy::too_many_arguments)]
    pub fn partitioned_events(
        records: Vec<(Value, u64)>,
        p_timestamp: DateTime<Utc>,
        stream_name: &str,
        storage_schema: &HashMap<String, Arc<Field>>,
        static_schema_flag: bool,
        custom_partitions: Option<&String>,
        time_partition: Option<&String>,
        schema_version: SchemaVersion,
        p_custom_fields: &HashMap<String, String>,
        telemetry_type: TelemetryType,
        tenant_id: &Option<String>,
        infer_timestamp: bool,
        batch: bool,
    ) -> Result<PartitionedEvents, anyhow::Error> {
        let new_times = NewTimeColumns::new(
            storage_schema,
            p_custom_fields,
            schema_version,
            infer_timestamp,
        );
        let p_custom_fields = new_times.custom_fields();
        let convert = |json, origin_size| {
            Self::new(json, p_timestamp).into_event(
                stream_name.to_owned(),
                origin_size,
                storage_schema,
                static_schema_flag,
                custom_partitions,
                time_partition,
                schema_version,
                StreamType::UserDefined,
                p_custom_fields,
                telemetry_type,
                tenant_id,
                false,
            )
        };
        let typed = |mut events: PartitionedEvents| {
            new_times.apply(&mut events.events)?;
            Ok(events)
        };
        let per_record = |records: Vec<(Value, u64)>, parallel: bool| {
            let converted: Vec<_> = if parallel && records.len() >= 1024 {
                records
                    .into_par_iter()
                    .map(|(json, size)| convert(json, size))
                    .collect()
            } else {
                records
                    .into_iter()
                    .map(|(json, size)| convert(json, size))
                    .collect()
            };
            let events = converted.into_iter().collect::<Result<Vec<_>, _>>()?;
            let rows = events
                .iter()
                .enumerate()
                .map(|(index, e)| (index, 0, e.origin_size, e.parsed_timestamp))
                .collect();
            Ok(PartitionedEvents { events, rows })
        };
        if !batch
            || records.iter().any(|(json, _)| {
                json.as_object().is_some_and(|row| {
                    row.values()
                        .any(|v| matches!(v, Value::Array(_) | Value::Object(_)))
                })
            })
        {
            return per_record(records, batch).and_then(typed);
        }
        let attempt = || -> anyhow::Result<PartitionedEvents> {
            let partition_fields = custom_partitions
                .map(|s| s.split(',').collect_vec())
                .unwrap_or_default();
            struct Group {
                positions: Vec<usize>,
                partitions: HashMap<String, String>,
                timestamp: NaiveDateTime,
                known: bool,
            }
            let mut groups: Vec<Group> = Vec::new();
            let mut indices: HashMap<u64, Vec<usize>> = HashMap::new();
            let mut active_keys: Vec<String> = Vec::new();
            for (position, (json, _)) in records.iter().enumerate() {
                let known = json.as_object().is_some_and(|row| {
                    !row.contains_key(crate::DEFAULT_TIMESTAMP_KEY)
                        && !p_custom_fields.keys().any(|key| row.contains_key(key))
                }) && known_scalar_schema(
                    std::slice::from_ref(json),
                    storage_schema,
                    schema_version,
                    static_schema_flag,
                )
                .is_some();
                let partitions = if custom_partitions.is_some() {
                    extract_custom_partition_values(json, &partition_fields)?
                } else {
                    HashMap::new()
                };
                let timestamp = match time_partition {
                    Some(field) => extract_and_parse_time(json, field)?,
                    None => p_timestamp.naive_utc(),
                };
                if !known {
                    indices.clear();
                    active_keys.clear();
                    groups.push(Group {
                        positions: vec![position],
                        partitions,
                        timestamp,
                        known,
                    });
                    continue;
                }
                let row = json.as_object().unwrap();
                if row.len() != active_keys.len()
                    || !active_keys.iter().all(|k| row.contains_key(k))
                {
                    indices.clear();
                    active_keys = row.keys().cloned().collect();
                }
                let minute = timestamp.and_utc().timestamp().div_euclid(60);
                let mut hasher = DefaultHasher::new();
                minute.hash(&mut hasher);
                for (key, value) in partitions.iter().sorted_by_key(|(k, _)| *k) {
                    key.hash(&mut hasher);
                    value.hash(&mut hasher);
                }
                let key = hasher.finish();
                let index = indices.get(&key).and_then(|candidates| {
                    candidates.iter().copied().find(|&i| {
                        groups[i].partitions == partitions
                            && groups[i].timestamp.and_utc().timestamp().div_euclid(60) == minute
                    })
                });
                if let Some(index) = index {
                    groups[index].positions.push(position);
                } else {
                    indices.entry(key).or_default().push(groups.len());
                    groups.push(Group {
                        positions: vec![position],
                        partitions,
                        timestamp,
                        known,
                    });
                }
            }
            let mut events = Vec::with_capacity(groups.len());
            let mut rows = vec![(0, 0, 0, p_timestamp.naive_utc()); records.len()];
            // Insertion order is the order of each group's first input record.
            for group in groups {
                let event = if group.known {
                    let data = group.positions.iter().map(|&p| &records[p].0).collect_vec();
                    let schema = known_scalar_schema(
                        std::slice::from_ref(data[0]),
                        storage_schema,
                        schema_version,
                        static_schema_flag,
                    )
                    .unwrap();
                    let schema = super::update_field_type_in_schema(
                        Arc::new(Schema::new(schema)),
                        None,
                        time_partition,
                        None,
                        schema_version,
                        infer_timestamp,
                    );
                    let rb = decode_rows(&data, schema)?;
                    let rb = crate::arrow::add_parseable_fields(
                        rb,
                        p_timestamp,
                        p_custom_fields,
                        storage_schema,
                    )?;
                    crate::arrow::count_custom_fields_not_applied(
                        &rb,
                        p_custom_fields,
                        stream_name,
                        tenant_id,
                    );
                    super::Event {
                        rb,
                        is_first_event: false,
                        stream_name: stream_name.to_owned(),
                        origin_format: "json",
                        origin_size: group.positions.iter().map(|&p| records[p].1).sum(),
                        parsed_timestamp: group.timestamp,
                        time_partition: None,
                        custom_partition_values: group.partitions,
                        stream_type: StreamType::UserDefined,
                        telemetry_type,
                        tenant_id: tenant_id.clone(),
                    }
                } else {
                    let (json, size) = &records[group.positions[0]];
                    convert(json.clone(), *size)?
                };
                for (offset, &position) in group.positions.iter().enumerate() {
                    let timestamp = match time_partition {
                        Some(field) => extract_and_parse_time(&records[position].0, field)?,
                        None => p_timestamp.naive_utc(),
                    };
                    rows[position] = (events.len(), offset, records[position].1, timestamp);
                }
                events.push(event);
            }
            Ok(PartitionedEvents { events, rows })
        };
        match attempt() {
            Ok(events) => typed(events),
            // The attempt only builds batches; it cannot change schema, staging,
            // counters or subscribers. Replay also handles group-only failures.
            Err(_) => per_record(records, false).and_then(typed),
        }
    }
}

impl EventFormat for Event {
    type Data = Vec<Value>;

    /// Returns the time at ingestion, i.e. the `p_timestamp` value
    fn get_p_timestamp(&self) -> DateTime<Utc> {
        self.p_timestamp
    }

    // convert the incoming json to a vector of json values
    // also extract the arrow schema, tags and metadata from the incoming json
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn to_data(
        self,
        schema: &HashMap<String, Arc<Field>>,
        time_partition: Option<&String>,
        schema_version: SchemaVersion,
        static_schema_flag: bool,
        infer_timestamp: bool,
    ) -> Result<(Self::Data, Vec<Arc<Field>>, bool), anyhow::Error> {
        let stream_schema = schema;

        // incoming event may be a single json or a json array
        // but Data (type defined above) is a vector of json values
        // hence we need to convert the incoming event to a vector of json values
        let value_arr = match self.json {
            Value::Array(arr) => arr,
            value @ Value::Object(_) => vec![value],
            _ => unreachable!("flatten would have failed beforehand"),
        };

        // Common case: every key is already in the stream schema with a scalar
        // value the existing checks accept as-is. The result is then the one the
        // full path below would produce, without inferring a schema for the batch.
        if let Some(schema) = known_scalar_schema(
            &value_arr,
            stream_schema,
            schema_version,
            static_schema_flag,
        ) {
            return Ok((value_arr, schema, false));
        }

        to_data_full(
            value_arr,
            stream_schema,
            time_partition,
            schema_version,
            static_schema_flag,
            infer_timestamp,
        )
    }

    // Convert the Data type (defined above) to arrow record batch
    fn decode(data: Self::Data, schema: Arc<Schema>) -> Result<RecordBatch, anyhow::Error> {
        decode_rows(&data, schema)
    }

    /// Converts a JSON event into a Parseable Event
    fn into_event(
        self,
        stream_name: String,
        origin_size: u64,
        storage_schema: &HashMap<String, Arc<Field>>,
        static_schema_flag: bool,
        custom_partitions: Option<&String>,
        time_partition: Option<&String>,
        schema_version: SchemaVersion,
        stream_type: StreamType,
        p_custom_fields: &HashMap<String, String>,
        telemetry_type: TelemetryType,
        tenant_id: &Option<String>,
        infer_timestamp: bool,
    ) -> Result<super::Event, anyhow::Error> {
        let custom_partition_values = match custom_partitions.as_ref() {
            Some(custom_partition) => {
                let custom_partitions = custom_partition.split(',').collect_vec();
                extract_custom_partition_values(&self.json, &custom_partitions)?
            }
            None => HashMap::new(),
        };

        let parsed_timestamp = match time_partition {
            Some(time_partition) => extract_and_parse_time(&self.json, time_partition)?,
            _ => self.p_timestamp.naive_utc(),
        };

        let (rb, is_first_event) = self.into_recordbatch(
            storage_schema,
            static_schema_flag,
            time_partition,
            schema_version,
            p_custom_fields,
            infer_timestamp,
        )?;
        crate::arrow::count_custom_fields_not_applied(
            &rb,
            p_custom_fields,
            &stream_name,
            tenant_id,
        );

        Ok(super::Event {
            rb,
            stream_name,
            origin_format: "json",
            origin_size,
            is_first_event,
            parsed_timestamp,
            time_partition: None,
            custom_partition_values,
            stream_type,
            telemetry_type,
            tenant_id: tenant_id.to_owned(),
        })
    }
}

/// Gives the new columns of a request to a partitioned dataset one type. Its records with a new
/// field are converted one by one, so none of them can tell what the others have in it. They are
/// converted without `infer_timestamp` and with `custom_fields`, and then `apply` makes the new
/// columns named like a time timestamps if all their text is one, see `TimeTexts`.
///
/// Only the values of the records can make a column a timestamp. A custom field, from a request
/// header, fills its column where the records have no value, and must be a time there for the
/// column to be one. Its text cannot be told from that of a record afterwards. So if the request
/// has a custom field that is a new column named like a time, the records are converted without
/// custom fields, and `apply` adds them once the values of the records are known.
pub struct NewTimeColumns<'a> {
    storage_schema: &'a HashMap<String, Arc<Field>>,
    p_custom_fields: &'a HashMap<String, String>,
    enabled: bool,
    // Holds nothing: what the records get if the custom fields are added by `apply`
    later: Option<HashMap<String, String>>,
}

impl<'a> NewTimeColumns<'a> {
    pub fn new(
        storage_schema: &'a HashMap<String, Arc<Field>>,
        p_custom_fields: &'a HashMap<String, String>,
        schema_version: SchemaVersion,
        infer_timestamp: bool,
    ) -> Self {
        let enabled = schema_version == SchemaVersion::V1 && infer_timestamp;
        let later = enabled
            && p_custom_fields
                .keys()
                .any(|name| !storage_schema.contains_key(name) && super::is_time_field_name(name));
        Self {
            storage_schema,
            p_custom_fields,
            enabled,
            later: later.then(HashMap::new),
        }
    }

    /// The custom fields to convert the records with
    pub fn custom_fields(&self) -> &HashMap<String, String> {
        self.later.as_ref().unwrap_or(self.p_custom_fields)
    }

    /// Finishes `events`, all the records of the request. Events that brought no new field are
    /// only read if another one did.
    pub fn apply(&self, events: &mut [super::Event]) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        let times = self.time_columns(events);
        if self.later.is_some() {
            for event in events.iter_mut() {
                event.rb = crate::arrow::add_custom_fields(
                    &event.rb,
                    self.p_custom_fields,
                    self.storage_schema,
                )?;
                crate::arrow::count_custom_fields_not_applied(
                    &event.rb,
                    self.p_custom_fields,
                    &event.stream_name,
                    &event.tenant_id,
                );
            }
        }
        make_timestamps(events, &times)
    }

    /// The new text columns of `events` that are timestamps. Those named like a time have only
    /// values of records in them yet.
    fn time_columns(&self, events: &[super::Event]) -> Vec<String> {
        let mut seen = rustc_hash::FxHashSet::default();
        let mut times = Vec::new();
        for event in events.iter().filter(|event| event.is_first_event) {
            for field in event.rb.schema_ref().fields() {
                let name = field.name().as_str();
                if field.data_type() == &DataType::Utf8
                    && seen.insert(name)
                    && !self.storage_schema.contains_key(name)
                    && super::is_time_field_name(name)
                    && self.is_timestamp(events, name)
                {
                    times.push(name.to_owned());
                }
            }
        }
        times
    }

    fn is_timestamp(&self, events: &[super::Event], name: &str) -> bool {
        let mut texts = super::TimeTexts::default();
        let mut missing = false;
        for event in events {
            let Some(column) = event.rb.column_by_name(name) else {
                missing = true;
                continue;
            };
            for text in column
                .as_string_opt::<i32>()
                .into_iter()
                .flatten()
                .flatten()
            {
                texts.add(text);
            }
            if texts.any_other {
                return false;
            }
        }
        let header = self.p_custom_fields.get(name).filter(|_| missing);
        texts.any_time && header.is_none_or(|header| super::is_arrow_timestamp(header))
    }
}

/// Decodes the text columns `times` of `events`, whose every text is a time
fn make_timestamps(events: &mut [super::Event], times: &[String]) -> Result<(), anyhow::Error> {
    if times.is_empty() {
        return Ok(());
    }
    for event in events {
        let schema = event.rb.schema_ref();
        if !times
            .iter()
            .any(|name| schema.column_with_name(name).is_some())
        {
            continue;
        }
        let (fields, columns): (Vec<Arc<Field>>, Vec<ArrayRef>) = schema
            .fields()
            .iter()
            .zip(event.rb.columns())
            .map(|(field, column)| match column.as_string_opt::<i32>() {
                Some(texts) if times.contains(field.name()) => {
                    let field = Field::new(
                        field.name(),
                        DataType::Timestamp(TimeUnit::Millisecond, None),
                        true,
                    );
                    // As the decoder does; every text was found to be a time
                    let column: TimestampMillisecondArray = texts
                        .iter()
                        .map(|text| Some(string_to_datetime(&Utc, text?).ok()?.timestamp_millis()))
                        .collect();
                    (Arc::new(field), Arc::new(column) as ArrayRef)
                }
                _ => (field.clone(), column.clone()),
            })
            .unzip();
        event.rb = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)?;
    }
    Ok(())
}

/// Converts records into the data and event schema to decode, inferring
/// types and renaming conflicting fields to typed siblings where needed.
fn to_data_full(
    value_arr: Vec<Value>,
    stream_schema: &HashMap<String, Arc<Field>>,
    time_partition: Option<&String>,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
    infer_timestamp: bool,
) -> Result<(Vec<Value>, super::EventSchema, bool), anyhow::Error> {
    // Rename JSON keys starting with '@' to '_' to match the schema
    // Reject event if renaming would cause a key collision
    let value_arr = rename_json_keys(value_arr)?;

    // First, infer raw schema from incoming event to detect type conflicts
    // IMPORTANT: Detect conflicts BEFORE update_field_type_in_schema, because
    // update_field_type_in_schema may override types (e.g., force Utf8 to Timestamp
    // if existing schema has Timestamp), which would hide the actual conflict.
    let raw_inferred_schema = {
        let _span = info_span!("infer_json_schema", record_count = value_arr.len()).entered();
        infer_json_schema_from_iterator(value_arr.iter().map(Ok))
            .map_err(|err| anyhow!("Could not infer schema for this event due to err {:?}", err))?
    };

    let value_arr = if static_schema_flag {
        value_arr
    } else {
        // Detect schema conflicts using raw inferred schema vs existing stream schema
        // Pass the actual values and schema_version to check if values can be coerced to existing types
        let conflicts = detect_schema_conflicts(
            &raw_inferred_schema,
            stream_schema,
            &value_arr,
            schema_version,
        );

        // If there are conflicts, rename the fields in JSON values
        let value_arr = if !conflicts.is_empty() {
            rename_conflicting_fields_in_json(value_arr, &conflicts, stream_schema, schema_version)
        } else {
            value_arr
        };

        // Per-record fallback: catches batches with mixed JSON types for the
        // same field, which the batch-level detect_schema_conflicts misses
        // because arrow's inference picks one winning type (string over bool).
        super::rename_per_record_type_mismatches(
            value_arr,
            &raw_inferred_schema,
            stream_schema,
            schema_version,
        )
    };

    // collect all the keys from all the json objects in the request body
    let fields =
        collect_keys(value_arr.iter()).expect("fields can be collected from array of objects");

    let mut is_first = false;
    let res = {
        let _span = info_span!("derive_arrow_schema").entered();
        derive_arrow_schema(stream_schema, fields)
    };
    let (value_arr, schema) = match res {
        Ok(schema) => (value_arr, schema),
        Err(_) => {
            let mut infer_schema = infer_json_schema_from_iterator(value_arr.iter().map(Ok))
                .map_err(|err| {
                    anyhow!("Could not infer schema for this event due to err {:?}", err)
                })?;
            let new_infer_schema = super::update_field_type_in_schema(
                Arc::new(infer_schema),
                Some(stream_schema),
                time_partition,
                Some(&value_arr),
                schema_version,
                infer_timestamp,
            );
            infer_schema = Schema::new(new_infer_schema.fields().clone());
            Schema::try_merge(vec![
                Schema::new(stream_schema.values().cloned().collect::<Fields>()),
                infer_schema.clone(),
            ])
            .map_err(|err| {
                anyhow!(
                    "Could not merge schema of this event with that of the existing stream. {:?}",
                    err
                )
            })?;
            is_first = true;
            let schema: Vec<Arc<Field>> = infer_schema
                .fields
                .iter()
                .filter(|field| !field.data_type().is_null())
                .cloned()
                .sorted_by(|a, b| a.name().cmp(b.name()))
                .collect();
            (value_arr, schema)
        }
    };

    // One lookup table for the whole batch instead of a linear scan of the
    // schema per field of every row.
    let mut schema_by_name: HashMap<&str, &Field> = HashMap::with_capacity(schema.len());
    for field in &schema {
        // The first field of a name wins, as in the scan this replaces
        schema_by_name
            .entry(field.name().as_str())
            .or_insert(field.as_ref());
    }
    if let Some(mismatch) = value_arr.iter().find_map(|value| {
        fields_mismatch(&schema_by_name, value, schema_version, static_schema_flag)
    }) {
        return Err(anyhow!(
            "Could not process this event due to mismatch in datatype: {mismatch}"
        ));
    }

    Ok((value_arr, schema, is_first))
}

/// Returns the event schema for `values` when `to_data_full` would keep every
/// record unchanged and derive the schema from the stream's existing fields.
///
/// That holds when every record is an object with no `@` keys, every key
/// (including null-valued ones) is a stream field of a scalar type, and every
/// non-null value is a scalar that passes both the conflict check (skipped for
/// static schemas, as in `to_data_full`) and `valid_type`. Conflicts and
/// per-record renames then find nothing, `derive_arrow_schema` succeeds and
/// `fields_mismatch` passes. Anything else returns `None` so the caller takes
/// the full path. Values are still decoded by arrow afterwards.
fn known_scalar_schema(
    values: &[Value],
    stream_schema: &HashMap<String, Arc<Field>>,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
) -> Option<Vec<Arc<Field>>> {
    if values.is_empty() {
        return None;
    }
    let initial_cap = values[0].as_object().map_or(0, serde_json::Map::len);
    let mut seen = rustc_hash::FxHashMap::with_capacity_and_hasher(initial_cap, Default::default());
    for value in values {
        for (name, val) in value.as_object()? {
            if name.starts_with('@') {
                return None;
            }
            let field = match seen.entry(name.as_str()) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let field = stream_schema.get(name)?;
                    if field.name() != name || !is_known_scalar_type(field.data_type()) {
                        return None;
                    }
                    *entry.insert(field)
                }
            };
            match val {
                Value::Null => {}
                Value::Array(_) | Value::Object(_) => return None,
                val => {
                    if !static_schema_flag
                        && !super::value_compatible_with_type(
                            val,
                            field.data_type(),
                            schema_version,
                        )
                    {
                        return None;
                    }
                    if !valid_type(field, val, schema_version, static_schema_flag) {
                        return None;
                    }
                }
            }
        }
    }
    let mut fields: Vec<_> = seen.into_values().cloned().collect();
    fields.sort_unstable_by(|a, b| a.name().cmp(b.name()));
    Some(fields)
}

pub(super) fn is_known_scalar_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float16
            | DataType::Float32
            | DataType::Float64
            | DataType::Utf8
            | DataType::Date32
            | DataType::Timestamp(_, _)
    )
}

/// Extracts custom partition values from provided JSON object
/// e.g. `json: {"status": 400, "msg": "Hello, World!"}, custom_partition_list: ["status"]` returns `{"status" => 400}`
///
/// The values name staging files, so one that could name another directory is an error here
/// too, whether or not the caller validated the row.
pub fn extract_custom_partition_values(
    json: &Value,
    custom_partition_list: &[&str],
) -> Result<HashMap<String, String>, anyhow::Error> {
    let json = json
        .as_object()
        .ok_or_else(|| anyhow!("Expected a JSON object for custom partition fields"))?;
    let mut custom_partition_values: HashMap<String, String> = HashMap::new();
    for custom_partition_field in custom_partition_list {
        let custom_partition_value = json
            .get(custom_partition_field.trim())
            .ok_or_else(|| {
                anyhow!(
                    "Missing field for custom partition in json: {}",
                    custom_partition_field.trim()
                )
            })?
            .to_owned();
        let custom_partition_value = match custom_partition_value {
            e @ Value::Number(_) | e @ Value::Bool(_) => e.to_string(),
            Value::String(s) if is_unsafe_in_file_name(&s) => {
                return Err(err_unsafe_character(custom_partition_field.trim()).into());
            }
            Value::String(s) => s,
            _ => "".to_string(),
        };
        custom_partition_values.insert(
            custom_partition_field.trim().to_string(),
            custom_partition_value,
        );
    }
    Ok(custom_partition_values)
}

/// Returns the parsed timestamp of deignated time partition from json object
/// e.g. `json: {"timestamp": "2025-05-15T15:30:00Z"}` returns `2025-05-15T15:30:00`
fn extract_and_parse_time(
    json: &Value,
    time_partition: &str,
) -> Result<NaiveDateTime, anyhow::Error> {
    let current_time = json
        .get(time_partition)
        .ok_or_else(|| anyhow!("Missing field for time partition in json: {time_partition}"))?;
    let parsed_time: DateTime<Utc> = serde_json::from_value(current_time.clone())?;

    Ok(parsed_time.naive_utc())
}

// Returns arrow schema with the fields that are present in the request body
// This schema is an input to convert the request body to arrow record batch
fn derive_arrow_schema(
    schema: &HashMap<String, Arc<Field>>,
    fields: Vec<&str>,
) -> Result<Vec<Arc<Field>>, ()> {
    let mut res = Vec::with_capacity(fields.len());
    let fields = fields.into_iter().map(|field_name| schema.get(field_name));
    for field in fields {
        let Some(field) = field else { return Err(()) };
        res.push(field.clone())
    }
    Ok(res)
}

fn collect_keys<'a>(values: impl Iterator<Item = &'a Value>) -> Result<Vec<&'a str>, ()> {
    let mut keys = Vec::new();
    for value in values {
        if let Some(obj) = value.as_object() {
            for key in obj.keys() {
                match keys.binary_search(&key.as_str()) {
                    Ok(_) => (),
                    Err(pos) => {
                        keys.insert(pos, key.as_str());
                    }
                }
            }
        } else {
            return Err(());
        }
    }
    Ok(keys)
}

/// Renames JSON keys to match the schema transformation using normalize_field_name.
/// Returns an error if renaming would cause a key collision.
pub fn rename_json_keys(values: Vec<Value>) -> Result<Vec<Value>, anyhow::Error> {
    values
        .into_iter()
        .map(|value| {
            if let Value::Object(map) = value {
                if !map.keys().any(|key| key.starts_with('@')) {
                    return Ok(Value::Object(map));
                }

                // Collect original keys to check for collisions
                let original_keys: HashSet<String> = map.keys().cloned().collect();

                // Check for collisions before renaming
                for key in map.keys() {
                    if key.starts_with('@') {
                        let mut normalized_key = key.clone();
                        super::normalize_field_name(&mut normalized_key);
                        if original_keys.contains(&normalized_key) {
                            return Err(anyhow!(
                                "Key collision detected: '{}' and '{}' would both map to '{}'",
                                key,
                                normalized_key,
                                normalized_key
                            ));
                        }
                    }
                }

                let new_map: serde_json::Map<String, Value> = map
                    .into_iter()
                    .map(|(mut key, val)| {
                        if key.starts_with('@') {
                            super::normalize_field_name(&mut key);
                        }
                        (key, val)
                    })
                    .collect();
                Ok(Value::Object(new_map))
            } else {
                Ok(value)
            }
        })
        .collect()
}

/// Returns `Some(reason)` when `body` does not match the target `schema`.
/// `reason` names the offending field and includes the expected vs. actual
/// types so the caller can surface it in the error message.
fn fields_mismatch(
    schema: &HashMap<&str, &Field>,
    body: &Value,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
) -> Option<String> {
    for (name, val) in body.as_object().expect("body is of object variant") {
        if val.is_null() {
            continue;
        }
        let Some(field) = schema.get(name.as_str()).copied() else {
            return Some(format!(
                "field '{name}' not present in stream schema (got {})",
                json_value_kind(val)
            ));
        };
        if !valid_type(field, val, schema_version, static_schema_flag) {
            return Some(format!(
                "field '{name}' expected {:?} but got {} value",
                field.data_type(),
                json_value_kind(val),
            ));
        }
    }
    None
}

/// The schema scan `fields_mismatch` used before the per-batch lookup table,
/// kept as a differential oracle for tests and benchmarks.
#[cfg(test)]
pub mod fields_mismatch_legacy {
    use super::*;
    use crate::arrow::get_field;

    pub fn fields_mismatch(
        schema: &[Arc<Field>],
        body: &Value,
        schema_version: SchemaVersion,
        static_schema_flag: bool,
    ) -> Option<String> {
        for (name, val) in body.as_object().expect("body is of object variant") {
            if val.is_null() {
                continue;
            }
            let Some(field) = get_field(schema, name) else {
                return Some(format!(
                    "field '{name}' not present in stream schema (got {})",
                    json_value_kind(val)
                ));
            };
            if !valid_type(field, val, schema_version, static_schema_flag) {
                return Some(format!(
                    "field '{name}' expected {:?} but got {} value",
                    field.data_type(),
                    json_value_kind(val),
                ));
            }
        }
        None
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() => "i64",
        Value::Number(n) if n.is_u64() => "u64",
        Value::Number(_) => "f64",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn valid_type(
    field: &Field,
    value: &Value,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
) -> bool {
    match field.data_type() {
        DataType::Boolean => value.is_boolean(),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            validate_int(value, static_schema_flag)
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => value.is_u64(),
        DataType::Float16 | DataType::Float32 => value.is_f64(),
        DataType::Float64 => validate_float(value, schema_version, static_schema_flag),
        DataType::Utf8 => value.is_string(),
        DataType::List(field) => validate_list(field, value, schema_version, static_schema_flag),
        DataType::Struct(fields) => {
            validate_struct(fields, value, schema_version, static_schema_flag)
        }
        DataType::Date32 => {
            if let Value::String(s) = value {
                return NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok();
            }
            false
        }
        DataType::Timestamp(_, _) => value.is_string() || value.is_number(),
        _ => {
            error!(
                "Unsupported datatype {:?}, value {:?}",
                field.data_type(),
                value
            );
            false
        }
    }
}

fn validate_int(value: &Value, static_schema_flag: bool) -> bool {
    // allow casting string to int for static schema
    if static_schema_flag && let Value::String(s) = value {
        return s.trim().parse::<i64>().is_ok();
    }
    value.is_i64()
}

fn validate_float(value: &Value, schema_version: SchemaVersion, static_schema_flag: bool) -> bool {
    // allow casting string to int for static schema
    if static_schema_flag {
        if let Value::String(s) = value.clone() {
            let trimmed = s.trim();
            return trimmed.parse::<f64>().is_ok() || trimmed.parse::<i64>().is_ok();
        }
        return value.is_number();
    }
    match schema_version {
        SchemaVersion::V1 => value.is_number(),
        _ => value.is_f64(),
    }
}

fn validate_list(
    field: &Field,
    value: &Value,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
) -> bool {
    if let Value::Array(arr) = value {
        for elem in arr {
            if elem.is_null() {
                continue;
            }
            if !valid_type(field, elem, schema_version, static_schema_flag) {
                return false;
            }
        }
    }
    true
}

fn validate_struct(
    fields: &Fields,
    value: &Value,
    schema_version: SchemaVersion,
    static_schema_flag: bool,
) -> bool {
    if let Value::Object(val) = value {
        for (key, value) in val {
            let field = fields.iter().find(|f| f.name() == key);

            if let Some(field) = field {
                if value.is_null() {
                    continue;
                }
                if !valid_type(field, value, schema_version, static_schema_flag) {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use arrow_array::UInt64Array;
    use serde_json::json;

    use super::*;
    use parseable_otel::metrics::SERIES_HASH_COLUMN;

    fn custom_partition_event(value: Value) -> anyhow::Result<crate::Event> {
        Event::new(value, Utc::now()).into_event(
            "test".to_owned(),
            0,
            &HashMap::new(),
            false,
            Some(&"region".to_owned()),
            None,
            SchemaVersion::V1,
            StreamType::UserDefined,
            &HashMap::new(),
            TelemetryType::Logs,
            &None,
            false,
        )
    }

    #[test]
    fn custom_partition_array_returns_error() {
        let value = json!([{"region": "west"}]);
        let err = extract_custom_partition_values(&value, &["region"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Expected a JSON object for custom partition fields"
        );
        let err = custom_partition_event(value)
            .err()
            .expect("conversion must fail");
        assert_eq!(
            err.to_string(),
            "Expected a JSON object for custom partition fields"
        );
    }

    #[test]
    fn custom_partition_missing_field_returns_error() {
        let value = json!({"message": "missing region"});
        let err = extract_custom_partition_values(&value, &["region"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Missing field for custom partition in json: region"
        );
        let err = custom_partition_event(value)
            .err()
            .expect("conversion must fail");
        assert_eq!(
            err.to_string(),
            "Missing field for custom partition in json: region"
        );
    }

    #[test]
    fn custom_partition_unsafe_in_file_name_returns_error() {
        for region in ["../../x", "a/b", "a\\b", "a\nb"] {
            let value = json!({"region": region});
            let err = extract_custom_partition_values(&value, &[" region "]).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Ingestion failed as field region contains an unsafe character in the value"
            );
            assert!(custom_partition_event(value).is_err());
        }
    }

    #[test]
    fn custom_partition_non_object_returns_error() {
        for value in [Value::Null, json!(true), json!(42), json!("west")] {
            assert!(extract_custom_partition_values(&value, &["region"]).is_err());
            assert!(custom_partition_event(value).is_err());
        }
    }

    #[test]
    fn custom_partition_valid_object_preserves_values() {
        let value = json!({"region": "west", "status": 200, "active": true});
        let partitions =
            extract_custom_partition_values(&value, &[" region ", "status", "active"]).unwrap();
        assert_eq!(
            partitions,
            HashMap::from([
                ("region".to_owned(), "west".to_owned()),
                ("status".to_owned(), "200".to_owned()),
                ("active".to_owned(), "true".to_owned()),
            ])
        );

        let event = custom_partition_event(value).unwrap();
        assert_eq!(
            event.custom_partition_values,
            HashMap::from([("region".to_owned(), "west".to_owned())])
        );
        assert_eq!(event.rb.num_rows(), 1);
    }

    #[test]
    fn empty_json_batch_is_rejected_without_panicking() {
        for storage_schema in [
            HashMap::new(),
            HashMap::from([(
                "value".to_owned(),
                Arc::new(Field::new("value", DataType::Int64, true)),
            )]),
        ] {
            let error = Event::decode(
                vec![],
                Arc::new(Schema::new(
                    storage_schema.values().cloned().collect::<Vec<_>>(),
                )),
            )
            .expect_err("decoding an empty JSON batch must return a normal input error");
            assert_eq!(
                error.to_string(),
                "JSON batch must contain at least one event"
            );

            for static_schema in [false, true] {
                for version in [SchemaVersion::V0, SchemaVersion::V1] {
                    let error = Event::new(json!([]), Utc::now())
                        .into_recordbatch(
                            &storage_schema,
                            static_schema,
                            None,
                            version,
                            &HashMap::new(),
                            true,
                        )
                        .expect_err("an empty JSON batch must return a normal input error");
                    assert_eq!(
                        error.to_string(),
                        "JSON batch must contain at least one event"
                    );
                }
            }
        }
    }

    #[test]
    fn series_hash_is_decoded_as_uint64_without_precision_loss() {
        let hash = u64::MAX;
        let event = Event::new(json!({ "__series_hash_u64": hash }), Utc::now());

        let (data, fields, _) = event
            .to_data(&HashMap::new(), None, SchemaVersion::V1, false, true)
            .unwrap();
        let schema = Arc::new(Schema::new(fields));
        assert_eq!(
            schema
                .field_with_name(SERIES_HASH_COLUMN)
                .unwrap()
                .data_type(),
            &DataType::UInt64
        );

        let batch = Event::decode(data, schema).unwrap();
        let hashes = batch
            .column_by_name(SERIES_HASH_COLUMN)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt64Array>()
            .unwrap();
        assert_eq!(hashes.value(0), hash);
    }

    #[test]
    fn parse_time_parition_from_value() {
        let json = json!({"timestamp": "2025-05-15T15:30:00Z"});
        let parsed = extract_and_parse_time(&json, "timestamp");

        let expected = NaiveDateTime::from_str("2025-05-15T15:30:00").unwrap();
        assert_eq!(parsed.unwrap(), expected);
    }

    #[test]
    fn time_parition_not_in_json() {
        let json = json!({"hello": "world!"});
        let parsed = extract_and_parse_time(&json, "timestamp");

        assert!(parsed.is_err());
    }

    #[test]
    fn time_parition_not_parseable_as_datetime() {
        let json = json!({"timestamp": "not time"});
        let parsed = extract_and_parse_time(&json, "timestamp");

        assert!(parsed.is_err());
    }

    /// Differential tests: `to_data` with the known-schema fast path must give
    /// the same data, event schema, is_first, record batch and errors as the
    /// full path alone.
    mod known_scalar_schema {
        mod track_e {
            include!("json/track_e.rs");
        }

        use arrow_schema::TimeUnit;
        use chrono::TimeZone;

        use super::*;

        /// Runs only the full path, through the same `into_recordbatch` as `Event`.
        struct FullPathEvent(Event);

        impl EventFormat for FullPathEvent {
            type Data = Vec<Value>;

            fn get_p_timestamp(&self) -> DateTime<Utc> {
                self.0.p_timestamp
            }

            fn to_data(
                self,
                schema: &HashMap<String, Arc<Field>>,
                time_partition: Option<&String>,
                schema_version: SchemaVersion,
                static_schema_flag: bool,
                infer_timestamp: bool,
            ) -> Result<(Self::Data, Vec<Arc<Field>>, bool), anyhow::Error> {
                let value_arr = match self.0.json {
                    Value::Array(arr) => arr,
                    value => vec![value],
                };
                to_data_full(
                    value_arr,
                    schema,
                    time_partition,
                    schema_version,
                    static_schema_flag,
                    infer_timestamp,
                )
            }

            fn decode(data: Self::Data, schema: Arc<Schema>) -> Result<RecordBatch, anyhow::Error> {
                Event::decode(data, schema)
            }

            fn into_event(
                self,
                _: String,
                _: u64,
                _: &HashMap<String, Arc<Field>>,
                _: bool,
                _: Option<&String>,
                _: Option<&String>,
                _: SchemaVersion,
                _: StreamType,
                _: &HashMap<String, String>,
                _: TelemetryType,
                _: &Option<String>,
                _: bool,
            ) -> Result<super::super::super::Event, anyhow::Error> {
                unimplemented!("only into_recordbatch is compared")
            }
        }

        #[derive(Clone, Copy)]
        struct Options<'a> {
            time_partition: Option<&'a String>,
            schema_version: SchemaVersion,
            static_schema_flag: bool,
            infer_timestamp: bool,
        }

        const ALL_SCHEMA_VERSIONS: [SchemaVersion; 2] = [SchemaVersion::V0, SchemaVersion::V1];

        fn stream_schema() -> HashMap<String, Arc<Field>> {
            let ts = DataType::Timestamp(TimeUnit::Millisecond, None);
            let fields = vec![
                Field::new("a", DataType::Utf8, true),
                Field::new("s", DataType::Utf8, true),
                Field::new("n", DataType::Int64, true),
                Field::new("i8", DataType::Int8, true),
                Field::new("i32", DataType::Int32, true),
                Field::new("u", DataType::UInt64, true),
                Field::new("u8", DataType::UInt8, true),
                Field::new("f", DataType::Float64, true),
                Field::new("f32", DataType::Float32, true),
                Field::new("b", DataType::Boolean, true),
                Field::new("ts", ts.clone(), true),
                Field::new("event_time", DataType::Utf8, true),
                Field::new("d", DataType::Date32, true),
                Field::new(crate::DEFAULT_TIMESTAMP_KEY, ts, true),
                Field::new(SERIES_HASH_COLUMN, DataType::UInt64, true),
                Field::new("big", DataType::LargeUtf8, true),
                Field::new(
                    "lst",
                    DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
                    true,
                ),
                Field::new(
                    "st",
                    DataType::Struct(vec![Field::new("x", DataType::Utf8, true)].into()),
                    true,
                ),
                // typed siblings the full path may route values into
                Field::new("f_utf8", DataType::Utf8, true),
                Field::new("s_bool", DataType::Boolean, true),
                Field::new("ts_utf8", DataType::Utf8, true),
            ];
            let mut schema: HashMap<String, Arc<Field>> = fields
                .into_iter()
                .map(|field| (field.name().to_owned(), Arc::new(field)))
                .collect();
            // a stored '@' name, which the full path never matches since it
            // renames '@a' to '_a' first
            schema.insert(
                "@a".to_owned(),
                Arc::new(Field::new("@a", DataType::Utf8, true)),
            );
            // key that disagrees with its field name
            schema.insert(
                "alias".to_owned(),
                Arc::new(Field::new("other", DataType::Utf8, true)),
            );
            schema
        }

        fn error_string(err: anyhow::Error) -> String {
            format!("{err:#}")
        }

        /// Asserts the candidate matches the full path; returns whether the
        /// fast path accepted the input.
        fn assert_matches_full_path(
            json: &Value,
            schema: &HashMap<String, Arc<Field>>,
            options: Options,
        ) -> bool {
            let Options {
                time_partition,
                schema_version,
                static_schema_flag,
                infer_timestamp,
            } = options;
            let values = match json {
                Value::Array(arr) => arr.clone(),
                value => vec![value.clone()],
            };
            let fast = known_scalar_schema(&values, schema, schema_version, static_schema_flag);
            let context = format!(
                "input={json} version={schema_version:?} static={static_schema_flag} \
                 time_partition={time_partition:?} infer_timestamp={infer_timestamp}"
            );
            let p_timestamp = Utc.timestamp_millis_opt(1_700_000_000_123).unwrap();

            let candidate = Event::new(json.clone(), p_timestamp)
                .to_data(
                    schema,
                    time_partition,
                    schema_version,
                    static_schema_flag,
                    infer_timestamp,
                )
                .map_err(error_string);
            let full = FullPathEvent(Event::new(json.clone(), p_timestamp))
                .to_data(
                    schema,
                    time_partition,
                    schema_version,
                    static_schema_flag,
                    infer_timestamp,
                )
                .map_err(error_string);
            assert_eq!(candidate, full, "to_data differs: {context}");
            if let (Some(fields), Ok((_, full_fields, is_first))) = (&fast, &full) {
                assert_eq!(fields, full_fields, "{context}");
                assert!(!is_first, "{context}");
            }

            // Both decoders currently panic on an empty nonpartitioned batch.
            // Skip decoding here: this compares schema conversion, not that
            // inherited empty-input API behavior.
            if values.is_empty() {
                return fast.is_some();
            }
            let p_custom_fields = HashMap::from([("p_user_agent".to_owned(), "ua".to_owned())]);
            let candidate = Event::new(json.clone(), p_timestamp)
                .into_recordbatch(
                    schema,
                    static_schema_flag,
                    time_partition,
                    schema_version,
                    &p_custom_fields,
                    infer_timestamp,
                )
                .map_err(error_string);
            let full = FullPathEvent(Event::new(json.clone(), p_timestamp))
                .into_recordbatch(
                    schema,
                    static_schema_flag,
                    time_partition,
                    schema_version,
                    &p_custom_fields,
                    infer_timestamp,
                )
                .map_err(error_string);
            assert_eq!(candidate, full, "into_recordbatch differs: {context}");
            fast.is_some()
        }

        fn for_all_options(json: &Value, schema: &HashMap<String, Arc<Field>>) -> Vec<bool> {
            let time_partition = "ts".to_owned();
            let mut taken = Vec::new();
            for schema_version in ALL_SCHEMA_VERSIONS {
                for static_schema_flag in [false, true] {
                    for infer_timestamp in [true, false] {
                        for time_partition in [None, Some(&time_partition)] {
                            taken.push(assert_matches_full_path(
                                json,
                                schema,
                                Options {
                                    time_partition,
                                    schema_version,
                                    static_schema_flag,
                                    infer_timestamp,
                                },
                            ));
                        }
                    }
                }
            }
            taken
        }

        fn options(schema_version: SchemaVersion, static_schema_flag: bool) -> Options<'static> {
            Options {
                time_partition: None,
                schema_version,
                static_schema_flag,
                infer_timestamp: true,
            }
        }

        #[test]
        fn known_scalars_take_fast_path() {
            let schema = stream_schema();
            for json in [
                json!({"a": "x", "n": 1, "b": true, "ts": "2024-05-01T10:00:00Z"}),
                json!({"a": "x", "f": 1.5, "u": 18446744073709551615u64}),
                json!([{"a": "x"}, {"n": -3}, {"a": null, "b": false}]),
                json!({"a": null, "n": null}),
                json!({"n": 1, "a": "z"}),
                json!({"i8": 1000, "u8": 300, "i32": 9007199254740993i64}),
                json!({ SERIES_HASH_COLUMN: 18446744073709551615u64 }),
                json!({"ts": "2024-05-01T10:00:00"}),
                json!({"ts": "2024-05-01 10:00:00.123"}),
                json!({"event_time": "2024-05-01T10:00:00Z"}),
            ] {
                for schema_version in ALL_SCHEMA_VERSIONS {
                    for static_schema_flag in [false, true] {
                        assert!(
                            assert_matches_full_path(
                                &json,
                                &schema,
                                options(schema_version, static_schema_flag)
                            ),
                            "expected fast path for {json}"
                        );
                    }
                }
                for_all_options(&json, &schema);
            }
        }

        #[test]
        fn fast_path_derives_present_fields_sorted() {
            let schema = stream_schema();
            let values = vec![
                json!({"n": 1, "b": true}),
                serde_json::from_str(r#"{"a":"first","a":null,"n":2}"#).unwrap(),
            ];
            let fields = known_scalar_schema(&values, &schema, SchemaVersion::V1, false).unwrap();
            let names = fields.iter().map(|f| f.name().as_str()).collect_vec();
            assert_eq!(names, ["a", "b", "n"]);
            assert!(Arc::ptr_eq(&fields[0], &schema["a"]));
        }

        #[test]
        fn shapes_outside_fast_path_fall_back() {
            let schema = stream_schema();
            for json in [
                // unknown fields, even null-valued
                json!({"a": "x", "new": null}),
                json!({"a": "x", "new": 1}),
                json!([{"a": "x"}, {"new": "y"}]),
                // '@' keys, renamed or colliding
                json!({"@a": "x"}),
                json!({"@a": "x", "_a": "y"}),
                json!({"@s": "x", "a": "y"}),
                // nested values and structural or unsupported field types
                json!({"a": {"x": "y"}}),
                json!({"a": ["x"]}),
                json!({"a": []}),
                json!({"lst": ["x"]}),
                json!({"lst": null}),
                json!({"lst": "x"}),
                json!({"st": {"x": "y"}}),
                json!({"st": null}),
                json!({"big": "x"}),
                // map key disagrees with its field name
                json!({"alias": "x"}),
                // non-object records and empty batches
                json!([]),
                json!([1, {"a": "x"}]),
                json!([{"a": "x"}, "y"]),
                // values the full path renames to typed siblings or rejects
                json!({"f": "1.5"}),
                json!({"f": "high"}),
                json!({"f": true}),
                json!({"n": 1.5}),
                json!({"n": "42"}),
                json!({"n": " 42 "}),
                json!({"n": 18446744073709551615u64}),
                json!({"u": -1}),
                json!({"u": 1.0}),
                json!({"f32": 1}),
                json!({"f32": 1.5}),
                json!({"b": "true"}),
                json!({"a": 1}),
                json!({"a": true}),
                json!([{"s": "true"}, {"s": true}]),
                json!([{"f": 1.5}, {"f": "x"}]),
                json!([{"a": "x"}, {"a": 1}]),
                json!({"ts": 1714557600000i64}),
                json!({"ts": "not a time"}),
                json!({"ts": "Wed, 1 May 2024 10:00:00 +0000"}),
                json!({"ts": "2024-05-01"}),
                json!({"ts": "2024-13-01T10:00:00Z"}),
                json!({"d": "2024-05-01"}),
                json!({"d": "2024-5-1x"}),
                json!({"d": 1}),
                // reserved field
                json!({ crate::DEFAULT_TIMESTAMP_KEY: "2024-05-01T10:00:00Z" }),
                json!({ crate::DEFAULT_TIMESTAMP_KEY: 1 }),
                json!({ SERIES_HASH_COLUMN: -1 }),
            ] {
                for_all_options(&json, &schema);
            }
            // a V0 integer is not compatible with Float64; a V1 integer is
            let json = json!({"f": 1});
            assert!(!assert_matches_full_path(
                &json,
                &schema,
                options(SchemaVersion::V0, false)
            ));
            assert!(assert_matches_full_path(
                &json,
                &schema,
                options(SchemaVersion::V1, false)
            ));
            // static schemas accept parseable strings for numbers and dates
            for json in [
                json!({"f": " 1.5 "}),
                json!({"n": " 42 "}),
                json!({"d": "2024-05-01"}),
            ] {
                assert!(assert_matches_full_path(
                    &json,
                    &schema,
                    options(SchemaVersion::V1, true)
                ));
                assert!(!assert_matches_full_path(
                    &json,
                    &schema,
                    options(SchemaVersion::V1, false)
                ));
            }
        }

        /// Inputs where trusting known keys alone (keep the records, derive the
        /// present fields, is_first = false) differs from the full path.
        #[test]
        fn broad_known_key_shortcut_counterexamples() {
            let schema = stream_schema();
            let naive = |values: &[Value]| {
                let fields = collect_keys(values.iter()).ok()?;
                let fields = derive_arrow_schema(&schema, fields).unwrap_or_default();
                Some((values.to_vec(), fields, false))
            };
            for (json, schema_version, static_schema_flag) in [
                // null-only unknown field: full path infers, drops it, is_first
                (json!({"a": "x", "new": null}), SchemaVersion::V1, false),
                // stored '@a' never matches: the record becomes '_a'
                (json!({"@a": "x"}), SchemaVersion::V1, false),
                // per-record typed sibling for the losing type in a mixed batch
                (json!([{"s": "x"}, {"s": true}]), SchemaVersion::V1, false),
                (json!([{"f": 1.5}, {"f": "x"}]), SchemaVersion::V1, false),
                // integer into Float64 is a conflict in V0, not in V1
                (json!({"f": 1}), SchemaVersion::V0, false),
                // valid_type accepts numbers for timestamps, the conflict check does not
                (json!({"ts": 1714557600000i64}), SchemaVersion::V1, false),
                // chrono parses RFC 2822, Arrow does not
                (
                    json!({"ts": "Wed, 1 May 2024 10:00:00 +0000"}),
                    SchemaVersion::V1,
                    false,
                ),
                // passes the conflict check, rejected by valid_type
                (json!({"f32": 1}), SchemaVersion::V1, false),
                (json!({"n": "42"}), SchemaVersion::V1, false),
                (json!({"f": "1.5"}), SchemaVersion::V1, false),
                // u64 above i64::MAX into Int64
                (
                    json!({"n": 18446744073709551615u64}),
                    SchemaVersion::V1,
                    false,
                ),
            ] {
                let values = match &json {
                    Value::Array(arr) => arr.clone(),
                    value => vec![value.clone()],
                };
                assert!(
                    known_scalar_schema(&values, &schema, schema_version, static_schema_flag)
                        .is_none(),
                    "{json}"
                );
                let full = FullPathEvent(Event::new(json.clone(), Utc::now()))
                    .to_data(&schema, None, schema_version, static_schema_flag, true)
                    .ok();
                assert_ne!(full, naive(&values), "{json}");
                assert_matches_full_path(
                    &json,
                    &schema,
                    options(schema_version, static_schema_flag),
                );
            }
        }

        /// The fast path keeps Arrow decoding, so out-of-range values still fail.
        #[test]
        fn fast_path_keeps_decoder_errors() {
            let schema = stream_schema();
            for json in [json!({"i8": 1000}), json!({"u8": 300})] {
                assert!(assert_matches_full_path(
                    &json,
                    &schema,
                    options(SchemaVersion::V1, false)
                ));
                let err = Event::new(json, Utc::now())
                    .into_recordbatch(
                        &schema,
                        false,
                        None,
                        SchemaVersion::V1,
                        &HashMap::new(),
                        true,
                    )
                    .unwrap_err();
                assert!(
                    err.to_string().contains("Failed to create recordbatch"),
                    "{err}"
                );
            }
        }

        #[test]
        fn empty_and_new_streams_fall_back() {
            for json in [
                json!({"a": "x", "n": 1}),
                json!({"a": null}),
                json!([{"event_time": "2024-05-01T10:00:00Z"}, {"x": true}]),
            ] {
                let taken = for_all_options(&json, &HashMap::new());
                assert!(taken.iter().all(|taken| !taken));
            }
        }

        /// Small deterministic xorshift generator, so failures reproduce.
        struct Rng(u64);

        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }

            fn below(&mut self, n: usize) -> usize {
                (self.next() % n as u64) as usize
            }

            fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
                &items[self.below(items.len())]
            }
        }

        fn generated_value(rng: &mut Rng, field: Option<&Arc<Field>>) -> Value {
            let any = [
                json!(null),
                json!(true),
                json!(0),
                json!(-1),
                json!(u64::MAX),
                json!(1.5),
                json!("x"),
                json!("true"),
                json!(" 7 "),
                json!("1.5"),
                json!("2024-05-01"),
                json!("2024-05-01T10:00:00Z"),
                json!("Wed, 1 May 2024 10:00:00 +0000"),
                json!(["x"]),
                json!({"x": "y"}),
                json!([]),
            ];
            let typed: &[Value] = match field.map(|field| field.data_type()) {
                _ if rng.below(4) == 0 => &any,
                Some(DataType::Boolean) => &[json!(true), json!(false)],
                Some(DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64) => &[
                    json!(0),
                    json!(-1),
                    json!(127),
                    json!(128),
                    json!(9007199254740993i64),
                    json!(i64::MAX),
                    json!(i64::MIN),
                ],
                Some(DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64) => {
                    &[
                        json!(0),
                        json!(255),
                        json!(256),
                        json!(i64::MAX),
                        json!(u64::MAX),
                    ]
                }
                Some(DataType::Float16 | DataType::Float32 | DataType::Float64) => &[
                    json!(0.0),
                    json!(-0.0),
                    json!(1.5),
                    json!(1e300),
                    json!(3),
                    json!(u64::MAX),
                ],
                Some(DataType::Utf8) => &[json!(""), json!("x"), json!("2024-05-01T10:00:00Z")],
                Some(DataType::Date32) => &[json!("2024-05-01"), json!("2024-02-30")],
                Some(DataType::Timestamp(_, _)) => &[
                    json!("2024-05-01T10:00:00Z"),
                    json!("2024-05-01T10:00:00.123+05:30"),
                    json!("2024-05-01T10:00:00"),
                    json!("2024-05-01 10:00:00"),
                    json!("2024-05-01T10:00:00.123456789"),
                    json!("+275760-09-13T00:00:00Z"),
                ],
                _ => &any,
            };
            if rng.below(8) == 0 {
                json!(null)
            } else {
                rng.pick(typed).clone()
            }
        }

        fn generated_record(
            rng: &mut Rng,
            keys: &[&str],
            schema: &HashMap<String, Arc<Field>>,
        ) -> Value {
            let mut map = serde_json::Map::new();
            for _ in 0..=rng.below(4) {
                let key = *rng.pick(keys);
                map.insert(key.to_owned(), generated_value(rng, schema.get(key)));
            }
            Value::Object(map)
        }

        #[test]
        fn generated_batches_match_full_path() {
            let schema = stream_schema();
            let mostly_known = [
                "a",
                "s",
                "n",
                "i8",
                "i32",
                "u",
                "u8",
                "f",
                "f32",
                "b",
                "ts",
                "event_time",
                "d",
                SERIES_HASH_COLUMN,
            ];
            let with_rare = [
                "a",
                "n",
                "f",
                "s",
                "ts",
                "new",
                "@a",
                "_a",
                "lst",
                "alias",
                crate::DEFAULT_TIMESTAMP_KEY,
            ];
            let time_partition = "ts".to_owned();
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
            let (mut fast, mut full) = (0, 0);
            for case in 0..4000 {
                let keys: &[&str] = if case % 4 == 0 {
                    &with_rare
                } else {
                    &mostly_known
                };
                let len = 1 + rng.below(4);
                let records = (0..len)
                    .map(|_| generated_record(&mut rng, keys, &schema))
                    .collect_vec();
                let json = if len == 1 && rng.below(2) == 0 {
                    records.into_iter().next().unwrap()
                } else {
                    Value::Array(records)
                };
                let options = Options {
                    time_partition: *rng.pick(&[None, Some(&time_partition)]),
                    schema_version: *rng.pick(&ALL_SCHEMA_VERSIONS),
                    static_schema_flag: rng.below(4) == 0,
                    infer_timestamp: rng.below(4) != 0,
                };
                if assert_matches_full_path(&json, &schema, options) {
                    fast += 1;
                } else {
                    full += 1;
                }
            }
            assert!(fast > 800 && full > 800, "fast={fast} full={full}");
        }

        /// Typical application logs: every batch after the first uses the fast path.
        #[test]
        fn stable_stream_reuses_schema_after_first_batch() {
            let batch = |i: i64| {
                json!([
                    {"level": "info", "msg": format!("m{i}"), "latency": 1.25, "status": 200, "ok": true},
                    {"level": "warn", "msg": "w", "latency": 3, "status": null, "ok": false},
                ])
            };
            let mut schema = HashMap::new();
            for i in 0..3 {
                let json = batch(i);
                for schema_version in ALL_SCHEMA_VERSIONS {
                    assert_matches_full_path(&json, &schema, options(schema_version, false));
                }
                let (_, fields, is_first) = Event::new(json, Utc::now())
                    .to_data(&schema, None, SchemaVersion::V1, false, true)
                    .unwrap();
                assert_eq!(is_first, i == 0);
                if i > 0 {
                    assert!(
                        known_scalar_schema(
                            batch(i).as_array().unwrap(),
                            &schema,
                            SchemaVersion::V1,
                            false
                        )
                        .is_some()
                    );
                }
                schema.extend(fields.into_iter().map(|f| (f.name().to_owned(), f)));
            }
        }
    }
}

#[cfg(test)]
mod partition_batching_tests {
    use super::*;
    use serde_json::json;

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
        Event::partitioned_events(
            records
                .into_iter()
                .map(|v| {
                    let size = parseable_json::json_byte_size(&v);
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

    /// `process` observes once per date with the summed size and row count
    /// of exactly the rows the per-row observer would have counted, including
    /// partial failures.
    #[test]
    fn date_totals_batch_observations_per_date() {
        let records = vec![
            json!({"service":"a", "id":1}),
            json!({"service":"b", "id":2}),
            json!({"service":"a", "id":3}),
        ];
        let events = regression(records, true).unwrap();
        let mut totals = DateTotals::default();
        let mut per_row: Vec<(NaiveDate, u64)> = Vec::new();
        events
            .process_with(
                |_| Ok::<_, ()>(()),
                |event, _, size, timestamp| {
                    totals.add(event, size, timestamp);
                    per_row.push((timestamp.date(), size));
                },
            )
            .unwrap();
        let day = per_row[0].0;
        assert!(per_row.iter().all(|&(date, _)| date == day));
        let sum: u64 = per_row.iter().map(|&(_, size)| size).sum();
        assert_eq!(totals.totals(), vec![(day, sum, 3)]);

        // A second date gets its own entry; dates keep first-seen order and
        // rows of an earlier date still merge into its entry.
        let next = (day + chrono::Days::new(1)).and_hms_opt(0, 0, 0).unwrap();
        totals.add(&events[0], 7, next);
        totals.add(&events[1], 5, day.and_hms_opt(23, 59, 59).unwrap());
        totals.add(&events[0], 1, next);
        assert_eq!(
            totals.totals(),
            vec![(day, sum + 5, 4), (next.date(), 8, 2)]
        );

        // A row of another stream never merges into this stream's entry.
        let mut other = events[0].clone();
        other.stream_name = "another_stream".to_owned();
        totals.add(&other, 3, next);
        assert_eq!(
            totals.totals(),
            vec![(day, sum + 5, 4), (next.date(), 8, 2), (next.date(), 3, 1)]
        );

        // Partial failure: only the rows of completed groups are counted.
        let mut totals = DateTotals::default();
        let mut stages = 0;
        let _ = events.process_with(
            |_| {
                stages += 1;
                if stages == 2 { Err(()) } else { Ok(()) }
            },
            |event, _, size, timestamp| totals.add(event, size, timestamp),
        );
        assert_eq!(totals.totals(), vec![(day, per_row[0].1 + per_row[2].1, 2)]);
    }

    #[test]
    fn multiple_invalid_timestamps_return_first_input_error() {
        let records = vec![
            json!({"service":"a", "ts":"2026-11-10T12:00:00Z"}),
            json!({"service":"b", "ts":"bad-first"}),
            json!({"service":"a", "ts":"bad-second"}),
        ];
        let old = regression(records.clone(), false)
            .err()
            .unwrap()
            .to_string();
        let new = regression(records, true).err().unwrap().to_string();
        assert!(old.contains("bad-first"), "{old}");
        assert_eq!(old, new);
    }

    // --- fields_mismatch lookup table ---

    #[test]
    fn fields_mismatch_lookup_table_matches_the_linear_scan() {
        let schema: Vec<Arc<Field>> = [
            ("a", DataType::Utf8),
            ("s", DataType::Utf8),
            ("n", DataType::Int64),
            ("u", DataType::UInt64),
            ("f", DataType::Float64),
            ("b", DataType::Boolean),
            (
                "ts",
                DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None),
            ),
            ("d", DataType::Date32),
            (
                "lst",
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            ),
            (
                "st",
                DataType::Struct(vec![Field::new("x", DataType::Utf8, true)].into()),
            ),
        ]
        .into_iter()
        .map(|(name, ty)| Arc::new(Field::new(name, ty, true)))
        .collect();
        let by_name: HashMap<&str, &Field> = schema
            .iter()
            .map(|field| (field.name().as_str(), field.as_ref()))
            .collect();

        let rows = [
            json!({}),
            json!({"a": "x", "n": 1, "b": true}),
            json!({"missing": "x"}),
            json!({"missing": null, "a": "x"}),
            json!({"a": null}),
            json!({"n": "x"}),
            json!({"f": "not a number"}),
            json!({"b": 1}),
            json!({"ts": 1714557600000i64}),
            json!({"ts": "2024-05-01T10:00:00Z"}),
            json!({"d": "2024-05-01"}),
            json!({"d": "nope"}),
            json!({"lst": ["x", 1]}),
            json!({"lst": ["x", null]}),
            json!({"st": {"x": "y"}}),
            json!({"st": {"x": 1}}),
            json!({"st": {"missing": 1}}),
            // the first mismatch stays the row's first offending field
            json!({"n": "x", "a": 1, "b": 2}),
            json!({"a": 1, "n": "x"}),
            json!({"ünïcode": 1, "a": 1}),
        ];
        for schema_version in [SchemaVersion::V0, SchemaVersion::V1] {
            for static_schema_flag in [false, true] {
                for row in &rows {
                    assert_eq!(
                        fields_mismatch(&by_name, row, schema_version, static_schema_flag),
                        fields_mismatch_legacy::fields_mismatch(
                            &schema,
                            row,
                            schema_version,
                            static_schema_flag
                        ),
                        "row {row} version {schema_version:?} static {static_schema_flag}"
                    );
                }
            }
        }
    }

    /// The per-batch schema validation of `to_data_full`: a linear scan of
    /// the schema per field of every row, against one lookup table per
    /// batch, over a wide batch (100 fields, 400 rows).
    #[ignore = "release-profile microbenchmark; select the section with HUNT_BENCH_SECTION"]
    #[test]
    fn bench_fields_mismatch() {
        let iters: usize = std::env::var("HUNT_BENCH_ITERS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(200);
        let old = !matches!(std::env::var("HUNT_BENCH_SECTION").as_deref(), Ok("new"));

        let schema: Vec<Arc<Field>> = (0..100)
            .map(|index| {
                Arc::new(Field::new(
                    format!("field_{index:03}"),
                    DataType::Utf8,
                    true,
                ))
            })
            .collect();
        let rows: Vec<Value> = (0..400)
            .map(|row| {
                let mut object = serde_json::Map::new();
                for index in 0..100u32 {
                    object.insert(
                        format!("field_{index:03}"),
                        json!(format!("value {row}-{index}")),
                    );
                }
                Value::Object(object)
            })
            .collect();

        let mut checksum = 0u64;
        let start = std::time::Instant::now();
        for _ in 0..iters {
            if old {
                let mismatch = rows.iter().find_map(|row| {
                    fields_mismatch_legacy::fields_mismatch(&schema, row, SchemaVersion::V1, false)
                });
                checksum = checksum.wrapping_add(u64::from(mismatch.is_some()));
            } else {
                let by_name: HashMap<&str, &Field> = schema
                    .iter()
                    .map(|field| (field.name().as_str(), field.as_ref()))
                    .collect();
                let mismatch = rows
                    .iter()
                    .find_map(|row| fields_mismatch(&by_name, row, SchemaVersion::V1, false));
                checksum = checksum.wrapping_add(u64::from(mismatch.is_some()));
            }
        }
        let section = if old { "old" } else { "new" };
        println!(
            "bench_fields_mismatch section={section} iters={iters} checksum={checksum} elapsed={:?}",
            start.elapsed()
        );
    }
}

/// Differential tests of the batches built without Arrow's JSON decoder:
/// `decode_rows_direct` against the decoder on the same rows, and
/// `try_parse_flat_json_bytes_to_recordbatch` against what the general path
/// makes of the same body.
#[cfg(test)]
mod direct_batch_tests {
    use arrow_array::{
        Array, BooleanArray, Float64Array, Int64Array, StringArray, TimestampMillisecondArray,
    };
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use parseable_json::flatten::{FlattenLimits, pipeline_flattening_owned};
    use parseable_json::strict::{StrictValue, flat_batch_len};

    const MILLIS: DataType = DataType::Timestamp(TimeUnit::Millisecond, None);

    /// A stream with a field of every type that is built directly, some that
    /// are left to Arrow, the reserved field and a field that is not nullable
    fn stream_schema() -> HashMap<String, Arc<Field>> {
        let nullable = [
            ("s", DataType::Utf8),
            ("s2", DataType::Utf8),
            ("we\"ird\n", DataType::Utf8),
            ("f", DataType::Float64),
            ("f32", DataType::Float32),
            ("i", DataType::Int64),
            ("i32", DataType::Int32),
            ("i16", DataType::Int16),
            ("i8", DataType::Int8),
            ("u", DataType::UInt64),
            ("u32", DataType::UInt32),
            ("u16", DataType::UInt16),
            ("u8", DataType::UInt8),
            ("b", DataType::Boolean),
            ("ts", MILLIS),
            ("d", DataType::Date32),
            // Left to Arrow
            ("f16", DataType::Float16),
            ("ts_ns", DataType::Timestamp(TimeUnit::Nanosecond, None)),
            (
                "ts_tz",
                DataType::Timestamp(TimeUnit::Millisecond, Some("+05:30".into())),
            ),
            (
                "tags",
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            ),
            (crate::DEFAULT_TIMESTAMP_KEY, MILLIS),
        ]
        .into_iter()
        .map(|(name, data_type)| Field::new(name, data_type, true));
        nullable
            .chain([Field::new("req", DataType::Utf8, false)])
            .map(|field| (field.name().clone(), Arc::new(field)))
            .collect()
    }

    fn direct(bytes: &[u8], schema: &HashMap<String, Arc<Field>>) -> Option<FlatJsonBatch> {
        try_parse_flat_json_bytes_to_recordbatch(
            bytes,
            schema,
            SchemaVersion::V1,
            false,
            &mut FlattenBudget::new(FlattenLimits::DEFAULT),
        )
    }

    /// What the general path makes of a body that is a flat batch, for a
    /// stream of schema version 1 with a dynamic schema and no partitions, a
    /// `LogSource::Json` and a flatten level of 2 or more: `stage_json` up to
    /// the batch that `add_parseable_fields` extends, decoded by Arrow's JSON
    /// decoder. The steps are taken one by one, as `stage_json` reads the
    /// flatten level from the server's options, which tests share.
    struct General {
        rb: RecordBatch,
        origin_size: u64,
        charged: FlattenCost,
        /// The body took every shortcut of the general path and has no field
        /// of a type left to Arrow: the direct path has to take it
        direct: bool,
    }

    fn general_path(
        bytes: &[u8],
        schema: &HashMap<String, Arc<Field>>,
        limits: FlattenLimits,
    ) -> Result<General, String> {
        let json = serde_json::from_slice::<StrictValue>(bytes)
            .map_err(|e| e.to_string())?
            .into_inner();
        let mut budget = FlattenBudget::new(limits);
        // `process_non_partitioned`. A body that is not a flat batch within
        // the limits is flattened, or refused, by a pipeline of no interest
        // here: the direct path has to leave it alone.
        let origin_size = flat_batch_len(&json, &mut budget)
            .ok_or("not a flat batch within the flatten limits")?;
        let rows = match json {
            Value::Array(rows) => rows,
            row => vec![row],
        };
        let known = known_scalar_schema(&rows, schema, SchemaVersion::V1, false).is_some();
        let (data, fields, is_first) = Event::new(Value::Array(rows), Utc::now())
            .to_data(schema, None, SchemaVersion::V1, false, true)
            .map_err(|e| e.to_string())?;
        if fields
            .iter()
            .any(|field| field.name() == crate::DEFAULT_TIMESTAMP_KEY)
        {
            return Err("reserved field".to_owned());
        }
        if data.is_empty() {
            return Err("JSON batch must contain at least one event".to_owned());
        }
        let built = fields
            .iter()
            .all(|field| ColumnBuilder::new(field.data_type(), 0).is_some());
        let rb = decode_rows_arrow_json(&data, Arc::new(Schema::new(fields)))
            .map_err(|e| e.to_string())?;
        Ok(General {
            rb,
            origin_size,
            charged: budget.used(),
            direct: known && !is_first && built,
        })
    }

    /// Checks the direct path against the general one for a body, and returns
    /// whether the direct path took it.
    fn check_body(
        bytes: &[u8],
        schema: &HashMap<String, Arc<Field>>,
        limits: FlattenLimits,
    ) -> bool {
        let body = String::from_utf8_lossy(bytes);
        let mut budget = FlattenBudget::new(limits);
        let direct = try_parse_flat_json_bytes_to_recordbatch(
            bytes,
            schema,
            SchemaVersion::V1,
            false,
            &mut budget,
        );
        match (direct, general_path(bytes, schema, limits)) {
            (Some(direct), Ok(general)) => {
                assert!(general.direct, "taken off the shortcuts: {body}");
                assert_eq!(direct.rb, general.rb, "{body}");
                assert_eq!(direct.origin_size, general.origin_size, "{body}");
                assert_eq!(budget.used(), general.charged, "{body}");
                true
            }
            (Some(_), Err(error)) => panic!("took a body that is rejected ({error}): {body}"),
            (None, general) => {
                if let Ok(general) = general {
                    assert!(!general.direct, "gave up on a body it takes: {body}");
                }
                assert_eq!(budget.used(), FlattenCost::default(), "{body}");
                false
            }
        }
    }

    /// Checks `decode_rows` and `decode_rows_direct` against Arrow's JSON
    /// decoder for rows and a schema, and returns whether the rows were built
    /// directly.
    fn check_rows(rows: &[Value], schema: Arc<Schema>) -> bool {
        let arrow = decode_rows_arrow_json(rows, schema.clone()).map_err(|e| e.to_string());
        let direct = decode_rows_direct(rows, &schema);
        if let Some(direct) = &direct {
            assert_eq!(Ok(direct), arrow.as_ref(), "{rows:?}");
        }
        if !rows.is_empty() {
            assert_eq!(
                decode_rows(rows, schema).map_err(|e| e.to_string()),
                arrow,
                "{rows:?}"
            );
        }
        direct.is_some()
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn one_in(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    // JSON literals, as they are written in a body
    const STRINGS: &[&str] = &[
        r#""""#,
        r#""plain""#,
        r#""with space and \"quotes\" and \\ and \/""#,
        r#""雪 \n\t\r\b\f \u0000 \u001f \u00e9 \ud83d\ude00 é""#,
        r#""12""#,
        r#""true""#,
    ];
    const TIMESTAMPS: &[&str] = &[
        r#""2025-01-02T03:04:05Z""#,
        r#""2025-01-02T03:04:05.123Z""#,
        r#""2025-01-02T03:04:05.123456789z""#,
        r#""2025-01-02T03:04:05.1234567891234Z""#,
        r#""2025-01-02 03:04:05""#,
        r#""2025-01-02T03:04:05""#,
        r#""2025-01-02T03:04:05.5""#,
        r#""2025-01-02T03:04:05+05:30""#,
        r#""2025-01-02T03:04:05.25-08:00""#,
        r#""2025-01-02t03:04:05Z""#,
        r#""1970-01-01T00:00:00Z""#,
        r#""1969-12-31T23:59:59.999Z""#,
        r#""9999-12-31T23:59:59Z""#,
        r#""0000-01-01T00:00:00Z""#,
        r#""2024-02-29T00:00:00Z""#,
        r#""2025-02-29T00:00:00Z""#,
        r#""2025-01-02T03:04:60Z""#,
        r#""2025-01-02T24:00:00Z""#,
        r#""2025-01-02T03:04:05+10:99""#,
        r#""2025-01-02T03:04:05+0530""#,
        r#""2025-01-02T03:04:05 +05:30""#,
        r#""2025-01-02T03:04:05 UTC""#,
        r#""2025-01-02T03:04:05 America/New_York""#,
        r#""2025-01-02""#,
        r#""2025-01-02T030405""#,
        r#""2025-1-2""#,
        r#""Thu, 02 Jan 2025 03:04:05 +0000""#,
        r#""2025-01-02T03:04:05.Z""#,
        r#""2025\u002d01-02T03:04:05Z""#,
        r#""not a time""#,
    ];
    const INTEGERS: &[&str] = &[
        "0",
        "1",
        "-1",
        "7",
        "127",
        "128",
        "-128",
        "-129",
        "255",
        "256",
        "32767",
        "32768",
        "-32768",
        "-32769",
        "65535",
        "65536",
        "2147483647",
        "2147483648",
        "-2147483648",
        "-2147483649",
        "4294967295",
        "4294967296",
        "9007199254740993",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "-9223372036854775809",
        "18446744073709551615",
        "18446744073709551616",
        "13835058055282163713",
        "123456789012345678901234567890",
    ];
    const FLOATS: &[&str] = &[
        "-0",
        "0.0",
        "-0.0",
        "1.0",
        "1.5",
        "-2.25",
        "0.1",
        "0.30000000000000004",
        "1e3",
        "1E-3",
        "100.0e-2",
        "1.0E+2",
        "3.4028235e38",
        "3.5e38",
        "1e39",
        "1.7976931348623157e308",
        "5e-324",
        "1e-400",
        "123456.789e3",
        "16777217.0",
    ];
    const BROKEN: &[&str] = &[
        "NaN",
        "Infinity",
        "-Infinity",
        "1e400",
        "01",
        "1.",
        "+1",
        "tru",
        "'s'",
        "\"\\x\"",
        "\"\\ud800\"",
        "",
    ];
    const NESTED: &[&str] = &["[]", "[1]", "{}", r#"{"a":1}"#, r#"["x"]"#];
    // Keys of `stream_schema`, the usual ones first
    const KEYS: &[&str] = &[
        "s",
        "s2",
        "f",
        "i",
        "b",
        "ts",
        "u",
        "f32",
        "i8",
        "i16",
        "i32",
        "u8",
        "u16",
        "u32",
        "we\"ird\n",
        "d",
        "req",
        "f16",
        "ts_ns",
        "ts_tz",
        "tags",
        "p_timestamp",
    ];

    /// A literal for a value of the field, mostly one of its type
    fn literal(rng: &mut Rng, key: &str) -> &'static str {
        if rng.one_in(12) {
            return "null";
        }
        if rng.one_in(25) {
            let any = [STRINGS, TIMESTAMPS, INTEGERS, FLOATS, &["true", "false"]];
            let pool = any[rng.below(any.len())];
            return rng.pick(pool);
        }
        match key {
            "s" | "s2" | "we\"ird\n" | "req" => {
                if rng.one_in(4) {
                    rng.pick(TIMESTAMPS)
                } else {
                    rng.pick(STRINGS)
                }
            }
            "f" | "f32" | "f16" => {
                if rng.one_in(2) {
                    rng.pick(FLOATS)
                } else {
                    rng.pick(INTEGERS)
                }
            }
            "b" => rng.pick(&["true", "false"]),
            "ts" | "ts_ns" | "ts_tz" | "p_timestamp" => rng.pick(TIMESTAMPS),
            "d" => rng.pick(&[
                r#""2025-01-02""#,
                r#""2025-1-2""#,
                r#""2025-01-02T03:04:05Z""#,
            ]),
            "tags" => rng.pick(NESTED),
            _ => rng.pick(INTEGERS),
        }
    }

    /// A key as a JSON string, sometimes spelled with an escape
    fn key_literal(rng: &mut Rng, key: &str) -> String {
        if rng.one_in(15) {
            let mut chars = key.chars();
            let first = chars.next().unwrap();
            return format!("\"\\u{:04x}{}\"", first as u32, json_tail(chars.as_str()));
        }
        serde_json::to_string(key).unwrap()
    }

    fn json_tail(rest: &str) -> String {
        let quoted = serde_json::to_string(rest).unwrap();
        quoted[1..quoted.len() - 1].to_owned()
    }

    /// The text of a body: mostly flat rows of the usual fields, with the
    /// faults that take a body off the direct path mixed in
    fn body(rng: &mut Rng) -> String {
        let space = |rng: &mut Rng| {
            if rng.one_in(6) {
                [" ", "\n", "\t", " \r\n "][rng.below(4)]
            } else {
                ""
            }
        };
        // Most bodies stay with the usual fields, to be taken directly
        let usual = !rng.one_in(4);
        let key_count = if usual { 7 } else { KEYS.len() };
        let faulty = rng.one_in(3);
        let rows = if rng.one_in(30) { 0 } else { 1 + rng.below(5) };
        let single = rows == 1 && rng.one_in(3);
        let mut text = String::new();
        text.push_str(space(rng));
        if !single {
            text.push('[');
        }
        for row in 0..rows {
            if row > 0 {
                text.push(',');
            }
            text.push_str(space(rng));
            if faulty && rng.one_in(40) {
                text.push_str(rng.pick(&["1", "null", "\"row\"", "[]", "[{}]"]));
                continue;
            }
            text.push('{');
            let mut first = true;
            let mut used: Vec<&str> = Vec::new();
            for _ in 0..rng.below(key_count + 2) {
                let key = KEYS[rng.below(key_count)];
                // A repeated key only as a fault
                if used.contains(&key) && !(faulty && rng.one_in(10)) {
                    continue;
                }
                used.push(key);
                if !first {
                    text.push(',');
                }
                first = false;
                text.push_str(space(rng));
                if faulty && rng.one_in(30) {
                    text.push_str(rng.pick(&[
                        "\"unknown\"",
                        "\"@s\"",
                        "\"@timestamp\"",
                        "\"S\"",
                        "\"\"",
                        "\"p_timestamp\"",
                    ]));
                } else {
                    text.push_str(&key_literal(rng, key));
                }
                text.push_str(space(rng));
                text.push(':');
                text.push_str(space(rng));
                if faulty && rng.one_in(30) {
                    text.push_str(rng.pick(NESTED));
                } else if faulty && rng.one_in(60) {
                    text.push_str(rng.pick(BROKEN));
                } else {
                    text.push_str(literal(rng, key));
                }
                text.push_str(space(rng));
            }
            text.push('}');
            text.push_str(space(rng));
        }
        if !single {
            text.push(']');
        }
        text.push_str(space(rng));
        if faulty && rng.one_in(25) {
            text.push_str(rng.pick(&["x", "{}", "]", ",", "1", "\0"]));
        }
        if faulty && rng.one_in(25) && !text.is_empty() {
            let mut end = rng.below(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        text
    }

    #[test]
    fn predicted_keys_preserve_validation_and_accounting() {
        let mut schema = stream_schema();
        for name in ["a", "ab", "b", "a\":1,\"b", "a\"b", "a\\n", "a\n", "雪"] {
            schema.insert(
                name.into(),
                Arc::new(Field::new(name, DataType::Float64, true)),
            );
        }
        let limits = FlattenLimits::DEFAULT;
        for body in [
            r#"[{"a":1,"b":2},{"a":3,"b":4},{"b":5,"a":6}]"#,
            r#"[{"a":1},{"ab":2},{"a":3},{"\u0061":4},{"a" : 5}]"#,
            r#"[{"雪":1},{"雪":2},{"雪":3},{"雪":4}]"#,
            r#"[{"a\":1,\"b":1},{"a":1,"b":2},{"a":2,"b":3}]"#,
            r#"[{"a\\n":1},{"a\n":2},{"a\\n":3},{"a\n":4}]"#,
        ] {
            assert!(check_body(body.as_bytes(), &schema, limits), "{body}");
        }
        for body in [
            r#"[{"a":1,"b":2},{"b":null,"b":2},{"a":3,"b":4}]"#,
            r#"[{"a":1,"b":2},{"\u0062":1,"b":2},{"a":3,"b":4}]"#,
            r#"[{"a\"b":1},{"a"b":2},{"a":3,"b":4}]"#,
            "[{\"a\\n\":1},{\"a\n\":2},{\"a\":3,\"b\":4}]",
            r#"[{"a":1},{"a"x:2},{"a":3,"b":4}]"#,
        ] {
            assert!(!check_body(body.as_bytes(), &schema, limits), "{body}");
        }
        let body = br#"[{"a":1,"ab":2},{"a":3,"ab":4},{"a":5,"ab":6}]"#;
        for end in 0..body.len() {
            assert!(!check_body(&body[..end], &schema, limits));
        }
    }

    #[test]
    fn flat_bodies_match_the_general_path() {
        let schema = stream_schema();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut taken, mut total) = (0, 0);
        for _ in 0..30_000 {
            let body = body(&mut rng);
            total += 1;
            taken += check_body(body.as_bytes(), &schema, FlattenLimits::DEFAULT) as usize;
        }
        // The generator is of no use if it rarely yields a body that is taken
        assert!(
            taken * 8 > total,
            "{taken} of {total} bodies taken directly"
        );
    }

    #[test]
    fn flat_bodies_are_charged_to_the_budget_like_the_general_path() {
        let schema = stream_schema();
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        let (mut taken, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let body = body(&mut rng);
            let limits = FlattenLimits {
                max_rows_per_event: [0, 1, usize::MAX][rng.below(3).max(rng.below(3))],
                max_rows_per_request: [0, 1, 2, 3, usize::MAX][rng.below(5)],
                max_bytes_per_request: [0, 2, 20, 60, 150, usize::MAX][rng.below(6)],
            };
            let unlimited = check_body(body.as_bytes(), &schema, FlattenLimits::DEFAULT);
            let limited = check_body(body.as_bytes(), &schema, limits);
            taken += limited as usize;
            refused += (unlimited && !limited) as usize;
        }
        assert!(
            taken > 500 && refused > 500,
            "{taken} taken, {refused} refused"
        );
    }

    #[test]
    fn rows_are_decoded_like_arrow_decodes_them() {
        let stream = stream_schema();
        let mut sorted: Vec<_> = stream.values().cloned().collect();
        sorted.sort_by(|a, b| a.name().cmp(b.name()));
        // Every field that is built directly, nullable or not
        let built: Vec<_> = sorted
            .iter()
            .filter(|field| ColumnBuilder::new(field.data_type(), 0).is_some())
            .cloned()
            .collect();
        let nullable: Vec<_> = built
            .iter()
            .filter(|field| field.is_nullable())
            .cloned()
            .collect();
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let (mut direct, mut known_direct, mut total) = (0, 0, 0);
        for _ in 0..30_000 {
            let body = body(&mut rng);
            let Ok(json) = serde_json::from_str::<StrictValue>(&body) else {
                continue;
            };
            let rows = match json.into_inner() {
                Value::Array(rows) => rows,
                row => vec![row],
            };
            total += 1;
            direct += check_rows(&rows, Arc::new(Schema::new(nullable.clone()))) as usize;
            check_rows(&rows, Arc::new(Schema::new(built.clone())));
            check_rows(&rows, Arc::new(Schema::new(sorted.clone())));
            // The schema the rows are decoded with on the known-schema path
            for version in [SchemaVersion::V0, SchemaVersion::V1] {
                for static_schema in [false, true] {
                    let Some(fields) = known_scalar_schema(&rows, &stream, version, static_schema)
                    else {
                        continue;
                    };
                    let handled = fields
                        .iter()
                        .all(|field| ColumnBuilder::new(field.data_type(), 0).is_some());
                    let schema = Arc::new(Schema::new(fields));
                    let arrow = decode_rows_arrow_json(&rows, schema.clone());
                    let is_direct = check_rows(&rows, schema);
                    known_direct += is_direct as usize;
                    // A static schema casts strings, which is left to Arrow
                    if handled && !static_schema && arrow.is_ok() {
                        assert!(is_direct, "left to Arrow: {body}");
                    }
                }
            }
        }
        assert!(direct * 20 > total, "{direct} of {total} built directly");
        assert!(known_direct * 2 > total, "{known_direct} of {total}");
    }

    #[test]
    fn every_scalar_type_is_built_from_bytes() {
        let schema = stream_schema();
        let body = br#"[
            {"s": "a\n\u00e9", "f": 1.5, "f32": 0.1, "i": -9223372036854775808, "i32": -2147483648,
             "i16": 32767, "i8": -128, "u": 18446744073709551615, "u32": 4294967295, "u16": 65535,
             "u8": 255, "b": true, "ts": "2025-01-02T03:04:05.678Z"},
            {"ts": "2025-01-02 03:04:05", "b": false, "f": 3, "s": null},
            {},
            {"f": -7, "s2": "only here", "ts": "2025-01-02T03:04:05+05:30", "i": 12}
        ]"#;
        assert!(check_body(body, &schema, FlattenLimits::DEFAULT));
        let batch = direct(body, &schema).unwrap();
        let rb = &batch.rb;
        assert_eq!(rb.num_rows(), 4);
        // The fields the rows name, sorted, each the stream's own
        let names: Vec<_> = rb
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        assert_eq!(
            names,
            [
                "b", "f", "f32", "i", "i16", "i32", "i8", "s", "s2", "ts", "u", "u16", "u32", "u8"
            ]
        );
        for field in rb.schema().fields() {
            assert!(Arc::ptr_eq(field, &schema[field.name()]));
        }
        let column = |name: &str| rb.column_by_name(name).unwrap().clone();
        assert_eq!(
            column("s").as_any().downcast_ref::<StringArray>().unwrap(),
            &StringArray::from(vec![Some("a\n\u{e9}"), None, None, None])
        );
        assert_eq!(
            column("s2").as_any().downcast_ref::<StringArray>().unwrap(),
            &StringArray::from(vec![None, None, None, Some("only here")])
        );
        assert_eq!(
            column("f").as_any().downcast_ref::<Float64Array>().unwrap(),
            &Float64Array::from(vec![Some(1.5), Some(3.0), None, Some(-7.0)])
        );
        assert_eq!(
            column("i").as_any().downcast_ref::<Int64Array>().unwrap(),
            &Int64Array::from(vec![Some(i64::MIN), None, None, Some(12)])
        );
        assert_eq!(
            column("b").as_any().downcast_ref::<BooleanArray>().unwrap(),
            &BooleanArray::from(vec![Some(true), Some(false), None, None])
        );
        assert_eq!(
            column("ts")
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .unwrap(),
            &TimestampMillisecondArray::from(vec![
                Some(1_735_787_045_678),
                Some(1_735_787_045_000),
                None,
                Some(1_735_767_245_000),
            ])
        );
        // The rows as a compact JSON array
        let rows: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(
            batch.origin_size,
            serde_json::to_vec(&rows).unwrap().len() as u64
        );
    }

    #[test]
    fn a_single_object_is_a_batch_of_one_row() {
        let schema = stream_schema();
        for (body, len) in [
            (&br#" {"s":"x","i":1} "#[..], r#"[{"s":"x","i":1}]"#.len()),
            (b"{}", "[{}]".len()),
            (b"[{},{}]", "[{},{}]".len()),
        ] {
            assert!(check_body(body, &schema, FlattenLimits::DEFAULT));
            assert_eq!(direct(body, &schema).unwrap().origin_size, len as u64);
        }
        // No columns, yet a row each
        assert_eq!(direct(b"[{},{}]", &schema).unwrap().rb.num_rows(), 2);
        assert_eq!(direct(b"[{},{}]", &schema).unwrap().rb.num_columns(), 0);
    }

    #[test]
    fn bodies_off_the_direct_path_are_left_to_the_general_path() {
        let schema = stream_schema();
        for body in [
            // Not strict JSON
            r#"[{"s":"a","s":"b"}]"#,
            r#"[{"s":"a","\u0073":"b"}]"#,
            r#"[{"s":"a"},{"i":1,"f":2,"i":3}]"#,
            r#"[{"s":"a"}"#,
            r#"[{"s":"a"}] x"#,
            r#"[{"s":"a"}]{}"#,
            r#"[{"s":"a",}]"#,
            r#"[{"f":NaN}]"#,
            r#"[{"f":Infinity}]"#,
            r#"[{"f":1e400}]"#,
            "",
            // Not rows
            "[]",
            "1",
            "null",
            r#""s""#,
            "[1]",
            r#"[{"s":"a"},null]"#,
            r#"[[{"s":"a"}]]"#,
            // Keys that add, rename or are refused
            r#"[{"new":1}]"#,
            r#"[{"@s":"a"}]"#,
            r#"[{"S":"a"}]"#,
            r#"[{"p_timestamp":"2025-01-02T03:04:05Z"}]"#,
            r#"[{"p_timestamp":null}]"#,
            // Nested values
            r#"[{"s":{"a":1}}]"#,
            r#"[{"s":[]}]"#,
            r#"[{"tags":["a"]}]"#,
            r#"[{"s":"a","i":{}}]"#,
            // Values that are not of the field's type
            r#"[{"s":1}]"#,
            r#"[{"s":true}]"#,
            r#"[{"i":"1"}]"#,
            r#"[{"i":1.5}]"#,
            r#"[{"i":-0}]"#,
            r#"[{"i":9223372036854775808}]"#,
            r#"[{"u":-1}]"#,
            r#"[{"b":"true"}]"#,
            r#"[{"b":1}]"#,
            r#"[{"f":"1.5"}]"#,
            r#"[{"f32":1}]"#,
            r#"[{"ts":1735787045678}]"#,
            r#"[{"ts":"2025-01-02"}]"#,
            r#"[{"ts":"Thu, 02 Jan 2025 03:04:05 +0000"}]"#,
            r#"[{"ts":"2025-01-02T03:04:05+10:99"}]"#,
            r#"[{"ts":"yesterday"}]"#,
            r#"[{"d":"2025-01-02"}]"#,
            // Values Arrow's decoder rejects for the field's type
            r#"[{"i8":128}]"#,
            r#"[{"i16":-32769}]"#,
            r#"[{"i32":2147483648}]"#,
            r#"[{"u8":256}]"#,
            r#"[{"u16":65536}]"#,
            r#"[{"u32":4294967296}]"#,
            r#"[{"s":"a"},{"req":null}]"#,
            r#"[{"req":"a"},{"s":"a"}]"#,
            // Types left to Arrow, even for a null
            r#"[{"f16":1.5}]"#,
            r#"[{"f16":null}]"#,
            r#"[{"ts_ns":"2025-01-02T03:04:05Z"}]"#,
            r#"[{"ts_tz":"2025-01-02T03:04:05Z"}]"#,
        ] {
            assert!(
                !check_body(body.as_bytes(), &schema, FlattenLimits::DEFAULT),
                "{body}"
            );
        }
        // Not UTF-8
        assert!(!check_body(
            b"[{\"s\":\"\xff\"}]",
            &schema,
            FlattenLimits::DEFAULT
        ));
        // Each of them only for the fault it has
        for body in [
            r#"[{"s":"a","s2":"b"}]"#,
            r#"[{"s":"a"},{"i":1,"f":2,"i8":3}]"#,
            r#"[{"f":1e300}]"#,
            r#"[{"i":0}]"#,
            r#"[{"i":9223372036854775807}]"#,
            r#"[{"u":0}]"#,
            r#"[{"f32":1.0}]"#,
            r#"[{"ts":"2025-01-02T03:04:05+10:59"}]"#,
            r#"[{"d":null}]"#,
            r#"[{"i8":127}]"#,
            r#"[{"u32":4294967295}]"#,
            r#"[{"s":"a","req":"b"},{"req":""}]"#,
        ] {
            assert!(
                check_body(body.as_bytes(), &schema, FlattenLimits::DEFAULT),
                "{body}"
            );
        }
    }

    #[test]
    fn only_dynamic_streams_of_schema_version_1_are_taken() {
        let schema = stream_schema();
        let body = br#"[{"s":"a","i":1}]"#;
        for (version, static_schema, taken) in [
            (SchemaVersion::V1, false, true),
            (SchemaVersion::V1, true, false),
            (SchemaVersion::V0, false, false),
            (SchemaVersion::V0, true, false),
        ] {
            let mut budget = FlattenBudget::new(FlattenLimits::DEFAULT);
            let batch = try_parse_flat_json_bytes_to_recordbatch(
                body,
                &schema,
                version,
                static_schema,
                &mut budget,
            );
            assert_eq!(batch.is_some(), taken);
            assert_eq!(budget.used().rows, taken as usize);
        }
    }

    #[test]
    fn a_body_over_the_flatten_limits_is_left_to_the_general_path() {
        let schema = stream_schema();
        let body = br#"[{"s":"a"},{"s":"b"},{"s":"c"}]"#;
        let row = r#"{"s":"a"}"#.len();
        let limits = |rows_per_event, rows, bytes| FlattenLimits {
            max_rows_per_event: rows_per_event,
            max_rows_per_request: rows,
            max_bytes_per_request: bytes,
        };
        for (limits, taken) in [
            (limits(1, 3, 3 * row), true),
            (limits(0, 3, 3 * row), false),
            (limits(1, 2, 3 * row), false),
            (limits(1, 3, 3 * row - 1), false),
            (limits(1, 3, row - 1), false),
        ] {
            assert_eq!(check_body(body, &schema, limits), taken, "{limits:?}");
            // A request over a limit is refused by the general path, which
            // charges its flattening to the same budget
            if !taken {
                let json: Value = serde_json::from_slice(body).unwrap();
                let error =
                    pipeline_flattening_owned(json, &mut FlattenBudget::new(limits)).unwrap_err();
                assert!(error.is_limit_exceeded(), "{error}");
            }
        }
        // What was charged before stays charged, and adds up
        let mut budget = FlattenBudget::new(limits(1, 4, usize::MAX));
        for (taken, rows) in [(true, 3), (false, 3)] {
            let batch = try_parse_flat_json_bytes_to_recordbatch(
                body,
                &schema,
                SchemaVersion::V1,
                false,
                &mut budget,
            );
            assert_eq!(batch.is_some(), taken);
            assert_eq!(budget.used().rows, rows);
        }
    }

    #[test]
    fn rows_of_every_scalar_type_are_decoded_directly() {
        let fields: Vec<_> = stream_schema()
            .into_values()
            .filter(|field| ColumnBuilder::new(field.data_type(), 0).is_some())
            .filter(|field| field.is_nullable())
            .sorted_by(|a, b| a.name().cmp(b.name()))
            .collect();
        let schema = Arc::new(Schema::new(fields));
        let rows = vec![
            json!({"s": "a", "f": 1.5, "f32": 0.1, "i": i64::MIN, "i32": i32::MIN, "i16": i16::MAX,
                   "i8": i8::MIN, "u": u64::MAX, "u32": u32::MAX, "u16": u16::MAX, "u8": u8::MAX,
                   "b": true, "ts": "2025-01-02T03:04:05.678Z", "d": "2025-01-02"}),
            json!({"f": 3, "ts": "2025-01-02", "s": null}),
            json!({}),
            json!({"f": u64::MAX, "u": 0, "d": "1969-12-31"}),
        ];
        assert!(check_rows(&rows, schema.clone()));
        // References decode like values
        let references: Vec<&Value> = rows.iter().collect();
        assert_eq!(
            decode_rows_direct(&references, &schema),
            decode_rows_direct(&rows, &schema)
        );
        // What the builders do not repeat goes to Arrow, which may decode it
        for (row, decodes) in [
            (json!({"i": 1.5}), true),
            (json!({"i": "12"}), true),
            (json!({"f": "1.5"}), true),
            (json!({"f32": 1}), true),
            (json!({"ts": 1_735_787_045_678_i64}), true),
            (json!({"unknown": 1}), true),
            (json!({"i8": 128}), false),
            (json!({"u": -1}), false),
            (json!({"s": 1}), false),
            (json!({"b": "true"}), false),
            (json!({"ts": "yesterday"}), false),
            (json!({"d": "yesterday"}), false),
            (json!({"s": {"nested": 1}}), false),
            (json!("row"), false),
        ] {
            let rows = [rows[0].clone(), row];
            assert!(!check_rows(&rows, schema.clone()), "{rows:?}");
            assert_eq!(
                decode_rows_arrow_json(&rows, schema.clone()).is_ok(),
                decodes,
                "{rows:?}"
            );
        }
    }

    #[test]
    fn the_types_that_are_built_are_told_without_a_builder() {
        let mut types: Vec<DataType> = stream_schema()
            .into_values()
            .map(|field| field.data_type().clone())
            .collect();
        types.extend([
            DataType::Null,
            DataType::Float16,
            DataType::LargeUtf8,
            DataType::Binary,
            DataType::Date64,
            DataType::Timestamp(TimeUnit::Second, None),
            DataType::Timestamp(TimeUnit::Microsecond, None),
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            DataType::Duration(TimeUnit::Millisecond),
        ]);
        let mut built = 0;
        for data_type in &types {
            let builder = ColumnBuilder::new(data_type, 0);
            assert_eq!(
                ColumnBuilder::builds(data_type),
                builder.is_some(),
                "{data_type}"
            );
            built += builder.is_some() as usize;
        }
        // A field of every kind of column that is built is among them
        assert!(built >= 14, "{built}");
    }

    /// `decode_rows_direct` as it was while it gave every field of the schema
    /// a column, with room for every row, before it read the first row
    fn decode_rows_eagerly(data: &[Value], schema: &Arc<Schema>) -> Option<RecordBatch> {
        if data.is_empty() {
            return None;
        }
        let mut columns = DirectColumns::with_capacity(schema.fields().len());
        for field in schema.fields() {
            columns.add(field, data.len())?;
        }
        for row in data {
            for (key, value) in row.as_object()? {
                let column = columns.find(key)?;
                columns.take_key(column)?;
                let builder = columns.value(column);
                match value {
                    Value::Null => builder.append_nulls(1),
                    Value::Bool(value) => builder.append_bool(*value)?,
                    Value::Number(number) => {
                        if let Some(value) = number.as_u64() {
                            builder.append_u64(value)?
                        } else if let Some(value) = number.as_i64() {
                            builder.append_i64(value)?
                        } else {
                            builder.append_f64(number.as_f64()?)?
                        }
                    }
                    Value::String(value) => builder.append_str(value)?,
                    Value::Array(_) | Value::Object(_) => return None,
                }
            }
            columns.end_row();
        }
        columns.finish(schema.clone())
    }

    /// `count` nullable fields, of every type that is built directly in turn
    fn wide_fields(count: usize) -> Vec<Arc<Field>> {
        let types = [
            DataType::Utf8,
            DataType::Float64,
            DataType::Int64,
            DataType::Boolean,
            MILLIS,
            DataType::Utf8,
            DataType::UInt64,
            DataType::Float32,
            DataType::Int32,
            DataType::Date32,
            DataType::Int8,
            DataType::Int16,
            DataType::UInt8,
            DataType::UInt16,
            DataType::UInt32,
        ];
        (0..count)
            .map(|index| {
                let data_type = types[index % types.len()].clone();
                Arc::new(Field::new(format!("f{index:02}"), data_type, true))
            })
            .collect()
    }

    /// A value the builder of the type takes, or a null
    fn sparse_value(rng: &mut Rng, data_type: &DataType) -> Value {
        if rng.one_in(9) {
            return Value::Null;
        }
        match data_type {
            DataType::Utf8 => Value::from("x".repeat(rng.below(40))),
            DataType::Boolean => Value::from(rng.one_in(2)),
            DataType::Float64 if rng.one_in(2) => Value::from(rng.below(1000) as u64),
            DataType::Float64 => Value::from(rng.below(1000) as f64 / 8.0),
            DataType::Float32 => Value::from(rng.below(1000) as f64 + 0.5),
            DataType::Timestamp(_, _) => {
                Value::from(format!("2025-01-02T03:04:{:02}Z", rng.below(60)))
            }
            DataType::Date32 => Value::from(format!("2025-01-{:02}", 1 + rng.below(28))),
            // The integer types, within the range of the smallest of them
            _ => Value::from(rng.below(100) as u64),
        }
    }

    /// Rows that each name a few of the first `named` fields, in no order.
    /// The later a row, the more of those fields it picks from, so that
    /// fields are first named anywhere in the batch.
    fn sparse_rows(rng: &mut Rng, fields: &[Arc<Field>], named: usize, rows: usize) -> Vec<Value> {
        (0..rows)
            .map(|row| {
                let reach = (named * (row + 1)).div_ceil(rows).max(1);
                let mut object = serde_json::Map::new();
                for _ in 0..rng.below(6) {
                    let field = &fields[rng.below(reach)];
                    object.insert(field.name().clone(), sparse_value(rng, field.data_type()));
                }
                Value::Object(object)
            })
            .collect()
    }

    /// Columns are made when a row first names their field. The batch is the
    /// one built with a column for every field of the schema up front, for
    /// rows that name few of the fields, name them late, or never.
    #[test]
    fn sparse_rows_are_decoded_as_with_a_column_for_every_field_up_front() {
        let fields = wide_fields(60);
        let schema = Arc::new(Schema::new(fields.clone()));
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut decoded, mut total) = (0, 0);
        for round in 0..700 {
            // From a single row to more rows than capacity is given back from
            let count = [1, 2, 7, 33, 99, 100, 180][round % 7];
            let mut rows = sparse_rows(&mut rng, &fields, 40, count);
            // Now and then a row the builders do not take
            if round % 5 == 4 {
                let row = rng.below(count);
                let fault = [
                    ("f00", json!({"nested": 1})),
                    ("f00", json!(["a"])),
                    ("f01", json!("not a number")),
                    ("f02", json!(1.5)),
                    ("f10", json!(128)),
                    ("unknown", json!(1)),
                ][rng.below(6)]
                .clone();
                match fault {
                    (_, Value::Array(_)) if rng.one_in(2) => rows[row] = json!("not a row"),
                    (key, value) => {
                        rows[row]
                            .as_object_mut()
                            .unwrap()
                            .insert(key.to_owned(), value);
                    }
                }
            }
            let lazy = decode_rows_direct(&rows, &schema);
            let eager = decode_rows_eagerly(&rows, &schema);
            assert_eq!(lazy, eager, "{rows:?}");
            total += 1;
            let (Some(lazy), Some(eager)) = (lazy, eager) else {
                // Left to Arrow, which decodes the rows or reports them
                check_rows(&rows, schema.clone());
                continue;
            };
            decoded += 1;
            assert_eq!(lazy.num_rows(), rows.len());
            assert_eq!(lazy.schema(), schema);
            // The same columns: value for value, null for null
            for (index, field) in fields.iter().enumerate() {
                let (lazy, eager) = (lazy.column(index), eager.column(index));
                assert_eq!(lazy.to_data(), eager.to_data(), "{}", field.name());
                assert_eq!(lazy.null_count(), eager.null_count(), "{}", field.name());
                assert_eq!(lazy.len(), rows.len());
                if !rows.iter().any(|row| row.get(field.name()).is_some()) {
                    assert_eq!(lazy.null_count(), rows.len(), "{}", field.name());
                }
            }
            // Which are the columns Arrow's decoder makes of the rows
            assert!(check_rows(&rows, schema.clone()));
        }
        assert!(
            decoded * 2 > total,
            "{decoded} of {total} batches decoded directly"
        );

        // A field that leaves the batch to Arrow does so whether or not a
        // row names it
        let rows = sparse_rows(&mut rng, &fields, 40, 20);
        for extra in [
            Field::new("required", DataType::Utf8, false),
            Field::new("half", DataType::Float16, true),
            // A second field of a name
            Field::new("f00", DataType::Utf8, true),
        ] {
            let mut fields = fields.clone();
            fields.push(Arc::new(extra));
            let schema = Arc::new(Schema::new(fields));
            assert_eq!(decode_rows_direct(&rows, &schema), None);
            assert_eq!(decode_rows_eagerly(&rows, &schema), None);
        }
    }

    /// A field that no row names takes no room for values it never gets.
    #[test]
    fn fields_that_no_row_names_hold_no_room_for_values() {
        let fields: Vec<_> = (0..50)
            .map(|index| Arc::new(Field::new(format!("s{index:02}"), DataType::Utf8, true)))
            .collect();
        let schema = Arc::new(Schema::new(fields));
        // Fewer rows than capacity is given back from, to compare the
        // batches as their builders left them
        let rows: Vec<Value> = (0..SHRINK_MIN_ROWS - 1)
            .map(|row| json!({"s00": format!("row {row}")}))
            .collect();
        let lazy = decode_rows_direct(&rows, &schema).unwrap();
        let eager = decode_rows_eagerly(&rows, &schema).unwrap();
        assert_eq!(lazy, eager);
        // The column with values is built the same either way
        assert_eq!(
            lazy.column(0).get_array_memory_size(),
            eager.column(0).get_array_memory_size()
        );
        // The 49 others are without the 16 bytes a row that a column made
        // up front is given for its values. (Half of that is asked for, to
        // leave room for how the buffers of offsets and nulls are sized.)
        let saved = 49 * 16 * rows.len();
        assert!(
            lazy.get_array_memory_size() + saved / 2 <= eager.get_array_memory_size(),
            "{} and {}",
            lazy.get_array_memory_size(),
            eager.get_array_memory_size()
        );
    }

    /// The row count from which capacity is given back is the one from which
    /// the staging writer compresses a batch whatever memory it holds. For
    /// fewer rows the writer goes by that memory, which is then left as it is.
    #[test]
    fn capacity_is_given_back_where_rows_alone_decide_the_compression() {
        use parseable_staging::writer::is_compressed_batch;
        let batch = |rows: usize| {
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new("i", DataType::Int64, false)])),
                vec![Arc::new(Int64Array::from(vec![0i64; rows]))],
            )
            .unwrap()
        };
        assert!(is_compressed_batch(&batch(SHRINK_MIN_ROWS)));
        assert!(!is_compressed_batch(&batch(SHRINK_MIN_ROWS - 1)));
    }

    /// Bytes the buffers of a column use, and bytes they are allocated with
    fn buffer_bytes(rb: &RecordBatch, name: &str) -> (usize, usize) {
        let column = rb.column_by_name(name).unwrap();
        let used = match column.data_type() {
            DataType::Utf8 => column
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .used_buffer_bytes(),
            _ => column
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap()
                .used_buffer_bytes(),
        };
        (used, column.get_buffer_memory_size())
    }

    #[test]
    fn a_column_built_from_bytes_gives_back_the_capacity_it_does_not_use() {
        let schema = stream_schema();
        // Rows this long are far fewer than their bytes suggest, which is
        // what the builders of a body are sized by
        let long = "x".repeat(2000);
        let body = |rows: usize| {
            let rows: Vec<Value> = (0..rows)
                .map(|row| json!({"s": format!("{row} {long}"), "f": row as f64 + 0.5}))
                .collect();
            serde_json::to_vec(&rows).unwrap()
        };

        let bytes = body(SHRINK_MIN_ROWS);
        // The batch is still the one the general path builds
        assert!(check_body(&bytes, &schema, FlattenLimits::DEFAULT));
        let rb = direct(&bytes, &schema).unwrap().rb;
        assert_eq!(rb.num_rows(), SHRINK_MIN_ROWS);
        // The numbers were given room for many times the rows there are
        assert_eq!(
            buffer_bytes(&rb, "f"),
            (SHRINK_MIN_ROWS * 8, SHRINK_MIN_ROWS * 8)
        );
        // No column is left with more than a quarter of its bytes, and a
        // little, to spare. One that has less to spare is not reallocated.
        for name in ["s", "f"] {
            let (used, allocated) = buffer_bytes(&rb, name);
            assert!(
                used <= allocated && allocated <= used + used / 4 + SHRINK_MIN_SLACK_BYTES,
                "{name}: {used} of {allocated}"
            );
        }

        // With a row less, the batch is as its builders left it
        let bytes = body(SHRINK_MIN_ROWS - 1);
        assert!(check_body(&bytes, &schema, FlattenLimits::DEFAULT));
        let rb = direct(&bytes, &schema).unwrap().rb;
        assert_eq!(rb.num_rows(), SHRINK_MIN_ROWS - 1);
        let (used, allocated) = buffer_bytes(&rb, "f");
        assert!(
            allocated > used + used / 4 + SHRINK_MIN_SLACK_BYTES,
            "{used} of {allocated}"
        );
    }

    #[test]
    fn a_column_built_from_values_gives_back_the_capacity_it_does_not_use() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, true),
            Field::new("f", DataType::Float64, true),
        ]));
        // Strings of eight times the bytes a row is given room for: the
        // buffer of the values grows by doubling, to nearly twice their size
        let rows: Vec<Value> = (0..2 * SHRINK_MIN_ROWS)
            .map(|row| {
                if row % 3 == 0 {
                    json!({"s": "x".repeat(130), "f": row})
                } else {
                    json!({"s": "y".repeat(130), "f": null})
                }
            })
            .collect();
        // The batch is still the one Arrow's decoder builds
        assert!(check_rows(&rows, schema.clone()));
        let rb = decode_rows_direct(&rows, &schema).unwrap();
        let (used, allocated) = buffer_bytes(&rb, "s");
        assert_eq!(used, rows.len() * 130 + (rows.len() + 1) * 4);
        assert_eq!(allocated, used);
        // A column that was sized right is left as it is
        let (used, allocated) = buffer_bytes(&rb, "f");
        assert!(used <= allocated && allocated <= used + SHRINK_MIN_SLACK_BYTES);
    }

    /// A batch of 2,000 flat rows of 12 existing fields, as a log shipper
    /// posts it: parsed to a `StrictValue` and decoded by Arrow's JSON decoder
    /// (`old`), parsed to a `StrictValue` and built from the values
    /// (`values`), or built from the bytes (`new`).
    #[ignore = "release-profile microbenchmark; select the section with HUNT_BENCH_SECTION"]
    #[test]
    fn bench_flat_json_body() {
        let iters: usize = std::env::var("HUNT_BENCH_ITERS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(200);
        let section = std::env::var("HUNT_BENCH_SECTION").unwrap_or_else(|_| "old".to_owned());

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
        let rows: Vec<Value> = (0..2000u32)
            .map(|row| {
                json!({
                    "timestamp": format!("2025-01-02T03:{:02}:{:02}.{:03}Z", row / 60 % 60, row % 60, row % 1000),
                    "level": LEVELS[row as usize % 3],
                    "message": format!("request {row} served from the upstream pool without retries"),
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
        let body = serde_json::to_vec(&rows).unwrap();

        let through_values = |decode: fn(&[Value], Arc<Schema>) -> RecordBatch| {
            let json = serde_json::from_slice::<StrictValue>(&body)
                .unwrap()
                .into_inner();
            let mut budget = FlattenBudget::new(FlattenLimits::DEFAULT);
            let origin_size = flat_batch_len(&json, &mut budget).unwrap();
            let Value::Array(rows) = json else {
                unreachable!()
            };
            let fields = known_scalar_schema(&rows, &schema, SchemaVersion::V1, false).unwrap();
            (decode(&rows, Arc::new(Schema::new(fields))), origin_size)
        };
        let run = || match section.as_str() {
            "old" => through_values(|rows, schema| decode_rows_arrow_json(rows, schema).unwrap()),
            "values" => through_values(|rows, schema| decode_rows_direct(rows, &schema).unwrap()),
            "new" => {
                let batch = direct(&body, &schema).unwrap();
                (batch.rb, batch.origin_size)
            }
            section => panic!("no section {section}"),
        };
        let expected = through_values(|rows, schema| decode_rows_arrow_json(rows, schema).unwrap());
        assert_eq!(run(), expected);

        let start = std::time::Instant::now();
        let mut checksum = 0;
        for _ in 0..iters {
            let (rb, origin_size) = std::hint::black_box(run());
            checksum += rb.num_rows() as u64 + origin_size;
        }
        let elapsed = start.elapsed();
        println!(
            "bench_flat_json_body section={section} iters={iters} body_bytes={} checksum={checksum} total_ms={:.1} per_iter_us={:.1}",
            body.len(),
            elapsed.as_secs_f64() * 1e3,
            elapsed.as_secs_f64() * 1e6 / iters as f64,
        );
    }

    fn timestamp_text() -> impl Strategy<Value = String> {
        prop_oneof![
            "20[0-9]{2}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])[T ]([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,12})?(Z|[+-][01][0-9]:[0-5][0-9])?",
            any::<String>(),
        ]
    }

    /// A value for a field of the stream, mostly of its type
    fn scalar(key: &'static str) -> BoxedStrategy<Value> {
        let typed = match key {
            "s" | "s2" => prop_oneof![
                any::<String>().prop_map(Value::from),
                timestamp_text().prop_map(Value::from)
            ]
            .boxed(),
            "f" | "f32" => prop_oneof![
                any::<f64>()
                    .prop_filter("finite", |f| f.is_finite())
                    .prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                any::<u64>().prop_map(Value::from),
            ]
            .boxed(),
            "i" => any::<i64>().prop_map(Value::from).boxed(),
            "i8" => (-200i64..200).prop_map(Value::from).boxed(),
            "u" => any::<u64>().prop_map(Value::from).boxed(),
            "u8" => (-10i64..300).prop_map(Value::from).boxed(),
            "b" => any::<bool>().prop_map(Value::from).boxed(),
            "ts" => timestamp_text().prop_map(Value::from).boxed(),
            _ => unreachable!(),
        };
        prop_oneof![
            8 => typed,
            1 => Just(Value::Null),
            1 => prop_oneof![
                any::<bool>().prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                any::<f64>().prop_filter("finite", |f| f.is_finite()).prop_map(Value::from),
                any::<String>().prop_map(Value::from),
                Just(json!([1])),
                Just(json!({"a": 1})),
            ],
        ]
        .boxed()
    }

    fn row() -> impl Strategy<Value = Value> {
        const FIELDS: [&str; 10] = ["s", "s2", "f", "f32", "i", "i8", "u", "u8", "b", "ts"];
        let fields: Vec<_> = FIELDS
            .into_iter()
            .map(|key| proptest::option::weighted(0.7, scalar(key)))
            .collect();
        (
            fields,
            any::<prop::sample::Index>(),
            proptest::option::weighted(0.03, "[a-z@_]{1,6}"),
        )
            .prop_map(|(values, rotate, extra)| {
                // Rows name their fields in different orders
                let mut entries: Vec<_> = FIELDS
                    .into_iter()
                    .zip(values)
                    .filter_map(|(key, value)| Some((key.to_owned(), value?)))
                    .collect();
                if !entries.is_empty() {
                    let by = rotate.index(entries.len());
                    entries.rotate_left(by);
                }
                if let Some(extra) = extra {
                    entries.push((extra, json!("extra")));
                }
                Value::Object(entries.into_iter().collect())
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        #[test]
        fn serialized_rows_match_the_general_path(
            rows in proptest::collection::vec(row(), 1..8),
            single in any::<bool>(),
            pretty in any::<bool>(),
        ) {
            let schema = stream_schema();
            let body = if single { rows[0].clone() } else { Value::Array(rows.clone()) };
            let bytes = if pretty {
                serde_json::to_vec_pretty(&body).unwrap()
            } else {
                serde_json::to_vec(&body).unwrap()
            };
            check_body(&bytes, &schema, FlattenLimits::DEFAULT);

            // The same rows, decoded from their values
            let fields: Vec<_> = schema
                .values()
                .filter(|field| ColumnBuilder::new(field.data_type(), 0).is_some())
                .filter(|field| field.is_nullable())
                .cloned()
                .sorted_by(|a, b| a.name().cmp(b.name()))
                .collect();
            check_rows(&rows, Arc::new(Schema::new(fields)));
            for version in [SchemaVersion::V0, SchemaVersion::V1] {
                if let Some(fields) = known_scalar_schema(&rows, &schema, version, false) {
                    let schema = Arc::new(Schema::new(fields));
                    let decodes = decode_rows_arrow_json(&rows, schema.clone()).is_ok();
                    prop_assert_eq!(check_rows(&rows, schema), decodes);
                }
            }
        }

        #[test]
        fn float_json_len_matches_serde_json_for_any_f64_bits(bits in any::<u64>()) {
            let value = f64::from_bits(bits);
            let expected = serde_json::to_vec(&value).unwrap().len();
            prop_assert_eq!(float_json_len(value), expected);
        }
    }

    #[test]
    fn float_json_len_matches_serde_json_edge_cases() {
        let mut cases = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.1,
            -0.1,
            0.5,
            0.1234567890123456,
            123456.789,
            1e-5,
            1e-4,
            1e15,
            1e16,
            1e20,
            1e-20,
            f64::MIN,
            f64::MAX,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::EPSILON,
            f64::from_bits(1),
            f64::from_bits(1 | (1u64 << 63)),
            f64::from_bits(0x000f_ffff_ffff_ffff),
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for exp in -308..=308 {
            let p = 10f64.powi(exp);
            cases.push(p);
            cases.push(-p);
        }
        for value in cases {
            let expected = serde_json::to_vec(&value).unwrap().len();
            assert_eq!(
                float_json_len(value),
                expected,
                "mismatch for {value:?} (bits={:#018x})",
                value.to_bits()
            );
        }
    }
}

#[cfg(test)]
mod column_type_tests {
    use serde_json::json;

    use super::*;
    use crate::DEFAULT_TIMESTAMP_KEY;
    use parseable_otel::metrics::SERIES_HASH_COLUMN;

    /// What `into_recordbatch` makes of `records` in a V1 or V0 dataset without partitions
    /// whose stored fields are `stored`
    fn batch_for(
        stored: &HashMap<String, Arc<Field>>,
        records: Value,
        version: SchemaVersion,
        infer_timestamp: bool,
    ) -> anyhow::Result<(RecordBatch, bool)> {
        Event::new(records, Utc::now()).into_recordbatch(
            stored,
            false,
            None,
            version,
            &HashMap::new(),
            infer_timestamp,
        )
    }

    fn stored_fields<const N: usize>(fields: [(&str, DataType); N]) -> HashMap<String, Arc<Field>> {
        fields
            .into_iter()
            .map(|(name, ty)| (name.to_owned(), Arc::new(Field::new(name, ty, true))))
            .collect()
    }

    /// Commits the fields of `batch` as `merge_into_schema` does for a first event
    fn commit(stored: &mut HashMap<String, Arc<Field>>, batch: &RecordBatch) {
        let merged = Schema::try_merge([
            Schema::new(stored.values().cloned().collect::<Fields>()),
            batch.schema().as_ref().clone(),
        ])
        .unwrap();
        *stored = merged
            .fields()
            .iter()
            .map(|field| (field.name().clone(), field.clone()))
            .collect();
    }

    fn cells(batch: &RecordBatch, name: &str) -> Vec<String> {
        let column = batch
            .column_by_name(name)
            .unwrap_or_else(|| panic!("no column {name} in {:?}", batch.schema()));
        (0..batch.num_rows())
            .map(|row| arrow::util::display::array_value_to_string(column, row).unwrap())
            .collect()
    }

    const MS: DataType = DataType::Timestamp(TimeUnit::Millisecond, None);
    const TIME: &str = "2026-01-02T03:04:05.678Z";

    /// A text column with a name like a time that holds text like a time stays text when a
    /// batch also brings a field that the dataset lacks. It had become a timestamp, and the
    /// whole batch was refused as its schema could not be merged with the stored one.
    #[test]
    fn a_new_field_does_not_change_the_type_of_a_stored_text_column() {
        let stored = stored_fields([
            ("body_ts", DataType::Float64),
            ("body_ts_utf8", DataType::Utf8),
            ("msg", DataType::Utf8),
        ]);
        // Each is renamed to the stored sibling in this very batch, or has its name already
        for (records, expected) in [
            (
                json!([
                    {"body_ts": 1.5, "msg": "number"},
                    {"body_ts": TIME, "msg": "text", "added": "x"},
                    {"msg": "unrelated"},
                ]),
                ["", TIME, ""],
            ),
            (
                json!([
                    {"body_ts_utf8": "03:04", "msg": "a"},
                    {"body_ts_utf8": TIME, "msg": "b"},
                    {"body_ts_utf8": TIME, "msg": "c", "added": 1},
                ]),
                ["03:04", TIME, TIME],
            ),
        ] {
            let (batch, is_first) = batch_for(&stored, records, SchemaVersion::V1, true).unwrap();
            assert!(is_first);
            assert_eq!(cells(&batch, "body_ts_utf8"), expected);
            assert!(batch.column_by_name("added").is_some());
            let mut committed = stored.clone();
            commit(&mut committed, &batch);
            for (name, field) in &stored {
                assert_eq!(&committed[name], field);
            }
        }
    }

    /// A field that is only ever null has no type to store, so each batch that has it brings a
    /// field that the dataset lacks.
    #[test]
    fn a_field_that_is_always_null_is_accepted_every_time() {
        let mut stored = stored_fields([
            ("body_ts", DataType::Float64),
            ("body_ts_utf8", DataType::Utf8),
        ]);
        let before = stored.clone();
        for _ in 0..3 {
            let (batch, is_first) = batch_for(
                &stored,
                json!([{"body_ts": TIME, "parent": null}]),
                SchemaVersion::V1,
                true,
            )
            .unwrap();
            assert!(is_first);
            assert_eq!(cells(&batch, "body_ts_utf8"), [TIME]);
            commit(&mut stored, &batch);
            stored.remove(DEFAULT_TIMESTAMP_KEY);
            assert_eq!(stored, before);
        }
    }

    /// For every type of a stored column and value it takes: a batch gives the column the same
    /// type and cells with and without a field that the dataset lacks.
    #[test]
    fn a_new_field_leaves_every_stored_column_as_it_is() {
        let numbers = [json!(0), json!(7), json!(-7), json!(1.5), json!(u64::MAX)];
        let texts = [
            json!(TIME),
            json!("Fri, 02 Jan 2026 03:04:05 +0000"),
            json!("2026-01-02 03:04:05"),
            json!("text"),
        ];
        let values = || {
            numbers
                .iter()
                .chain(&texts)
                .chain([&Value::Bool(true), &Value::Null])
        };
        let mut compared = 0;
        for ty in [
            DataType::Boolean,
            DataType::Int64,
            DataType::UInt64,
            DataType::Float64,
            DataType::Utf8,
            MS,
            DataType::Timestamp(TimeUnit::Second, None),
            DataType::Timestamp(TimeUnit::Microsecond, None),
        ] {
            for name in ["created", "_time", "n", SERIES_HASH_COLUMN] {
                // Every sibling that a conflict can rename to is stored as well, as text or
                // as what its name says
                let mut stored = stored_fields([(name, ty.clone())]);
                for (suffix, ty) in [
                    ("utf8", DataType::Utf8),
                    ("int64", DataType::Int64),
                    ("uint64", DataType::UInt64),
                    ("float64", DataType::Float64),
                    ("bool", DataType::Boolean),
                ] {
                    let name = format!("{name}_{suffix}");
                    stored.insert(name.clone(), Arc::new(Field::new(name, ty, true)));
                }
                for (first, second) in values().cartesian_product(values()) {
                    // `_time` arrives as `@time` in the first record
                    let arrives = name.strip_prefix('_').map(|name| format!("@{name}"));
                    let arrives = arrives.as_deref().unwrap_or(name);
                    let known = json!([{arrives: first}, {name: second}]);
                    for version in [SchemaVersion::V0, SchemaVersion::V1] {
                        for infer in [true, false] {
                            let case = format!("{name}: {ty}, {known}, {version:?}, {infer}");
                            // A batch may be refused without the new field, too
                            let Ok((without, false)) =
                                batch_for(&stored, known.clone(), version, infer)
                            else {
                                continue;
                            };
                            for added in [json!("x"), json!(TIME), json!(2), Value::Null] {
                                let mut records = known.clone();
                                records[1]["added"] = added.clone();
                                let (with, is_first) = batch_for(&stored, records, version, infer)
                                    .unwrap_or_else(|e| panic!("{case}, {added}: {e}"));
                                assert!(is_first);
                                for field in without.schema().fields() {
                                    if field.name() == DEFAULT_TIMESTAMP_KEY {
                                        continue;
                                    }
                                    let name = field.name();
                                    assert_eq!(field.data_type(), stored[name].data_type());
                                    assert_eq!(
                                        with.column_by_name(name),
                                        without.column_by_name(name),
                                        "{name} of {case}, {added}"
                                    );
                                }
                                compared += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(compared > 5000, "{compared}");
    }

    /// Only the types of stored columns are kept: a new field gets the type that it gets in an
    /// empty dataset.
    #[test]
    fn a_new_field_gets_the_type_it_gets_in_an_empty_dataset() {
        let stored = stored_fields([("created", DataType::Utf8), ("n", DataType::Int64)]);
        for version in [SchemaVersion::V0, SchemaVersion::V1] {
            for infer in [true, false] {
                for value in [
                    json!(TIME),
                    json!("text"),
                    json!(3),
                    json!(1.5),
                    json!(true),
                ] {
                    let record = json!([{"@start_time": value.clone(), "count": value}]);
                    let (alone, _) =
                        batch_for(&HashMap::new(), record.clone(), version, infer).unwrap();
                    let mut joined = record;
                    joined[0]["created"] = json!(TIME);
                    joined[0]["n"] = json!(3);
                    let (joined, _) = batch_for(&stored, joined, version, infer).unwrap();
                    for name in ["_start_time", "count"] {
                        assert_eq!(joined.column_by_name(name), alone.column_by_name(name));
                    }
                    assert_eq!(
                        joined.column_by_name("created").unwrap().data_type(),
                        &DataType::Utf8
                    );
                    assert_eq!(
                        joined.column_by_name("n").unwrap().data_type(),
                        &DataType::Int64
                    );
                }
            }
        }
    }

    /// The column that objects are renamed to can gain children, so nested columns keep the type
    /// of the batch, which is merged into the stored one.
    #[test]
    fn a_stored_nested_column_still_gains_children() {
        let child = |name: &str, ty| Field::new(name, ty, true);
        let one = DataType::Struct(vec![child("a", DataType::Utf8)].into());
        let both =
            DataType::Struct(vec![child("a", DataType::Utf8), child("b", DataType::Int64)].into());
        let mut stored = stored_fields([("nested", DataType::Utf8), ("nested_struct", one)]);
        let records = json!([{"nested": {"a": "x", "b": 1}, "added": "y"}]);
        let (batch, _) = batch_for(&stored, records, SchemaVersion::V1, true).unwrap();
        assert_eq!(
            batch.column_by_name("nested_struct").unwrap().data_type(),
            &both
        );
        commit(&mut stored, &batch);
        assert_eq!(stored["nested_struct"].data_type(), &both);
    }

    /// Datasets with a time partition or a custom partition convert each record on its own or
    /// in groups; both keep the stored types.
    #[test]
    fn partitioned_datasets_keep_the_types_of_stored_columns() {
        let stored = stored_fields([
            ("at", MS),
            ("region", DataType::Utf8),
            ("body_ts", DataType::Float64),
            ("body_ts_utf8", DataType::Utf8),
        ]);
        let record = |ts: Value, added: Option<Value>| {
            let mut record = json!({"at": TIME, "region": "west", "body_ts": ts});
            if let Some(added) = added {
                record["added"] = added;
            }
            (record, 1)
        };
        let (at, region) = ("at".to_owned(), "region".to_owned());
        for (custom, time) in [(Some(&region), None), (None, Some(&at))] {
            let events = Event::partitioned_events(
                vec![
                    record(json!(1.5), None),
                    record(json!(TIME), None),
                    record(json!(TIME), Some(json!("x"))),
                    record(json!(TIME), Some(Value::Null)),
                ],
                Utc::now(),
                "test",
                &stored,
                false,
                custom,
                time,
                SchemaVersion::V1,
                &HashMap::new(),
                TelemetryType::Logs,
                &None,
                true,
                true,
            )
            .unwrap();
            let mut texts = Vec::new();
            for event in events.iter() {
                for field in event.rb.schema().fields() {
                    if let Some(stored) = stored.get(field.name()) {
                        assert_eq!(field.data_type(), stored.data_type(), "{}", field.name());
                    }
                }
                if event.rb.column_by_name("body_ts_utf8").is_some() {
                    texts.extend(cells(&event.rb, "body_ts_utf8"));
                }
            }
            texts.retain(|text| !text.is_empty());
            assert_eq!(texts, [TIME; 3]);
        }
    }

    /// The type that the values of a new column named like a time should give it, by what
    /// Arrow makes of them, `None` when none of them is text
    fn expected_time_type(values: &[Option<Value>]) -> Option<DataType> {
        let texts: Vec<_> = values
            .iter()
            .flatten()
            .filter(|value| value.is_string())
            .collect();
        if texts.is_empty() {
            return None;
        }
        let is_time = |text: &&Value| {
            let text = text.as_str().unwrap();
            DateTime::parse_from_rfc3339(text).is_ok() || DateTime::parse_from_rfc2822(text).is_ok()
        };
        let rows: Vec<_> = texts.iter().map(|text| json!({"at": text})).collect();
        let schema = Arc::new(Schema::new(vec![Field::new("at", MS, true)]));
        let decodes = decode_rows_arrow_json(&rows, schema).is_ok();
        Some(if texts.iter().any(is_time) && decodes {
            MS
        } else {
            DataType::Utf8
        })
    }

    /// Every batch of up to three records whose new column named like a time has any mix of
    /// timestamps, other text, other values, null and nothing is stored, its type does not
    /// depend on the order of the records, and every value can be read back. A batch that mixed a
    /// timestamp with text that Arrow does not decode as one was refused.
    #[test]
    fn a_new_time_column_is_a_timestamp_only_if_all_its_text_is() {
        let pool = [
            Some(json!(TIME)),
            Some(json!("2026-01-02T03:04:05+05:30")),
            Some(json!("2024-01-01 00:00:00")),
            Some(json!("2024-01-01")),
            Some(json!("Fri, 02 Jan 2026 03:04:05 +0000")),
            Some(json!("")),
            Some(json!("-")),
            Some(json!("03:04:05")),
            Some(json!(5)),
            Some(json!(true)),
            Some(Value::Null),
            None,
        ];
        let batches =
            (1..=3).flat_map(|len| (0..len).map(|_| 0..pool.len()).multi_cartesian_product());
        let (mut times, mut texts) = (0, 0);
        for picked in batches {
            let values: Vec<_> = picked.iter().map(|&i| pool[i].clone()).collect();
            let expected = expected_time_type(&values);
            // `_time` arrives as `@time`
            for name in ["seen_ts", "@time"] {
                let records: Vec<_> = values
                    .iter()
                    .map(|value| {
                        let mut record = json!({"msg": "x"});
                        if let Some(value) = value {
                            record[name] = value.clone();
                        }
                        record
                    })
                    .collect();
                let (batch, _) =
                    batch_for(&HashMap::new(), json!(records), SchemaVersion::V1, true)
                        .unwrap_or_else(|e| panic!("{records:?}: {e}"));
                let stored = name.replace('@', "_");
                if let Some(expected) = &expected {
                    let column = batch.column_by_name(&stored).unwrap();
                    assert_eq!(column.data_type(), expected, "{records:?}");
                    let read = cells(&batch, &stored);
                    for (value, read) in values.iter().zip(read) {
                        let text = value.as_ref().and_then(Value::as_str).unwrap_or_default();
                        if *expected == MS && !text.is_empty() {
                            let time = string_to_datetime(&Utc, text).unwrap().naive_utc();
                            assert_eq!(read.parse::<NaiveDateTime>().unwrap(), time);
                        } else {
                            assert_eq!(read, text, "{records:?}");
                        }
                    }
                }
                let filled: usize = batch
                    .schema()
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .filter(|(field, _)| field.name().starts_with(&stored))
                    .map(|(_, column)| column.len() - column.null_count())
                    .sum();
                let sent = values.iter().flatten().filter(|v| !v.is_null()).count();
                assert_eq!(filled, sent, "{records:?}");
            }
            times += usize::from(expected == Some(MS));
            texts += usize::from(expected == Some(DataType::Utf8));
        }
        assert!(times > 200 && texts > 200, "{times}, {texts}");
    }

    /// Whatever a dataset gets after a mixed first batch is stored, in the same text column.
    #[test]
    fn batches_after_a_mixed_first_batch_are_stored() {
        for first in [[TIME, "-"], ["-", TIME]] {
            let mut stored = HashMap::new();
            for (values, added) in [
                (first, None),
                ([TIME, TIME], None),
                (["-", ""], None),
                (["", TIME], None),
                ([TIME, "x"], Some("a")),
                ([TIME, TIME], Some("b")),
            ] {
                let records = values.map(|value| {
                    let mut record = json!({"seen_ts": value});
                    if let Some(added) = added {
                        record[added] = json!(1);
                    }
                    record
                });
                let (batch, _) =
                    batch_for(&stored, json!(records), SchemaVersion::V1, true).unwrap();
                assert_eq!(cells(&batch, "seen_ts"), values);
                commit(&mut stored, &batch);
                assert_eq!(stored["seen_ts"].data_type(), &DataType::Utf8);
            }
        }
    }

    /// The column that a type conflict renames text to is a new column like any other.
    #[test]
    fn a_new_renamed_column_takes_mixed_text() {
        let stored = stored_fields([("body_ts", DataType::Float64)]);
        for values in [[TIME, "-"], ["-", TIME]] {
            let records = values.map(|value| json!({"body_ts": value}));
            let (batch, _) = batch_for(&stored, json!(records), SchemaVersion::V1, true).unwrap();
            assert_eq!(cells(&batch, "body_ts_utf8"), values);
        }
    }

    /// Times are only looked for in schema V1, with `infer_timestamp`, and at the top level.
    #[test]
    fn mixed_text_stays_text_where_times_are_not_looked_for() {
        for (version, infer) in [
            (SchemaVersion::V0, true),
            (SchemaVersion::V0, false),
            (SchemaVersion::V1, false),
        ] {
            for values in [[TIME, TIME], [TIME, "-"], ["-", TIME]] {
                let records = values.map(|value| json!({"seen_ts": value}));
                let (batch, _) =
                    batch_for(&HashMap::new(), json!(records), version, infer).unwrap();
                assert_eq!(cells(&batch, "seen_ts"), values);
            }
        }
        for values in [[TIME, TIME], [TIME, "-"], ["-", TIME]] {
            let records = values.map(|v| json!({"meta": {"ts": v}, "times": [v, "x"]}));
            let (batch, _) =
                batch_for(&HashMap::new(), json!(records), SchemaVersion::V1, true).unwrap();
            assert_eq!(
                cells(&batch, "meta"),
                values.map(|v| format!("{{ts: {v}}}"))
            );
            assert_eq!(cells(&batch, "times"), values.map(|v| format!("[{v}, x]")));
        }
    }

    /// The records of a partitioned dataset are converted one by one, but give a new column one
    /// type together: the type it gets in a dataset without partitions.
    #[test]
    fn partitioned_datasets_give_a_new_time_column_one_type() {
        let pool = [TIME, "2024-01-01 00:00:00", "2024-01-01", "", "-"];
        let base = stored_fields([("at", MS), ("region", DataType::Utf8)]);
        let conflicting = stored_fields([
            ("at", MS),
            ("region", DataType::Utf8),
            ("seen_ts", DataType::Float64),
        ]);
        let (at, region) = ("at".to_owned(), "region".to_owned());
        for texts in (0..3).map(|_| pool).multi_cartesian_product() {
            let values: Vec<_> = texts.iter().map(|text| Some(json!(text))).collect();
            let expected = expected_time_type(&values).unwrap();
            for (custom, time) in [(Some(&region), None), (None, Some(&at))] {
                for ((stored, name), batch) in [(&base, "seen_ts"), (&conflicting, "seen_ts_utf8")]
                    .into_iter()
                    .cartesian_product([true, false])
                {
                    let mut records: Vec<_> = texts
                        .iter()
                        .enumerate()
                        .map(|(i, text)| {
                            (
                                json!({"at": TIME, "region": format!("r{i}"), "seen_ts": text}),
                                1,
                            )
                        })
                        .collect();
                    // Known fields only
                    records.insert(1, (json!({"at": TIME, "region": "r0"}), 1));
                    let events = Event::partitioned_events(
                        records,
                        Utc::now(),
                        "test",
                        stored,
                        false,
                        custom,
                        time,
                        SchemaVersion::V1,
                        &HashMap::from([("p_seen_time".to_owned(), TIME.to_owned())]),
                        TelemetryType::Logs,
                        &None,
                        true,
                        batch,
                    )
                    .unwrap();
                    let mut read = Vec::new();
                    for event in events.iter() {
                        // The value of a header stays text
                        assert_eq!(cells(&event.rb, "p_seen_time")[0], TIME);
                        assert_eq!(event.rb.column_by_name("at").unwrap().data_type(), &MS);
                        if let Some(column) = event.rb.column_by_name(name) {
                            assert_eq!(column.data_type(), &expected, "{texts:?}");
                            read.extend(cells(&event.rb, name));
                        }
                    }
                    let sent = texts.iter().map(|text| match expected {
                        DataType::Utf8 => (*text).to_owned(),
                        _ => string_to_datetime(&Utc, text)
                            .unwrap()
                            .format("%Y-%m-%dT%H:%M:%S%.f")
                            .to_string(),
                    });
                    assert_eq!(read, sent.collect_vec());
                }
            }
        }
    }

    /// Partitioned datasets, too, only look for times in schema V1, with `infer_timestamp`, and
    /// in columns named like one.
    #[test]
    fn partitioned_datasets_keep_text_where_times_are_not_looked_for() {
        let region = "region".to_owned();
        for (version, infer, expected) in [
            (SchemaVersion::V0, true, DataType::Utf8),
            (SchemaVersion::V1, false, DataType::Utf8),
            (SchemaVersion::V1, true, MS),
        ] {
            let record = |region| (json!({"region": region, "seen_ts": TIME, "note": TIME}), 1);
            let events = Event::partitioned_events(
                vec![record("a"), record("b")],
                Utc::now(),
                "test",
                &HashMap::new(),
                false,
                Some(&region),
                None,
                version,
                &HashMap::new(),
                TelemetryType::Logs,
                &None,
                infer,
                true,
            )
            .unwrap();
            for event in events.iter() {
                let type_of = |name| event.rb.column_by_name(name).unwrap().data_type().clone();
                assert_eq!(type_of("seen_ts"), expected);
                assert_eq!(type_of("note"), DataType::Utf8);
            }
        }
    }

    /// Partitions `records` by `region`, batched or not, and returns the type of `column` and its
    /// cells in the order of the records
    fn partitioned_column(
        stored: &HashMap<String, Arc<Field>>,
        static_schema: bool,
        records: &Value,
        headers: &HashMap<String, String>,
        column: &str,
        batch: bool,
    ) -> anyhow::Result<(DataType, Vec<String>)> {
        let events = Event::partitioned_events(
            records
                .as_array()
                .unwrap()
                .iter()
                .map(|record| (record.clone(), 1))
                .collect(),
            Utc::now(),
            "test",
            stored,
            static_schema,
            Some(&"region".to_owned()),
            None,
            SchemaVersion::V1,
            headers,
            TelemetryType::Logs,
            &None,
            true,
            batch,
        )?;
        let mut types = HashSet::new();
        let mut cells_read = Vec::new();
        for event in events.ordered_rows() {
            let found = event.rb.column_by_name(column);
            types.extend(found.map(|found| found.data_type().clone()));
            cells_read.push(found.map_or_else(String::new, |_| cells(&event.rb, column).remove(0)));
        }
        anyhow::ensure!(types.len() == 1, "more than one type: {types:?}");
        Ok((types.into_iter().next().unwrap(), cells_read))
    }

    /// A request header fills its column where a record has no value. Only the values of records
    /// can make a new column a timestamp, and it stays one only if the header is one too, where
    /// it fills something.
    #[test]
    fn a_header_does_not_decide_that_a_new_time_column_is_a_timestamp() {
        const DAY: &str = "2024-01-01";
        const MIDNIGHT: &str = "2024-01-01T00:00:00";
        let (time, read) = (json!(TIME), &TIME[..TIME.len() - 1]);
        let field = |region: &str, value: Option<Value>| {
            let mut record = json!({"region": region});
            if let Some(value) = value {
                record["seen_ts"] = value;
            }
            record
        };
        let mut wrong = Vec::new();
        for (header, values, expected, column) in [
            // The same text in the header and in a record
            (TIME, vec![Some(time.clone())], MS, vec![read]),
            (TIME, vec![Some(time.clone()), None], MS, vec![read, read]),
            // The header fills the rest, also where the value is null
            (
                TIME,
                vec![Some(json!(DAY)), None],
                DataType::Utf8,
                vec![DAY, TIME],
            ),
            (
                TIME,
                vec![None, Some(json!(DAY))],
                DataType::Utf8,
                vec![TIME, DAY],
            ),
            (
                TIME,
                vec![Some(Value::Null), None],
                DataType::Utf8,
                vec![TIME, TIME],
            ),
            (
                DAY,
                vec![Some(time.clone()), Some(Value::Null)],
                MS,
                vec![read, MIDNIGHT],
            ),
            (
                "-",
                vec![Some(time.clone()), None],
                DataType::Utf8,
                vec![TIME, "-"],
            ),
            (
                "-",
                vec![None, Some(time.clone())],
                DataType::Utf8,
                vec!["-", TIME],
            ),
            // It fills nothing
            (
                "-",
                vec![Some(time.clone()), Some(json!(DAY))],
                MS,
                vec![read, MIDNIGHT],
            ),
            // No record has the field
            (TIME, vec![None, None], DataType::Utf8, vec![TIME, TIME]),
        ] {
            let records: Vec<_> = values
                .iter()
                .zip(["a", "b"])
                .map(|(value, region)| field(region, value.clone()))
                .collect();
            let records = json!(records);
            let headers = HashMap::from([
                ("seen_ts".to_owned(), header.to_owned()),
                ("team".to_owned(), "x".to_owned()),
            ]);
            for stored in [HashMap::new(), stored_fields([("region", DataType::Utf8)])] {
                for batch in [true, false] {
                    let got = |name| {
                        partitioned_column(&stored, false, &records, &headers, name, batch)
                            .map_err(|error| error.to_string())
                    };
                    let expected = (
                        expected.clone(),
                        column.iter().map(|c| c.to_string()).collect(),
                    );
                    let found = got("seen_ts");
                    if found.as_ref() != Ok(&expected) {
                        wrong.push(format!(
                            "header {header}, {records}, batch {batch}: {found:?}"
                        ));
                    }
                    assert_eq!(got("team").unwrap().1, vec!["x"; values.len()]);
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A header can also have the name that a type conflict gives a field of the records.
    #[test]
    fn a_header_with_the_name_of_a_renamed_field_does_not_decide_its_type() {
        let stored = stored_fields([("region", DataType::Utf8), ("seen_ts", DataType::Float64)]);
        let headers = HashMap::from([("seen_ts_utf8".to_owned(), TIME.to_owned())]);
        for (value, expected) in [(TIME, MS), ("2024-01-01", DataType::Utf8)] {
            let records = json!([{"region": "a", "seen_ts": value}, {"region": "b", "seen_ts": 1}]);
            for batch in [true, false] {
                let (ty, _) =
                    partitioned_column(&stored, false, &records, &headers, "seen_ts_utf8", batch)
                        .unwrap();
                assert_eq!(ty, expected);
            }
        }
    }

    #[test]
    fn partitioned_new_time_columns_take_null_and_missing_values_and_an_at_sign() {
        for (texts, expected) in [
            ([TIME, "2024-01-01"], MS),
            ([TIME, "-"], DataType::Utf8),
            (["-", TIME], DataType::Utf8),
        ] {
            let records = json!([
                {"region": "a", "@time": null},
                {"region": "a", "@time": texts[0]},
                {"region": "b"},
                {"region": "b", "@time": texts[1]},
            ]);
            for batch in [true, false] {
                let (ty, cells) = partitioned_column(
                    &HashMap::new(),
                    false,
                    &records,
                    &HashMap::new(),
                    "_time",
                    batch,
                )
                .unwrap();
                assert_eq!(ty, expected);
                assert_eq!([&cells[0], &cells[2]], ["", ""]);
                if expected == DataType::Utf8 {
                    assert_eq!([&cells[1], &cells[3]], texts);
                }
            }
        }
    }

    /// In a static schema there are no new columns: a timestamp stays one, and text that is no
    /// time is refused.
    #[test]
    fn partitioned_static_schemas_keep_their_timestamps() {
        let stored = stored_fields([("region", DataType::Utf8), ("seen_ts", MS)]);
        for batch in [true, false] {
            let column = |texts: [&str; 2]| {
                let records = json!([
                    {"region": "a", "seen_ts": texts[0]},
                    {"region": "b", "seen_ts": texts[1]},
                ]);
                partitioned_column(&stored, true, &records, &HashMap::new(), "seen_ts", batch)
            };
            let (ty, cells) = column([TIME, "2024-01-01 00:00:00"]).unwrap();
            assert_eq!(ty, MS);
            assert_eq!(cells, [&TIME[..TIME.len() - 1], "2024-01-01T00:00:00"]);
            for texts in [[TIME, "-"], ["-", TIME]] {
                let error = column(texts).unwrap_err().to_string();
                assert!(error.contains("as Timestamp(ms)"), "{error}");
            }
            let new = json!([{"region": "a", "seen_ts": TIME, "other_ts": TIME}]);
            let error = partitioned_column(&stored, true, &new, &HashMap::new(), "other_ts", batch);
            assert_eq!(error.unwrap_err().to_string(), "Schema mismatch");
        }
    }

    /// The column that a dataset is partitioned by can itself be a new one named like a time.
    /// The partitions are the texts as they were sent, whatever the type.
    #[test]
    fn a_new_time_column_can_be_the_custom_partition() {
        for (texts, expected) in [
            ([TIME, "2024-01-01"], MS),
            ([TIME, "-"], DataType::Utf8),
            (["-", TIME], DataType::Utf8),
        ] {
            for batch in [true, false] {
                let events = Event::partitioned_events(
                    texts.map(|text| (json!({"day_ts": text}), 1)).to_vec(),
                    Utc::now(),
                    "test",
                    &HashMap::new(),
                    false,
                    Some(&"day_ts".to_owned()),
                    None,
                    SchemaVersion::V1,
                    &HashMap::new(),
                    TelemetryType::Logs,
                    &None,
                    true,
                    batch,
                )
                .unwrap();
                for (event, text) in events.iter().zip(texts) {
                    let column = event.rb.column_by_name("day_ts").unwrap();
                    assert_eq!(column.data_type(), &expected);
                    assert_eq!(event.custom_partition_values["day_ts"], text);
                }
            }
        }
    }

    /// The column that a dataset is partitioned by in time is a timestamp whatever the other
    /// columns are, and a record without a time in it is still refused.
    #[test]
    fn the_time_partition_column_stays_a_timestamp() {
        let at = "at_time".to_owned();
        let events = |values: [&str; 2]| {
            Event::partitioned_events(
                values
                    .map(|value| (json!({"at_time": value, "seen_ts": value}), 1))
                    .to_vec(),
                Utc::now(),
                "test",
                &HashMap::new(),
                false,
                None,
                Some(&at),
                SchemaVersion::V1,
                &HashMap::new(),
                TelemetryType::Logs,
                &None,
                true,
                true,
            )
        };
        for event in events([TIME, TIME]).unwrap().iter() {
            assert_eq!(event.rb.column_by_name("at_time").unwrap().data_type(), &MS);
            assert_eq!(event.rb.column_by_name("seen_ts").unwrap().data_type(), &MS);
        }
        for values in [[TIME, "-"], ["-", TIME]] {
            let error = events(values).err().unwrap().to_string();
            assert_eq!(error, "premature end of input");
        }
    }
}
