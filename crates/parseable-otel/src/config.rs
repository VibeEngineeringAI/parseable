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

//! Process-wide OTLP configuration and optional metrics counter hooks,
//! decoupled from the server's `PARSEABLE` singleton and Prometheus registry.

use std::sync::OnceLock;

/// Static OTLP flattening configuration installed once at server startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OtelConfig {
    /// Whether OTLP metric exemplars are flattened into metric rows.
    pub flatten_exemplars: bool,
}

static CONFIG: OnceLock<OtelConfig> = OnceLock::new();

/// Installs the OTLP configuration. Like the server singleton, the first
/// installation wins; subsequent calls return `Err(config)`.
pub fn init_config(config: OtelConfig) -> Result<(), OtelConfig> {
    CONFIG.set(config)
}

/// Returns the installed OTLP configuration, or [`OtelConfig::default()`] if
/// none has been installed yet.
#[inline]
pub fn config() -> OtelConfig {
    CONFIG.get().copied().unwrap_or_default()
}

/// Whether OTLP metric exemplars should be flattened by default.
#[inline]
pub fn flatten_exemplars() -> bool {
    config().flatten_exemplars
}

/// Zero-allocation function-pointer hooks for recording collected OTLP counts.
#[derive(Clone, Copy)]
pub struct OtelMetricsHooks {
    pub on_logs: fn(count: u64, date: &str, tenant_id: &str),
    pub on_metrics: fn(count: u64, date: &str, tenant_id: &str),
    pub on_traces: fn(count: u64, date: &str, tenant_id: &str),
}

static METRICS_HOOKS: OnceLock<OtelMetricsHooks> = OnceLock::new();

/// Registers the process-wide OTLP collection metrics hooks. Idempotent: the
/// first registration wins.
pub fn set_metrics_hooks(hooks: OtelMetricsHooks) {
    let _ = METRICS_HOOKS.set(hooks);
}

#[inline]
pub(crate) fn increment_logs_collected_by_date(count: u64, date: &str, tenant_id: &str) {
    if let Some(hooks) = METRICS_HOOKS.get() {
        (hooks.on_logs)(count, date, tenant_id);
    }
}

#[inline]
pub(crate) fn increment_metrics_collected_by_date(count: u64, date: &str, tenant_id: &str) {
    if let Some(hooks) = METRICS_HOOKS.get() {
        (hooks.on_metrics)(count, date, tenant_id);
    }
}

#[inline]
pub(crate) fn increment_traces_collected_by_date(count: u64, date: &str, tenant_id: &str) {
    if let Some(hooks) = METRICS_HOOKS.get() {
        (hooks.on_traces)(count, date, tenant_id);
    }
}
