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

use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use rustls::{ServerConfig, pki_types::CertificateDer};
use tonic::transport::{Identity, Server, ServerTlsConfig};

/// The certificates in the files of `dir`, the directory of trusted ones.
pub fn trusted_ca_certs(dir: Option<&Path>) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    let Some(dir) = dir else {
        return Ok(certs);
    };
    // No error, as that would keep nodes from starting that did so before.
    if !dir.is_dir() {
        tracing::warn!(
            "No trusted CA certificates: {} is not a directory, or does not exist",
            dir.display()
        );
        return Ok(certs);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() {
            let file = &mut BufReader::new(File::open(&path)?);
            certs.append(&mut rustls_pemfile::certs(file).collect::<Result<_, _>>()?);
        }
    }
    Ok(certs)
}

/// What a node with the certificate file `cert` presents to its clients: the
/// certificates in there, and the trusted ones, which can be intermediate.
pub fn server_certs(
    cert: &Path,
    trusted: Option<&Path>,
) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let cert_file = &mut BufReader::new(File::open(cert)?);
    let mut certs = rustls_pemfile::certs(cert_file).collect::<Result<Vec<_>, _>>()?;
    certs.append(&mut trusted_ca_certs(trusted)?);
    Ok(certs)
}

pub fn get_ssl_acceptor(
    tls_cert: &Option<PathBuf>,
    tls_key: &Option<PathBuf>,
    other_certs: &Option<PathBuf>,
) -> anyhow::Result<Option<ServerConfig>> {
    match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let server_config = ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()?
                .with_no_client_auth();

            let certs = server_certs(cert, other_certs.as_deref())?;
            let key_file = &mut BufReader::new(File::open(key)?);
            let private_key = rustls_pemfile::private_key(key_file)?
                .ok_or(anyhow::anyhow!("Could not parse private key."))?;

            Ok(Some(server_config.with_single_cert(certs, private_key)?))
        }
        (_, _) => Ok(None),
    }
}

/// A gRPC server with TLS if the node has a certificate. If that cannot be used
/// there is no server: clients of such a node do not expect plaintext. They get
/// the same certificates as from the HTTP server.
pub fn server_builder(
    cert: Option<&Path>,
    key: Option<&Path>,
    trusted: Option<&Path>,
) -> anyhow::Result<Server> {
    let (Some(cert), Some(key)) = (cert, key) else {
        return Ok(Server::builder());
    };
    let mut chain = String::new();
    for cert in server_certs(cert, trusted)? {
        let cert = BASE64_STANDARD.encode(cert);
        chain.extend(["-----BEGIN CERTIFICATE-----\n", &cert]);
        chain.push_str("\n-----END CERTIFICATE-----\n");
    }
    let identity = Identity::from_pem(chain, std::fs::read(key)?);
    Ok(Server::builder().tls_config(ServerTlsConfig::new().identity(identity))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_with_a_certificate_never_serves_plaintext() {
        let certs = crate::utils::arrow::flight_test_certs::write();
        let (cert, key) = (certs.path().join("node.pem"), certs.path().join("node.key"));
        assert!(server_builder(None, None, None).is_ok());
        assert!(server_builder(Some(&cert), Some(&key), None).is_ok());
        let missing = certs.path().join("missing");
        assert!(server_builder(Some(&missing), Some(&key), None).is_err());
        assert!(server_builder(Some(&cert), Some(&missing), None).is_err());
        assert!(server_builder(Some(&cert), Some(&cert), None).is_err());

        // The HTTP server accepts comments in any encoding around it.
        let mut commented = b"Subject: CN = M\xfcller\n".to_vec();
        commented.extend(std::fs::read(&cert).unwrap());
        std::fs::write(&cert, commented).unwrap();
        assert!(server_builder(Some(&cert), Some(&key), None).is_ok());
    }
}
