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

//! Streaming, range-partitioned row groups for unclustered log conversion.
//!
//! The pipeline in `write_log_parquet_part_file_on_pool` decodes every IPC
//! message of a conversion on one thread and keeps whole decoded row groups
//! in memory while they are encoded. This module instead plans the row
//! groups from the IPC message headers the reader already scanned, before
//! any message body is read: which rows of which messages each row group
//! takes, in the exact order the merged reverse reader yields them. Row
//! groups are then encoded several at a time on the conversion pool. Each
//! worker decodes the messages of its own row group one at a time, reverses
//! and adapts each piece while it is hot, and writes it straight to that row
//! group's column writers, so a row group's decoded rows are never held at
//! once and decompression runs in parallel.
//!
//! Rows, row order, batch boundaries and therefore Parquet pages are the
//! same as the sequential writer's. Row groups are cut every `max_rows` rows,
//! as there; when a byte limit is set, a row group is also closed when the
//! estimated Arrow bytes of its rows reach it, by the same estimate as
//! `LogRowGroupSource`, counted from the start of each planned range.
//!
//! Files with dictionary batches, too many files, oversized messages, or
//! anything the planner cannot order exactly from headers and timestamps
//! fall back to `LogRowGroupSource`.

use std::sync::atomic::{AtomicBool, Ordering};

use itertools::kmerge_by;
use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};

use super::*;
use crate::parseable::staging::reader::{StagedFileLayout, reverse_reader_buffer_bytes};
use crate::utils::arrow::batch_adapter::BatchAdapter;

/// Most staged files one streamed conversion merges. Every row group that
/// takes rows of a file opens it, so a group of more files is converted by
/// the merged reader, which opens each file once.
const LOG_STREAMED_MAX_FILES: usize = 64;

/// Largest IPC record batch message the streamed pipeline decodes. Each
/// worker holds one decoded message at a time; a larger message goes to the
/// merged reader, which decodes it once rather than once per row group it
/// spans.
const LOG_STREAMED_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// A message whose rows span more than this many row groups is decoded by
/// every one of them; such a group goes to the merged reader.
const LOG_STREAMED_MAX_ROW_GROUPS_PER_MESSAGE: usize = 4;

/// Maximum on-disk IPC bytes packed into a single planned range when a
/// `row_group_bytes` cap is active, bounding per-worker encoded memory even
/// when row widths jump mid-file.
pub(super) const LOG_STREAMED_MAX_RANGE_IPC_BYTES: usize = 64 * 1024 * 1024;

/// Maximum combined on-disk IPC bytes encoded concurrently in one wave.
/// Each worker decodes one batch at a time (~1-2 MiB) and buffers only
/// compressed Parquet pages (~10-15 MiB per row group), so 384 MiB of on-disk
/// LZ4/ZSTD IPC allows 4-8 concurrent ranges without idling pool threads.
const LOG_STREAMED_WAVE_MAX_IPC_BYTES: usize = 384 * 1024 * 1024;

const LOG_STREAMED_CONVERSION_VAR: &str = "LOG_STREAMED_CONVERSION";
const LOG_STREAMED_ROW_GROUPS_IN_FLIGHT_VAR: &str = "LOG_STREAMED_ROW_GROUPS_IN_FLIGHT";

/// Whether unclustered log conversions may use the streamed pipeline; set
/// `LOG_STREAMED_CONVERSION=false` (or `0`/`off`) to always use the merged
/// reader.
pub(super) static LOG_STREAMED_CONVERSION: Lazy<bool> = Lazy::new(|| {
    log_streamed_conversion_enabled(std::env::var(LOG_STREAMED_CONVERSION_VAR).ok().as_deref())
});

pub(super) fn log_streamed_conversion_enabled(var: Option<&str>) -> bool {
    !var.is_some_and(|var| {
        matches!(
            var.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// Row groups of one log Parquet file the streamed pipeline encodes at once:
/// a positive override, else the threads of the pool clamped to 2..=8. A
/// row group in flight holds one decoded message and its column writers'
/// buffered pages (its compressed chunks and the open page of each column),
/// not its decoded rows, so this can be wider than
/// `LOG_ROW_GROUP_ENCODE_IN_FLIGHT`.
pub(super) fn log_streamed_row_groups_in_flight(var: Option<&str>, threads: usize) -> usize {
    var.and_then(|var| var.trim().parse::<usize>().ok())
        .filter(|&in_flight| in_flight > 0)
        .unwrap_or_else(|| threads.clamp(2, 8))
}

pub(super) static LOG_STREAMED_ROW_GROUPS_IN_FLIGHT: Lazy<Option<String>> =
    Lazy::new(|| std::env::var(LOG_STREAMED_ROW_GROUPS_IN_FLIGHT_VAR).ok());

/// `rows` rows of record batch `batch` of file `file`, starting `offset`
/// rows into it as the conversion writes it (newest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamedLogPiece {
    pub(super) file: usize,
    pub(super) batch: usize,
    pub(super) offset: usize,
    pub(super) rows: usize,
}

/// The rows of one planned range of the conversion, at most `max_rows`, in
/// the order they are written. Batches without rows are kept so that they
/// are still decoded and checked against the schema, as the merged reader
/// does.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct StreamedLogPlan {
    pub(super) pieces: Vec<StreamedLogPiece>,
    pub(super) rows: usize,
}

/// The record batches of `layouts` in the order the merged reverse reader
/// yields them: `(file, batch, rows)`. `None` when that order cannot be
/// found without decoding more than one column, or a file cannot be read.
fn merged_batch_order(
    layouts: &[StagedFileLayout],
    time_partition: Option<&str>,
) -> Option<Vec<(usize, usize, usize)>> {
    if let [layout] = layouts {
        // One reader: the merge is its batches, last first.
        return Some(
            (0..layout.batches.len())
                .rev()
                .map(|batch| (0, batch, layout.batches[batch].2))
                .collect(),
        );
    }
    // The merge compares the first timestamp of each decoded batch. Decode
    // only that column of every batch, then run the same merge over the keys.
    let keys = layouts
        .par_iter()
        .map(|layout| layout.batch_order_keys(time_partition))
        .collect::<Result<Vec<_>, ArrowError>>();
    let keys = match keys {
        Ok(keys) => keys,
        Err(err) => {
            debug!("Streamed log conversion falls back: order keys unreadable: {err}");
            return None;
        }
    };
    let files = layouts
        .iter()
        .zip(&keys)
        .enumerate()
        .map(|(file, (layout, keys))| {
            (0..layout.batches.len())
                .rev()
                .map(move |batch| (file, batch, layout.batches[batch].2, keys[batch]))
        });
    // The comparator of `MergedReverseRecordReader::merged_decoded_iter` for
    // batches that decode.
    let order = kmerge_by(
        files,
        |(_, _, _, a): &(usize, usize, usize, Option<i64>),
         (_, _, _, b): &(usize, usize, usize, Option<i64>)| match (a, b) {
            (Some(a), Some(b)) => a > b,
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
        },
    )
    .map(|(file, batch, rows, _)| (file, batch, rows))
    .collect();
    Some(order)
}

/// Estimates the target row count per planned range when `max_bytes` is set
/// by sampling the first non-empty batch. Keeps row groups uniform (avoiding
/// alternating full + tail-fragment row groups when `row_group_bytes` binds
/// before `max_rows`) and keeps wide-row ranges bounded to ~1 row group.
pub(super) fn estimate_streamed_range_max_rows(
    layouts: &[StagedFileLayout],
    max_rows: usize,
    max_bytes: Option<usize>,
    merged_columns: usize,
    merged_row_bytes: usize,
) -> usize {
    let Some(max_bytes) = max_bytes else {
        return max_rows;
    };
    let mut bytes_per_row = merged_row_bytes.max(1);
    'sample: for layout in layouts {
        if layout.has_dictionaries || layout.has_non_record_batch_messages {
            continue;
        }
        // Sample the newest non-empty batch (the first batch in reverse order).
        for (batch_idx, &(_, size, rows)) in layout.batches.iter().enumerate().rev() {
            if rows == 0 || size > LOG_STREAMED_MAX_MESSAGE_BYTES {
                continue;
            }
            if let Ok(mut reader) = layout.batch_reader([batch_idx], reverse_reader_buffer_bytes(1))
                && let Some(Ok(batch)) = reader.next()
                && batch.num_rows() > 0
            {
                bytes_per_row = log_batch_bytes_per_row(&batch, merged_columns, merged_row_bytes);
                break 'sample;
            }
            break 'sample;
        }
    }
    // Bound each range to ~92% of `max(max_bytes, 64 MiB)` estimated adapted
    // bytes so slight per-batch row-width variance never triggers a tiny tail
    // row-group split at the end of a range (avoiding 2x row-group counts),
    // while still keeping wide-row ranges bounded to ~1 row group and small
    // byte-limit inputs (< 64 MiB) single-range so they cut identically to
    // `LogRowGroupSource`.
    let range_byte_cap = max_bytes.max(LOG_STREAMED_MAX_RANGE_IPC_BYTES);
    let target_bytes = (range_byte_cap / 100).saturating_mul(92);
    max_rows.min((target_bytes / bytes_per_row.max(1)).max(1))
}

/// Proportional on-disk IPC bytes covered by `piece`.
fn piece_ipc_bytes(piece: &StreamedLogPiece, layouts: &[StagedFileLayout]) -> usize {
    let (_, size, total_rows) = layouts[piece.file].batches[piece.batch];
    if total_rows == 0 || piece.rows == 0 {
        return 0;
    }
    if piece.rows >= total_rows {
        return size;
    }
    ((size as u128 * piece.rows as u128).div_ceil(total_rows as u128)) as usize
}

/// On-disk IPC bytes covered by a planned range.
fn plan_ipc_bytes(plan: &StreamedLogPlan, layouts: &[StagedFileLayout]) -> usize {
    plan.pieces
        .iter()
        .map(|piece| piece_ipc_bytes(piece, layouts))
        .fold(0usize, usize::saturating_add)
}

/// Plans the row groups of a log conversion of `layouts` from their message
/// headers: consecutive ranges of `max_rows` rows of the merged order, the
/// last one shorter. `None` when the conversion is to use the merged reader.
#[cfg(test)]
pub(super) fn plan_streamed_log_row_groups(
    layouts: &[StagedFileLayout],
    time_partition: Option<&str>,
    max_rows: usize,
) -> Option<Vec<StreamedLogPlan>> {
    plan_streamed_log_row_groups_with_limits(layouts, time_partition, max_rows, None)
}

/// Plans streamed log row-group ranges with an optional per-range on-disk IPC
/// byte cap (`max_range_ipc_bytes`).
pub(super) fn plan_streamed_log_row_groups_with_limits(
    layouts: &[StagedFileLayout],
    time_partition: Option<&str>,
    max_rows: usize,
    max_range_ipc_bytes: Option<usize>,
) -> Option<Vec<StreamedLogPlan>> {
    if max_rows == 0 || layouts.is_empty() || layouts.len() > LOG_STREAMED_MAX_FILES {
        return None;
    }
    let max_message_rows = max_rows.saturating_mul(LOG_STREAMED_MAX_ROW_GROUPS_PER_MESSAGE);
    for layout in layouts {
        if layout.has_dictionaries
            || layout.has_non_record_batch_messages
            || layout.batches.iter().any(|&(_, size, rows)| {
                size > LOG_STREAMED_MAX_MESSAGE_BYTES || rows > max_message_rows
            })
        {
            return None;
        }
    }
    let order = merged_batch_order(layouts, time_partition)?;

    let mut plans = Vec::new();
    let mut current = StreamedLogPlan::default();
    let mut current_ipc_bytes = 0usize;
    for (file, batch, rows) in order {
        if rows == 0 {
            current.pieces.push(StreamedLogPiece {
                file,
                batch,
                offset: 0,
                rows: 0,
            });
            continue;
        }
        let batch_ipc_size = layouts[file].batches[batch].1;
        let mut offset = 0;
        let mut touched_ranges = 0usize;
        while offset < rows {
            let ipc_full =
                max_range_ipc_bytes.is_some_and(|cap| current.rows > 0 && current_ipc_bytes >= cap);
            if current.rows == max_rows || ipc_full {
                plans.push(std::mem::take(&mut current));
                current_ipc_bytes = 0;
            }
            let remaining_by_rows = max_rows - current.rows;
            let remaining_by_ipc = match max_range_ipc_bytes {
                Some(cap) if batch_ipc_size > 0 => {
                    let avail = cap.saturating_sub(current_ipc_bytes);
                    let fit = ((avail as u128 * rows as u128) / (batch_ipc_size as u128)) as usize;
                    if fit == 0 && current.rows > 0 {
                        plans.push(std::mem::take(&mut current));
                        current_ipc_bytes = 0;
                        continue;
                    }
                    fit.max(1)
                }
                _ => usize::MAX,
            };
            let taken = (rows - offset).min(remaining_by_rows).min(remaining_by_ipc);
            touched_ranges += 1;
            if touched_ranges > LOG_STREAMED_MAX_ROW_GROUPS_PER_MESSAGE {
                return None;
            }
            let piece = StreamedLogPiece {
                file,
                batch,
                offset,
                rows: taken,
            };
            current_ipc_bytes = current_ipc_bytes.saturating_add(piece_ipc_bytes(&piece, layouts));
            current.pieces.push(piece);
            current.rows += taken;
            offset += taken;
        }
    }
    if current.rows > 0 {
        plans.push(current);
    } else if let Some(last) = plans.last_mut() {
        // Trailing batches without rows are still checked.
        last.pieces.extend(current.pieces);
    }
    // A conversion without rows writes no file; the merged reader handles it.
    (!plans.is_empty()).then_some(plans)
}

/// The order a row group's fields are encoded in: those with the most bytes
/// per row first, so that the long text columns of a log row (its message)
/// start first and smaller columns fill in around them.
pub(super) fn log_field_encode_order(schema: &Schema) -> Vec<usize> {
    fn weight(data_type: &arrow_schema::DataType) -> usize {
        use arrow_schema::DataType;
        match data_type {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::Utf8View
            | DataType::BinaryView => 64,
            DataType::List(field)
            | DataType::LargeList(field)
            | DataType::FixedSizeList(field, _)
            | DataType::Map(field, _) => 8 + weight(field.data_type()),
            DataType::Struct(fields) => fields.iter().map(|f| weight(f.data_type())).sum(),
            DataType::Dictionary(_, value) => weight(value),
            other => adapted_field_row_bytes_floor(other),
        }
    }
    let mut order: Vec<usize> = (0..schema.fields().len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(weight(schema.field(index).data_type())));
    order
}

/// A row group being written: the column writers of each field, in encode
/// order, and the rows and estimated bytes written to them.
struct OpenLogRowGroup {
    fields: Vec<(usize, Vec<ArrowColumnWriter>)>,
    rows: usize,
    bytes: usize,
}

/// The rows of one planned range, encoded: its row groups (more than one
/// when the byte limit cut it) and the statistics of its rows.
pub(super) struct StreamedLogRange {
    pub(super) row_groups: Vec<EncodedLogRowGroup>,
    pub(super) stats: Option<FieldStatsAccumulator>,
}

/// Encodes planned ranges of one log Parquet file; shared by the tasks of
/// a conversion, which all run on the pool of its caller.
pub(super) struct StreamedLogEncoder<'a> {
    pub(super) factory: &'a ArrowRowGroupWriterFactory,
    pub(super) schema: &'a Arc<Schema>,
    /// Parquet leaf columns under each Arrow field, in field order.
    pub(super) leaves_per_field: &'a [usize],
    /// Fields in the order their columns are encoded.
    pub(super) field_order: &'a [usize],
    pub(super) layouts: &'a [StagedFileLayout],
    pub(super) max_bytes: Option<usize>,
    pub(super) merged_columns: usize,
    pub(super) merged_row_bytes: usize,
    /// Whether each batch's columns are written in parallel: when there are
    /// fewer row groups than threads to encode them.
    pub(super) column_parallel: bool,
    /// The inline statistics each range starts from, if collected.
    pub(super) stats: Option<&'a FieldStatsAccumulator>,
    /// Set once the statistics are dropped, so no worker counts more.
    pub(super) stats_dropped: &'a AtomicBool,
    pub(super) part_path: &'a Path,
}

type StreamedLogReader = crate::parseable::staging::reader::ForwardStreamReader;

impl StreamedLogEncoder<'_> {
    fn open_row_group(&self, row_group_index: usize) -> Result<OpenLogRowGroup, StagingError> {
        let writers = self.factory.create_column_writers(row_group_index)?;
        let leaves = self.leaves_per_field.iter().sum::<usize>();
        if writers.len() != leaves {
            return Err(ParquetError::General(format!(
                "Parquet column writer count {} does not match schema leaf count {leaves}",
                writers.len(),
            ))
            .into());
        }
        let mut writers = writers.into_iter();
        let mut by_field: Vec<Option<Vec<ArrowColumnWriter>>> = self
            .leaves_per_field
            .iter()
            .map(|leaves| Some(writers.by_ref().take(*leaves).collect()))
            .collect();
        let fields = self
            .field_order
            .iter()
            .map(|&field| (field, by_field[field].take().expect("field ordered once")))
            .collect();
        Ok(OpenLogRowGroup {
            fields,
            rows: 0,
            bytes: 0,
        })
    }

    /// Writes `batch` to every column of `row_group`, as `ArrowWriter` does,
    /// so that its pages are those of a sequential write.
    fn write_batch(
        &self,
        row_group: &mut OpenLogRowGroup,
        batch: &RecordBatch,
    ) -> Result<(), ParquetError> {
        let write_field = |(field_index, writers): &mut (usize, Vec<ArrowColumnWriter>)| {
            let field = self.schema.field(*field_index);
            let leaves = compute_leaves(field, batch.column(*field_index))?;
            if leaves.len() != writers.len() {
                return Err(ParquetError::General(format!(
                    "Arrow field {} has {} leaves for {} Parquet column writers",
                    field.name(),
                    leaves.len(),
                    writers.len()
                )));
            }
            for (writer, leaf) in writers.iter_mut().zip(&leaves) {
                writer.write(leaf)?;
            }
            Ok(())
        };
        if self.column_parallel
            && batch.num_rows() >= LOG_PARALLEL_ENCODE_MIN_ROWS
            && row_group.fields.len() > 1
        {
            row_group
                .fields
                .par_iter_mut()
                .with_min_len(1)
                .try_for_each(write_field)
        } else {
            row_group.fields.iter_mut().try_for_each(write_field)
        }
    }

    fn close_row_group(
        &self,
        row_group: OpenLogRowGroup,
        row_group_index: usize,
    ) -> Result<EncodedLogRowGroup, StagingError> {
        #[cfg(test)]
        record_log_pipeline_thread(self.part_path, LogPipelineStage::EncodeRowGroup);
        let close_field = |(field_index, writers): (usize, Vec<ArrowColumnWriter>)| {
            #[cfg(test)]
            record_log_pipeline_thread(self.part_path, LogPipelineStage::EncodeColumn);
            writers
                .into_iter()
                .map(ArrowColumnWriter::close)
                .collect::<Result<Vec<_>, ParquetError>>()
                .map(|chunks| (field_index, chunks))
        };
        let mut closed: Vec<(usize, Vec<ArrowColumnChunk>)> =
            if self.column_parallel && row_group.fields.len() > 1 {
                row_group
                    .fields
                    .into_par_iter()
                    .with_min_len(1)
                    .map(close_field)
                    .collect::<Result<_, _>>()?
            } else {
                row_group
                    .fields
                    .into_iter()
                    .map(close_field)
                    .collect::<Result<_, _>>()?
            };
        closed.sort_unstable_by_key(|(field_index, _)| *field_index);
        Ok(EncodedLogRowGroup {
            row_group_index,
            chunks: closed.into_iter().flat_map(|(_, chunks)| chunks).collect(),
        })
    }

    /// Decodes the next batch of `piece`'s file and returns the rows of the
    /// piece as written, and the byte estimate per row of the whole batch.
    fn decode_piece(
        &self,
        readers: &mut [Option<(StreamedLogReader, BatchAdapter)>],
        piece: StreamedLogPiece,
    ) -> Result<(RecordBatch, usize), StagingError> {
        let (reader, adapter) = readers[piece.file]
            .as_mut()
            .expect("a reader is opened for every file of the range");
        let decoded = reader.next().ok_or_else(|| {
            ArrowError::IpcError("Arrow IPC record batch missing from its range".to_owned())
        })??;
        let declared = self.layouts[piece.file].batches[piece.batch].2;
        let rows = decoded.num_rows();
        if rows != declared || piece.offset + piece.rows > rows {
            return Err(ArrowError::IpcError(format!(
                "Arrow IPC record batch has {rows} rows, its header declares {declared}"
            ))
            .into());
        }
        let bytes_per_row =
            log_batch_bytes_per_row(&decoded, self.merged_columns, self.merged_row_bytes);
        // Rows `offset..offset + rows` of the reversed batch are these rows
        // of the decoded one; only they are reversed and adapted.
        let decoded = if piece.rows == rows {
            decoded
        } else {
            decoded.slice(rows - piece.offset - piece.rows, piece.rows)
        };
        #[cfg(test)]
        if piece.offset == 0 {
            // Once per staged batch, however many ranges share it.
            record_log_pipeline_thread(self.part_path, LogPipelineStage::Reverse);
        }
        let finished = adapter.adapt(&crate::utils::arrow::reverse(&decoded))?;
        Ok((finished, bytes_per_row))
    }

    /// Writes the finished rows of one piece to the open row group, closing
    /// it whenever the byte limit is reached, as `LogRowGroupSource` cuts.
    fn write_piece(
        &self,
        open: &mut Option<OpenLogRowGroup>,
        encoded: &mut Vec<EncodedLogRowGroup>,
        next_index: &mut usize,
        batch: &RecordBatch,
        bytes_per_row: usize,
    ) -> Result<(), StagingError> {
        let rows = batch.num_rows();
        let mut offset = 0;
        while offset < rows {
            let row_group = match open {
                Some(row_group) => row_group,
                None => open.insert(self.open_row_group(*next_index)?),
            };
            let rows_within_bytes = match self.max_bytes {
                // An empty row group takes a row whatever its size.
                Some(max_bytes) => (max_bytes.saturating_sub(row_group.bytes) / bytes_per_row)
                    .max(usize::from(row_group.rows == 0)),
                None => usize::MAX,
            };
            let taken = (rows - offset).min(rows_within_bytes);
            if taken > 0 {
                if taken == rows {
                    self.write_batch(row_group, batch)?;
                } else {
                    self.write_batch(row_group, &batch.slice(offset, taken))?;
                }
                row_group.rows += taken;
                row_group.bytes = row_group
                    .bytes
                    .saturating_add(taken.saturating_mul(bytes_per_row));
                offset += taken;
            }
            let full = offset < rows;
            if full
                || self
                    .max_bytes
                    .is_some_and(|max_bytes| row_group.bytes >= max_bytes)
            {
                let row_group = open.take().expect("row group is open");
                encoded.push(self.close_row_group(row_group, *next_index)?);
                *next_index += 1;
            }
        }
        Ok(())
    }

    /// Encodes the rows of `plan`, `first_index` being the file position its
    /// first row group is expected at (only Parquet encryption uses it; the
    /// row groups are numbered again as they are appended).
    pub(super) fn encode_range(
        &self,
        plan: &StreamedLogPlan,
        first_index: usize,
    ) -> Result<StreamedLogRange, StagingError> {
        #[cfg(test)]
        record_log_pipeline_thread(self.part_path, LogPipelineStage::Prepare);
        // One decoder per file of the range, over just its batches, in the
        // order the range takes them.
        let mut per_file: Vec<Vec<usize>> = vec![Vec::new(); self.layouts.len()];
        for piece in &plan.pieces {
            per_file[piece.file].push(piece.batch);
        }
        let buffer_bytes = reverse_reader_buffer_bytes(
            per_file
                .iter()
                .filter(|batches| !batches.is_empty())
                .count(),
        );
        let mut readers = per_file
            .into_iter()
            .zip(self.layouts)
            .map(|(batches, layout)| {
                if batches.is_empty() {
                    return Ok(None);
                }
                let reader = layout.batch_reader(batches, buffer_bytes)?;
                Ok(Some((reader, BatchAdapter::new(self.schema.clone()))))
            })
            .collect::<Result<Vec<_>, std::io::Error>>()?;

        let mut stats = self
            .stats
            .filter(|_| !self.stats_dropped.load(Ordering::Relaxed))
            .map(FieldStatsAccumulator::for_range);
        let mut open = None;
        let mut encoded = Vec::new();
        let mut next_index = first_index;
        let pieces = plan.pieces.as_slice();
        let Some(&first) = pieces.first() else {
            return Ok(StreamedLogRange {
                row_groups: encoded,
                stats,
            });
        };
        let mut next = Some(self.decode_piece(&mut readers, first)?);
        for index in 0..pieces.len() {
            let (batch, bytes_per_row) = next.take().expect("decoded ahead");
            // The next piece is decoded while this one is written; another
            // pool thread takes either side when one is free.
            let mut write = || {
                if stats.is_some() && self.stats_dropped.load(Ordering::Relaxed) {
                    stats = None;
                }
                let counting = stats.is_some();
                let written = with_log_field_stats(
                    &mut stats,
                    std::slice::from_ref(&batch),
                    self.part_path,
                    || {
                        self.write_piece(
                            &mut open,
                            &mut encoded,
                            &mut next_index,
                            &batch,
                            bytes_per_row,
                        )
                    },
                );
                if counting && stats.is_none() {
                    self.stats_dropped.store(true, Ordering::Relaxed);
                }
                written
            };
            let decode = || {
                pieces
                    .get(index + 1)
                    .map(|&piece| self.decode_piece(&mut readers, piece))
                    .transpose()
            };
            let (written, decoded) = if index + 1 < pieces.len() {
                rayon::join(write, decode)
            } else {
                (write(), Ok(None))
            };
            written?;
            next = decoded?;
        }
        if let Some(row_group) = open.take() {
            encoded.push(self.close_row_group(row_group, next_index)?);
        }
        Ok(StreamedLogRange {
            row_groups: encoded,
            stats,
        })
    }
}

/// Merges the statistics of a range into those of the ranges before it.
/// Fields left to the reread by either are left to it by the result; either
/// being dropped, with no field left, drops the result.
pub(super) fn merge_range_stats(
    total: Option<FieldStatsAccumulator>,
    range: Option<FieldStatsAccumulator>,
) -> Option<FieldStatsAccumulator> {
    total?.merge_inline(range?, MAX_INLINE_FIELD_STATS_BYTES)
}

/// Writes the planned row groups of a log conversion to `part_file`, `in_flight`
/// ranges at a time, on the pool of the caller. While one wave of ranges is
/// encoded, the row groups of the previous one are appended to the file, in
/// order, and released.
#[allow(clippy::too_many_arguments)]
pub(super) fn write_streamed_log_parquet<W: Write + Send>(
    part_file: W,
    schema: &Arc<Schema>,
    props: &WriterProperties,
    layouts: &[StagedFileLayout],
    plans: &[StreamedLogPlan],
    max_bytes: Option<usize>,
    stats: Option<FieldStatsAccumulator>,
    in_flight: usize,
    part_path: &Path,
) -> Result<
    (
        parquet::file::metadata::ParquetMetaData,
        Option<FieldStatsAccumulator>,
        LogParquetPhaseTimings,
    ),
    StagingError,
> {
    let in_flight = in_flight.max(1);
    let arrow_writer = ArrowWriter::try_new(part_file, schema.clone(), Some(props.clone()))?;
    let (mut writer, factory) = arrow_writer.into_serialized_writer()?;
    let mut leaves_per_field = vec![0usize; schema.fields().len()];
    let parquet_schema = writer.schema_descr();
    for leaf in 0..parquet_schema.num_columns() {
        leaves_per_field[parquet_schema.get_column_root_idx(leaf)] += 1;
    }
    let field_order = log_field_encode_order(schema);
    let stats_dropped = AtomicBool::new(stats.is_none());
    let range_stats = stats.as_ref().map(FieldStatsAccumulator::for_range);
    let encoder = StreamedLogEncoder {
        factory: &factory,
        schema,
        leaves_per_field: &leaves_per_field,
        field_order: &field_order,
        layouts,
        max_bytes,
        merged_columns: schema.fields().len(),
        merged_row_bytes: merged_schema_adapted_row_bytes(schema.as_ref()),
        // With a row group for every thread, row groups alone keep the pool
        // busy; with fewer, each one writes its columns in parallel too.
        column_parallel: plans.len() < rayon::current_num_threads(),
        stats: range_stats.as_ref(),
        stats_dropped: &stats_dropped,
        part_path,
    };
    let append = |writer: &mut SerializedFileWriter<W>, mut encoded: Vec<EncodedLogRowGroup>| {
        #[cfg(test)]
        record_log_pipeline_thread(part_path, LogPipelineStage::Append);
        let started = Instant::now();
        let base = writer.flushed_row_groups().len();
        for (offset, row_group) in encoded.iter_mut().enumerate() {
            row_group.row_group_index = base + offset;
        }
        Stream::append_encoded_log_row_groups(writer, encoded).map(|()| started.elapsed())
    };

    let mut stats = stats;
    let mut timings = LogParquetPhaseTimings {
        columns_per_task: 1,
        ..Default::default()
    };
    let mut pending: Vec<EncodedLogRowGroup> = Vec::new();
    let max_pending_row_groups = in_flight.saturating_mul(2).max(2);
    let mut cursor = 0usize;
    while cursor < plans.len() {
        let first_plan = cursor;
        let mut wave_end = cursor;
        let mut wave_ipc_bytes = 0usize;
        while wave_end < plans.len() && (wave_end - cursor) < in_flight {
            let next_bytes = plan_ipc_bytes(&plans[wave_end], layouts);
            if wave_end > cursor
                && wave_ipc_bytes.saturating_add(next_bytes) > LOG_STREAMED_WAVE_MAX_IPC_BYTES
            {
                break;
            }
            wave_ipc_bytes = wave_ipc_bytes.saturating_add(next_bytes);
            wave_end += 1;
        }
        let wave = &plans[cursor..wave_end];
        cursor = wave_end;

        // If the previous wave produced an unusually large number of byte-cut
        // row groups, flush them synchronously before starting the next wave
        // so two oversized waves are never retained in memory at once.
        if pending.len() >= max_pending_row_groups {
            let previous = std::mem::take(&mut pending);
            timings.append_duration += append(&mut writer, previous)?;
        }

        let encode = || {
            let started = Instant::now();
            let ranges = wave
                .par_iter()
                .enumerate()
                .map(|(offset, plan)| encoder.encode_range(plan, first_plan + offset))
                .collect::<Result<Vec<_>, _>>();
            (ranges, started.elapsed())
        };
        let (appended, (ranges, encode_duration)) = if pending.is_empty() {
            (Ok(Duration::ZERO), encode())
        } else {
            let previous = std::mem::take(&mut pending);
            rayon::join(|| append(&mut writer, previous), encode)
        };
        timings.append_duration += appended?;
        timings.encode_duration += encode_duration;
        timings.rows += wave.iter().map(|plan| plan.rows).sum::<usize>();
        for range in ranges? {
            timings.row_groups += range.row_groups.len();
            pending.extend(range.row_groups);
            stats = merge_range_stats(stats, range.stats);
        }
        if stats.is_none() {
            stats_dropped.store(true, Ordering::Relaxed);
        }
    }
    timings.append_duration += append(&mut writer, pending)?;

    let close_started = Instant::now();
    let parquet_metadata = writer.close()?;
    timings.close_duration = close_started.elapsed();
    Ok((parquet_metadata, stats, timings))
}
