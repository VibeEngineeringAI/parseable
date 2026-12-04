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
//! Arrow helpers used by staging: schema adaptation and row reversal.

use std::sync::{Arc, OnceLock};

use arrow::{
    buffer::{BooleanBuffer, Buffer, NullBuffer, OffsetBuffer, ScalarBuffer},
    compute::take,
    datatypes::ArrowNativeType,
};
use arrow_array::{
    Array, ArrayRef, ArrowPrimitiveType, BooleanArray, GenericByteArray, PrimitiveArray,
    RecordBatch, RecordBatchOptions, UInt32Array, UInt64Array,
    cast::AsArray,
    types::{
        BinaryType, ByteArrayType, Date32Type, Date64Type, DurationMicrosecondType,
        DurationMillisecondType, DurationNanosecondType, DurationSecondType, Float32Type,
        Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, LargeBinaryType, LargeUtf8Type,
        Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType,
        TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
        TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type, Utf8Type,
    },
};
use arrow_schema::{ArrowError, DataType, TimeUnit};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

pub mod batch_adapter;

pub use batch_adapter::{adapt_batch, try_adapt_batch, widens_losslessly};

/// Fewest columns for which `reverse` takes the columns in parallel.
const PARALLEL_REVERSE_MIN_COLUMNS: usize = 4;
/// Fewest rows for which `reverse` takes the columns in parallel. Below this
/// a column is reversed faster than a task for it is scheduled.
const PARALLEL_REVERSE_MIN_ROWS: usize = 256;

/// Returns `rb` with its rows in the opposite order.
///
/// Dominant scalar column types (primitives, strings, binaries, booleans) are
/// reversed directly without constructing index arrays or invoking generic
/// `take`; nested/dictionary/exotic types fall back to `arrow::compute::take`
/// with a lazily allocated index array.
///
/// The columns of a batch with enough columns and rows are reversed in
/// parallel, but only on a thread that already belongs to a Rayon pool, and
/// then on that pool. A caller outside any pool gets a sequential reversal:
/// this function never moves work onto the global Rayon pool.
pub fn reverse(rb: &RecordBatch) -> RecordBatch {
    let rows = rb.num_rows();
    if rows <= 1 || rb.num_columns() == 0 {
        return rb.clone();
    }
    let fallback_indices = OnceLock::new();
    reverse_columns(rb, |column| reverse_array(column, &fallback_indices))
}

/// `reverse`, with the kernel applied to each column given by the caller.
#[cfg(test)]
fn reverse_with(
    rb: &RecordBatch,
    take_column: impl Fn(&ArrayRef, &dyn Array) -> Result<ArrayRef, ArrowError> + Sync,
) -> RecordBatch {
    let rows = rb.num_rows();
    // Nothing to reorder; the columns are shared, not copied.
    if rows <= 1 || rb.num_columns() == 0 {
        return rb.clone();
    }
    let indices = make_reverse_indices(rows);
    reverse_columns(rb, |column| take_column(column, indices.as_ref()))
}

fn make_reverse_indices(rows: usize) -> ArrayRef {
    // Arrow's take kernels are fastest with 32-bit indices; a batch too long
    // for them is not expected, and uses 64-bit ones.
    match u32::try_from(rows) {
        Ok(rows) => Arc::new(UInt32Array::from_iter_values((0..rows).rev())),
        Err(_) => Arc::new(UInt64Array::from_iter_values((0..rows as u64).rev())),
    }
}

fn reverse_columns(
    rb: &RecordBatch,
    reverse_column: impl Fn(&ArrayRef) -> Result<ArrayRef, ArrowError> + Sync,
) -> RecordBatch {
    let rows = rb.num_rows();
    let parallel = rb.num_columns() >= PARALLEL_REVERSE_MIN_COLUMNS
        && rows >= PARALLEL_REVERSE_MIN_ROWS
        && rayon::current_thread_index().is_some();
    let columns: Result<Vec<ArrayRef>, ArrowError> = if parallel {
        rb.columns().par_iter().map(&reverse_column).collect()
    } else {
        rb.columns().iter().map(reverse_column).collect()
    };
    RecordBatch::try_new_with_options(
        rb.schema(),
        columns.unwrap(),
        &RecordBatchOptions::new().with_row_count(Some(rows)),
    )
    .unwrap()
}

fn reverse_array(
    array: &ArrayRef,
    fallback_indices: &OnceLock<ArrayRef>,
) -> Result<ArrayRef, ArrowError> {
    let len = array.len();
    if len <= 1 || array.null_count() == len || matches!(array.data_type(), DataType::Null) {
        return Ok(array.clone());
    }

    match array.data_type() {
        DataType::Int8 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Int8Type>(),
        )),
        DataType::Int16 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Int16Type>(),
        )),
        DataType::Int32 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Int32Type>(),
        )),
        DataType::Int64 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Int64Type>(),
        )),
        DataType::UInt8 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<UInt8Type>(),
        )),
        DataType::UInt16 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<UInt16Type>(),
        )),
        DataType::UInt32 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<UInt32Type>(),
        )),
        DataType::UInt64 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<UInt64Type>(),
        )),
        DataType::Float32 => Ok(reverse_primitive_by(
            array,
            array.as_primitive::<Float32Type>(),
            |a, b| a.to_bits() == b.to_bits(),
        )),
        DataType::Float64 => Ok(reverse_primitive_by(
            array,
            array.as_primitive::<Float64Type>(),
            |a, b| a.to_bits() == b.to_bits(),
        )),
        DataType::Timestamp(TimeUnit::Second, _) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<TimestampSecondType>(),
        )),
        DataType::Timestamp(TimeUnit::Millisecond, _) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<TimestampMillisecondType>(),
        )),
        DataType::Timestamp(TimeUnit::Microsecond, _) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<TimestampMicrosecondType>(),
        )),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<TimestampNanosecondType>(),
        )),
        DataType::Date32 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Date32Type>(),
        )),
        DataType::Date64 => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Date64Type>(),
        )),
        DataType::Time32(TimeUnit::Second) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Time32SecondType>(),
        )),
        DataType::Time32(TimeUnit::Millisecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Time32MillisecondType>(),
        )),
        DataType::Time64(TimeUnit::Microsecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Time64MicrosecondType>(),
        )),
        DataType::Time64(TimeUnit::Nanosecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<Time64NanosecondType>(),
        )),
        DataType::Duration(TimeUnit::Second) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<DurationSecondType>(),
        )),
        DataType::Duration(TimeUnit::Millisecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<DurationMillisecondType>(),
        )),
        DataType::Duration(TimeUnit::Microsecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<DurationMicrosecondType>(),
        )),
        DataType::Duration(TimeUnit::Nanosecond) => Ok(reverse_primitive_eq(
            array,
            array.as_primitive::<DurationNanosecondType>(),
        )),
        DataType::Utf8 => Ok(reverse_byte_array::<Utf8Type>(
            array,
            array.as_string::<i32>(),
        )),
        DataType::LargeUtf8 => Ok(reverse_byte_array::<LargeUtf8Type>(
            array,
            array.as_string::<i64>(),
        )),
        DataType::Binary => Ok(reverse_byte_array::<BinaryType>(
            array,
            array.as_binary::<i32>(),
        )),
        DataType::LargeBinary => Ok(reverse_byte_array::<LargeBinaryType>(
            array,
            array.as_binary::<i64>(),
        )),
        DataType::Boolean => Ok(reverse_boolean_array(array, array.as_boolean())),
        _ => {
            let indices = fallback_indices.get_or_init(|| make_reverse_indices(len));
            take(array, indices.as_ref(), None)
        }
    }
}

fn is_constant_by<T: Copy>(slice: &[T], eq: impl Fn(T, T) -> bool) -> bool {
    if slice.len() <= 1 {
        return true;
    }
    let first = slice[0];
    if !eq(first, slice[1]) || !eq(first, slice[slice.len() - 1]) {
        return false;
    }
    if slice.len() <= 3 {
        return true;
    }
    slice[2..slice.len() - 1].iter().all(|&v| eq(first, v))
}

fn reverse_primitive_eq<T>(array: &ArrayRef, typed: &PrimitiveArray<T>) -> ArrayRef
where
    T: ArrowPrimitiveType,
    T::Native: PartialEq,
{
    reverse_primitive_by(array, typed, |a, b| a == b)
}

fn reverse_primitive_by<T>(
    array: &ArrayRef,
    typed: &PrimitiveArray<T>,
    eq: impl Fn(T::Native, T::Native) -> bool,
) -> ArrayRef
where
    T: ArrowPrimitiveType,
{
    let values = typed.values();
    if typed.null_count() == 0 && is_constant_by(values, eq) {
        return array.clone();
    }
    let reversed: Vec<T::Native> = values.iter().rev().copied().collect();
    let nulls = reverse_null_buffer(typed.nulls());
    Arc::new(
        PrimitiveArray::<T>::new(ScalarBuffer::from(reversed), nulls)
            .with_data_type(typed.data_type().clone()),
    )
}

fn reverse_byte_array<T: ByteArrayType>(array: &ArrayRef, typed: &GenericByteArray<T>) -> ArrayRef {
    let len = typed.len();
    let offsets = typed.value_offsets();
    let data = typed.value_data();
    let null_count = typed.null_count();

    if null_count == 0 {
        let first = &data[offsets[0].as_usize()..offsets[1].as_usize()];
        let second = &data[offsets[1].as_usize()..offsets[2].as_usize()];
        let last = &data[offsets[len - 1].as_usize()..offsets[len].as_usize()];
        if first == second
            && first == last
            && (2..len - 1)
                .all(|i| &data[offsets[i].as_usize()..offsets[i + 1].as_usize()] == first)
        {
            return array.clone();
        }
    }

    let total_bytes = if null_count == 0 {
        offsets[len].as_usize() - offsets[0].as_usize()
    } else {
        let nulls = typed.nulls().expect("null_count > 0 implies nulls buffer");
        (0..len)
            .filter(|&i| nulls.is_valid(i))
            .map(|i| offsets[i + 1].as_usize() - offsets[i].as_usize())
            .sum()
    };
    let mut new_offsets: Vec<T::Offset> = Vec::with_capacity(len + 1);
    let mut new_values: Vec<u8> = Vec::with_capacity(total_bytes);
    let mut cur_offset = 0usize;
    new_offsets.push(T::Offset::from_usize(0).expect("0 fits in offset"));

    if null_count == 0 {
        for i in (0..len).rev() {
            let start = offsets[i].as_usize();
            let end = offsets[i + 1].as_usize();
            new_values.extend_from_slice(&data[start..end]);
            cur_offset += end - start;
            new_offsets.push(
                T::Offset::from_usize(cur_offset).expect("reversed byte length fits in offset"),
            );
        }
    } else {
        let nulls = typed.nulls().expect("null_count > 0 implies nulls buffer");
        for i in (0..len).rev() {
            if nulls.is_valid(i) {
                let start = offsets[i].as_usize();
                let end = offsets[i + 1].as_usize();
                new_values.extend_from_slice(&data[start..end]);
                cur_offset += end - start;
            }
            new_offsets.push(
                T::Offset::from_usize(cur_offset).expect("reversed byte length fits in offset"),
            );
        }
    }

    let new_nulls = reverse_null_buffer(typed.nulls());
    // Safety:
    // - `new_offsets` has `len + 1 >= 3` elements, starts at 0, is monotonically
    //   non-decreasing, and ends at `new_values.len() <= total_bytes <= T::Offset::MAX`.
    // - Every slice copied into `new_values` comes verbatim from `typed`, so for
    //   `Utf8`/`LargeUtf8` `new_values` is valid UTF-8 and every offset lands on
    //   a UTF-8 character boundary.
    // - `new_nulls`, when present, has length `len`.
    let reversed = unsafe {
        GenericByteArray::<T>::new_unchecked(
            OffsetBuffer::new_unchecked(ScalarBuffer::from(new_offsets)),
            Buffer::from_vec(new_values),
            new_nulls,
        )
    };
    Arc::new(reversed)
}

fn reverse_boolean_array(array: &ArrayRef, typed: &BooleanArray) -> ArrayRef {
    if typed.null_count() == 0 {
        let trues = typed.true_count();
        if trues == 0 || trues == typed.len() {
            return array.clone();
        }
    }
    let values = reverse_boolean_buffer(typed.values());
    let nulls = reverse_null_buffer(typed.nulls());
    Arc::new(BooleanArray::new(values, nulls))
}

fn reverse_null_buffer(nulls: Option<&NullBuffer>) -> Option<NullBuffer> {
    let nulls = nulls?;
    if nulls.null_count() == 0 {
        return None;
    }
    Some(NullBuffer::new(reverse_boolean_buffer(nulls.inner())))
}

fn reverse_boolean_buffer(buf: &BooleanBuffer) -> BooleanBuffer {
    let len = buf.len();
    if len == 0 {
        return BooleanBuffer::new(Buffer::from_vec(Vec::<u8>::new()), 0, 0);
    }
    let src = buf.values();
    let offset = buf.offset();
    let mut out = vec![0u8; len.div_ceil(8)];
    let full_words = len / 64;

    for w in 0..full_words {
        let src_start = offset + len - (w + 1) * 64;
        let byte_idx = src_start >> 3;
        let bit_shift = src_start & 7;
        let lo = u64::from_le_bytes(src[byte_idx..byte_idx + 8].try_into().unwrap());
        let word = if bit_shift == 0 {
            lo
        } else {
            let hi = src[byte_idx + 8] as u64;
            (lo >> bit_shift) | (hi << (64 - bit_shift))
        };
        let rev = word.reverse_bits();
        out[w * 8..w * 8 + 8].copy_from_slice(&rev.to_le_bytes());
    }

    let rem = len % 64;
    if rem > 0 {
        let mut tail = 0u64;
        for k in 0..rem {
            let src_bit = offset + rem - 1 - k;
            if (src[src_bit >> 3] >> (src_bit & 7)) & 1 != 0 {
                tail |= 1u64 << k;
            }
        }
        let tail_bytes = rem.div_ceil(8);
        out[full_words * 8..full_words * 8 + tail_bytes]
            .copy_from_slice(&tail.to_le_bytes()[..tail_bytes]);
    }

    BooleanBuffer::new(Buffer::from_vec(out), 0, len)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{Field, Schema};

    use super::*;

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

    /// The former implementation, kept as the reference result.
    fn reverse_reference(rb: &RecordBatch) -> RecordBatch {
        let indices = UInt64Array::from_iter_values((0..rb.num_rows()).rev().map(|x| x as u64));
        arrow::compute::take_record_batch(rb, &indices).unwrap()
    }

    #[test]
    fn reverse_matches_reference_for_every_shape() {
        for (rows, columns) in [
            (0, 3),
            (1, 3),
            (2, 1),
            (255, 8),
            (256, 3),
            (256, 4),
            (1000, 12),
        ] {
            let batch = reverse_fixture(rows, columns);
            let reversed = reverse(&batch);
            assert_eq!(reversed, reverse_reference(&batch), "{rows}x{columns}");
            assert_eq!(reversed.schema(), batch.schema());
            // Reversing twice is the identity.
            assert_eq!(reverse(&reversed), batch, "{rows}x{columns}");
        }
        // A slice is reversed within its own bounds.
        let sliced = reverse_fixture(1000, 6).slice(100, 300);
        assert_eq!(reverse(&sliced), reverse_reference(&sliced));
    }

    #[test]
    fn reverse_keeps_row_count_without_columns() {
        let batch = RecordBatch::try_new_with_options(
            Arc::new(Schema::empty()),
            vec![],
            &RecordBatchOptions::new().with_row_count(Some(5)),
        )
        .unwrap();
        assert_eq!(reverse(&batch).num_rows(), 5);
    }

    #[test]
    fn reverse_stays_on_the_pool_of_its_caller() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .thread_name(|index| format!("reverse-test-{index}"))
            .build()
            .unwrap();
        let threads = std::sync::Mutex::new(Vec::new());
        let recording_take = |column: &ArrayRef, indices: &dyn Array| {
            threads.lock().unwrap().push((
                std::thread::current().id(),
                std::thread::current().name().unwrap_or_default().to_owned(),
            ));
            // Long enough for the other workers to pick columns up.
            std::thread::sleep(std::time::Duration::from_millis(2));
            take(column, indices, None)
        };
        let batch = reverse_fixture(4096, 16);
        let expected = reverse_reference(&batch);

        // Outside any pool every column is reversed on the caller's thread.
        assert!(rayon::current_thread_index().is_none());
        assert_eq!(reverse_with(&batch, recording_take), expected);
        let sequential = std::mem::take(&mut *threads.lock().unwrap());
        assert_eq!(sequential.len(), 16);
        assert!(
            sequential
                .iter()
                .all(|(id, _)| *id == std::thread::current().id())
        );

        // Inside a pool the columns are spread over that pool's threads only.
        assert_eq!(
            pool.install(|| reverse_with(&batch, recording_take)),
            expected
        );
        let parallel = std::mem::take(&mut *threads.lock().unwrap());
        assert_eq!(parallel.len(), 16);
        assert!(
            parallel
                .iter()
                .all(|(_, name)| name.starts_with("reverse-test-")),
            "{parallel:?}"
        );
        let distinct = parallel
            .iter()
            .map(|(id, _)| *id)
            .collect::<std::collections::HashSet<_>>();
        assert!(distinct.len() > 1, "{parallel:?}");

        // A batch below either threshold is reversed by the calling worker
        // alone, even inside a pool.
        for small in [reverse_fixture(4096, 3), reverse_fixture(255, 16)] {
            let expected = reverse_reference(&small);
            let (reversed, caller) = pool.install(|| {
                (
                    reverse_with(&small, recording_take),
                    std::thread::current().id(),
                )
            });
            assert_eq!(reversed, expected);
            let threads = std::mem::take(&mut *threads.lock().unwrap());
            assert_eq!(threads.len(), small.num_columns());
            assert!(threads.iter().all(|(id, _)| *id == caller), "{threads:?}");
        }
    }

    #[test]
    fn reverse_matches_reference_across_all_supported_and_fallback_types() {
        use arrow_array::{
            BinaryArray, Date32Array, Date64Array, DictionaryArray, DurationMicrosecondArray,
            DurationMillisecondArray, DurationNanosecondArray, DurationSecondArray, Float32Array,
            Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
            LargeStringArray, ListArray, NullArray, StructArray, Time32MillisecondArray,
            Time32SecondArray, Time64MicrosecondArray, Time64NanosecondArray,
            TimestampMicrosecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
            UInt16Array,
        };
        use arrow_schema::Fields;

        let rows = 135usize;
        let tz: Arc<str> = Arc::from("UTC");

        // StringArray where null slots have non-empty backing bytes in `value_data`.
        let backing_utf8 = StringArray::from_iter_values((0..rows).map(|i| format!("raw-{i}-é")));
        let custom_nulls =
            NullBuffer::from_iter((0..rows).map(|i| i != 0 && i != rows - 1 && i % 4 != 0));
        let utf8_with_nonempty_nulls = StringArray::new(
            backing_utf8.offsets().clone(),
            backing_utf8.values().clone(),
            Some(custom_nulls),
        );

        const DICT_KEYS: [&str; 5] = ["k0", "k1", "k2", "k3", "k4"];
        let dict_array: DictionaryArray<Int32Type> = (0..rows)
            .map(|i| (i % 6 != 0).then_some(DICT_KEYS[i % 5]))
            .collect();

        let list_offsets = OffsetBuffer::from_lengths((0..rows).map(|i| i % 4));
        let total_list_items: usize = (0..rows).map(|i| i % 4).sum();
        let list_values =
            Arc::new(Int32Array::from_iter_values(0..total_list_items as i32)) as ArrayRef;
        let list_field = Arc::new(Field::new("item", DataType::Int32, true));
        let list_array = ListArray::new(
            list_field.clone(),
            list_offsets,
            list_values,
            Some(NullBuffer::from_iter((0..rows).map(|i| i % 9 != 0))),
        );

        let struct_fields = Fields::from(vec![
            Field::new("a", DataType::Int32, true),
            Field::new("b", DataType::Utf8, true),
        ]);
        let struct_array = StructArray::new(
            struct_fields.clone(),
            vec![
                Arc::new(Int32Array::from_iter(
                    (0..rows).map(|i| (i % 3 != 0).then_some(i as i32)),
                )) as ArrayRef,
                Arc::new(StringArray::from_iter(
                    (0..rows).map(|i| (i % 5 != 0).then(|| format!("s{i}"))),
                )) as ArrayRef,
            ],
            Some(NullBuffer::from_iter((0..rows).map(|i| i % 11 != 0))),
        );

        let cols: Vec<(Field, ArrayRef)> = vec![
            (
                Field::new("i8", DataType::Int8, true),
                Arc::new(Int8Array::from_iter(
                    (0..rows).map(|i| (i % 7 != 0).then_some(i as i8)),
                )),
            ),
            (
                Field::new("i16", DataType::Int16, false),
                Arc::new(Int16Array::from_iter_values((0..rows).map(|i| -(i as i16)))),
            ),
            (
                Field::new("i32", DataType::Int32, true),
                Arc::new(Int32Array::from_iter(
                    (0..rows).map(|i| (i != 0 && i != rows - 1).then_some(i as i32 * 3)),
                )),
            ),
            (
                Field::new("i64", DataType::Int64, true),
                Arc::new(Int64Array::from_iter(
                    (0..rows).map(|i| (i % 13 != 0).then_some(i as i64 * -17)),
                )),
            ),
            (
                Field::new("u8", DataType::UInt8, false),
                Arc::new(UInt8Array::from_iter_values((0..rows).map(|i| i as u8))),
            ),
            (
                Field::new("u16", DataType::UInt16, true),
                Arc::new(UInt16Array::from_iter(
                    (0..rows).map(|i| (i % 4 != 1).then_some(i as u16 * 11)),
                )),
            ),
            (
                Field::new("u32", DataType::UInt32, false),
                Arc::new(UInt32Array::from_iter_values((0..rows).map(|i| i as u32))),
            ),
            (
                Field::new("u64", DataType::UInt64, true),
                Arc::new(UInt64Array::from_iter(
                    (0..rows).map(|i| (i % 5 != 2).then_some(i as u64 * 1000)),
                )),
            ),
            (
                Field::new("f32", DataType::Float32, true),
                Arc::new(Float32Array::from_iter((0..rows).map(|i| match i {
                    0 => Some(-0.0f32),
                    1 => Some(0.0f32),
                    2 => Some(f32::NAN),
                    _ if i % 8 == 0 => None,
                    _ => Some(i as f32 * 0.25),
                }))),
            ),
            (
                Field::new("f64", DataType::Float64, true),
                Arc::new(Float64Array::from_iter((0..rows).map(|i| match i {
                    0 => Some(f64::NEG_INFINITY),
                    1 => Some(-0.0f64),
                    2 => Some(0.0f64),
                    3 => Some(f64::NAN),
                    _ if i % 6 == 0 => None,
                    _ => Some(i as f64 * 1.125),
                }))),
            ),
            (
                Field::new("ts_s", DataType::Timestamp(TimeUnit::Second, None), false),
                Arc::new(TimestampSecondArray::from_iter_values(
                    (0..rows).map(|i| i as i64),
                )),
            ),
            (
                Field::new(
                    "ts_ms_tz",
                    DataType::Timestamp(TimeUnit::Millisecond, Some(tz.clone())),
                    true,
                ),
                Arc::new(
                    TimestampMillisecondArray::from_iter(
                        (0..rows).map(|i| (i % 10 != 0).then_some(i as i64 * 1000)),
                    )
                    .with_timezone(tz.clone()),
                ),
            ),
            (
                Field::new(
                    "ts_us_tz",
                    DataType::Timestamp(TimeUnit::Microsecond, Some(tz.clone())),
                    false,
                ),
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values((0..rows).map(|i| i as i64 * 17))
                        .with_timezone(tz.clone()),
                ),
            ),
            (
                Field::new(
                    "ts_ns",
                    DataType::Timestamp(TimeUnit::Nanosecond, None),
                    true,
                ),
                Arc::new(TimestampNanosecondArray::from_iter(
                    (0..rows).map(|i| (i != rows / 2).then_some(i as i64 * 99)),
                )),
            ),
            (
                Field::new("d32", DataType::Date32, true),
                Arc::new(Date32Array::from_iter(
                    (0..rows).map(|i| (i % 3 != 0).then_some(i as i32)),
                )),
            ),
            (
                Field::new("d64", DataType::Date64, false),
                Arc::new(Date64Array::from_iter_values(
                    (0..rows).map(|i| i as i64 * 86_400_000),
                )),
            ),
            (
                Field::new("t32s", DataType::Time32(TimeUnit::Second), false),
                Arc::new(Time32SecondArray::from_iter_values(
                    (0..rows).map(|i| i as i32),
                )),
            ),
            (
                Field::new("t32ms", DataType::Time32(TimeUnit::Millisecond), true),
                Arc::new(Time32MillisecondArray::from_iter(
                    (0..rows).map(|i| (i % 4 != 0).then_some(i as i32 * 10)),
                )),
            ),
            (
                Field::new("t64us", DataType::Time64(TimeUnit::Microsecond), false),
                Arc::new(Time64MicrosecondArray::from_iter_values(
                    (0..rows).map(|i| i as i64 * 100),
                )),
            ),
            (
                Field::new("t64ns", DataType::Time64(TimeUnit::Nanosecond), true),
                Arc::new(Time64NanosecondArray::from_iter(
                    (0..rows).map(|i| (i % 5 != 0).then_some(i as i64 * 1000)),
                )),
            ),
            (
                Field::new("dur_s", DataType::Duration(TimeUnit::Second), false),
                Arc::new(DurationSecondArray::from_iter_values(
                    (0..rows).map(|i| i as i64),
                )),
            ),
            (
                Field::new("dur_ms", DataType::Duration(TimeUnit::Millisecond), true),
                Arc::new(DurationMillisecondArray::from_iter(
                    (0..rows).map(|i| (i % 7 != 0).then_some(i as i64)),
                )),
            ),
            (
                Field::new("dur_us", DataType::Duration(TimeUnit::Microsecond), false),
                Arc::new(DurationMicrosecondArray::from_iter_values(
                    (0..rows).map(|i| i as i64),
                )),
            ),
            (
                Field::new("dur_ns", DataType::Duration(TimeUnit::Nanosecond), true),
                Arc::new(DurationNanosecondArray::from_iter(
                    (0..rows).map(|i| (i % 11 != 0).then_some(i as i64)),
                )),
            ),
            (
                Field::new("utf8", DataType::Utf8, true),
                Arc::new(StringArray::from_iter((0..rows).map(|i| match i {
                    0 => None,
                    1 => Some(String::new()),
                    2 => Some("ünïcödé-🦀-日本語".to_string()),
                    _ if i == rows - 1 => None,
                    _ if i % 6 == 0 => Some(String::new()),
                    _ if i % 5 == 0 => None,
                    _ => Some(format!("msg-{i}")),
                }))),
            ),
            (
                Field::new("utf8_nonempty_nulls", DataType::Utf8, true),
                Arc::new(utf8_with_nonempty_nulls),
            ),
            (
                Field::new("large_utf8", DataType::LargeUtf8, true),
                Arc::new(LargeStringArray::from_iter((0..rows).map(|i| {
                    (i % 4 != 0).then(|| {
                        if i % 3 == 0 {
                            String::new()
                        } else {
                            format!("L-{i}-λ")
                        }
                    })
                }))),
            ),
            (
                Field::new("bin", DataType::Binary, true),
                Arc::new(BinaryArray::from_iter((0..rows).map(|i| {
                    (i % 5 != 0).then(|| vec![0u8, (i & 0xFF) as u8, 0xFF])
                }))),
            ),
            (
                Field::new("large_bin", DataType::LargeBinary, false),
                Arc::new(LargeBinaryArray::from_iter_values((0..rows).map(|i| {
                    if i % 2 == 0 {
                        vec![]
                    } else {
                        vec![i as u8; i % 7]
                    }
                }))),
            ),
            (
                Field::new("bool", DataType::Boolean, true),
                Arc::new(BooleanArray::from_iter(
                    (0..rows).map(|i| (i % 9 != 0).then_some(i % 3 == 0)),
                )),
            ),
            (
                Field::new("null_col", DataType::Null, true),
                Arc::new(NullArray::new(rows)),
            ),
            (
                Field::new("all_null_i64", DataType::Int64, true),
                Arc::new(Int64Array::from(vec![None; rows])),
            ),
            (
                Field::new("all_null_utf8", DataType::Utf8, true),
                Arc::new(StringArray::from(vec![Option::<&str>::None; rows])),
            ),
            (
                Field::new(
                    "dict",
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                    true,
                ),
                Arc::new(dict_array),
            ),
            (
                Field::new("list", DataType::List(list_field), true),
                Arc::new(list_array),
            ),
            (
                Field::new("struct", DataType::Struct(struct_fields), true),
                Arc::new(struct_array),
            ),
        ];

        let schema = Arc::new(Schema::new(
            cols.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(),
        ));
        let arrays = cols.into_iter().map(|(_, a)| a).collect::<Vec<_>>();
        let batch = RecordBatch::try_new(schema, arrays).unwrap();

        let reversed = reverse(&batch);
        assert_eq!(reversed, reverse_reference(&batch));
        assert_eq!(reverse(&reversed), batch);

        // Verify sliced batches at multiple bit-unaligned offsets and lengths.
        for (offset, len) in [
            (0, 1),
            (1, 134),
            (3, 64),
            (7, 65),
            (13, 121),
            (63, 72),
            (64, 71),
        ] {
            let sliced = batch.slice(offset, len);
            let rev_sliced = reverse(&sliced);
            assert_eq!(
                rev_sliced,
                reverse_reference(&sliced),
                "slice({offset}, {len})"
            );
            assert_eq!(
                reverse(&rev_sliced),
                sliced,
                "double slice({offset}, {len})"
            );
        }
    }

    #[test]
    fn reverse_boolean_buffer_all_lengths_and_offsets() {
        let total = 200usize;
        let full = BooleanArray::from_iter((0..total).map(|i| {
            // Mix nulls and irregular true/false bit patterns across word boundaries.
            if i % 13 == 0 {
                None
            } else {
                Some(((i * 37 + 11) & 5) == 0 || i == 0 || i == total - 1)
            }
        }));
        let schema = Arc::new(Schema::new(vec![Field::new("b", DataType::Boolean, true)]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(full)]).unwrap();

        for offset in 0..=16 {
            for len in [0, 1, 2, 7, 8, 9, 63, 64, 65, 127, 128, 129, total - offset] {
                if offset + len > total {
                    continue;
                }
                let sliced = batch.slice(offset, len);
                let reversed = reverse(&sliced);
                assert_eq!(
                    reversed,
                    reverse_reference(&sliced),
                    "bool slice({offset}, {len})"
                );
            }
        }
    }

    #[test]
    fn reverse_zero_copy_for_constant_and_all_null_columns_and_preserves_signed_zero() {
        use arrow_array::{Float64Array, Int64Array, NullArray};

        let rows = 512usize;
        let ts_const = Arc::new(TimestampMillisecondArray::from_value(
            1_700_000_000_000,
            rows,
        )) as ArrayRef;
        let utf8_const = Arc::new(StringArray::from_iter_values(std::iter::repeat_n(
            "production-eu-west-1",
            rows,
        ))) as ArrayRef;
        let bool_const = Arc::new(BooleanArray::from(vec![true; rows])) as ArrayRef;
        let all_null_i64 = Arc::new(Int64Array::from(vec![None; rows])) as ArrayRef;
        let null_arr = Arc::new(NullArray::new(rows)) as ArrayRef;
        // Not constant bitwise: -0.0 followed by +0.0.
        let mut signed_zeros = vec![0.0f64; rows];
        signed_zeros[0] = -0.0f64;
        let f64_signed_zero = Arc::new(Float64Array::from(signed_zeros)) as ArrayRef;

        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts_const",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                false,
            ),
            Field::new("utf8_const", DataType::Utf8, false),
            Field::new("bool_const", DataType::Boolean, false),
            Field::new("all_null_i64", DataType::Int64, true),
            Field::new("null_arr", DataType::Null, true),
            Field::new("f64_signed_zero", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                ts_const.clone(),
                utf8_const.clone(),
                bool_const.clone(),
                all_null_i64.clone(),
                null_arr.clone(),
                f64_signed_zero.clone(),
            ],
        )
        .unwrap();

        let reversed = reverse(&batch);
        assert_eq!(reversed, reverse_reference(&batch));

        // Constant and all-null columns are zero-copy shared.
        assert!(Arc::ptr_eq(reversed.column(0), &ts_const));
        assert!(Arc::ptr_eq(reversed.column(1), &utf8_const));
        assert!(Arc::ptr_eq(reversed.column(2), &bool_const));
        assert!(Arc::ptr_eq(reversed.column(3), &all_null_i64));
        assert!(Arc::ptr_eq(reversed.column(4), &null_arr));

        // -0.0 moved from index 0 to index rows - 1.
        let rev_f64 = reversed.column(5).as_primitive::<Float64Type>();
        assert_eq!(rev_f64.value(0).to_bits(), 0.0f64.to_bits());
        assert_eq!(rev_f64.value(rows - 1).to_bits(), (-0.0f64).to_bits());
    }

    #[test]
    fn reverse_two_and_three_equal_non_null_values_does_not_panic() {
        use arrow_array::{Float64Array, Int64Array};

        for len in [2usize, 3usize, 4usize] {
            let i64_col = Arc::new(Int64Array::from(vec![7_i64; len])) as ArrayRef;
            let f64_col = Arc::new(Float64Array::from(vec![1.5_f64; len])) as ArrayRef;
            let utf8_col = Arc::new(StringArray::from(vec!["same"; len])) as ArrayRef;
            let bool_col = Arc::new(BooleanArray::from(vec![true; len])) as ArrayRef;
            let schema = Arc::new(Schema::new(vec![
                Field::new("i", DataType::Int64, false),
                Field::new("f", DataType::Float64, false),
                Field::new("s", DataType::Utf8, false),
                Field::new("b", DataType::Boolean, false),
            ]));
            let batch = RecordBatch::try_new(
                schema,
                vec![
                    i64_col.clone(),
                    f64_col.clone(),
                    utf8_col.clone(),
                    bool_col.clone(),
                ],
            )
            .unwrap();

            let reversed = reverse(&batch);
            assert_eq!(reversed, reverse_reference(&batch));
            assert!(Arc::ptr_eq(reversed.column(0), &i64_col));
            assert!(Arc::ptr_eq(reversed.column(1), &f64_col));
            assert!(Arc::ptr_eq(reversed.column(2), &utf8_col));
            assert!(Arc::ptr_eq(reversed.column(3), &bool_col));
        }
    }

    #[test]
    fn reverse_nullable_byte_array_does_not_reserve_discarded_null_payload() {
        use arrow::buffer::{Buffer, NullBuffer, OffsetBuffer};

        // Slot 0 is null with a 64 KiB backing payload; slot 1 is valid "x" (1 byte).
        let mut backing = vec![b'a'; 64 * 1024];
        backing.push(b'x');
        let offsets = OffsetBuffer::new(vec![0_i32, 64 * 1024, 64 * 1024 + 1].into());
        let nulls = NullBuffer::from(vec![false, true]);
        let arr = Arc::new(
            StringArray::try_new(offsets, Buffer::from_vec(backing), Some(nulls)).unwrap(),
        ) as ArrayRef;
        let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)]));
        let batch = RecordBatch::try_new(schema, vec![arr]).unwrap();

        let reversed = reverse(&batch);
        assert_eq!(reversed, reverse_reference(&batch));
        let rev_str = reversed.column(0).as_string::<i32>();
        assert_eq!(rev_str.values().len(), 1);
        assert!(
            rev_str.values().capacity() < 1024,
            "reversed values buffer retained discarded null payload capacity: {}",
            rev_str.values().capacity()
        );
    }
}
