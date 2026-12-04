#![allow(clippy::double_must_use)]
#![cfg_attr(test, allow(clippy::disallowed_methods))]
// `async_trait` currently expands async trait methods with a redundant
// `must_use` marker under Rust 1.99. Keep the compatibility allowance scoped
// to this lint until the upstream macro/compiler combination stops emitting it.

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

pub mod common;
#[cfg(feature = "kafka")]
pub mod kafka;
