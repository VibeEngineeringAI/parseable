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

//! Event ingestion formats (JSON, known textual log schemas), Arrow custom-field
//! injection helpers, and deterministic schema-key hashing.

use std::{collections::HashMap, sync::Arc};

use arrow_array::RecordBatch;
use arrow_schema::Field;
use chrono::NaiveDateTime;

pub use parseable_common::{DEFAULT_TIMESTAMP_KEY, StreamType, TelemetryType};

pub mod arrow;
pub mod format;

#[cfg(test)]
parseable_test_util::install_global_allocator!();

pub const USER_AGENT_KEY: &str = "p_user_agent";
pub const SOURCE_IP_KEY: &str = "p_src_ip";
pub const FORMAT_KEY: &str = "p_format";
pub const FORMAT_VERIFY_KEY: &str = "p_format_verified";

#[derive(Clone)]
pub struct Event {
    pub stream_name: String,
    pub rb: RecordBatch,
    pub origin_format: &'static str,
    pub origin_size: u64,
    pub is_first_event: bool,
    pub parsed_timestamp: NaiveDateTime,
    pub time_partition: Option<String>,
    pub custom_partition_values: HashMap<String, String>,
    pub stream_type: StreamType,
    pub telemetry_type: TelemetryType,
    pub tenant_id: Option<String>,
}

const _: () = assert!(std::mem::size_of::<Event>() <= 256);

/// Key of the staging writer, and so of the Arrow file, a batch is appended to.
///
/// An Arrow IPC file declares one schema, so the key covers field names *and*
/// types: a batch whose field has another type must not be appended to a file
/// whose header declares the old one. Every name and type is framed, so
/// `["ab", "c"]` and `["a", "bc"]` differ: `0xFF` never occurs in a UTF-8 name,
/// and `DataType`'s hash is length-prefixed where it is variable.
///
/// The key is the first dot-separated component of a staged file name and is
/// opaque everywhere else: discovery goes by extension and grouping by the
/// rest of the name, so files named by an older key are still converted.
/// Nullability, metadata and field order are not part of the key; the writer
/// compares the exact schema before reusing a file (`Writer::push_disk_ref`).
pub fn get_schema_key(fields: &[Arc<Field>]) -> String {
    use std::hash::Hash;

    #[inline]
    fn hash_field(hasher: &mut xxhash_rust::xxh3::Xxh3, field: &Field) {
        hasher.update(field.name().as_bytes());
        hasher.update(&[0xFF]);
        field.data_type().hash(hasher);
        hasher.update(&[0xFE]);
    }

    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    if fields
        .windows(2)
        .all(|pair| pair[0].name() <= pair[1].name())
    {
        for field in fields {
            hash_field(&mut hasher, field);
        }
    } else if fields[1..]
        .windows(2)
        .all(|pair| pair[0].name() <= pair[1].name())
    {
        // Common ingested-batch layout (`add_parseable_fields`): `p_timestamp`
        // prepended to already-sorted body fields. Insert `fields[0]` before
        // any equal name in `fields[1..]` to preserve stable sort order.
        let insert_at = fields[1..].partition_point(|f| f.name() < fields[0].name());
        for field in &fields[1..1 + insert_at] {
            hash_field(&mut hasher, field);
        }
        hash_field(&mut hasher, &fields[0]);
        for field in &fields[1 + insert_at..] {
            hash_field(&mut hasher, field);
        }
    } else {
        const STACK_SORT_LIMIT: usize = 128;
        if fields.len() <= STACK_SORT_LIMIT {
            let mut order = [0u16; STACK_SORT_LIMIT];
            let order = &mut order[..fields.len()];
            for (idx, slot) in order.iter_mut().enumerate() {
                *slot = idx as u16;
            }
            order.sort_unstable_by(|&a, &b| {
                fields[a as usize]
                    .name()
                    .cmp(fields[b as usize].name())
                    .then_with(|| a.cmp(&b))
            });
            for &idx in order.iter() {
                hash_field(&mut hasher, &fields[idx as usize]);
            }
        } else {
            let mut order: Vec<usize> = (0..fields.len()).collect();
            order.sort_unstable_by(|&a, &b| {
                fields[a]
                    .name()
                    .cmp(fields[b].name())
                    .then_with(|| a.cmp(&b))
            });
            for idx in order {
                hash_field(&mut hasher, &fields[idx]);
            }
        }
    }
    let hash = hasher.digest();
    let mut hex = [0; 16];
    hex::encode_to_slice(hash.to_be_bytes(), &mut hex).expect("a u64 fits in 16 hex digits");
    // Match LowerHex: omit leading zeroes, retaining one digit for zero.
    let first = (hash.leading_zeros() / 4).min(15) as usize;
    str::from_utf8(&hex[first..])
        .expect("ASCII hex digits")
        .to_owned()
}
