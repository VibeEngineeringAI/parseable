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

//! Server-independent DataFusion/Parquet query machinery: logical and
//! physical optimizer rules, execution plans, the read-only SQL gate, and the
//! process-wide small-file Parquet cache.
//!
//! Nothing here reads server state. The server wires configuration and
//! storage invalidation in at startup (see `small_file_cache::set_*`), and
//! re-exports these modules under `crate::query`.

#[cfg(test)]
parseable_test_util::install_global_allocator!();

pub mod dict_agg;
pub mod filter_optimizer;
pub mod ordered_topk;
pub mod read_only;
pub mod regex_optimizer;
pub mod small_file_cache;
pub mod staging_scan;
pub mod text_and_fusion;
