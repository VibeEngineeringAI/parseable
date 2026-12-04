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

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rdkafka::consumer::{CommitMode, Consumer};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, error, warn};

use crate::common::{processor::Processor, shutdown::Shutdown};

use super::partition_stream::{PARTITION_BYTES, QueuePermit, QueuedRecord};
use super::{ConsumerRecord, StreamConsumer, TopicPartition, config::BufferConfig};

// Keep the byte reservation with the data. A Rayon job can outlive the async
// worker on revocation, and must hold its permits until its records are dropped.
pub struct PartitionBatch {
    records: Vec<ConsumerRecord>,
    _bytes: QueuePermit,
}

impl PartitionBatch {
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(records: Vec<ConsumerRecord>) -> Self {
        Self {
            records,
            _bytes: QueuePermit::test_permit(1),
        }
    }
}

#[derive(Clone)]
pub struct BatchAttempt {
    batch: Arc<PartitionBatch>,
    retrying: bool,
}

impl BatchAttempt {
    pub fn records(&self) -> &[ConsumerRecord] {
        &self.batch.records
    }

    pub fn is_retrying(&self) -> bool {
        self.retrying
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(records: Vec<ConsumerRecord>, retrying: bool) -> Self {
        Self {
            batch: Arc::new(PartitionBatch::for_test(records)),
            retrying,
        }
    }
}

#[derive(Clone)]
pub struct StreamWorker<P>
where
    P: Processor<BatchAttempt, ()>,
{
    processor: Arc<P>,
    consumer: Arc<StreamConsumer>,
    buffer_config: BufferConfig,
    shutdown: Shutdown,
}

impl<P> StreamWorker<P>
where
    P: Processor<BatchAttempt, ()> + Send + Sync + 'static,
{
    pub fn new(processor: Arc<P>, consumer: Arc<StreamConsumer>, shutdown: Shutdown) -> Self {
        let buffer_config = consumer
            .context()
            .config()
            .consumer()
            .expect("Consumer config is missing")
            .buffer_config();

        Self {
            processor,
            consumer,
            buffer_config,
            shutdown,
        }
    }

    pub async fn process_partition(
        &self,
        tp: TopicPartition,
        record_stream: UnboundedReceiverStream<QueuedRecord>,
    ) -> anyhow::Result<()> {
        let chunked_stream = partition_chunks(record_stream, &self.buffer_config);
        run_partition_chunks(
            self.processor.as_ref(),
            tp,
            &self.shutdown,
            chunked_stream,
            |tpl| {
                // Synchronous commits avoid librdkafka's asynchronous commit race.
                if let Err(e) = self.consumer.commit(tpl, CommitMode::Sync) {
                    error!(error = %e, "Failed to commit offsets for {:?}", tpl);
                } else {
                    debug!("Committed offsets for {:?}", tpl);
                }
            },
        )
        .await?;

        self.processor.post_stream().await?;

        Ok(())
    }
}

/// Eight chunks allow useful processing overlap while bounding memory and CPU
/// work per partition. Ordered buffering holds commits behind earlier chunks.
const MAX_IN_FLIGHT_CHUNKS_PER_PARTITION: usize = 8;

pub fn chunk_needs_stream(records: &[ConsumerRecord]) -> bool {
    records.iter().any(|record| record.payload.is_some())
}

/// Flush by bytes as well as count and time. Otherwise a worker holding the
/// partition's permits could wait the full batch timeout for the next record.
fn partition_chunks(
    receiver: UnboundedReceiverStream<QueuedRecord>,
    config: &BufferConfig,
) -> impl futures_util::Stream<Item = PartitionBatch> {
    let max_records = config.buffer_size;
    let timeout = config.buffer_timeout;
    futures_util::stream::unfold(receiver, move |mut receiver| async move {
        let first = receiver.next().await?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut records = vec![first.record];
        let mut bytes = first.permit;
        while records.len() < max_records && bytes.bytes() < PARTITION_BYTES / 4 {
            let Ok(Some(next)) = tokio::time::timeout_at(deadline, receiver.next()).await else {
                break;
            };
            records.push(next.record);
            bytes.merge(next.permit);
        }
        Some((
            PartitionBatch {
                records,
                _bytes: bytes,
            },
            receiver,
        ))
    })
}

/// Process chunks concurrently, yielding commit offsets in partition input order.
async fn run_partition_chunks<P, S>(
    processor: &P,
    tp: TopicPartition,
    shutdown: &Shutdown,
    chunks: S,
    mut commit: impl FnMut(&rdkafka::TopicPartitionList),
) -> anyhow::Result<()>
where
    P: Processor<BatchAttempt, ()>,
    S: futures_util::Stream<Item = PartitionBatch>,
{
    let completed = chunks
        .map(|batch| {
            let tp = &tp;
            async move {
                let Some(last) = batch.records.iter().max_by_key(|r| r.offset) else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let tpl = last.offset_to_commit()?;
                let mut attempt = BatchAttempt {
                    batch: Arc::new(batch),
                    retrying: false,
                };
                let mut delay = Duration::from_secs(1);
                while let Err(err) = processor.process(attempt.clone()).await {
                    if processor.is_permanent_error(&err) {
                        error!(
                            ?tp,
                            offsets = ?tpl,
                            %err,
                            "Skipping Kafka chunk after permanent validation/schema error"
                        );
                        break;
                    }
                    attempt.retrying = true;
                    warn!(
                        ?tp,
                        offsets = ?tpl,
                        %err,
                        ?delay,
                        "Kafka staging failed; retrying chunk before committing"
                    );
                    tokio::select! {
                        _ = shutdown.recv() => return Err(err),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
                Ok(Some(tpl))
            }
        })
        .buffered(MAX_IN_FLIGHT_CHUNKS_PER_PARTITION);
    futures_util::pin_mut!(completed);
    while let Some(result) = completed.next().await {
        if let Some(tpl) = result? {
            commit(&tpl);
        }
    }
    Ok(())
}

/// Test-only entry point for driving [`run_partition_chunks`] with synthetic
/// [`PartitionBatch`] streams.
#[cfg(any(test, feature = "test-support"))]
pub async fn process_partition_chunks<P, S>(
    processor: &P,
    tp: TopicPartition,
    shutdown: &Shutdown,
    chunks: S,
    commit: impl FnMut(&rdkafka::TopicPartitionList),
) -> anyhow::Result<()>
where
    P: Processor<BatchAttempt, ()>,
    S: futures_util::Stream<Item = PartitionBatch>,
{
    run_partition_chunks(processor, tp, shutdown, chunks, commit).await
}

#[cfg(test)]
mod offset_marker_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    fn marker(offset: i64) -> ConsumerRecord {
        ConsumerRecord::new(None, None, "rejected".into(), 2, offset, Some(123), None)
    }

    fn batch(records: Vec<ConsumerRecord>) -> PartitionBatch {
        PartitionBatch::for_test(records)
    }

    fn committed_offset(tpl: &rdkafka::TopicPartitionList) -> i64 {
        assert_eq!(tpl.count(), 1);
        let entry = tpl.find_partition("rejected", 2).unwrap();
        match entry.offset() {
            rdkafka::Offset::Offset(offset) => offset,
            other => panic!("unexpected offset: {other:?}"),
        }
    }

    #[tokio::test]
    async fn all_rejected_partition_commits_next_offset() {
        let shutdown = Shutdown::default();
        let mut commits = Vec::new();
        process_partition_chunks(
            &GatedProcessor {
                release: Mutex::new(None),
                processed: Mutex::new(Vec::new()),
            },
            TopicPartition::new("rejected".into(), 2),
            &shutdown,
            futures_util::stream::iter([vec![marker(10), marker(11)], vec![marker(12)]]).map(batch),
            |tpl| commits.push(committed_offset(tpl)),
        )
        .await
        .unwrap();
        assert_eq!(commits, [12, 13]);
    }

    struct FailFirst(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl Processor<BatchAttempt, ()> for FailFirst {
        async fn process(&self, attempt: BatchAttempt) -> anyhow::Result<()> {
            let records = attempt.records();
            if records[0].offset == 10 && self.0.swap(false, std::sync::atomic::Ordering::Relaxed) {
                anyhow::bail!("staging unavailable");
            }
            Ok(())
        }

        fn is_permanent_error(&self, _err: &anyhow::Error) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn retryable_error_holds_later_commits_until_recovery() {
        let processor = FailFirst(true.into());
        let shutdown = Shutdown::default();
        let commits = Mutex::new(Vec::new());
        let processing = process_partition_chunks(
            &processor,
            TopicPartition::new("rejected".into(), 2),
            &shutdown,
            futures_util::stream::iter([batch(vec![marker(10)]), batch(vec![marker(11)])]),
            |tpl| commits.lock().unwrap().push(committed_offset(tpl)),
        );
        tokio::pin!(processing);
        assert!(futures_util::poll!(&mut processing).is_pending());
        assert!(commits.lock().unwrap().is_empty());
        processing.await.unwrap();
        assert_eq!(*commits.lock().unwrap(), [11, 12]);
    }

    #[tokio::test]
    async fn shutdown_leaves_failed_and_later_offsets_uncommitted() {
        let processor = FailFirst(true.into());
        let shutdown = Shutdown::default();
        shutdown.start();
        let result = process_partition_chunks(
            &processor,
            TopicPartition::new("rejected".into(), 2),
            &shutdown,
            futures_util::stream::iter([batch(vec![marker(10)]), batch(vec![marker(11)])]),
            |_| panic!("failed chunk or later offsets committed"),
        )
        .await;
        assert!(result.is_err());
    }

    struct GatedProcessor {
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        processed: Mutex<Vec<i64>>,
    }

    #[async_trait]
    impl Processor<BatchAttempt, ()> for GatedProcessor {
        async fn process(&self, attempt: BatchAttempt) -> anyhow::Result<()> {
            let records = attempt.records();
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                release.await?;
            }
            self.processed.lock().unwrap().extend(
                records
                    .iter()
                    .filter(|r| r.payload.is_some())
                    .map(|r| r.offset),
            );
            Ok(())
        }

        fn is_permanent_error(&self, _err: &anyhow::Error) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn rejected_tail_waits_for_accepted_records_before_commit() {
        let (release, wait) = tokio::sync::oneshot::channel();
        let processor = GatedProcessor {
            release: Mutex::new(Some(wait)),
            processed: Mutex::new(Vec::new()),
        };
        let mut accepted = marker(10);
        accepted.payload = Some(br#"{"value":1}"#.to_vec());
        let commits = Mutex::new(Vec::new());
        let shutdown = Shutdown::default();
        let processing = process_partition_chunks(
            &processor,
            TopicPartition::new("rejected".into(), 2),
            &shutdown,
            futures_util::stream::iter([vec![accepted, marker(11)], vec![marker(12), marker(13)]])
                .map(batch),
            |tpl| {
                assert_eq!(*processor.processed.lock().unwrap(), [10]);
                commits.lock().unwrap().push(committed_offset(tpl));
            },
        );
        tokio::pin!(processing);
        assert!(futures_util::poll!(&mut processing).is_pending());
        assert!(commits.lock().unwrap().is_empty());
        release.send(()).unwrap();
        processing.await.unwrap();
        assert_eq!(*commits.lock().unwrap(), [12, 14]);
    }

    #[test]
    fn chunk_needs_stream_only_for_payload_records() {
        assert!(!chunk_needs_stream(&[]));
        assert!(!chunk_needs_stream(&[marker(1), marker(2)]));
        let mut accepted = marker(3);
        accepted.payload = Some(b"{}".to_vec());
        assert!(chunk_needs_stream(&[marker(2), accepted]));
    }

    struct OverlapProcessor {
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        started: Mutex<Vec<i64>>,
    }

    #[async_trait]
    impl Processor<BatchAttempt, ()> for OverlapProcessor {
        async fn process(&self, attempt: BatchAttempt) -> anyhow::Result<()> {
            let records = attempt.records();
            let offset = records[0].offset;
            self.started.lock().unwrap().push(offset);
            if offset == 10 {
                let wait = self.release.lock().unwrap().take().unwrap();
                wait.await?;
            }
            Ok(())
        }

        fn is_permanent_error(&self, _err: &anyhow::Error) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn later_chunk_starts_while_earlier_chunk_blocks_commits() {
        let (release, wait) = tokio::sync::oneshot::channel();
        let processor = OverlapProcessor {
            release: Mutex::new(Some(wait)),
            started: Mutex::new(Vec::new()),
        };
        let commits = Mutex::new(Vec::new());
        let shutdown = Shutdown::default();
        let processing = process_partition_chunks(
            &processor,
            TopicPartition::new("rejected".into(), 2),
            &shutdown,
            futures_util::stream::iter([vec![marker(10)], vec![marker(11)]]).map(batch),
            |tpl| commits.lock().unwrap().push(committed_offset(tpl)),
        );
        tokio::pin!(processing);
        assert!(futures_util::poll!(&mut processing).is_pending());
        assert_eq!(*processor.started.lock().unwrap(), [10, 11]);
        assert!(commits.lock().unwrap().is_empty());
        release.send(()).unwrap();
        processing.await.unwrap();
        assert_eq!(*commits.lock().unwrap(), [11, 12]);
    }
}
