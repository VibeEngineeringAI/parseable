// SPDX-License-Identifier: AGPL-3.0-or-later

//! Operator-side range coordinator. Nodes read the same immutable dataset
//! through their own authorized storage path. No raw samples cross this hop.

use std::{env, error::Error, io, time::Duration};

use chrono::{DateTime, SecondsFormat};
use clap::Parser;
use futures::{StreamExt, stream};
use parseable_promql::{
    QueryPlan, QueryValue,
    partition::{MAX_REPLY_BYTES, Partition, Receipt, ScanPlan},
};
use reqwest::{Client, Url};
use serde_json::json;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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
    /// Disjoint ranges of evaluation timestamps, scheduled round-robin.
    #[arg(long)]
    partitions: usize,
    /// Reject a replay unless the physical scan count matches the fixture.
    #[arg(long)]
    expect_scanned: Option<u64>,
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
}

impl Session<'_> {
    async fn read(&self, node: usize, part: Partition) -> Result<Vec<u8>> {
        let a = self.args;
        let response = self
            .client
            .post(a.node[node].clone())
            .basic_auth(&self.user, Some(&self.password))
            .form(&[
                ("stream", a.stream.as_str()),
                ("query", a.query.as_str()),
                ("start", &timestamp(a.start_ms)),
                ("end", &timestamp(a.end_ms)),
                ("step", &format!("{}ms", a.step_ms)),
                ("scan_partition", &format!("{}/{}", part.index, part.count)),
            ])
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(format!(
                "partition {} on node {} returned HTTP {}",
                part.index,
                node,
                response.status()
            )
            .into());
        }
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_REPLY_BYTES - body.len() {
                return Err("oversized partition reply".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

// One in-flight request per node. Dropping this stream on any error
// cancels the other futures. No task can detach and publish a late result.
async fn dispatch<F>(
    scan: &ScanPlan,
    width: usize,
    read: impl Fn(usize, Partition) -> F,
) -> Result<(QueryValue, Vec<Receipt>)>
where
    F: Future<Output = Result<Vec<u8>>>,
{
    let read = &read;
    let mut pending = stream::select_all((0..width).map(|node| {
        let parts = scan.partitions().iter().copied().skip(node).step_by(width);
        stream::iter(parts)
            .then(move |part| async move { (part.index, read(node, part).await) })
            .boxed_local()
    }));
    let mut collector = scan.collector();
    while let Some((index, reply)) = pending.next().await {
        collector = collector.accept(index, &reply?)?;
    }
    Ok(collector.finish()?)
}

async fn execute(args: &Args) -> Result<()> {
    let plan = QueryPlan::parse(&args.query)?;
    let scan = ScanPlan::new(
        &plan,
        args.start_ms,
        args.end_ms,
        args.step_ms,
        args.partitions,
    )?;
    let width = args.node.len();
    if width > 8 || width > args.partitions {
        return Err("use at most eight nodes and at least one partition per node".into());
    }
    if args
        .node
        .iter()
        .enumerate()
        .any(|(i, url)| args.node[..i].contains(url))
    {
        return Err("scan node origins must be distinct".into());
    }
    let session = Session {
        args,
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(35))
            .build()?,
        user: env::var("P_USERNAME")?,
        password: env::var("P_PASSWORD")?,
    };
    let (matrix, receipts) = dispatch(&scan, width, |node, part| session.read(node, part)).await?;
    let scanned: u64 = receipts.iter().map(|r| r.scanned as u64).sum();
    if let Some(expected) = args.expect_scanned
        && expected != scanned
    {
        return Err(format!("expected {expected} scanned rows, got {scanned}").into());
    }
    for r in receipts {
        eprintln!("{}", json!({"node":r.partition.index % width,"receipt":r}));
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
    use parseable_promql::partition::ScanReply;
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
