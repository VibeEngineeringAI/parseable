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

use std::sync::Arc;

use arrow::compute::take;
use arrow_array::{ArrayRef, RecordBatch, RecordBatchOptions, UInt32Array, UInt64Array};
use arrow_schema::ArrowError;

pub mod flight;
mod flight_tls;

#[cfg(test)]
pub(crate) mod flight_test_certs;

use anyhow::Result;
pub use parseable_event_format::arrow::{
    add_parseable_fields, count_custom_fields_not_applied, get_field, get_timestamp_array,
};
pub use parseable_staging::arrow::{
    adapt_batch, batch_adapter, reverse, try_adapt_batch, widens_losslessly,
};
use serde_json::{Map, Value};

/// Converts a slice of record batches to JSON.
///
/// # Arguments
///
/// * `records` - The record batches to convert.
///
/// # Returns
/// * Result<Vec<Map<String, Value>>>
///
/// A vector of JSON objects representing the record batches.
pub fn record_batches_to_json(records: &[RecordBatch]) -> Result<Vec<Map<String, Value>>> {
    let buf = vec![];
    let mut writer = arrow_json::ArrayWriter::new(buf);
    for record in records {
        writer.write(record)?;
    }
    writer.finish()?;

    let buf = writer.into_inner();

    let json_rows: Vec<Map<String, Value>> =
        serde_json::from_reader(buf.as_slice()).unwrap_or_default();

    Ok(json_rows)
}

/// Returns the rows of `rb` at the positions `rows`, in the order given.
///
/// Every position must be a row of `rb`. A batch without columns keeps one
/// row for each position.
pub fn take_rows(rb: &RecordBatch, rows: &[usize]) -> Result<RecordBatch, ArrowError> {
    // 32-bit indices where the batch allows them, as in `reverse`.
    let indices: ArrayRef = if u32::try_from(rb.num_rows()).is_ok() {
        Arc::new(UInt32Array::from_iter_values(
            rows.iter().map(|row| *row as u32),
        ))
    } else {
        Arc::new(UInt64Array::from_iter_values(
            rows.iter().map(|row| *row as u64),
        ))
    };
    let columns = rb
        .columns()
        .iter()
        .map(|column| take(column, indices.as_ref(), None))
        .collect::<Result<Vec<_>, _>>()?;
    RecordBatch::try_new_with_options(
        rb.schema(),
        columns,
        &RecordBatchOptions::new().with_row_count(Some(rows.len())),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};

    use super::*;

    #[test]
    fn check_empty_json_to_record_batches() {
        let r = RecordBatch::new_empty(Arc::new(Schema::empty()));
        let rb = vec![r];
        let batches = record_batches_to_json(&rb).unwrap();
        assert_eq!(batches, vec![]);
    }

    fn reverse_fixture(rows: usize, columns: usize) -> RecordBatch {
        let fields = (0..columns)
            .map(|column| match column % 3 {
                0 => Field::new(format!("c{column}"), DataType::Int64, true),
                1 => Field::new(format!("c{column}"), DataType::Utf8, true),
                _ => Field::new(
                    format!("c{column}"),
                    DataType::Timestamp(TimeUnit::Millisecond, None),
                    false,
                ),
            })
            .collect::<Vec<_>>();
        let arrays = (0..columns)
            .map(|column| match column % 3 {
                0 => {
                    Arc::new(arrow_array::Int64Array::from_iter((0..rows).map(|row| {
                        (row % 7 != 0).then_some((row * (column + 1)) as i64)
                    }))) as ArrayRef
                }
                1 => {
                    Arc::new(StringArray::from_iter((0..rows).map(|row| {
                        (row % 5 != 0).then(|| format!("value-{column}-{row}"))
                    }))) as ArrayRef
                }
                _ => Arc::new(TimestampMillisecondArray::from_iter_values(
                    (0..rows).map(|row| (row + column) as i64),
                )) as ArrayRef,
            })
            .collect::<Vec<_>>();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap()
    }

    #[test]
    fn take_rows_returns_the_rows_in_the_order_given() {
        let batch = reverse_fixture(1000, 6);
        // Descending and sparse, as a newest-first scan of matching rows asks.
        let rows = [999, 998, 700, 12, 3, 0];
        let taken = take_rows(&batch, &rows).unwrap();
        assert_eq!(taken.schema(), batch.schema());
        assert_eq!(taken.num_rows(), rows.len());
        for (position, row) in rows.iter().enumerate() {
            assert_eq!(taken.slice(position, 1), batch.slice(*row, 1), "{row}");
        }
        // Every row, last first, is the reversed batch.
        let all = (0..batch.num_rows()).rev().collect::<Vec<_>>();
        assert_eq!(take_rows(&batch, &all).unwrap(), reverse(&batch));
        // Positions are those of the slice, not of the batch it is cut from.
        let sliced = batch.slice(100, 50);
        assert_eq!(
            take_rows(&sliced, &[49, 0]).unwrap(),
            take_rows(&batch, &[149, 100]).unwrap()
        );
        assert_eq!(take_rows(&batch, &[]).unwrap().num_rows(), 0);

        let no_columns = RecordBatch::try_new_with_options(
            Arc::new(Schema::empty()),
            vec![],
            &RecordBatchOptions::new().with_row_count(Some(5)),
        )
        .unwrap();
        assert_eq!(take_rows(&no_columns, &[4, 1]).unwrap().num_rows(), 2);
    }
}
