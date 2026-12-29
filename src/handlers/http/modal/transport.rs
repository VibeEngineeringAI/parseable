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

//! How responses travel to clients and other nodes.

use std::{any::Any, fmt};

use actix_http::{Request, Response, encoding::Encoder};
use actix_service::IntoServiceFactory;
use actix_web::{
    App, Error, HttpServer,
    body::{BodySize, EitherBody, MessageBody},
    dev::{AppConfig, Extensions, ServiceFactory, ServiceRequest, ServiceResponse},
    http::header::{ACCEPT_ENCODING, CONTENT_TYPE, ContentEncoding, HeaderValue},
    middleware::{Compress, Next, from_fn},
    rt::net::TcpStream,
};

/// The HTTP server of a node, before its limits and addresses are set.
pub(super) fn http_server<F, I, S, B>(app: F) -> HttpServer<F, I, S, B>
where
    F: Fn() -> I + Send + Clone + 'static,
    I: IntoServiceFactory<S, Request>,
    S: ServiceFactory<Request, Config = AppConfig> + 'static,
    S::Error: Into<Error>,
    S::InitError: fmt::Debug,
    S::Response: Into<Response<B>>,
    B: MessageBody + 'static,
{
    HttpServer::new(app).on_connect(send_without_delay)
}

/// Turns Nagle's algorithm off.
///
/// A compressed response goes out in several writes, as its length is not
/// known up front. With Nagle's algorithm the last one waits until the client
/// acknowledges the first, which it delays by up to 40 ms.
fn send_without_delay(connection: &dyn Any, _: &mut Extensions) {
    type Tls = actix_tls::accept::rustls_0_23::TlsStream<TcpStream>;
    let stream = connection
        .downcast_ref::<TcpStream>()
        .or_else(|| connection.downcast_ref::<Tls>().map(|tls| tls.get_ref().0));
    if let Some(stream) = stream
        && let Err(error) = stream.set_nodelay(true)
    {
        // The connection works without it, only slower.
        tracing::debug!("Could not set TCP_NODELAY: {error}");
    }
}

/// Compresses the responses of `app` as each client accepts it.
pub(super) fn compressed<S, B>(
    app: App<S>,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<impl MessageBody>,
        Error = Error,
        InitError = (),
    >,
>
where
    S: ServiceFactory<
            ServiceRequest,
            Config = (),
            Response = ServiceResponse<B>,
            Error = Error,
            InitError = (),
        > + 'static,
    B: MessageBody + 'static,
{
    app.wrap(from_fn(prefer_zstd)).wrap(Compress::default())
}

/// Compresses a response with zstd if the client accepts that as readily as
/// brotli. `Compress`, which leaves such a response alone, would choose brotli,
/// which takes about twice the time here for a larger query response.
///
/// Not for a response that is still being produced: zstd holds back up to
/// 128 KiB of it, several times as much as brotli.
async fn prefer_zstd<B: MessageBody + 'static>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<Encoder<B>, B>>, Error> {
    let accepted = request
        .headers()
        .get(ACCEPT_ENCODING)
        .is_some_and(accepts_both_alike);
    let response = next.call(request).await?;
    Ok(response.map_body(|head, body| {
        let is_media = head.headers().get(CONTENT_TYPE).is_some_and(|kind| {
            kind.as_bytes().starts_with(b"image/") || kind.as_bytes().starts_with(b"video/")
        });
        if accepted && !is_media && matches!(body.size(), BodySize::Sized(_)) {
            EitherBody::left(Encoder::response(ContentEncoding::Zstd, head, body))
        } else {
            EitherBody::right(body)
        }
    }))
}

/// Whether `accepted` lists zstd and brotli and ranks nothing. A client that
/// weighs its encodings gets what it asked for.
fn accepts_both_alike(accepted: &HeaderValue) -> bool {
    let Ok(accepted) = accepted.to_str() else {
        return false;
    };
    let listed = |name: &str| {
        accepted
            .split(',')
            .any(|encoding| encoding.trim().eq_ignore_ascii_case(name))
    };
    !accepted.contains(';') && listed("br") && listed("zstd")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use actix_web::{HttpResponse, http::header::CONTENT_ENCODING, test, web};
    use futures::{StreamExt, stream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[actix_web::test]
    async fn responses_do_not_wait_for_acknowledgements() {
        let two_writes = || async {
            let parts = stream::iter(["first", "second"]).then(|part| async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                Ok::<_, Error>(web::Bytes::from_static(part.as_bytes()))
            });
            HttpResponse::Ok().streaming(Box::pin(parts))
        };
        let server = http_server(move || App::new().route("/", web::get().to(two_writes)))
            .workers(1)
            .disable_signals()
            .bind(("127.0.0.1", 0))
            .unwrap();
        let address = server.addrs()[0];
        let server = server.run();
        let handle = server.handle();
        actix_web::rt::spawn(server);

        let mut client = TcpStream::connect(address).await.unwrap();
        let mut took = Vec::new();
        for _ in 0..40 {
            let asked = Instant::now();
            client
                .write_all(b"GET / HTTP/1.1\r\nhost: a\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            while !response.ends_with(b"0\r\n\r\n") {
                assert_ne!(client.read_buf(&mut response).await.unwrap(), 0);
            }
            took.push(asked.elapsed());
        }
        // A new connection is acknowledged without delay at first. Later on,
        // every response would take 40 ms.
        let fastest = took[20..].iter().min().unwrap();
        assert!(*fastest < Duration::from_millis(30), "{took:?}");
        handle.stop(false).await;
    }

    #[actix_web::test]
    async fn zstd_is_chosen_unless_the_client_ranks_encodings() {
        let json = || async {
            HttpResponse::Ok()
                .content_type("application/json")
                .body("[1]".repeat(1000))
        };
        let image = || async {
            HttpResponse::Ok()
                .content_type("image/png")
                .body("png".repeat(1000))
        };
        let streamed = || async {
            let rows = stream::iter([Ok::<_, Error>(web::Bytes::from_static(b"{}"))]);
            HttpResponse::Ok()
                .content_type("application/x-ndjson")
                .streaming(rows)
        };
        let app = compressed(App::new())
            .route("/json", web::get().to(json))
            .route("/image", web::get().to(image))
            .route("/streamed", web::get().to(streamed));
        let app = test::init_service(app).await;
        for (path, accepted, chosen) in [
            ("/json", "gzip, deflate, br, zstd", Some("zstd")),
            ("/json", "zstd,BR", Some("zstd")),
            ("/json", "gzip, br", Some("br")),
            ("/json", "gzip", Some("gzip")),
            ("/json", "identity", None),
            ("/json", "br;q=1.0, zstd;q=0.5", Some("br")),
            ("/json", "br;q=0.5, zstd;q=0.8", Some("zstd")),
            ("/image", "gzip, deflate, br, zstd", None),
            // Its first rows would reach the client later than with brotli.
            ("/streamed", "gzip, deflate, br, zstd", Some("br")),
            ("/streamed", "zstd", Some("zstd")),
        ] {
            let request = test::TestRequest::get()
                .uri(path)
                .insert_header((ACCEPT_ENCODING, accepted))
                .to_request();
            let response = test::call_service(&app, request).await;
            let encodings = response.headers().get_all(CONTENT_ENCODING);
            let encodings: Vec<_> = encodings.map(|value| value.to_str().unwrap()).collect();
            assert_eq!(encodings, Vec::from_iter(chosen), "{path} {accepted}");
        }
    }
}
