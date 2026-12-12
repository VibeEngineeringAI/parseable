// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{ExecutionBudget, promql};
use std::{
    future::Future,
    io::{self, Read, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    runtime::Handle,
    sync::watch,
};

#[derive(Clone)]
struct Wait {
    runtime: Handle,
    cancelled: watch::Receiver<bool>,
}

impl Wait {
    fn new(budget: &ExecutionBudget) -> Self {
        let (notify, cancelled) = watch::channel(false);
        budget.on_cancel(move || {
            notify.send_replace(true);
        });
        Self {
            runtime: Handle::current(),
            cancelled,
        }
    }

    fn run<T>(&mut self, operation: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        self.runtime.block_on(async {
            let cancel = async {
                // A noncancellable budget drops the sender with false. A
                // cancelled budget stores true even if the receiver starts late.
                if self.cancelled.wait_for(|&v| v).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = cancel => Err(io::Error::other(promql::PromqlError::Cancelled)),
                result = tokio::time::timeout(Duration::from_secs(2), operation) =>
                    result.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
            }
        })
    }
}

struct Reader(OwnedReadHalf, Wait);
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1.run(self.0.read(buf))
    }
}

struct Writer(OwnedWriteHalf, Wait);
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.run(self.0.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.run(self.0.flush())
    }
}

pub(super) fn rank_workers(
    paths: &[PathBuf],
    budget: &ExecutionBudget,
) -> Result<Vec<promql::RankWorker>, promql::PromqlError> {
    if paths.len() > promql::MAX_RANK_WORKERS {
        return Err(promql::PromqlError::Worker);
    }
    if paths.is_empty() {
        return Ok(vec![]);
    }
    let mut wait = Wait::new(budget);
    paths
        .iter()
        .map(|path| {
            budget.check()?;
            if !path.is_absolute() {
                return Err(promql::PromqlError::Worker);
            }
            let stream = wait
                .run(UnixStream::connect(path))
                .map_err(|_| budget.check().err().unwrap_or(promql::PromqlError::Worker))?;
            let (read, write) = stream.into_split();
            Ok(promql::RankWorker::new(
                Reader(read, wait.clone()),
                Writer(write, wait.clone()),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn cancellation_wakes_blocked_reader_and_writer() {
        for write in [false, true] {
            let (mut socket, _silent_peer) = UnixStream::pair().unwrap();
            let (budget, guard) = ExecutionBudget::cancellable();
            let (blocked, started) = oneshot::channel();
            let job = tokio::task::spawn_blocking(move || {
                let mut blocked = Some(blocked);
                let mut wait = Wait::new(&budget);
                let operation = async {
                    if write {
                        let buffer = [0u8; 8192];
                        loop {
                            socket.write_all(&buffer).await?;
                        }
                    } else {
                        socket.read_u8().await?;
                        Ok(())
                    }
                };
                let mut operation = std::pin::pin!(operation);
                // Notify the test only after an actual socket operation reports
                // Pending. The peer neither drains its buffer nor sends bytes.
                wait.run(poll_fn(|cx| {
                    let result = operation.as_mut().poll(cx);
                    if result.is_pending()
                        && let Some(blocked) = blocked.take()
                    {
                        let _ = blocked.send(());
                    }
                    result
                }))
            });
            started.await.unwrap();
            drop(guard);
            let err = job.await.unwrap().unwrap_err();
            assert!(matches!(
                err.get_ref()
                    .and_then(|e| e.downcast_ref::<promql::PromqlError>()),
                Some(promql::PromqlError::Cancelled)
            ));
        }
    }
}
