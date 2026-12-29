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
    mime::{self, Mime},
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
    let accepted = accepts_both_alike(request.headers().get_all(ACCEPT_ENCODING));
    let response = next.call(request).await?;
    Ok(response.map_body(|head, body| {
        let kind = head.headers().get(CONTENT_TYPE);
        if accepted && is_compressible(kind) && matches!(body.size(), BodySize::Sized(_)) {
            EitherBody::left(Encoder::response(ContentEncoding::Zstd, head, body))
        } else {
            EitherBody::right(body)
        }
    }))
}

/// Whether `accepted`, all the `Accept-Encoding` headers of a request, lists
/// zstd and brotli and ranks nothing. A client that weighs its encodings gets
/// what it asked for.
fn accepts_both_alike<'a>(accepted: impl Iterator<Item = &'a HeaderValue>) -> bool {
    let (mut brotli, mut zstd) = (false, false);
    for value in accepted {
        let Some(value) = value.to_str().ok().filter(|value| !value.contains(';')) else {
            return false;
        };
        for encoding in value.split(',').map(str::trim) {
            brotli |= encoding.eq_ignore_ascii_case("br");
            zstd |= encoding.eq_ignore_ascii_case("zstd");
        }
    }
    brotli && zstd
}

/// The rule of `Compress`: everything but videos and images, except SVG.
fn is_compressible(content_type: Option<&HeaderValue>) -> bool {
    let kind = content_type.and_then(|kind| kind.to_str().ok()?.parse::<Mime>().ok());
    kind.is_none_or(|kind| match kind.type_() {
        mime::IMAGE => kind.subtype() == mime::SVG,
        mime::VIDEO => false,
        _ => true,
    })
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
        let image = |kind: web::Path<String>| async move {
            HttpResponse::Ok()
                .content_type(kind.into_inner())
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
            .route("/as/{kind:.*}", web::get().to(image))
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
            // Several headers count as one list.
            ("/json", "gzip\nbr, zstd", Some("zstd")),
            ("/json", "gzip, br\nzstd", Some("zstd")),
            ("/json", "br, zstd\nzstd;q=0", Some("br")),
            ("/as/image/png", "gzip, deflate, br, zstd", None),
            ("/as/IMAGE/PNG", "br, zstd", None),
            ("/as/Video/mp4", "br, zstd", None),
            ("/as/image/svg+xml", "br, zstd", Some("zstd")),
            // Its first rows would reach the client later than with brotli.
            ("/streamed", "gzip, deflate, br, zstd", Some("br")),
            ("/streamed", "zstd", Some("zstd")),
        ] {
            let mut request = test::TestRequest::get().uri(path);
            for header in accepted.split('\n') {
                request = request.append_header((ACCEPT_ENCODING, header));
            }
            let response = test::call_service(&app, request.to_request()).await;
            let encodings = response.headers().get_all(CONTENT_ENCODING);
            let encodings: Vec<_> = encodings.map(|value| value.to_str().unwrap()).collect();
            assert_eq!(encodings, Vec::from_iter(chosen), "{path} {accepted}");
        }
    }
}
