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

use crate::common::{processor::Processor, shutdown::Shutdown};
use crate::kafka::config::{KafkaConfig, OAuthProvider, SaslMechanism};
use aws_config::default_provider::region::DefaultRegionChain;
use aws_msk_iam_sasl_signer::generate_auth_token;
use aws_types::region::Region;
use parseable_common::TENANT_ID_HEADER;
use rdkafka::client::OAuthToken;
use rdkafka::consumer::{ConsumerContext, Rebalance};
use rdkafka::error::KafkaResult;
use rdkafka::message::BorrowedMessage;
use rdkafka::producer::ProducerContext;
use rdkafka::topic_partition_list::TopicPartitionListElem;
use rdkafka::{ClientContext, Message, Offset, Statistics};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;
use tracing::{error, info, warn};

pub mod config;
pub mod consumer;
pub mod metrics;
mod partition_stream;
pub mod rebalance_listener;
pub mod sink;
pub mod state;
pub mod worker;

pub async fn run_sink<P>(
    config: KafkaConfig,
    multi_tenant: bool,
    registry: prometheus::Registry,
    processor: P,
    shutdown: Shutdown,
) -> anyhow::Result<()>
where
    P: Processor<worker::BatchAttempt, ()> + Send + Sync + 'static,
{
    info!("Initializing KafkaSink connector...");

    let kafka_config = Arc::new(config);
    let (kafka_context, rebalance_rx) = KafkaContext::new(kafka_config);

    //TODO: fetch topics metadata from kafka then give dynamic value to StreamState
    let stream_state = Arc::new(tokio::sync::RwLock::new(state::StreamState::new(60)));
    let rebalance_listener = rebalance_listener::RebalanceListener::new(
        rebalance_rx,
        Arc::clone(&stream_state),
        shutdown.clone(),
    );

    let kafka_streams =
        consumer::KafkaStreams::init(kafka_context, stream_state, shutdown.clone(), multi_tenant)?;

    registry.register(Box::new(metrics::TENANT_MISMATCH_DROPPED.clone()))?;
    let stats = kafka_streams.statistics();
    registry.register(Box::new(metrics::KafkaMetricsCollector::new(stats)?))?;

    let kafka_parseable_sink_connector = sink::KafkaSinkConnector::new(kafka_streams, processor);

    rebalance_listener.start();
    kafka_parseable_sink_connector.run().await?;

    Ok(())
}
#[allow(dead_code)]
type BaseConsumer = rdkafka::consumer::BaseConsumer<KafkaContext>;
#[allow(dead_code)]
type FutureProducer = rdkafka::producer::FutureProducer<KafkaContext>;
type StreamConsumer = rdkafka::consumer::StreamConsumer<KafkaContext>;

/// Principal name reported to librdkafka for MSK IAM tokens. MSK does not
/// consume it, but librdkafka requires a non-empty value.
const MSK_OAUTH_PRINCIPAL: &str = "parseable";

/// Upper bound on a single MSK IAM token generation, covering the AWS
/// credential chain resolution (which may involve IMDS/STS round-trips).
const MSK_TOKEN_GENERATION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct KafkaContext {
    config: Arc<KafkaConfig>,
    statistics: Arc<RwLock<Statistics>>,
    rebalance_tx: mpsc::Sender<RebalanceEvent>,
    /// AWS region for MSK IAM token signing, resolved once on first use.
    /// Resolution can involve the AWS SDK default region chain (profile
    /// files, IMDS), so the result is cached for subsequent token refreshes.
    msk_region: Arc<OnceLock<Region>>,
}

impl KafkaContext {
    pub fn new(config: Arc<KafkaConfig>) -> (Self, Receiver<RebalanceEvent>) {
        let (rebalance_tx, rebalance_rx) = mpsc::channel(10);
        let statistics = Arc::new(RwLock::new(Statistics::default()));
        (
            Self {
                config,
                statistics,
                rebalance_tx,
                msk_region: Arc::new(OnceLock::new()),
            },
            rebalance_rx,
        )
    }

    pub fn notify(&self, rebalance_event: RebalanceEvent) {
        let rebalance_sender = self.rebalance_tx.clone();
        std::thread::spawn(move || {
            info!("Sending RebalanceEvent to listener...");
            if let Err(e) = rebalance_sender.blocking_send(rebalance_event) {
                warn!("Rebalance event receiver is closed! {:?}", e);
            } else {
                info!("RebalanceEvent sent successfully!");
            }
        });
    }

    pub fn config(&self) -> Arc<KafkaConfig> {
        Arc::clone(&self.config)
    }
}

#[derive(Debug, Clone)]
pub enum RebalanceEvent {
    Assign(TopicPartitionList),
    Revoke(TopicPartitionList, std::sync::mpsc::Sender<()>),
}

impl RebalanceEvent {
    pub fn get_assignment(&self) -> &TopicPartitionList {
        match self {
            RebalanceEvent::Assign(tpl) => tpl,
            RebalanceEvent::Revoke(tpl, _) => tpl,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct TopicPartition {
    pub topic: String,
    pub partition: i32,
}

impl TopicPartition {
    pub const fn new(topic: String, partition: i32) -> Self {
        Self { topic, partition }
    }

    pub fn from_kafka_msg(msg: &BorrowedMessage) -> Self {
        Self::new(msg.topic().to_owned(), msg.partition())
    }

    pub fn from_tp_elem(elem: &TopicPartitionListElem<'_>) -> Self {
        Self::new(elem.topic().to_owned(), elem.partition())
    }
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct TopicPartitionList {
    pub tpl: Vec<TopicPartition>,
}

impl TopicPartitionList {
    pub const fn new(tpl: Vec<TopicPartition>) -> Self {
        Self { tpl }
    }

    pub fn from_rdkafka_tpl(tpl: &rdkafka::topic_partition_list::TopicPartitionList) -> Self {
        let elements = tpl.elements();
        let mut tp_vec = Vec::with_capacity(elements.len());
        for ref element in elements {
            let tp = TopicPartition::from_tp_elem(element);
            tp_vec.push(tp);
        }
        Self::new(tp_vec)
    }

    pub fn is_empty(&self) -> bool {
        self.tpl.is_empty()
    }
}

#[derive(Debug, Hash, Eq, PartialEq)]
pub struct ConsumerRecord {
    pub payload: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
    pub timestamp: Option<i64>,
    /// Destination resolved exclusively from trusted consumer configuration.
    pub tenant_id: Option<String>,
}

impl ConsumerRecord {
    pub const fn new(
        payload: Option<Vec<u8>>,
        key: Option<Vec<u8>>,
        topic: String,
        partition: i32,
        offset: i64,
        timestamp: Option<i64>,
        tenant_id: Option<String>,
    ) -> Self {
        Self {
            payload,
            key,
            topic,
            partition,
            offset,
            timestamp,
            tenant_id,
        }
    }

    pub fn from_message<M: Message>(
        msg: M,
        configured_tenant: Option<&str>,
        multi_tenant: bool,
    ) -> Self {
        let tenant_id = tenant_for_ingestion(
            multi_tenant,
            configured_tenant,
            tenant_header_values(msg.headers()),
            &metrics::TENANT_MISMATCH_DROPPED,
        );

        if tenant_id.is_none() {
            warn_tenant_mismatch(msg.topic(), msg.partition(), configured_tenant.is_some());
        }

        // Rejected records retain their position in the partition queue, but
        // never retain producer payloads or keys. Tombstones use the same shape.
        let accepted = tenant_id.is_some();
        Self {
            key: accepted.then(|| msg.key().map(|k| k.to_vec())).flatten(),
            payload: accepted
                .then(|| msg.payload().map(|p| p.to_vec()))
                .flatten(),
            topic: msg.topic().to_owned(),
            partition: msg.partition(),
            offset: msg.offset(),
            timestamp: msg.timestamp().to_millis(),
            tenant_id: tenant_id.unwrap_or_else(|| configured_tenant.map(str::to_owned)),
        }
    }

    pub fn key_str(&self) -> String {
        self.key.clone().map_or_else(
            || String::from("null"),
            |k| String::from_utf8_lossy(k.as_ref()).to_string(),
        )
    }

    pub fn offset_to_commit(&self) -> KafkaResult<rdkafka::TopicPartitionList> {
        let mut offset_to_commit = rdkafka::TopicPartitionList::new();
        offset_to_commit.add_partition_offset(
            &self.topic,
            self.partition,
            Offset::Offset(self.offset + 1),
        )?;
        Ok(offset_to_commit)
    }
}

/// Extract only exact tenant-header keys, preserving null values for rejection.
fn tenant_header_values<H: rdkafka::message::Headers + ?Sized>(
    headers: Option<&H>,
) -> impl Iterator<Item = Option<&[u8]>> + '_ {
    headers
        .into_iter()
        .flat_map(|headers| (0..headers.count()).map(move |index| headers.get(index)))
        .filter(|header| header.key == TENANT_ID_HEADER)
        .map(|header| header.value)
}

/// Headers are assertions only: every supplied value must match the trusted
/// consumer tenant. Reject null, invalid UTF-8, and conflicting duplicate values.
/// Single-tenant mode ignores all headers. In multi-tenant mode, without
/// configuration only headerless records use the existing default destination.
fn resolve_tenant<'a>(
    multi_tenant: bool,
    configured: Option<&str>,
    mut headers: impl Iterator<Item = Option<&'a [u8]>>,
) -> Result<Option<String>, ()> {
    if !multi_tenant {
        return Ok(None);
    }
    if headers.any(|value| match (configured, value) {
        (Some(tenant), Some(value)) => tenant.as_bytes() != value,
        _ => true,
    }) {
        return Err(());
    }
    Ok(configured.map(str::to_owned))
}

fn tenant_for_ingestion<'a>(
    multi_tenant: bool,
    configured: Option<&str>,
    headers: impl Iterator<Item = Option<&'a [u8]>>,
    dropped: &prometheus::IntCounter,
) -> Option<Option<String>> {
    match resolve_tenant(multi_tenant, configured, headers) {
        Ok(tenant) => Some(tenant),
        Err(()) => {
            dropped.inc();
            None
        }
    }
}

/// A monotonic, process-wide warning window. The counter remains unlabeled;
/// each warning identifies the topic/partition of the drop that opens a window.
#[derive(Default)]
struct TenantDropWarnings {
    last_warning: Option<std::time::Instant>,
    dropped: u64,
}

impl TenantDropWarnings {
    fn record_drop(&mut self, now: std::time::Instant) -> Option<u64> {
        self.dropped = self.dropped.saturating_add(1);
        if self
            .last_warning
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_warning = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }
}

fn warn_tenant_mismatch(topic: &str, partition: i32, tenant_configured: bool) {
    static WARNINGS: std::sync::Mutex<TenantDropWarnings> =
        std::sync::Mutex::new(TenantDropWarnings {
            last_warning: None,
            dropped: 0,
        });
    let mut warnings = WARNINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(dropped) = warnings.record_drop(std::time::Instant::now()) {
        warn!(
            topic,
            partition,
            dropped,
            tenant_configured,
            "Dropping Kafka records with rejected x-p-tenant headers; drops since previous warning across all partitions; see parseable_kafka_tenant_mismatch_dropped_total"
        );
    }
}

impl ConsumerContext for KafkaContext {
    fn pre_rebalance(
        &self,
        _base_consumer: &rdkafka::consumer::BaseConsumer<Self>,
        rebalance: &Rebalance<'_>,
    ) {
        info!("Running pre-rebalance with {:?}", rebalance);
        match rebalance {
            Rebalance::Revoke(tpl) => {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "one completion signal; RebalanceEvent::Revoke carries an mpsc::Sender"
                )]
                let (pq_waiter_tx, pq_waiter_rx) = std::sync::mpsc::channel();

                let tpl = TopicPartitionList::from_rdkafka_tpl(tpl);
                self.notify(RebalanceEvent::Revoke(tpl, pq_waiter_tx));

                if pq_waiter_rx.recv().is_err() {
                    warn!("Queue termination sender dropped");
                }
                info!("Rebalance Revoke started");
            }
            Rebalance::Assign(tpl) => {
                let tpl = TopicPartitionList::from_rdkafka_tpl(tpl);
                self.notify(RebalanceEvent::Assign(tpl));
            }

            Rebalance::Error(err) => error!("Error occurred during rebalance {:?}", err),
        };
    }

    fn post_rebalance(
        &self,
        _base_consumer: &rdkafka::consumer::BaseConsumer<Self>,
        rebalance: &Rebalance<'_>,
    ) {
        info!("Running post-rebalance with {:?}", rebalance);
    }
}

impl ProducerContext for KafkaContext {
    type DeliveryOpaque = ();
    fn delivery(
        &self,
        _delivery_result: &rdkafka::message::DeliveryResult<'_>,
        _delivery_opaque: Self::DeliveryOpaque,
    ) {
    }
}

impl ClientContext for KafkaContext {
    // Handles application-managed OAuth refresh events for AWS MSK. When the
    // OIDC method is configured, librdkafka uses its own background token
    // refresh handler instead and does not enqueue these events.
    const ENABLE_REFRESH_OAUTH_TOKEN: bool = true;

    fn stats(&self, new_stats: Statistics) {
        match self.statistics.write() {
            Ok(mut stats) => {
                *stats = new_stats;
            }
            Err(e) => {
                error!("Cannot write to kafka statistics from RwLock. Error: {}", e)
            }
        };
    }

    /// Generates a SASL/OAUTHBEARER token for AWS MSK IAM authentication.
    ///
    /// librdkafka calls this synchronously whenever it needs a new token
    /// (initially and before expiry). The invocation can happen on a thread
    /// that is already executing inside a Tokio runtime — the consumer poll
    /// loop drives these events from within `block_on` — where nesting
    /// `Handle::block_on` panics. The async signer therefore runs on a
    /// dedicated short-lived thread with its own single-use runtime: safe from
    /// any calling thread, and at one refresh per ~15 minutes the overhead is
    /// negligible.
    fn generate_oauth_token(
        &self,
        _oauthbearer_config: Option<&str>,
    ) -> Result<OAuthToken, Box<dyn Error>> {
        let Some(security) = self.config.security() else {
            return Err("Kafka security configuration is missing".into());
        };

        // The application-managed callback is only used by the AWS MSK provider.
        // OIDC providers, including Google Managed Kafka's local auth server,
        // are refreshed by librdkafka's built-in OIDC handler.
        if !matches!(security.sasl_mechanism, Some(SaslMechanism::OAuthBearer))
            || !matches!(
                security.resolved_oauth_provider(),
                Some(OAuthProvider::AwsMsk)
            )
        {
            return Err(
                "Application-managed OAuth token generation is only supported for the aws-msk provider"
                    .into(),
            );
        }

        let explicit_region = security.resolved_aws_region().map(Region::new);
        let cached_region = Arc::clone(&self.msk_region);

        // The signer thread sends exactly one result, so one slot never blocks it.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("msk-iam-token".to_string())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to build MSK IAM signer runtime: {e}"))
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            let region = match cached_region.get() {
                                Some(region) => region.clone(),
                                None => {
                                    let region = match explicit_region {
                                        Some(region) => region,
                                        // Fall back to the AWS SDK default region
                                        // chain (profile files, IMDS) — the same
                                        // sources that supply the credentials.
                                        None => DefaultRegionChain::builder()
                                            .build()
                                            .region()
                                            .await
                                            .ok_or_else(|| {
                                                "Unable to resolve an AWS region for MSK IAM; set --aws-region or AWS_REGION"
                                                    .to_string()
                                            })?,
                                    };
                                    cached_region.get_or_init(|| region).clone()
                                }
                            };

                            info!("Generating AWS MSK IAM OAuth token for region {region}");

                            generate_auth_token(region).await.map_err(|e| {
                                format!("Failed to generate AWS MSK IAM auth token: {e}")
                            })
                        })
                    });
                // The receiver is dropped if the caller timed out; nothing to do.
                let _ = tx.send(result);
            })
            .map_err(|e| format!("Failed to spawn MSK IAM token thread: {e}"))?;

        let (token, expiration_time_ms) = rx
            .recv_timeout(MSK_TOKEN_GENERATION_TIMEOUT)
            .map_err(|e| format!("MSK IAM token generation did not complete: {e}"))??;

        Ok(OAuthToken {
            principal_name: MSK_OAUTH_PRINCIPAL.to_string(),
            token,
            lifetime_ms: expiration_time_ms,
        })
    }
}

#[cfg(test)]
mod tenant_tests {
    use super::*;

    #[test]
    fn single_tenant_headers_are_ignored_without_drops() {
        let counter =
            prometheus::IntCounter::new("test_ignored_tenant_drops", "test drops").unwrap();
        for header in [Some(b"tenant-b".as_slice()), None, Some(b"\xff".as_slice())] {
            assert_eq!(
                tenant_for_ingestion(false, None, [header].into_iter(), &counter),
                Some(None)
            );
        }
        assert_eq!(counter.get(), 0);
    }

    #[test]
    fn multi_tenant_without_config_or_header_keeps_base_default() {
        assert_eq!(resolve_tenant(true, None, std::iter::empty()), Ok(None));
    }

    fn config_with_tenant(tenant: Option<&str>) -> KafkaConfig {
        let mut config = KafkaConfig::default();
        config.consumer.as_mut().unwrap().tenant_id = tenant.map(str::to_owned);
        config
    }

    #[test]
    fn tenant_config_requires_multi_tenancy() {
        let error = config_with_tenant(Some("tenant-a"))
            .validate_tenant_mode(false)
            .unwrap_err();
        assert!(error.to_string().contains("requires --multi-tenancy"));
    }

    #[test]
    fn unsafe_configured_tenant_ids_are_rejected() {
        for tenant in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            " a",
            "a b",
            "a\t",
            "a\n",
            "a..b",
            "-tenant",
            "tenant!",
            "abcdefghijklmnopqrstuvwxyz01234567890",
        ] {
            assert!(
                config_with_tenant(Some(tenant))
                    .validate_tenant_mode(true)
                    .is_err(),
                "accepted {tenant:?}"
            );
        }
    }

    #[test]
    fn configured_tenant_uses_server_validation_including_reserved_default() {
        let tenant = parseable_common::DEFAULT_TENANT;
        assert!(
            config_with_tenant(Some(tenant))
                .validate_tenant_mode(true)
                .is_err()
        );
    }

    #[test]
    fn valid_and_unconfigured_modes_are_allowed() {
        assert!(
            config_with_tenant(Some("tenant-a"))
                .validate_tenant_mode(true)
                .is_ok()
        );
        assert!(config_with_tenant(None).validate_tenant_mode(false).is_ok());
        assert!(config_with_tenant(None).validate_tenant_mode(true).is_ok());
    }

    #[test]
    fn mismatch_is_dropped_and_counted() {
        let counter = prometheus::IntCounter::new("test_tenant_drops", "test drops").unwrap();
        let record = tenant_for_ingestion(
            true,
            Some("tenant-a"),
            [Some(b"tenant-b".as_slice())].into_iter(),
            &counter,
        );
        assert_eq!(record, None);
        assert_eq!(counter.get(), 1);
    }

    #[test]
    fn no_config_no_header_keeps_single_tenant_default() {
        assert_eq!(resolve_tenant(false, None, std::iter::empty()), Ok(None));
    }

    #[test]
    fn configured_tenant_without_header_is_used() {
        assert_eq!(
            resolve_tenant(true, Some("tenant-a"), std::iter::empty()),
            Ok(Some("tenant-a".into()))
        );
    }

    #[test]
    fn matching_header_is_accepted() {
        assert_eq!(
            resolve_tenant(
                true,
                Some("tenant-a"),
                [Some(b"tenant-a".as_slice())].into_iter()
            ),
            Ok(Some("tenant-a".into()))
        );
    }

    #[test]
    fn unconfigured_header_cannot_select_tenant() {
        assert_eq!(
            resolve_tenant(true, None, [Some(b"tenant-b".as_slice())].into_iter()),
            Err(())
        );
    }

    #[test]
    fn duplicate_headers_cannot_hide_mismatch() {
        assert_eq!(
            resolve_tenant(
                true,
                Some("tenant-a"),
                [Some(b"tenant-b".as_slice()), Some(b"tenant-a".as_slice())].into_iter()
            ),
            Err(())
        );
    }

    #[test]
    fn null_and_invalid_headers_are_rejected() {
        for header in [None, Some(b"\xff".as_slice())] {
            assert_eq!(
                resolve_tenant(true, Some("tenant-a"), [header].into_iter()),
                Err(())
            );
        }
    }

    #[test]
    fn owned_unrelated_headers_do_not_hide_tenant_mismatch() {
        use rdkafka::message::{Header, OwnedHeaders};

        let headers = OwnedHeaders::new()
            .insert(Header {
                key: "trace-id",
                value: Some("trace"),
            })
            .insert(Header {
                key: "x-p-tenant",
                value: Some("tenant-b"),
            })
            .insert(Header {
                key: "content-type",
                value: Some("application/json"),
            });
        let counter = prometheus::IntCounter::new("test_header_drops", "test drops").unwrap();
        assert_eq!(
            tenant_for_ingestion(
                true,
                Some("tenant-a"),
                tenant_header_values(Some(&headers)),
                &counter
            ),
            None
        );
        assert_eq!(counter.get(), 1);
    }

    #[test]
    fn owned_case_variant_key_does_not_select_tenant() {
        use rdkafka::message::{Header, OwnedHeaders};

        let headers = OwnedHeaders::new().insert(Header {
            key: "X-P-Tenant",
            value: Some("tenant-b"),
        });
        let counter = prometheus::IntCounter::new("test_header_drops", "test drops").unwrap();
        assert_eq!(
            tenant_for_ingestion(
                true,
                Some("tenant-a"),
                tenant_header_values(Some(&headers)),
                &counter
            ),
            Some(Some("tenant-a".into()))
        );
        assert_eq!(counter.get(), 0);
    }

    #[test]
    fn owned_matching_tenant_header_is_accepted() {
        use rdkafka::message::{Header, OwnedHeaders};

        let headers = OwnedHeaders::new().insert(Header {
            key: "x-p-tenant",
            value: Some("tenant-a"),
        });
        let counter = prometheus::IntCounter::new("test_header_drops", "test drops").unwrap();
        assert_eq!(
            tenant_for_ingestion(
                true,
                Some("tenant-a"),
                tenant_header_values(Some(&headers)),
                &counter
            ),
            Some(Some("tenant-a".into()))
        );
        assert_eq!(counter.get(), 0);
    }

    #[test]
    fn owned_null_tenant_header_is_dropped() {
        use rdkafka::message::{Header, OwnedHeaders};

        let headers = OwnedHeaders::new().insert(Header {
            key: "x-p-tenant",
            value: None::<&str>,
        });
        let counter = prometheus::IntCounter::new("test_header_drops", "test drops").unwrap();
        assert_eq!(
            tenant_for_ingestion(
                true,
                Some("tenant-a"),
                tenant_header_values(Some(&headers)),
                &counter
            ),
            None
        );
        assert_eq!(counter.get(), 1);
    }

    #[test]
    fn absent_headers_preserve_configured_or_default_destination() {
        use rdkafka::message::OwnedHeaders;

        let counter =
            prometheus::IntCounter::new("test_absent_header_drops", "test drops").unwrap();
        for configured in [Some("tenant-a"), None] {
            assert_eq!(
                tenant_for_ingestion(
                    true,
                    configured,
                    tenant_header_values(None::<&OwnedHeaders>),
                    &counter
                ),
                Some(configured.map(str::to_owned))
            );
        }
        assert_eq!(counter.get(), 0);
    }
}

#[cfg(test)]
mod tenant_warning_tests {
    use super::*;

    #[test]
    fn tenant_drop_warnings_repeat_after_sixty_seconds_with_interval_count() {
        let now = std::time::Instant::now();
        let mut warnings = TenantDropWarnings::default();
        assert_eq!(warnings.record_drop(now), Some(1));
        assert_eq!(warnings.record_drop(now), None);
        assert_eq!(warnings.record_drop(now + Duration::from_secs(59)), None);
        assert_eq!(warnings.record_drop(now + Duration::from_secs(60)), Some(3));
        assert_eq!(warnings.record_drop(now + Duration::from_secs(119)), None);
        assert_eq!(
            warnings.record_drop(now + Duration::from_secs(120)),
            Some(2)
        );
    }
}

#[cfg(test)]
mod message_conversion_tests {
    use super::*;
    use rdkafka::message::{Header, OwnedHeaders, OwnedMessage, Timestamp};

    pub(super) fn message(tenant: &str) -> OwnedMessage {
        OwnedMessage::new(
            Some(br#"{"value":1}"#.to_vec()),
            Some(b"record-key".to_vec()),
            "trusted-topic".into(),
            Timestamp::CreateTime(123456),
            3,
            42,
            Some(OwnedHeaders::new().insert(Header {
                key: TENANT_ID_HEADER,
                value: Some(tenant),
            })),
        )
    }

    #[test]
    fn rejected_message_becomes_marker_with_trusted_tenant_and_broker_metadata() {
        let record = ConsumerRecord::from_message(message("tenant-b"), Some("tenant-a"), true);
        assert_eq!(
            record,
            ConsumerRecord::new(
                None,
                None,
                "trusted-topic".into(),
                3,
                42,
                Some(123456),
                Some("tenant-a".into()),
            )
        );
        let tpl = record.offset_to_commit().unwrap();
        assert_eq!(
            tpl.find_partition("trusted-topic", 3).unwrap().offset(),
            Offset::Offset(43)
        );
    }

    #[test]
    fn accepted_message_preserves_payload_and_key() {
        let msg = message("tenant-a");
        let record = ConsumerRecord::from_message(msg, Some("tenant-a"), true);
        assert_eq!(
            record,
            ConsumerRecord::new(
                Some(br#"{"value":1}"#.to_vec()),
                Some(b"record-key".to_vec()),
                "trusted-topic".into(),
                3,
                42,
                Some(123456),
                Some("tenant-a".into()),
            )
        );
    }
}
