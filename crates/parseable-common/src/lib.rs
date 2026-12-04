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

//! Shared domain primitives, constants, and time utilities used across
//! Parseable workspace crates.

use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

pub mod time;

/// Error returned when a stream is not known to this node.
#[derive(Debug, thiserror::Error)]
#[error("Stream not found: {0}")]
pub struct StreamNotFound(pub String);

/// Error returned when a tenant is not known to this node.
#[derive(Debug, thiserror::Error)]
#[error("Tenant not found: {0}")]
pub struct TenantNotFound(pub String);

/// Panic message for poisoned sync locks.
pub const LOCK_EXPECT: &str = "Thread shouldn't panic while holding a lock";

/// Default tenant identifier when multi-tenancy headers are not supplied.
pub const DEFAULT_TENANT: &str = "DEFAULT_TENANT";

/// HTTP/Kafka header name carrying the Parseable tenant identifier.
pub const TENANT_ID_HEADER: &str = "x-p-tenant";

/// Validates a tenant identifier against `^[a-zA-Z0-9][a-zA-Z0-9_-]{0,35}$`
/// and rejects the reserved [`DEFAULT_TENANT`] sentinel.
pub fn validate_tenant_id(tenant_id: &str) -> Result<(), String> {
    let bytes = tenant_id.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 36
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err("tenant ID should follow regex- ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,35}$".into());
    }
    if tenant_id == DEFAULT_TENANT {
        return Err(format!("tenant ID can't be {DEFAULT_TENANT}"));
    }
    Ok(())
}

/// Default Parseable timestamp column name.
pub const DEFAULT_TIMESTAMP_KEY: &str = "p_timestamp";

/// Describes the duration at the end of which in-memory buffers are flushed,
/// Arrow files are "finished", and compacted into Parquet files.
pub const LOCAL_SYNC_INTERVAL: Duration = Duration::from_secs(60);

/// Duration (in minutes) used to configure object-store prefix generation.
pub const OBJECT_STORE_DATA_GRANULARITY: u32 = LOCAL_SYNC_INTERVAL.as_secs() as u32 / 60;

/// Describes the duration at the end of which Parquets are pushed into object store.
pub const STORAGE_UPLOAD_INTERVAL: Duration = Duration::from_secs(30);

/// In order to support backward compatibility with streams created before v1.6.4,
/// we consider past versions of stream schema to be v0. Streams created with
/// v1.6.4+ are v1.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[non_exhaustive]
#[serde(rename_all = "lowercase")]
pub enum SchemaVersion {
    #[default]
    V0,
    /// Applies generic JSON flattening, ignores null data, handles all numbers as
    /// float64 and uses the timestamp type to store compatible time information.
    V1,
}

/// Source of the logs, used to perform special processing for certain sources
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum LogSource {
    // AWS Kinesis sends logs in the format of a json array
    #[serde(rename = "kinesis")]
    Kinesis,
    // OpenTelemetry sends logs according to the specification as explained here
    // https://github.com/open-telemetry/opentelemetry-proto/tree/v1.0.0/opentelemetry/proto/logs/v1
    #[serde(rename = "otel-logs")]
    OtelLogs,
    // OpenTelemetry sends traces according to the specification as explained here
    // https://github.com/open-telemetry/opentelemetry-proto/blob/v1.0.0/opentelemetry/proto/trace/v1/trace.proto
    #[serde(rename = "otel-metrics")]
    OtelMetrics,
    // OpenTelemetry sends traces according to the specification as explained here
    // https://github.com/open-telemetry/opentelemetry-proto/tree/v1.0.0/opentelemetry/proto/metrics/v1
    #[serde(rename = "otel-traces")]
    OtelTraces,
    // Internal Stream format
    #[serde(rename = "pmeta")]
    Pmeta,
    #[default]
    #[serde(rename = "json")]
    // Json object or array
    Json,
    // Custom Log Sources e.g. "syslog"
    #[serde(untagged)]
    Custom(String),
}

impl From<&str> for LogSource {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "kinesis" => LogSource::Kinesis,
            "otel-logs" => LogSource::OtelLogs,
            "otel-metrics" => LogSource::OtelMetrics,
            "otel-traces" => LogSource::OtelTraces,
            "pmeta" => LogSource::Pmeta,
            "" | "json" => LogSource::Json,
            custom => LogSource::Custom(custom.to_owned()),
        }
    }
}

impl fmt::Display for LogSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LogSource::Kinesis => "kinesis",
            LogSource::OtelLogs => "otel-logs",
            LogSource::OtelMetrics => "otel-metrics",
            LogSource::OtelTraces => "otel-traces",
            LogSource::Json => "json",
            LogSource::Pmeta => "pmeta",
            LogSource::Custom(custom) => custom,
        })
    }
}

/// Telemetry signal type associated with a stream.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryType {
    #[default]
    Logs,
    Metrics,
    Traces,
    Events,
}

impl From<&str> for TelemetryType {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "logs" => TelemetryType::Logs,
            "metrics" => TelemetryType::Metrics,
            "traces" => TelemetryType::Traces,
            "events" => TelemetryType::Events,
            _ => TelemetryType::Logs,
        }
    }
}

impl fmt::Display for TelemetryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TelemetryType::Logs => "logs",
            TelemetryType::Metrics => "metrics",
            TelemetryType::Traces => "traces",
            TelemetryType::Events => "events",
        })
    }
}

/// Whether a stream is created by a user or maintained internally by Parseable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamType {
    #[default]
    UserDefined,
    Internal,
}

impl std::str::FromStr for StreamType {
    type Err = String;

    fn from_str(stream_type: &str) -> Result<Self, Self::Err> {
        match stream_type {
            "UserDefined" => Ok(Self::UserDefined),
            "Internal" => Ok(Self::Internal),
            t => Err(format!("Unexpected stream type: {t}")),
        }
    }
}

#[allow(
    clippy::fallible_impl_from,
    reason = "legacy public API kept for downstream compatibility; prefer FromStr"
)]
impl From<&str> for StreamType {
    fn from(stream_type: &str) -> Self {
        stream_type.parse().unwrap_or_else(|e| panic!("{e}"))
    }
}

impl fmt::Display for StreamType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamType::UserDefined => write!(f, "UserDefined"),
            StreamType::Internal => write!(f, "Internal"),
        }
    }
}

/// Disk capacity snapshot for a filesystem mount point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUtil {
    pub total_space: u64,
    pub available_space: u64,
    pub used_space: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_tenant_id_accepts_valid_and_rejects_invalid() {
        assert!(validate_tenant_id("a").is_ok());
        assert!(validate_tenant_id("tenant_01-prod").is_ok());
        assert!(validate_tenant_id(&"a".repeat(36)).is_ok());

        assert!(validate_tenant_id("").is_err());
        assert!(validate_tenant_id("-bad").is_err());
        assert!(validate_tenant_id("_bad").is_err());
        assert!(validate_tenant_id("bad.tenant").is_err());
        assert!(validate_tenant_id(&"a".repeat(37)).is_err());
        assert!(validate_tenant_id(DEFAULT_TENANT).is_err());
    }
}
