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

//! A certificate for 127.0.0.1 and the CA that signed it, made for tests and
//! valid until 2126.

/// The files `ca/ca.pem`, `node.pem` and `node.key` in a new directory.
///
/// Also picks the crypto of rustls as `main` does. Servers use the choice of
/// the process, which rustls cannot make alone in builds with the `kafka`
/// feature, as those contain two.
pub(crate) fn write() -> tempfile::TempDir {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("ca")).unwrap();
    for (name, pem) in [
        ("ca/ca.pem", CA),
        ("node.pem", NODE),
        ("node.key", NODE_KEY),
    ] {
        std::fs::write(dir.path().join(name), pem).unwrap();
    }
    dir
}

const CA: &str = "\
-----BEGIN CERTIFICATE-----
MIIBWTCCAQCgAwIBAgIUQ/sVoAh3PQTWcEm11iookDEgZ0IwCgYIKoZIzj0EAwIw
EjEQMA4GA1UEAwwHVGVzdCBDQTAgFw0yNjEyMjkxNTI4MTdaGA8yMTI2MTIwNTE1
MjgxN1owEjEQMA4GA1UEAwwHVGVzdCBDQTBZMBMGByqGSM49AgEGCCqGSM49AwEH
A0IABEDRviSDs0KRiMKn0VJNLh1ONwj8NWL28neUVWDeCmR/+Nx6Sh5NobO8F7J9
DVUmCdb7GiTaRQ2rjNNW8T3jRZ6jMjAwMB0GA1UdDgQWBBR8EANfc3XARSF2wYdk
NjVhE4ZuRTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIDVjbgYp
dV8joYYsbw87TSvn2naEqvI13BLgKppfw6xpAiAcAfG3P5oXhk/yrrCbUNkuu/tv
iXCva2lvBbv3col4HQ==
-----END CERTIFICATE-----
";

const NODE: &str = "\
-----BEGIN CERTIFICATE-----
MIIBNzCB3qADAgECAhQIj9Bm3EbBoYJ6XL0fhDs4yhwcEzAKBggqhkjOPQQDAjAS
MRAwDgYDVQQDDAdUZXN0IENBMCAXDTI2MTIyOTE1MjgxN1oYDzIxMjYxMjA1MTUy
ODE3WjAPMQ0wCwYDVQQDDARub2RlMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE
dmidNgHyHenehk+t08bG2QfqodlOmvWqBNeTzK2yiUILJogqmaH8c58WE+wdnAAD
riqmPKGyOTjkohnGkiJFiqMTMBEwDwYDVR0RBAgwBocEfwAAATAKBggqhkjOPQQD
AgNIADBFAiEA3Wpyn/V86aokgq2TBU3Xb2Lh9YxokOnZhpCo90QCyGgCIDYbBQ6+
8z9hWEHp+Z1akeYKbB5lGIrdlDpJvQGGzP4z
-----END CERTIFICATE-----
";

const NODE_KEY: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg6xumVX5GaYbiuH4u
CFE6Ts8EGtjMevtS6JYgzLfL+S2hRANCAAR2aJ02AfId6d6GT63TxsbZB+qh2U6a
9aoE15PMrbKJQgsmiCqZofxznxYT7B2cAAOuKqY8obI5OOSiGcaSIkWK
-----END PRIVATE KEY-----
";
