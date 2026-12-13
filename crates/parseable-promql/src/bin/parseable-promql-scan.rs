// SPDX-License-Identifier: AGPL-3.0-or-later

//! Operator-side range coordinator. Nodes read the same immutable dataset
//! through their own authorized storage path. No raw samples cross this hop.

use std::{env, error::Error, io, time::Duration};

use chrono::{DateTime, SecondsFormat};
use clap::{Parser, ValueEnum};
use futures::{StreamExt, stream};
use parseable_promql::{
    MAX_SCAN_BYTES, QueryPlan, QueryValue,
    partition::{MAX_REPLY_BYTES, Partition, Receipt, ScanPlan},
    shard::{SeriesShard, ShardReply},
};
use reqwest::{Client, Url};
use serde_json::json;
use tokio::sync::Semaphore;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Strategy {
    Time,
    Series,
    Hybrid,
}

#[derive(Parser)]
#[command(
    about = "Run a partitioned topk over summed rates. Set P_USERNAME and P_PASSWORD for the scan nodes."
)]
struct Args {
    /// Parseable origin. Repeat for each replica of the same dataset.
    #[arg(long, required = true, value_parser = origin)]
    node: Vec<Url>,
    #[arg(long)]
    stream: String,
    #[arg(long)]
    query: String,
    /// Inclusive Unix time in milliseconds.
    #[arg(long)]
    start_ms: i64,
    /// Inclusive Unix time in milliseconds.
    #[arg(long)]
    end_ms: i64,
    #[arg(long)]
    step_ms: i64,
    /// Split by time, by series hash, or by both axes.
    #[arg(long, value_enum, default_value = "time")]
    strategy: Strategy,
    /// Additional attempts on other replicas for transient failures only.
    #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u8).range(0..=7))]
    retries: u8,
    /// Time partitions for time/hybrid, or series shards for series.
    #[arg(long)]
    partitions: usize,
    /// Shards per time partition. Required only for hybrid. At most 128 tasks in total.
    #[arg(long)]
    series_shards: Option<usize>,
    /// Check returned scan rows, including repeated history at time boundaries.
    #[arg(long)]
    expect_scanned: Option<u64>,
}

impl Args {
    fn dimensions(&self) -> Result<(usize, Option<usize>)> {
        match (self.strategy, self.series_shards) {
            (Strategy::Time, None) => Ok((self.partitions, None)),
            (Strategy::Series, None) => Ok((1, Some(self.partitions))),
            (Strategy::Hybrid, Some(count)) => Ok((self.partitions, Some(count))),
            (Strategy::Hybrid, None) => Err("--strategy hybrid requires --series-shards".into()),
            (_, Some(_)) => Err("--series-shards requires --strategy hybrid".into()),
        }
    }
}

fn origin(s: &str) -> std::result::Result<Url, String> {
    let mut url = Url::parse(s).map_err(|_| "invalid scan node URL")?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected HTTPS origin or loopback HTTP origin".into());
    }
    url.set_path("/prometheus/api/v1/query_range");
    Ok(url)
}

fn timestamp(ms: i64) -> String {
    // A decimal Unix timestamp can round down a millisecond in HTTP parsing.
    DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

struct Session<'a> {
    args: &'a Args,
    client: Client,
    user: String,
    password: String,
    slots: Vec<Semaphore>,
    attempts: Vec<std::cell::Cell<usize>>,
}

#[derive(Clone, Copy)]
struct Task {
    part: Partition,
    shard: Option<SeriesShard>,
}

impl Task {
    // Time-major order keeps retries and receipts attached to the same pair.
    fn index(self) -> usize {
        self.shard
            .map_or(self.part.index, |s| self.part.index * s.count + s.index)
    }
}

#[derive(serde::Serialize)]
struct ScanRequest<'a> {
    stream: &'a str,
    query: &'a str,
    start: String,
    end: String,
    step: String,
    scan_partition: Option<String>,
    series_shard: Option<String>,
}

impl Session<'_> {
    async fn read(&self, task: Task) -> Result<Vec<u8>> {
        let index = task.index();
        for attempt in 0..=usize::from(self.args.retries) {
            let node = (index + attempt) % self.slots.len();
            self.attempts[index].set(attempt + 1);
            let permit = self.slots[node].acquire().await?;
            let result = self.request(node, task).await;
            drop(permit);
            if attempt == usize::from(self.args.retries)
                || !matches!(&result, Err(e) if retryable(e.as_ref()))
            {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
        }
        unreachable!()
    }

    async fn request(&self, node: usize, task: Task) -> Result<Vec<u8>> {
        let a = self.args;
        // Keep the original range on every request. Nodes derive the slice's
        // sample bounds (including overlapping history or gaps) independently.
        let response = self
            .client
            .post(a.node[node].clone())
            .basic_auth(&self.user, Some(&self.password))
            .form(&ScanRequest {
                stream: &a.stream,
                query: &a.query,
                start: timestamp(a.start_ms),
                end: timestamp(a.end_ms),
                step: format!("{}ms", a.step_ms),
                scan_partition: (a.strategy != Strategy::Series)
                    .then(|| format!("{}/{}", task.part.index, task.part.count)),
                series_shard: task.shard.map(|s| format!("{}/{}", s.index, s.count)),
            })
            .send()
            .await?;
        response.error_for_status_ref()?;
        if !response.status().is_success() {
            return Err(format!(
                "partition {} on node {} returned HTTP {}",
                task.index(),
                node,
                response.status()
            )
            .into());
        }
        let mut response = response;
        // Content-Length is only a bounded allocation hint. Enforce the
        // actual byte limit on every chunk, including for streaming replies.
        let capacity = response
            .content_length()
            .filter(|&n| n <= MAX_REPLY_BYTES as u64)
            .unwrap_or(0) as usize;
        let mut body = Vec::with_capacity(capacity);
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_REPLY_BYTES - body.len() {
                return Err("oversized partition reply".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn retryable(error: &(dyn Error + 'static)) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some_and(|e| {
        e.is_timeout()
            || e.is_connect()
            || e.is_body()
            || e.status()
                .is_some_and(|s| matches!(s.as_u16(), 408 | 429 | 502 | 503 | 504))
    })
}

// Give each node its own queue. A slow request cannot use up another
// node's slot, and dropping the stream cancels all outstanding reads.
fn requests<'a, T: Copy + 'a, F>(
    tasks: impl Iterator<Item = T> + Clone + 'a,
    width: usize,
    read: &'a impl Fn(usize, T) -> F,
) -> impl futures::Stream<Item = (T, Result<Vec<u8>>)> + 'a
where
    F: Future<Output = Result<Vec<u8>>> + 'a,
{
    stream::select_all((0..width).map(|node| {
        stream::iter(tasks.clone().skip(node).step_by(width))
            .then(move |task| async move { (task, read(node, task).await) })
            .boxed_local()
    }))
}

#[derive(Default)]
struct PartialSlice {
    replies: Vec<ShardReply>,
    encoded: usize,
    decoded: usize,
}

async fn dispatch_series<F>(
    plan: &QueryPlan,
    scan: &ScanPlan,
    count: usize,
    width: usize,
    read: impl Fn(Task) -> F,
) -> Result<(QueryValue, Vec<serde_json::Value>, u64)>
where
    F: Future<Output = Result<Vec<u8>>>,
{
    let mut receipts = vec![serde_json::Value::Null; scan.task_count(count)?];
    let mut collector = scan.collector();
    let mut slices: Vec<_> = scan
        .partitions()
        .iter()
        .map(|_| PartialSlice::default())
        .collect();
    // Work can cross time boundaries. All unfinished slices share the
    // same encoded and decoded byte budgets, released as each slice finishes.
    let tasks = scan.partitions().iter().flat_map(|&part| {
        (0..count).map(move |index| Task {
            part,
            shard: Some(SeriesShard { index, count }),
        })
    });
    let fetch = |_, task| read(task);
    let mut pending = requests(tasks, width, &fetch);
    let mut remaining = MAX_SCAN_BYTES;
    let mut resident = MAX_SCAN_BYTES;
    while let Some((task, result)) = pending.next().await {
        let bytes = result?;
        let encoded = bytes.len();
        remaining = remaining
            .checked_sub(encoded)
            .ok_or("aggregate shard replies exceed 64 MiB")?;
        let reply = ShardReply::decode(&bytes)?;
        // Keep the encoded charge until the slice completes, but release
        // the buffer before allocating any merge state.
        drop(bytes);
        let decoded = reply.resident_bytes();
        resident = resident
            .checked_sub(decoded)
            .ok_or("decoded shard replies exceed 64 MiB")?;
        if Some(reply.shard) != task.shard || reply.partition != task.part {
            return Err("misrouted series shard".into());
        }
        receipts[task.index()] = json!({
            "shard":reply.shard, "partition":reply.partition,
            "scanned":reply.scanned, "matched":reply.matched
        });
        let slice = &mut slices[task.part.index];
        slice.encoded += encoded;
        slice.decoded += decoded;
        slice.replies.push(reply);
        if slice.replies.len() == count {
            let complete = std::mem::take(slice);
            collector = collector.accept_shards(plan, task.part.index, count, complete.replies)?;
            remaining += complete.encoded;
            resident += complete.decoded;
        }
    }
    let (matrix, totals) = collector.finish()?;
    let scanned = totals.iter().map(|r| r.scanned as u64).sum();
    Ok((matrix, receipts, scanned))
}

async fn dispatch<F>(
    scan: &ScanPlan,
    width: usize,
    read: impl Fn(usize, Partition) -> F,
) -> Result<(QueryValue, Vec<Receipt>)>
where
    F: Future<Output = Result<Vec<u8>>>,
{
    let mut pending = requests(scan.partitions().iter().copied(), width, &read);
    let mut collector = scan.collector();
    while let Some((part, reply)) = pending.next().await {
        collector = collector.accept(part.index, &reply?)?;
    }
    Ok(collector.finish()?)
}

async fn execute(args: &Args) -> Result<()> {
    let plan = QueryPlan::parse(&args.query)?;
    let (times, shards) = args.dimensions()?;
    let scan = ScanPlan::new(&plan, args.start_ms, args.end_ms, args.step_ms, times)?;
    let tasks = scan.task_count(shards.unwrap_or(1))?;
    let width = args.node.len();
    if width > 8 || width > tasks {
        return Err("use at most eight nodes and at least one task per node".into());
    }
    if args
        .node
        .iter()
        .enumerate()
        .any(|(i, url)| args.node[..i].contains(url))
    {
        return Err("scan node origins must be distinct".into());
    }
    if usize::from(args.retries) >= width {
        return Err("retries must be less than the number of distinct nodes".into());
    }
    let session = Session {
        slots: (0..width).map(|_| Semaphore::new(1)).collect(),
        attempts: (0..tasks).map(|_| std::cell::Cell::new(0)).collect(),
        args,
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(35))
            .build()?,
        user: env::var("P_USERNAME")?,
        password: env::var("P_PASSWORD")?,
    };
    let (matrix, receipts, scanned) = match shards {
        None => {
            let (matrix, receipts) = dispatch(&scan, width, |_, part| {
                session.read(Task { part, shard: None })
            })
            .await?;
            let scanned = receipts.iter().map(|r| r.scanned as u64).sum();
            (
                matrix,
                receipts.into_iter().map(|r| json!(r)).collect(),
                scanned,
            )
        }
        Some(count) => {
            dispatch_series(&plan, &scan, count, width, |task| session.read(task)).await?
        }
    };
    if let Some(expected) = args.expect_scanned
        && expected != scanned
    {
        return Err(format!("expected {expected} scanned rows, got {scanned}").into());
    }
    for (index, r) in receipts.into_iter().enumerate() {
        let attempts = session.attempts[index].get();
        eprintln!(
            "{}",
            json!({"node":(index+attempts-1) % width,"attempts":attempts,"receipt":r})
        );
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({"status":"success","data":matrix.into_json()}),
    )?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    tokio::time::timeout(Duration::from_secs(300), execute(&args)).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use parseable_promql::{ExecutionBudget, Labels, RollingInput, Sample, partition::ScanReply};
    use std::{cell::Cell, future::pending, task::Poll};

    #[test]
    fn node_origins_require_tls_or_loopback_and_no_embedded_identity() {
        assert!(origin("https://scan.example.org").is_ok());
        assert!(origin("http://127.0.0.1:9000").is_ok());
        for bad in [
            "http://scan.example.org",
            "https://user@scan.example.org",
            "https://scan.example.org/query",
            "https://scan.example.org?x",
        ] {
            assert!(origin(bad).is_err());
        }
    }

    fn plan() -> ScanPlan {
        let query = QueryPlan::parse("topk(1,sum(rate(c[15s])))").unwrap();
        ScanPlan::new(&query, 0, 30000, 5000, 6).unwrap()
    }

    struct InFlight<'a>(&'a Cell<usize>);
    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    #[tokio::test]
    async fn hybrid_slices_fit_dense_partials_and_match_the_unsplit_evaluator() {
        let query = QueryPlan::parse("topk(5,sum by (bucket)(rate(c[15s])))").unwrap();
        let plan = &query;
        let grid = |times| ScanPlan::new(plan, 15_000, 86_415_000, 30_000, times).unwrap();
        // The busy shard has 87 * 2881 partials, just over the 250k limit.
        // The two other shards each add a series to the lowest-ranked
        // bucket, making it the overall winner only after summation.
        let input = |part: Partition, owner: Option<usize>| {
            let mut budget = ExecutionBudget::default();
            let mut input = RollingInput::new(|| panic!("unexpected spill"));
            let mut labels = vec![];
            let mut rows = 0;
            for id in 0..89usize {
                if owner.is_some_and(|shard| id.saturating_sub(86) != shard) {
                    continue;
                }
                let bucket = if id < 87 { id } else { 0 };
                let rate = if id < 87 { id + 1 } else { 50 };
                let index = labels.len();
                labels.push(Labels::from([
                    ("__name__".into(), "c".into()),
                    ("bucket".into(), bucket.to_string()),
                    ("host".into(), id.to_string()),
                ]));
                for t in (part.start_ms..=part.end_ms).step_by(part.step_ms as usize) {
                    for timestamp_ms in [t - 10_000, t] {
                        let value = (timestamp_ms / 1000) as f64 * rate as f64;
                        input
                            .push(
                                index,
                                Sample {
                                    timestamp_ms,
                                    value,
                                },
                                &mut budget,
                            )
                            .unwrap();
                        rows += 1;
                    }
                }
            }
            (input, labels, rows, budget)
        };
        let read = |task: Task| async move {
            let shard = task.shard.unwrap();
            let (input, labels, n, mut budget) = input(task.part, Some(shard.index));
            let reply = plan.rolling().unwrap().evaluate_partial(
                input,
                labels,
                task.part,
                shard,
                n,
                n,
                &mut budget,
            )?;
            Ok(reply.encode()?)
        };
        let single = grid(1);
        let error = dispatch_series(plan, &single, 3, 3, read)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("partial sample limit"));
        let (matrix, receipts, scanned) =
            dispatch_series(plan, &grid(2), 3, 3, read).await.unwrap();
        let part = single.partitions()[0];
        let (input, labels, rows, mut budget) = input(part, None);
        let reference = plan
            .rolling()
            .unwrap()
            .evaluate(
                input,
                labels,
                part.start_ms,
                part.end_ms,
                Some(part.step_ms),
                &mut budget,
            )
            .unwrap();
        assert_eq!(matrix, reference);
        assert_eq!(scanned, rows as u64);
        assert_eq!(receipts.len(), 6);
    }

    fn empty_shard(task: Task) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&json!({
            "partition": task.part, "shard": task.shard, "scanned": 0,
            "matched": 0, "identities": [], "rows": []
        }))?)
    }

    #[tokio::test]
    async fn shard_reply_budget_is_released_only_after_a_complete_slice() {
        let query = QueryPlan::parse("topk(1,sum(rate(c[15s])))").unwrap();
        let grid = |times| ScanPlan::new(&query, 0, 30000, 5000, times).unwrap();
        let padded = |task| async move {
            let mut bytes = empty_shard(task)?;
            bytes.resize(MAX_REPLY_BYTES, b' ');
            Ok(bytes)
        };
        // Nine full-size replies exceed the aggregate budget in one slice.
        let error = dispatch_series(&query, &grid(1), 9, 1, padded)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("aggregate shard replies"));
        let (_, receipts, _) = dispatch_series(&query, &grid(3), 3, 1, padded)
            .await
            .unwrap();
        assert_eq!(receipts.len(), 9);
    }

    #[tokio::test]
    async fn hybrid_fast_node_crosses_time_boundaries_while_its_peer_is_stalled() {
        let query = QueryPlan::parse("topk(1,sum(rate(c[15s])))").unwrap();
        let scan = ScanPlan::new(&query, 0, 30000, 5000, 2).unwrap();
        let started = std::cell::RefCell::new(Vec::new());
        let resume = Semaphore::new(0);
        let mut work = Box::pin(dispatch_series(&query, &scan, 3, 2, |task| {
            let resume = &resume;
            started.borrow_mut().push(task.index());
            async move {
                if task.index().is_multiple_of(2) {
                    drop(resume.acquire().await?);
                }
                empty_shard(task)
            }
        }));
        // While node 0 is busy, node 1 should finish its work on both slices.
        assert!(matches!(futures::poll!(&mut work), Poll::Pending));
        assert_eq!(*started.borrow(), [0, 1, 3, 5]);
        resume.add_permits(1);
        let (_, receipts, scanned) = work.await.unwrap();
        assert_eq!(scanned, 0);
        assert_eq!(receipts.len(), 6);
        for (i, receipt) in receipts.iter().enumerate() {
            assert_eq!(receipt["partition"]["index"], i / 3);
            assert_eq!(receipt["shard"]["index"], i % 3);
        }
    }

    #[tokio::test]
    async fn hybrid_rejects_wrong_coordinates_and_cancels_stalled_peers() {
        let query = QueryPlan::parse("topk(1,sum(rate(c[15s])))").unwrap();
        let scan = plan();
        let live = Cell::new(0);
        for wrong_time in [true, false] {
            let result = dispatch_series(&query, &scan, 2, 4, |mut task| {
                let live = &live;
                let scan = &scan;
                async move {
                    live.set(live.get() + 1);
                    let _guard = InFlight(live);
                    match task.index() {
                        0..4 => (),
                        4 => return pending().await,
                        5 if wrong_time => task.part = scan.partitions()[0],
                        5 => task.shard = Some(SeriesShard::new(0, 2)?),
                        _ => return pending().await,
                    }
                    empty_shard(task)
                }
            })
            .await;
            assert!(result.unwrap_err().to_string().contains("misrouted"));
            assert_eq!(live.get(), 0);
        }
    }

    #[tokio::test]
    async fn stalled_node_is_dropped_on_peer_failure_after_success() {
        let live = Cell::new(0);
        let started = Cell::new(0);
        let scan = plan();
        let result = dispatch(&scan, 2, |node, part| {
            assert_eq!(node, part.index % 2);
            started.set(started.get() + 1);
            let live = &live;
            async move {
                live.set(live.get() + 1);
                let _guard = InFlight(live);
                match part.index {
                    0 => pending().await,
                    1 => Ok(ScanReply::new(part, 0, 0, QueryValue::Matrix(vec![]))?.encode()?),
                    3 => Err("simulated connection reset".into()),
                    _ => panic!("a later scan overtook an unfinished partition"),
                }
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(started.get(), 3);
        assert_eq!(live.get(), 0);
    }

    #[tokio::test]
    async fn cancelling_dispatch_drops_all_pending_scans_without_a_timer() {
        let scan = plan();
        let live = Cell::new(0);
        let mut task = Box::pin(dispatch(&scan, 3, |_, _| async {
            live.set(live.get() + 1);
            let _guard = InFlight(&live);
            pending().await
        }));
        assert!(matches!(futures::poll!(&mut task), Poll::Pending));
        assert_eq!(live.get(), 3);
        drop(task);
        assert_eq!(live.get(), 0);
    }
}
