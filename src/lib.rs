#![allow(clippy::double_must_use)]
#![cfg_attr(test, allow(clippy::disallowed_methods))]
// `async_trait` currently expands async trait methods with a redundant
// `must_use` marker under Rust 1.99. Keep the compatibility allowance scoped
// to this lint until the upstream macro/compiler combination stops emitting it.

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

pub mod about;
pub mod alerts;
pub mod analytics;
pub mod apikeys;
pub mod banner;
pub mod catalog;
pub mod cli;
#[cfg(feature = "kafka")]
pub mod connectors;
pub mod enterprise;
pub mod event;
pub mod handlers;
pub mod hottier;
pub mod interactive;
mod livetail;
pub mod metadata;
pub mod metastore;
pub mod metrics;
pub mod migration;
pub mod oauth;
pub mod oidc;
pub mod option;
pub use parseable_otel as otel;
pub mod otel_generator;
pub mod parseable;
pub mod prism;
pub use parseable_promql as promql;
pub mod query;
pub mod rbac;
mod response;
pub mod sse;
mod static_schema;
mod stats;
pub mod storage;
pub mod sync;
pub mod telemetry;
pub mod tenants;
pub mod tool_catalog;
pub mod tool_executor;
pub mod users;
pub mod utils;
pub mod validator;
use std::{path::Path, time::Duration};

// Public re-exports of crates being used in enterprise
pub use arrow_array;
pub use arrow_flight;
pub use arrow_ipc;
pub use async_trait;
pub use catalog as parseable_catalog;
pub use datafusion;
pub use datafusion_proto;
use handlers::http::modal::ssl_acceptor::trusted_ca_certs;
pub use handlers::http::modal::{
    ParseableServer, ingest_server::IngestServer, query_server::QueryServer, server::Server,
};
#[cfg(feature = "hotpath")]
pub use hotpath;
use once_cell::sync::Lazy;
pub use openid;
use parseable::PARSEABLE;
pub use parseable_common::{
    LOCAL_SYNC_INTERVAL, LOCK_EXPECT, OBJECT_STORE_DATA_GRANULARITY, STORAGE_UPLOAD_INTERVAL,
};
use reqwest::{Certificate, Client, ClientBuilder};
pub use rustls;
use rustls::RootCertStore;
pub use sysinfo;
pub use utils as parseable_utils;
pub use {clap, tracing_actix_web, tracing_opentelemetry, tracing_subscriber};
pub use {opentelemetry, opentelemetry_otlp, opentelemetry_proto, opentelemetry_sdk};

// A single HTTP client for all outgoing HTTP requests from the parseable server
pub static HTTP_CLIENT: Lazy<Client> = Lazy::new(|| {
    ClientBuilder::new()
        .connect_timeout(Duration::from_secs(3)) // set a timeout of 3s for each connection setup
        .timeout(Duration::from_secs(30)) // set a timeout of 30s for each request
        .pool_idle_timeout(Duration::from_secs(90)) // set a timeout of 90s for each idle connection
        .pool_max_idle_per_host(32) // max 32 idle connections per host
        .gzip(true) // gzip compress for all requests
        .brotli(true) // brotli compress for all requests
        .use_rustls_tls() // use only the rustls backend
        .http1_only() // use only http/1.1
        .build()
        .expect("Construction of client shouldn't fail")
});

/// The HTTP client for calls to other nodes of the cluster. It trusts the
/// certificates in `P_TRUSTED_CA_CERTS_DIR` besides the public roots. With
/// `P_TLS_SKIP_VERIFY` it accepts any certificate, such as one for a domain
/// name from a node that is registered with its IP address.
pub static INTRA_CLUSTER_CLIENT: Lazy<Client> = Lazy::new(|| {
    let options = &PARSEABLE.options;
    intra_cluster_client(
        options.trusted_ca_certs_path.as_deref(),
        options.tls_skip_verify,
    )
});

/// Certificates in `ca_certs` that cannot be used are left out: without a
/// client no node could be called, whatever its certificate.
pub(crate) fn intra_cluster_client(ca_certs: Option<&Path>, skip_verify: bool) -> Client {
    let ca_certs = trusted_ca_certs(ca_certs).unwrap_or_else(|err| {
        tracing::error!("Calls to other nodes go without the trusted CA certificates: {err:#}");
        Vec::new()
    });
    let ca_certs = ca_certs.into_iter().filter_map(|cert| {
        // What `build` does with it, which would fail as a whole.
        let usable = RootCertStore::empty().add(cert.clone());
        if let Err(err) = usable {
            tracing::error!("Skipped a trusted CA certificate for calls to other nodes: {err}");
            return None;
        }
        Certificate::from_der(&cert).ok()
    });
    ca_certs
        .fold(ClientBuilder::new(), ClientBuilder::add_root_certificate)
        .connect_timeout(Duration::from_secs(3)) // set a timeout of 3s for each connection setup
        .timeout(Duration::from_secs(30)) // set a timeout of 30s for each request
        .pool_idle_timeout(Duration::from_secs(90)) // set a timeout of 90s for each idle connection
        .pool_max_idle_per_host(32) // max 32 idle connections per host
        .gzip(true) // gzip compress for all requests
        .brotli(true) // brotli compress for all requests
        .use_rustls_tls() // use only the rustls backend
        .http1_only() // use only http/1.1
        .danger_accept_invalid_certs(skip_verify)
        .build()
        .expect("Construction of client shouldn't fail")
}

// Counts what a test thread allocates, see `test_alloc::measure`
#[cfg(test)]
pub(crate) mod test_alloc;

// A real socket for tests of HTTP clients, see `test_http::serve`
#[cfg(test)]
pub(crate) mod test_http;

// Keep the native build contract covered without network or frontend tooling.
#[cfg(test)]
#[path = "../build_support/native_ui.rs"]
mod native_ui_build;

#[cfg(test)]
#[path = "../build_support/git_sha.rs"]
mod git_sha_build;

#[cfg(test)]
mod otel_integration_tests;
