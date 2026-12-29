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

//! TLS for the Flight connections from this node to others.

use std::{
    path::Path,
    sync::Arc,
    task::{Context, Poll},
};

use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::ring,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::sync::OnceCell;
use tonic::{
    Status,
    codegen::Service,
    transport::{Channel, Endpoint, Uri},
};

use crate::{handlers::http::modal::ssl_acceptor::trusted_ca_certs, parseable::PARSEABLE};

/// The TLS settings of this node for calls to others. Like those of
/// `INTRA_CLUSTER_CLIENT` they are read once, with the first call.
pub(super) async fn node_config() -> Result<Arc<ClientConfig>, Status> {
    static CONFIG: OnceCell<Arc<ClientConfig>> = OnceCell::const_new();
    let read = || async {
        let options = &PARSEABLE.options;
        let read = || {
            let ca_certs = options.trusted_ca_certs_path.as_deref();
            client_config(ca_certs, options.tls_skip_verify)
        };
        let config = tokio::task::spawn_blocking(read).await;
        config.map_err(anyhow::Error::from).flatten().map(Arc::new)
    };
    let config = CONFIG.get_or_try_init(read).await;
    config.cloned().map_err(|err| {
        Status::failed_precondition(format!(
            "Cannot read the TLS settings of this node: {err:#}"
        ))
    })
}

/// Trusts the roots of the system and the certificates in `ca_certs`, or any
/// certificate with `skip_verify`.
pub(super) fn client_config(
    ca_certs: Option<&Path>,
    skip_verify: bool,
) -> anyhow::Result<ClientConfig> {
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()?;
    let config = if skip_verify {
        config
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
    } else {
        let system = rustls_native_certs::load_native_certs();
        for err in &system.errors {
            tracing::warn!("Skipped root certificates of the system: {err}");
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(system.certs);
        let (_, ignored) = roots.add_parsable_certificates(trusted_ca_certs(ca_certs)?);
        if ignored > 0 {
            tracing::warn!("Skipped {ignored} trusted CA certificates that cannot be parsed");
        }
        config.with_root_certificates(roots)
    };
    let mut config = config.with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

/// Connects to `node`, an `https` address, over TLS and nothing else.
/// `endpoint` makes the settings of the connection.
pub(super) async fn connect(
    node: Uri,
    config: Arc<ClientConfig>,
    endpoint: impl FnOnce(Uri) -> Endpoint,
) -> Result<Channel, tonic::transport::Error> {
    // The TCP part as tonic sets it up.
    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    let mut https = HttpsConnector::from((tcp, config));
    https.enforce_https();
    // tonic's own TLS always verifies certificates, and without that it refuses
    // `https` addresses. So it gets another address, which `Node` ignores.
    endpoint(Uri::from_static("http://node"))
        .origin(node.clone())
        .connect_with_connector(Node { node, https })
        .await
}

/// Connects to `node`, whatever address it is asked for.
struct Node {
    node: Uri,
    https: HttpsConnector<HttpConnector>,
}

impl Service<Uri> for Node {
    type Response = <HttpsConnector<HttpConnector> as Service<Uri>>::Response;
    type Error = <HttpsConnector<HttpConnector> as Service<Uri>>::Error;
    type Future = <HttpsConnector<HttpConnector> as Service<Uri>>::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.https.poll_ready(cx)
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        self.https.call(self.node.clone())
    }
}

/// Accepts what reqwest does with `danger_accept_invalid_certs`.
#[derive(Debug)]
struct AnyCertificate;

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
