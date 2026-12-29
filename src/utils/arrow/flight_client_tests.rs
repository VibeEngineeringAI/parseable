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

//! What the querier asks ingestors for, and how, against real sockets.

use std::time::Duration;

use tokio::{io::AsyncReadExt, net::TcpListener};

use super::run_do_get_rpc;
use crate::handlers::http::modal::{IngestorMetadata, NodeType};

fn metadata(port: u16) -> IngestorMetadata {
    IngestorMetadata::new(
        "0".into(),
        "http://127.0.0.1:0/".into(),
        "bucket".into(),
        "node",
        "password",
        format!("node-{port}"),
        port.to_string(),
        None,
        NodeType::Ingestor,
    )
}

/// An ingestor may send this much before it hears back. With the default of
/// 64 KB a large answer waits for many round trips.
#[tokio::test]
async fn ingestors_may_send_megabytes_ahead() {
    const PREFACE: usize = 24;
    const SETTINGS: u8 = 4;
    const WINDOW_UPDATE: u8 = 8;
    const INITIAL_WINDOW_SIZE: [u8; 2] = [0, 4];

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(run_do_get_rpc(metadata(port), "{}".into()));
    let (mut client, _) = listener.accept().await.unwrap();
    client.read_exact(&mut [0; PREFACE]).await.unwrap();
    // What HTTP/2 starts with: one window per stream, one for the connection.
    let mut windows = (65_535, 65_535);
    let announced = async {
        while windows != (16 << 20, 32 << 20) {
            let mut header = [0; 9];
            client.read_exact(&mut header).await.unwrap();
            let [a, b, c, kind, _, stream @ ..] = header;
            let mut payload = vec![0; u32::from_be_bytes([0, a, b, c]) as usize];
            client.read_exact(&mut payload).await.unwrap();
            let number = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
            match kind {
                SETTINGS => {
                    for setting in payload.chunks(6) {
                        if setting[..2] == INITIAL_WINDOW_SIZE {
                            windows.0 = number(&setting[2..]);
                        }
                    }
                }
                WINDOW_UPDATE if stream == [0; 4] => windows.1 += number(&payload),
                _ => {}
            }
        }
    };
    let announced = tokio::time::timeout(Duration::from_secs(5), announced).await;
    assert!(announced.is_ok(), "the windows stayed at {windows:?} bytes");
}
