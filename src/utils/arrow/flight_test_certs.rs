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

//! Certificates for 127.0.0.1 made for tests and valid until 2125: one that a
//! CA signed, and one that an intermediate CA below it signed.

/// The files `ca/ca.pem`, `node.pem` and `node.key` in a new directory, and
/// `intermediate/ca.pem` and `leaf.pem`, which has the same key.
///
/// Also picks the crypto of rustls as `main` does. Servers use the choice of
/// the process, which rustls cannot make alone in builds with the `kafka`
/// feature, as those contain two.
pub(crate) fn write() -> tempfile::TempDir {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    for ca in ["ca", "intermediate"] {
        std::fs::create_dir(dir.path().join(ca)).unwrap();
    }
    for (name, pem) in [
        ("ca/ca.pem", CA),
        ("node.pem", NODE),
        ("node.key", NODE_KEY),
        ("intermediate/ca.pem", INTERMEDIATE),
        ("leaf.pem", LEAF),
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

const INTERMEDIATE: &str = "\
-----BEGIN CERTIFICATE-----
MIIBRTCB7KADAgECAgIbWTAKBggqhkjOPQQDAjASMRAwDgYDVQQDDAdUZXN0IENB
MCAXDTI2MTIyOTE2NTA1OFoYDzIxMjUxMDMxMTY1MDU4WjAcMRowGAYDVQQDDBFU
ZXN0IEludGVybWVkaWF0ZTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABAVvKofN
z+H9p5KC762KdXJ8ZcOkEyXxRWhIBGN/UDzOjKVpkZ4G6W8XTdlEBWMlvO+YAGT0
q5i+c7hahM87PVWjJjAkMBIGA1UdEwEB/wQIMAYBAf8CAQAwDgYDVR0PAQH/BAQD
AgIEMAoGCCqGSM49BAMCA0gAMEUCIQDdFuY7a+IQ3LQh8EBzA67WIHH7LRdyv5pK
FN9sQlaqPgIgMn3UL3/CconfhA/qeRc1q6LpFfWJbQNBgLY6HSP7kuw=
-----END CERTIFICATE-----
";

const LEAF: &str = "\
-----BEGIN CERTIFICATE-----
MIIBUTCB+KADAgECAgIbWjAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFUZXN0IElu
dGVybWVkaWF0ZTAgFw0yNjEyMjkxNjUwNThaGA8yMTI1MTAyMTE2NTA1OFowFDES
MBAGA1UEAwwJMTI3LjAuMC4xMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEdmid
NgHyHenehk+t08bG2QfqodlOmvWqBNeTzK2yiUILJogqmaH8c58WE+wdnAADriqm
PKGyOTjkohnGkiJFiqMwMC4wIQYDVR0RBBowGIcEfwAAAYcQAAAAAAAAAAAAAAAA
AAAAATAJBgNVHRMEAjAAMAoGCCqGSM49BAMCA0gAMEUCIQCf3nofDDmOvAVHLAYr
aY0Y2rG4dXTexaa5ok2al8+ehQIgZRRlqggEJ9CMwGwsU5H03KwTicroV2VtFEOv
whVBESo=
-----END CERTIFICATE-----
";
