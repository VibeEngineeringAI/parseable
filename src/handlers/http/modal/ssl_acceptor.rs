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

use rustls::{ServerConfig, pki_types::CertificateDer};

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
