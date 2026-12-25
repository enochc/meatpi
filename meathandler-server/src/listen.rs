//! Listening sockets that don't collect dead connections.
//!
//! A client can vanish without saying goodbye: a room scanner gives up on a
//! report, a phone leaves the house. The server never hears about it, and each
//! such connection holds an open file until the limit is reached and nobody
//! can connect any more. Two things prevent that:
//!
//! - TCP keepalive on every port: the kernel checks on a silent peer now and
//!   then, and closes the connection when it is gone.
//! - On the plain HTTP port, where the scanners report, a connection that
//!   sends no request is closed after [`HEADER_TIMEOUT`].

use std::{
    future::Future,
    io,
    net::{SocketAddr, TcpListener},
    pin::Pin,
    time::Duration,
};

use axum_server::{accept::Accept, Server};
use hyper_util::rt::TokioTimer;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;

/// How long a connection on the plain HTTP port may wait without sending a
/// request, both when new and between requests. Requests already being
/// answered, such as a held one, are not affected.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Silence before the first keepalive check. Long, so an idle phone on mobile
/// data is hardly ever woken.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(600);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_RETRIES: u32 = 4;

/// Listen on `addr`. Accepted connections inherit the keepalive settings.
pub fn bind(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    let listener = TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("listen on {addr}: {e}"))?;
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    SockRef::from(&listener).set_tcp_keepalive(&keepalive)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Drops a connection whose first byte doesn't arrive in time. hyper's own
/// header timeout only starts after that byte, so it can't do this part.
#[derive(Clone)]
pub struct FirstByte(Duration);

impl<S: Send + 'static> Accept<TcpStream, S> for FirstByte {
    type Stream = TcpStream;
    type Service = S;
    type Future = Pin<Box<dyn Future<Output = io::Result<(TcpStream, S)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let limit = self.0;
        Box::pin(async move {
            // peek, because readable() can report ready with nothing there.
            tokio::time::timeout(limit, stream.peek(&mut [0])).await??;
            Ok((stream, service))
        })
    }
}

/// The plain HTTP server, which closes connections that send no request.
pub fn http(listener: TcpListener) -> Server<FirstByte> {
    http_with_timeout(listener, HEADER_TIMEOUT)
}

fn http_with_timeout(listener: TcpListener, timeout: Duration) -> Server<FirstByte> {
    let mut server = axum_server::from_tcp(listener).acceptor(FirstByte(timeout));
    server.http_builder().http1().timer(TokioTimer::new()).header_read_timeout(timeout);
    server
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time::timeout,
    };

    async fn start() -> SocketAddr {
        let listener = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/", get(|| async { "ok" })).route(
            "/held",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(900)).await;
                "held"
            }),
        );
        let server = http_with_timeout(listener, Duration::from_millis(300));
        tokio::spawn(server.serve(app.into_make_service()));
        addr
    }

    /// Everything the server sends until it closes the connection.
    async fn until_closed(c: &mut TcpStream) -> String {
        let mut out = Vec::new();
        timeout(Duration::from_secs(5), c.read_to_end(&mut out)).await.expect("connection left open").unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn closes_a_connection_that_never_sends_a_request() {
        let mut c = TcpStream::connect(start().await).await.unwrap();
        until_closed(&mut c).await;
    }

    #[tokio::test]
    async fn closes_a_connection_that_goes_quiet_after_a_request() {
        let mut c = TcpStream::connect(start().await).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        assert!(until_closed(&mut c).await.ends_with("ok"));
    }

    #[tokio::test]
    async fn a_held_request_outlasts_the_timeout() {
        let mut c = TcpStream::connect(start().await).await.unwrap();
        c.write_all(b"GET /held HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        assert!(until_closed(&mut c).await.ends_with("held"));
    }

    #[tokio::test]
    async fn accepted_connections_have_keepalive() {
        let listener = tokio::net::TcpListener::from_std(bind("127.0.0.1:0".parse().unwrap()).unwrap()).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        assert!(SockRef::from(&accepted).keepalive().unwrap());
    }
}
