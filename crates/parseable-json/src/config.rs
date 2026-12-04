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

//! Server settings that flattening and validation read.
//!
//! The server installs its settings once, when it builds its configuration
//! ([`init_config`]); until then, and in embedders and unit tests that never
//! install any, [`config`] returns [`JsonConfig::DEFAULT`], the CLI defaults.

use std::sync::OnceLock;

use crate::flatten::FlattenLimits;

pub const DEFAULT_MAX_FLATTEN_ROWS_PER_EVENT: usize = 1000;
pub const DEFAULT_MAX_FLATTEN_ROWS_PER_REQUEST: usize = 10_000;
pub const DEFAULT_MAX_FLATTEN_BYTES_PER_REQUEST: usize = 64 * 1024 * 1024;
/// Default of `P_MAX_FLATTEN_LEVEL`.
pub const DEFAULT_EVENT_FLATTEN_LEVEL: usize = 10;
/// Default of `P_EVENT_MAX_CHUNK_AGE`, in hours.
pub const DEFAULT_EVENT_MAX_CHUNK_AGE: u64 = 1;

/// The server options JSON flattening and validation depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonConfig {
    /// Maximum level of flattening allowed for events (`P_MAX_FLATTEN_LEVEL`).
    pub event_flatten_level: usize,
    /// Max allowed age gap, in hours, between events within the same node,
    /// relative to the reference event (`P_EVENT_MAX_CHUNK_AGE`).
    pub event_max_chunk_age: u64,
    /// Row and byte limits on flattening (`P_MAX_FLATTEN_*`).
    pub flatten_limits: FlattenLimits,
}

impl JsonConfig {
    /// The CLI defaults.
    pub const DEFAULT: Self = Self {
        event_flatten_level: DEFAULT_EVENT_FLATTEN_LEVEL,
        event_max_chunk_age: DEFAULT_EVENT_MAX_CHUNK_AGE,
        flatten_limits: FlattenLimits::DEFAULT,
    };
}

impl Default for JsonConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

static CONFIG: OnceLock<JsonConfig> = OnceLock::new();

/// Installs the process-wide settings. Like the server's configuration
/// singleton, the first installation wins; a later one is returned as `Err`.
pub fn init_config(config: JsonConfig) -> Result<(), JsonConfig> {
    CONFIG.set(config)
}

/// The installed settings, or [`JsonConfig::DEFAULT`] when none are installed.
#[inline]
pub fn config() -> &'static JsonConfig {
    CONFIG.get().unwrap_or(&JsonConfig::DEFAULT)
}

/// Installs what the server's test configuration (a default `Options` with
/// `event_flatten_level` set to `LEVEL` unless it is 0) gives these settings.
/// The first installation in the test process wins, as it does for the
/// server's configuration singleton.
#[cfg(test)]
pub(crate) fn install_test_config_with_flatten_level<const LEVEL: usize>() {
    let _ = init_config(JsonConfig {
        event_flatten_level: LEVEL,
        event_max_chunk_age: 0,
        flatten_limits: FlattenLimits::from_configured(0, 0, 0),
    });
}
