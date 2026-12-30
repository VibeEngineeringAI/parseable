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

use crate::{
    INTRA_CLUSTER_CLIENT,
    handlers::http::{base_path_without_preceding_slash, modal::NodeType},
    prism::logstream::PrismLogstreamError,
};
use chrono::{DateTime, Utc};
use http::header;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use tokio::net::TcpStream;
use tracing::error;
use url::Url;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct QueriedStats {
    pub stream: String,
    pub time: DateTime<Utc>,
    pub ingestion: IngestionStats,
    pub storage: StorageStats,
}

impl QueriedStats {
    pub fn new(
        stream: &str,
        time: DateTime<Utc>,
        ingestion: IngestionStats,
        storage: StorageStats,
    ) -> Self {
        Self {
            stream: stream.to_string(),
            time,
            ingestion,
            storage,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ClusterInfo {
    domain_name: String,
    reachable: bool,
    staging_path: String,
    storage_path: String,
    error: Option<String>,  // error message if the ingestor is not reachable
    status: Option<String>, // status message if the ingestor is reachable
    node_type: NodeType,
}

impl ClusterInfo {
    pub fn new(
        domain_name: &str,
        reachable: bool,
        staging_path: String,
        storage_path: String,
        error: Option<String>,
        status: Option<String>,
        node_type: &NodeType,
    ) -> Self {
        Self {
            domain_name: domain_name.to_string(),
            reachable,
            staging_path,
            storage_path,
            error,
            status,
            node_type: node_type.clone(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct IngestionStats {
    pub count: u64,
    pub size: u64,
    pub format: String,
    pub lifetime_count: u64,
    pub lifetime_size: u64,
    pub deleted_count: u64,
    pub deleted_size: u64,
}

impl IngestionStats {
    pub fn new(
        count: u64,
        size: u64,
        lifetime_count: u64,
        lifetime_size: u64,
        deleted_count: u64,
        deleted_size: u64,
        format: &str,
    ) -> Self {
        Self {
            count,
            size,
            format: format.to_string(),
            lifetime_count,
            lifetime_size,
            deleted_count,
            deleted_size,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StorageStats {
    pub size: u64,
    pub format: String,
    pub lifetime_size: u64,
    pub deleted_size: u64,
}

impl StorageStats {
    pub fn new(size: u64, lifetime_size: u64, deleted_size: u64, format: &str) -> Self {
        Self {
            size,
            format: format.to_string(),
            lifetime_size,
            deleted_size,
        }
    }
}

pub fn merge_queried_stats(stats: Vec<QueriedStats>) -> Result<QueriedStats, PrismLogstreamError> {
    if stats.len() < 2 {
        return Err(PrismLogstreamError::Anyhow(anyhow::Error::msg(
            "Expected at least two logstreams in merge_queried_stats",
        )));
    }
    // get the stream name
    let stream_name = stats[1].stream.clone();

    let min_time = stats.iter().map(|x| x.time).min().unwrap_or_else(Utc::now);

    let cumulative_ingestion =
        stats
            .iter()
            .map(|x| &x.ingestion)
            .fold(IngestionStats::default(), |acc, x| IngestionStats {
                count: acc.count + x.count,

                size: acc.size + x.size,
                format: x.format.clone(),
                lifetime_count: acc.lifetime_count + x.lifetime_count,
                lifetime_size: acc.lifetime_size + x.lifetime_size,
                deleted_count: acc.deleted_count + x.deleted_count,
                deleted_size: acc.deleted_size + x.deleted_size,
            });

    let cumulative_storage =
        stats
            .iter()
            .map(|x| &x.storage)
            .fold(StorageStats::default(), |acc, x| StorageStats {
                size: acc.size + x.size,
                format: x.format.clone(),
                lifetime_size: acc.lifetime_size + x.lifetime_size,
                deleted_size: acc.deleted_size + x.deleted_size,
            });

    Ok(QueriedStats::new(
        &stream_name,
        min_time,
        cumulative_ingestion,
        cumulative_storage,
    ))
}

/// Where the node at `domain_name` says that it is alive.
fn liveness_url(domain_name: &str) -> Result<Url, url::ParseError> {
    Url::parse(&format!(
        "{}{}/liveness",
        domain_name,
        base_path_without_preceding_slash()
    ))
}

pub async fn check_liveness(domain_name: &str) -> bool {
    let uri = match liveness_url(domain_name) {
        Ok(uri) => uri,
        Err(err) => {
            error!("Node Indentifier Failed To Parse: {}", err);
            return false;
        }
    };

    let req = INTRA_CLUSTER_CLIENT
        .get(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .send()
        .await;

    req.is_ok()
}

/// What is at the address of a node.
#[derive(Debug)]
pub enum NodeState {
    Live,
    /// Something may run there, but asking it failed, for this reason.
    Unclear(String),
    /// Nothing is there.
    Gone,
}

/// Whether the node at `node` can be taken for gone. That it does not answer,
/// which is all [`check_liveness`] says, is not enough: so does a live node
/// whose certificate this one refuses.
///
/// A node is gone if nothing accepts a connection at its address. That is
/// asked separately, as the error of the call does not tell a host that is
/// down from one that hangs during the TLS handshake.
pub async fn node_state(client: &Client, node: &Url, connect_timeout: Duration) -> NodeState {
    let call = match liveness_url(node.as_str()) {
        Ok(url) => client.get(url).send().await,
        Err(err) => return NodeState::Unclear(err.to_string()),
    };
    let Err(err) = call else {
        return NodeState::Live;
    };
    let accepts = if err.is_connect() {
        accepts_connections(node, connect_timeout).await
    } else {
        Ok(true)
    };
    match accepts {
        Ok(true) => NodeState::Unclear(format!("{:#}", anyhow::Error::from(err.without_url()))),
        Ok(false) => NodeState::Gone,
        Err(err) => NodeState::Unclear(format!("this node cannot connect to it: {err}")),
    }
}

/// Whether anything accepts connections at the host and port of `node`. An
/// error says nothing about that host, such as one for too many open files.
async fn accepts_connections(node: &Url, timeout: Duration) -> io::Result<bool> {
    let host = node.host_str().unwrap_or_default();
    let host = host.trim_matches(['[', ']']);
    let port = node.port_or_known_default().unwrap_or_default();
    let addresses = match tokio::net::lookup_host((host, port)).await {
        Ok(addresses) => addresses,
        // Of the resolver, not of the system: the name has no address.
        Err(err) if err.raw_os_error().is_none() => return Ok(false),
        Err(err) => return Err(err),
    };
    let attempts =
        addresses.map(|address| tokio::time::timeout(timeout, TcpStream::connect(address)));
    let mut unanswered = false;
    let mut failure = None;
    for attempt in futures::future::join_all(attempts).await {
        match attempt {
            Ok(Ok(_)) => return Ok(true),
            Ok(Err(err)) if !says_nothing_is_there(&err) => failure = Some(err),
            Ok(Err(_)) | Err(_) => unanswered = true,
        }
    }
    // An address of a kind that this node cannot use, such as IPv6, does not
    // matter next to one that it could try.
    match failure {
        Some(err) if !unanswered => Err(err),
        _ => Ok(false),
    }
}

fn says_nothing_is_there(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

/// The address of a node as nodes register it, whether or not `address` has a
/// slash at the end or the default port of its scheme. Without credentials.
pub fn node_url(address: &str) -> Option<Url> {
    let mut url = Url::parse(address).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some(url)
}

pub fn to_url_string(str: String) -> String {
    // if the str is already a url i am guessing that it will end in '/'
    if str.starts_with("http://") || str.starts_with("https://") {
        return str;
    }

    format!("http://{str}/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{intra_cluster_client, test_http, utils::arrow::flight_test_certs};
    use std::fs;
    use tokio::net::{TcpListener, TcpSocket};

    const PATIENCE: Duration = Duration::from_millis(300);

    /// Why the node at `address` cannot be asked, or whether it is there.
    async fn state(client: &Client, address: &str) -> Result<bool, String> {
        match node_state(client, &node_url(address).unwrap(), PATIENCE).await {
            NodeState::Live => Ok(true),
            NodeState::Gone => Ok(false),
            NodeState::Unclear(reason) => Err(reason),
        }
    }

    #[tokio::test]
    async fn calls_to_nodes_trust_the_directory_of_ca_certificates() {
        let node = test_http::serve_tls().await;
        let certs = flight_test_certs::write();
        let dir = |name: &str| certs.path().join(name);
        // One file that is a certificate, and one that only looks like it.
        fs::create_dir(dir("mixed")).unwrap();
        fs::copy(dir("ca/ca.pem"), dir("mixed/ca.pem")).unwrap();
        let no_certificate = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        fs::write(dir("mixed/none.pem"), no_certificate).unwrap();
        fs::create_dir(dir("broken")).unwrap();
        let broken = no_certificate.replace("AAAA", "A?A");
        fs::write(dir("broken/broken.pem"), broken).unwrap();

        for (ca_certs, skip_verify, trusted) in [
            (Some("ca"), false, true),
            (Some("mixed"), false, true),
            (Some("broken"), false, false),
            (Some("missing"), false, false),
            (None, false, false),
            (None, true, true),
        ] {
            let client = intra_cluster_client(ca_certs.map(dir).as_deref(), skip_verify);
            match state(&client, &node.base_url).await {
                Ok(live) => assert!(live && trusted, "{ca_certs:?}"),
                Err(reason) => {
                    assert!(!trusted && reason.contains("UnknownIssuer"), "{reason}");
                }
            }
        }
    }

    /// Something answers in all of these cases, and it may be the node.
    #[tokio::test]
    async fn nodes_that_accept_connections_are_not_gone() {
        let client = Client::builder()
            .connect_timeout(PATIENCE)
            .timeout(PATIENCE * 2)
            .build()
            .unwrap();
        // Accepts connections, as the system does for it, and says nothing.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hanging = silent.local_addr().unwrap();
        let hangs_up = test_http::serve(|_| None).await;
        let https = test_http::serve_tls().await;
        let other_name = https.base_url.replace("127.0.0.1", "localhost");
        for (address, reason) in [
            (format!("http://{hanging}/"), "timed out"),
            (format!("https://{hanging}/"), "timed out"),
            (hangs_up.base_url.clone(), "connection closed"),
            (https.base_url.clone(), "UnknownIssuer"),
            (https.base_url.replace("https", "http"), ""),
        ] {
            let failure = state(&client, &address).await.unwrap_err();
            assert!(failure.contains(reason), "{address}: {failure}");
        }
        let certs = flight_test_certs::write();
        let client = intra_cluster_client(Some(&certs.path().join("ca")), false);
        let failure = state(&client, &other_name).await.unwrap_err();
        assert!(failure.contains("not valid for name"), "{failure}");
    }

    #[tokio::test]
    async fn nodes_without_anything_at_their_address_are_gone() {
        let client = Client::builder().connect_timeout(PATIENCE).build().unwrap();
        // The host is up, but the port is closed.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        // Its queue is full, so the system drops what else arrives, as
        // happens to all packets for a host that is down.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let full = socket.listen(0).unwrap();
        let full_address = full.local_addr().unwrap();
        let mut waiting = Vec::new();
        while let Ok(connection) =
            tokio::time::timeout(PATIENCE, TcpStream::connect(full_address)).await
        {
            waiting.push(connection.unwrap());
        }
        for scheme in ["http", "https"] {
            for host in [
                closed_address.to_string(),
                full_address.to_string(),
                "node.invalid:8000".to_owned(),
            ] {
                let address = format!("{scheme}://{host}/");
                assert_eq!(state(&client, &address).await, Ok(false), "{address}");
            }
        }
    }

    /// Too many open files, for one, say nothing about the other node.
    #[test]
    fn failures_of_this_node_do_not_make_others_gone() {
        let system_error = |code| says_nothing_is_there(&io::Error::from_raw_os_error(code));
        assert!(system_error(libc::ECONNREFUSED) && system_error(libc::EHOSTUNREACH));
        assert!(!system_error(libc::EMFILE) && !system_error(libc::EACCES));
    }
}
