// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Answers connections to the API.
//!
//! axum's own `serve` waits forever for a client that stops halfway through a
//! request, or that never asks for anything, and takes any number of them. This
//! one gives up on those, so they can't use up the server's file descriptors and
//! keep everyone else out.

use std::{
    future::Future,
    io,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{Router, body::Body, extract::ConnectInfo, http::Request};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::Sleep,
};
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;
use tracing::{debug, info, warn};

/// How patient the server is.
#[derive(Clone, Copy)]
pub struct Limits {
    /// The most connections at once. Others wait their turn.
    pub connections: usize,
    /// For a request's headers to arrive, and between requests.
    pub headers: Duration,
    /// For more of a request's body to arrive.
    pub body: Duration,
    /// For a client to take more of an answer that doesn't fit in the buffers. One
    /// that is connected to `/events` and only waits isn't affected.
    pub stalled: Duration,
    /// For answers that are on their way when the server stops.
    pub stopping: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            // More than the minute clients may poll at, so that they don't find
            // their connection closing just then.
            headers: Duration::from_secs(75),
            body: Duration::from_secs(60),
            stalled: Duration::from_secs(120),
            stopping: Duration::from_secs(10),
        }
    }
}

/// A connection that fails once nothing could be written for too long.
struct Patient {
    stream: TcpStream,
    most: Duration,
    /// Set while a write is waiting.
    until: Option<Pin<Box<Sleep>>>,
}

impl Patient {
    fn watch<T>(&mut self, done: Poll<io::Result<T>>, cx: &mut Context) -> Poll<io::Result<T>> {
        if done.is_ready() {
            self.until = None;
            return done;
        }
        let most = self.most;
        let until = self
            .until
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(most)));
        match until.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Patient {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Patient {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watch(done, cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        bufs: &[io::IoSlice],
    ) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watch(done, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Answers connections until `stop` is done, and then lets answers finish.
pub async fn serve(listener: TcpListener, router: Router, limits: Limits, stop: impl Future) {
    let free = Arc::new(Semaphore::new(limits.connections));
    let graceful = GracefulShutdown::new();
    let mut stop = pin!(stop);
    loop {
        let next = async {
            let slot = free.clone().acquire_owned().await;
            (slot, listener.accept().await)
        };
        let (slot, accepted) = tokio::select! {
            next = next => next,
            _ = &mut stop => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, say: others may be closed soon.
                warn!("accepting a connection: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        // Finds out about devices that left without saying so.
        let _ = socket2::SockRef::from(&stream).set_keepalive(true);
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let service = service_fn(move |mut request: Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            let request = request.map(|body| Body::new(TimeoutBody::new(limits.body, body)));
            router.clone().oneshot(request)
        });
        let stream = Patient {
            stream,
            most: limits.stalled,
            until: None,
        };
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.headers)
            .serve_connection(TokioIo::new(stream), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                debug!("a connection ended: {e}");
            }
            drop(slot);
        });
    }
    drop(listener);
    let finished = tokio::time::timeout(limits.stopping, graceful.shutdown()).await;
    if finished.is_err() {
        info!("closing connections that are still busy");
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        time::timeout,
    };

    async fn start(
        limits: Limits,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let slow = || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            "slow"
        };
        let endless = || async {
            let zeros = std::iter::repeat_with(|| Ok::<_, io::Error>(vec![0_u8; 65536]));
            Body::from_stream(futures::stream::iter(zeros))
        };
        let router =
            Router::new()
                .route(
                    "/",
                    get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                        peer.ip().to_string()
                    }),
                )
                .route("/echo", axum::routing::post(|body: String| async { body }))
                .route("/slow", get(slow))
                .route("/endless", get(endless));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let serving = tokio::spawn(serve(listener, router, limits, stopped));
        (address, stop, serving)
    }

    fn short() -> Limits {
        Limits {
            connections: 1,
            headers: Duration::from_millis(200),
            body: Duration::from_millis(200),
            stalled: Duration::from_millis(200),
            stopping: Duration::from_millis(1000),
        }
    }

    /// Everything until the server closes the connection.
    async fn rest(stream: &mut TcpStream) -> String {
        let mut all = Vec::new();
        let read = timeout(Duration::from_secs(5), stream.read_to_end(&mut all)).await;
        let _ = read.expect("the server closes it");
        String::from_utf8_lossy(&all).into_owned()
    }

    #[tokio::test]
    async fn someone_who_stops_halfway_doesnt_keep_others_out() {
        let (address, _stop, _serving) = start(short()).await;
        let mut first = TcpStream::connect(address).await.unwrap();
        first.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        // There's room for one.
        let mut second = TcpStream::connect(address).await.unwrap();
        second
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        rest(&mut first).await;
        assert!(rest(&mut second).await.ends_with("127.0.0.1"));
    }

    #[tokio::test]
    async fn a_body_that_never_comes_is_given_up_on() {
        let (address, _stop, _serving) = start(short()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"POST /echo HTTP/1.1\r\nHost: a\r\nContent-Length: 9\r\n\r\nhalf")
            .await
            .unwrap();
        assert!(rest(&mut stream).await.starts_with("HTTP/1.1 400"));
    }

    #[tokio::test]
    async fn a_reader_that_stalls_is_let_go_and_a_slow_answer_isnt() {
        let (address, _stop, _serving) = start(short()).await;
        let mut slow = TcpStream::connect(address).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        assert!(rest(&mut slow).await.ends_with("slow"));

        let mut stalled = TcpStream::connect(address).await.unwrap();
        stalled
            .write_all(b"GET /endless HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        // Takes the only place until then.
        let mut next = TcpStream::connect(address).await.unwrap();
        next.write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        assert!(rest(&mut next).await.contains("200 OK"));
    }

    #[tokio::test]
    async fn answers_finish_when_it_stops_but_not_forever() {
        let limits = Limits {
            connections: 2,
            ..short()
        };
        let (address, stop, serving) = start(limits).await;
        let mut slow = TcpStream::connect(address).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let mut endless = TcpStream::connect(address).await.unwrap();
        endless
            .write_all(b"GET /endless HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let reading = tokio::spawn(async move {
            let mut buf = vec![0; 65536];
            while endless.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();
        assert!(rest(&mut slow).await.ends_with("slow"));
        timeout(Duration::from_secs(5), serving)
            .await
            .unwrap()
            .unwrap();
        reading.abort();
    }
}
