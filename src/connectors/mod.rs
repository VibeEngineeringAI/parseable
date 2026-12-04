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

use actix_web_prometheus::PrometheusMetrics;
use common::shutdown::Shutdown;
use kafka::processor::ParseableSinkProcessor;
use tracing::{info, warn};

use crate::{option::Mode, parseable::PARSEABLE};

pub use parseable_connectors::common;

pub mod kafka {
    pub use parseable_connectors::kafka::*;

    pub mod processor;
}

pub async fn init(prometheus: &PrometheusMetrics) -> anyhow::Result<()> {
    if matches!(PARSEABLE.options.mode, Mode::Ingest | Mode::All) {
        match PARSEABLE.kafka_config.validate() {
            Err(e) => {
                // A misconfigured connector must abort startup loudly rather
                // than silently skipping ingestion. Only a completely absent
                // Kafka configuration is allowed to pass through.
                let kafka_configured = PARSEABLE.kafka_config.bootstrap_servers.is_some()
                    || std::env::vars().any(|(key, _)| key.starts_with("P_KAFKA_"));
                if kafka_configured {
                    anyhow::bail!("Kafka connector configuration invalid: {e}");
                }
                warn!("Kafka connector not configured, skipping. ({e})");
            }
            Ok(_) => {
                let config = PARSEABLE.kafka_config.clone();
                let multi_tenant = PARSEABLE.options.is_multi_tenant();
                let shutdown_handle = Shutdown::default();
                let registry = prometheus.registry.clone();
                let processor = ParseableSinkProcessor;

                tokio::spawn({
                    let shutdown_handle = shutdown_handle.clone();
                    async move {
                        shutdown_handle.signal_listener().await;
                        info!("Connector received shutdown signal!");
                    }
                });

                parseable_connectors::kafka::run_sink(
                    config,
                    multi_tenant,
                    registry,
                    processor,
                    shutdown_handle,
                )
                .await?;
            }
        }
    }

    Ok(())
}
