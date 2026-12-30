//! A minimal HTTP/1.1 server for tests that need a real socket on the other
//! side of an HTTP client: an identity provider, another cluster node.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub(crate) struct TestServer {
    /// `http://127.0.0.1:<port>/`
    pub base_url: String,
    connections: Arc<AtomicUsize>,
}

impl TestServer {
    /// Connections accepted so far: any request to the server opens one.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// Answers each request with the status and body `respond` gives for its
/// path, or closes the connection unanswered on `None`. It serves until the
/// test's runtime ends.
pub(crate) async fn serve<F>(respond: F) -> TestServer
where
    F: Fn(&str) -> Option<(u16, String)> + Send + Sync + 'static,
{
    serve_with_base(move |_, path| respond(path)).await
}

/// Like [`serve`], for answers that need the server's own base URL.
pub(crate) async fn serve_with_base<F>(respond: F) -> TestServer
where
    F: Fn(&str, &str) -> Option<(u16, String)> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let server = TestServer {
        base_url: base_url.clone(),
        connections: connections.clone(),
    };
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            connections.fetch_add(1, Ordering::SeqCst);
            let respond = respond.clone();
            let base_url = base_url.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&request);
                let path = head.split_whitespace().nth(1).unwrap_or("/");
                let Some((status, body)) = respond(&base_url, path) else {
                    return;
                };
                let response = format!(
                    "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    server
}

/// Sends `response` as it is to whatever arrives, then closes: for answers no
/// well-behaved server gives, such as plain HTTP to a TLS hello or a body
/// shorter than announced.
pub(crate) async fn serve_raw(response: &'static str) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let server = TestServer {
        base_url,
        connections: connections.clone(),
    };
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            connections.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                // Wait for the client to speak first, whatever it says.
                let mut buffer = [0u8; 4096];
                if matches!(socket.read(&mut buffer).await, Ok(0) | Err(_)) {
                    return;
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    server
}

/// A request as [`serve_keep_alive`] hands it to the responder.
pub(crate) struct TestRequest {
    pub method: String,
    pub path: String,
    /// Request line and headers.
    pub head: String,
}

/// Status, extra header lines (each ending in `\r\n`) and body.
pub(crate) type TestResponse = (u16, String, String);

/// Like [`serve`], but keeps connections open between requests as real servers
/// do, so that [`TestServer::connections`] shows whether a client reuses them.
pub(crate) async fn serve_keep_alive<F>(respond: F) -> TestServer
where
    F: Fn(&TestRequest) -> TestResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let server = TestServer {
        base_url: format!("http://{}/", listener.local_addr().unwrap()),
        connections: connections.clone(),
    };
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            connections.fetch_add(1, Ordering::SeqCst);
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut received = Vec::new();
                loop {
                    let head_end = loop {
                        if let Some(at) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        if matches!(socket.read_buf(&mut received).await, Ok(0) | Err(_)) {
                            return;
                        }
                    };
                    let head = String::from_utf8_lossy(&received[..head_end]).into_owned();
                    let body_len = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                    while received.len() < head_end + body_len {
                        if matches!(socket.read_buf(&mut received).await, Ok(0) | Err(_)) {
                            return;
                        }
                    }
                    received.drain(..head_end + body_len);
                    let mut words = head.split_whitespace().map(str::to_owned);
                    let request = TestRequest {
                        method: words.next().unwrap_or_default(),
                        path: words.next().unwrap_or_default(),
                        head,
                    };
                    let (status, headers, body) = respond(&request);
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\n{headers}content-length: {}\r\n\r\n{}",
                        body.len(),
                        if request.method == "HEAD" { "" } else { &body },
                    );
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    server
}

/// Answers with `200 OK` over TLS, as `127.0.0.1` with a certificate of the CA
/// in [`flight_test_certs`](crate::utils::arrow::flight_test_certs).
pub(crate) async fn serve_tls() -> TestServer {
    use crate::{
        handlers::http::modal::ssl_acceptor::get_ssl_acceptor, utils::arrow::flight_test_certs,
    };
    let certs = flight_test_certs::write();
    let file = |name| Some(certs.path().join(name));
    let config = get_ssl_acceptor(&file("node.pem"), &file("node.key"), &None);
    let config = Arc::new(config.unwrap().unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let server = TestServer {
        base_url: format!("https://{}/", listener.local_addr().unwrap()),
        connections: connections.clone(),
    };
    // It ends with the process.
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for socket in listener.incoming() {
            connections.fetch_add(1, Ordering::SeqCst);
            let tls = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut client = rustls::StreamOwned::new(tls, socket.unwrap());
            if matches!(client.read(&mut [0; 4096]), Ok(read) if read > 0) {
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = client.write_all(answer);
                client.conn.send_close_notify();
                let _ = client.flush();
            }
        }
    });
    server
}
