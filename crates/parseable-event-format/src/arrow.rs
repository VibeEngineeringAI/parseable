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

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use arrow::compute::{CastOptions, cast_with_options, take};
use arrow_array::{
    Array, ArrayRef, RecordBatch, StringArray, TimestampMillisecondArray, UInt32Array,
    builder::StringBuilder,
};
use arrow_schema::{ArrowError, DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, Utc};
use parseable_common::{DEFAULT_TENANT, DEFAULT_TIMESTAMP_KEY};

/// Optional server metrics callback invoked when request custom fields could
/// not be applied to a batch due to an incompatible existing column type.
/// Arguments: `(stream_name, tenant_id, count)`.
pub type HeaderFieldsNotAppliedHook = fn(&str, &str, u64);

static HEADER_FIELDS_NOT_APPLIED_HOOK: OnceLock<HeaderFieldsNotAppliedHook> = OnceLock::new();

/// Registers the server's Prometheus counter callback for skipped custom fields.
/// Idempotent; the first registration wins.
pub fn set_header_fields_not_applied_hook(hook: HeaderFieldsNotAppliedHook) {
    let _ = HEADER_FIELDS_NOT_APPLIED_HOOK.set(hook);
}

/// Retrieves a field from a slice of fields by name.
#[inline]
pub fn get_field<'a>(
    fields: &'a [impl AsRef<arrow_schema::Field>],
    name: &str,
) -> Option<&'a arrow_schema::Field> {
    fields
        .iter()
        .map(|x| x.as_ref())
        .find(|field| field.name() == name)
}

/// Constructs an array of the current timestamp in milliseconds.
#[inline]
pub fn get_timestamp_array(p_timestamp: DateTime<Utc>, size: usize) -> TimestampMillisecondArray {
    TimestampMillisecondArray::from_value(p_timestamp.timestamp_millis(), size)
}

/// Adds the ingestion timestamp and the custom fields of a request (the
/// `x-p-<name>` headers and the generated `p_` fields) to an event's batch.
///
/// A custom field is a text column, and is skipped when the body already has
/// a field of that name. `stream_schema` is the stream's schema: where it
/// already has a field of that name with a type text does not merge into
/// (`level: Float64` and a header `x-p-level`), the batch must not carry the
/// name as text. A staged column that contradicts the stream's schema cannot
/// be converted with the rest of the stream's data. So the value is stored in
/// the stream's type when it can be represented in it (`x-p-level: 30`), and
/// otherwise the custom field is left out of this event (the caller counts
/// it with `count_custom_fields_not_applied`). The body's data is unaffected
/// either way, and the request is not rejected.
pub fn add_parseable_fields(
    rb: RecordBatch,
    p_timestamp: DateTime<Utc>,
    p_custom_fields: &HashMap<String, String>,
    stream_schema: &HashMap<String, Arc<Field>>,
) -> Result<RecordBatch, ArrowError> {
    let schema = rb.schema();
    let row_count = rb.num_rows();

    let mut fields = Vec::with_capacity(1 + schema.fields().len() + p_custom_fields.len());
    fields.push(Arc::new(Field::new(
        DEFAULT_TIMESTAMP_KEY,
        DataType::Timestamp(TimeUnit::Millisecond, None),
        true,
    )));
    fields.extend(schema.fields().iter().cloned());
    let mut columns = Vec::with_capacity(1 + rb.num_columns() + p_custom_fields.len());
    columns.push(Arc::new(get_timestamp_array(p_timestamp, row_count)) as ArrayRef);
    columns.extend(rb.columns().iter().cloned());

    with_custom_fields(&rb, fields, columns, p_custom_fields, stream_schema)
}

/// Adds only the custom fields to a batch that `add_parseable_fields` made without any: together
/// the same as one call with them.
pub(crate) fn add_custom_fields(
    rb: &RecordBatch,
    p_custom_fields: &HashMap<String, String>,
    stream_schema: &HashMap<String, Arc<Field>>,
) -> Result<RecordBatch, ArrowError> {
    let fields = rb.schema_ref().fields().to_vec();
    with_custom_fields(
        rb,
        fields,
        rb.columns().to_vec(),
        p_custom_fields,
        stream_schema,
    )
}

/// A batch of `fields` and `columns` and the custom fields that `rb` has no column for
fn with_custom_fields(
    rb: &RecordBatch,
    mut fields: Vec<Arc<Field>>,
    mut columns: Vec<ArrayRef>,
    p_custom_fields: &HashMap<String, String>,
    stream_schema: &HashMap<String, Arc<Field>>,
) -> Result<RecordBatch, ArrowError> {
    let schema = rb.schema_ref();
    let row_count = rb.num_rows();
    // Add custom fields in sorted order
    let mut sorted_keys: Vec<&String> = p_custom_fields.keys().collect();
    sorted_keys.sort();

    // Ignore duplicate fields; no need to add them again
    for key in sorted_keys {
        if key == DEFAULT_TIMESTAMP_KEY || schema.fields().find(key).is_some() {
            continue;
        }
        let value = p_custom_fields.get(key).unwrap();

        let typed = stream_schema.get(key).filter(|existing| {
            existing.data_type() != &DataType::Utf8
                && (existing.data_type() != &DataType::Null
                    || Field::new(key, DataType::Utf8, true)
                        .try_merge(existing)
                        .is_err())
        });
        let (field, column) = match typed {
            // The usual case: the stream has no such field, or has it as text.
            None => (
                Field::new(key, DataType::Utf8, true),
                Arc::new(repeated_utf8(value, row_count)?) as ArrayRef,
            ),
            Some(existing) => match custom_field_value_as(value, existing.data_type(), row_count) {
                Some(column) => (Field::new(key, existing.data_type().clone(), true), column),
                // Counted by `count_custom_fields_not_applied`, where the stream is known.
                None => continue,
            },
        };
        fields.push(Arc::new(field));
        columns.push(column);
    }

    let new_schema = Arc::new(Schema::new(fields));
    RecordBatch::try_new(new_schema, columns)
}

/// A text column of `rows` copies of `value`, none of them null.
///
/// Both buffers are allocated once, at their final size. Collecting an
/// iterator of the repeated value instead starts the value buffer empty and
/// doubles it as it fills, which moves the bytes written so far at every
/// growth and can leave up to twice the bytes the column holds allocated.
/// Every request with a custom field builds one such column per field.
fn repeated_utf8(value: &str, rows: usize) -> Result<StringArray, ArrowError> {
    rows.checked_add(1)
        .and_then(|n| n.checked_mul(std::mem::size_of::<i32>()))
        .ok_or_else(|| ArrowError::OffsetOverflowError(rows))?;
    let bytes = rows
        .checked_mul(value.len())
        .filter(|bytes| i32::try_from(*bytes).is_ok())
        .ok_or_else(|| ArrowError::OffsetOverflowError(rows.saturating_mul(value.len())))?;
    let mut builder = StringBuilder::with_capacity(rows, bytes);
    builder.append_value_n(value, rows);
    Ok(builder.finish())
}

/// Counts, per stream, the custom fields `add_parseable_fields` left out of
/// `rb`: those of `p_custom_fields` the batch has no column for.
#[inline]
pub fn count_custom_fields_not_applied(
    rb: &RecordBatch,
    p_custom_fields: &HashMap<String, String>,
    stream_name: &str,
    tenant_id: &Option<String>,
) {
    let schema = rb.schema_ref();
    let not_applied = p_custom_fields
        .keys()
        .filter(|key| schema.fields().find(key).is_none())
        .count();
    if not_applied > 0
        && let Some(hook) = HEADER_FIELDS_NOT_APPLIED_HOOK.get()
    {
        hook(
            stream_name,
            tenant_id.as_deref().unwrap_or(DEFAULT_TENANT),
            not_applied as u64,
        );
    }
}

fn custom_field_value_as(value: &str, data_type: &DataType, rows: usize) -> Option<ArrayRef> {
    if !(data_type.is_numeric()
        || matches!(
            data_type,
            DataType::Boolean
                | DataType::LargeUtf8
                | DataType::Timestamp(_, _)
                | DataType::Date32
                | DataType::Date64
        ))
    {
        return None;
    }
    let text = StringArray::from(vec![value]);
    let options = CastOptions {
        safe: false,
        ..Default::default()
    };
    let one = cast_with_options(&text, data_type, &options).ok()?;
    if one.null_count() > 0 {
        return None;
    }
    take(&one, &UInt32Array::from(vec![0_u32; rows]), None).ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::RecordBatch;
    use arrow_schema::Schema;

    use super::*;

    #[test]
    fn body_field_wins_custom_collision_and_keeps_its_arc() {
        let field = Arc::new(Field::new("source", DataType::Int64, false));
        let rb = RecordBatch::new_empty(Arc::new(Schema::new(vec![field.clone()])));
        let custom = HashMap::from([("source".into(), "text".into())]);
        let rb = add_parseable_fields(rb, Utc::now(), &custom, &HashMap::new()).unwrap();
        assert_eq!(rb.num_columns(), 2);
        assert!(Arc::ptr_eq(&rb.schema().fields()[1], &field));
    }

    #[test]
    fn repeated_header_column_is_allocated_once_at_its_exact_size() {
        const OFFSET: usize = std::mem::size_of::<i32>();
        for (value, rows) in [
            ("production-eu-west-1", 20_000),
            ("x", 4096),
            ("ünïcödé", 1000),
            ("", 1000),
            ("only", 1),
            ("none", 0),
        ] {
            let collected = StringArray::from_iter_values(std::iter::repeat_n(value, rows));
            let (column, allocated) =
                parseable_test_util::measure(|| repeated_utf8(value, rows).unwrap());

            assert_eq!(column, collected, "{value:?} x {rows}");
            assert_eq!(column.data_type(), &DataType::Utf8);
            assert_eq!(column.len(), rows);
            assert_eq!(column.value_offsets(), collected.value_offsets());
            assert_eq!(column.value_data(), collected.value_data());
            assert!(column.nulls().is_none());
            assert_eq!(column.null_count(), 0);

            let bytes = rows * value.len();
            assert_eq!(column.values().len(), bytes);
            assert_eq!(column.values().capacity(), bytes, "{value:?} x {rows}");
            assert_eq!(
                column.offsets().inner().inner().capacity(),
                (rows + 1) * OFFSET
            );
            let exact = bytes + (rows + 1) * OFFSET;
            assert!(
                allocated.peak <= exact + 1024,
                "{value:?} x {rows}: {allocated:?}"
            );
            assert!(allocated.retained >= exact as isize);
        }

        let (value, rows) = ("production-eu-west-1", 20_000);
        let (collected, grown) = parseable_test_util::measure(|| {
            StringArray::from_iter_values(std::iter::repeat_n(value, rows))
        });
        assert!(collected.values().capacity() > rows * value.len());
        assert!(grown.peak > rows * value.len() + (rows + 1) * OFFSET + 1024);
    }

    #[test]
    fn repeated_header_column_too_long_for_its_offsets_is_an_error() {
        let value = "0123456789abcdef";
        let rows = i32::MAX as usize / value.len() + 1;
        assert!(matches!(
            repeated_utf8(value, rows),
            Err(ArrowError::OffsetOverflowError(_))
        ));
        assert!(matches!(
            repeated_utf8(value, usize::MAX),
            Err(ArrowError::OffsetOverflowError(_))
        ));
    }

    #[test]
    fn custom_field_column_repeats_its_value_for_every_row() {
        let rows = 300;
        let rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
            vec![Arc::new(arrow_array::Int64Array::from_iter_values(
                0..rows as i64,
            ))],
        )
        .unwrap();
        let custom = HashMap::from([
            ("p_src_ip".to_string(), "10.0.0.7".to_string()),
            ("environment".to_string(), "production".to_string()),
        ]);
        let rb = add_parseable_fields(rb, Utc::now(), &custom, &HashMap::new()).unwrap();
        assert_eq!(rb.num_rows(), rows);
        let names = rb
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [DEFAULT_TIMESTAMP_KEY, "id", "environment", "p_src_ip"]
        );
        for (index, value) in [(2, "production"), (3, "10.0.0.7")] {
            let field = rb.schema().field(index).clone();
            assert_eq!(field.data_type(), &DataType::Utf8);
            assert!(field.is_nullable());
            let column = rb
                .column(index)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(column.null_count(), 0);
            assert!(column.iter().all(|row| row == Some(value)));
            assert_eq!(column.values().capacity(), rows * value.len());
        }
    }

    #[test]
    fn test_timestamp_array_has_correct_size_and_value() {
        let size = 5;
        let now = Utc::now();

        let array = get_timestamp_array(now, size);

        assert_eq!(array.len(), size);
        for i in 0..size {
            assert!(array.value(i) >= now.timestamp_millis());
        }
    }

    #[test]
    fn test_timestamp_array_with_zero_size() {
        let array = get_timestamp_array(Utc::now(), 0);

        assert_eq!(array.len(), 0);
        assert!(array.is_empty());
    }
}
