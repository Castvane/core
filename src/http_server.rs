use std::{
    future::Future,
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{Router, body::Body, extract::ConnectInfo, serve::Listener};
use hyper::{Request, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::JoinSet,
    time::Sleep,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const WRITE_IDLE: Duration = Duration::from_secs(30);

/// Bound the time spent waiting for socket write progress, including TLS flushes.
pub(crate) struct WriteDeadline<T> {
    io: T,
    idle: Duration,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl<T> WriteDeadline<T> {
    pub(crate) fn new(io: T) -> Self {
        Self {
            io,
            idle: WRITE_IDLE,
            deadline: None,
        }
    }

    fn check<P>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<P>>,
    ) -> Poll<io::Result<P>> {
        if result.is_ready() {
            self.deadline = None;
            return result;
        }
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.idle)));
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP connection made no write progress",
            )));
        }
        Poll::Pending
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteDeadline<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteDeadline<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, buffer);
        self.check(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write_vectored(cx, buffers);
        self.check(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.io).poll_flush(cx);
        self.check(cx, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.io).poll_shutdown(cx);
        self.check(cx, result)
    }
}

/// Serve HTTP with bounded connections and allow complete uploads from senders
/// that close their write side without waiting for an HTTP response.
pub async fn serve_http<L>(listener: L, router: Router, stop: CancellationToken)
where
    L: Listener,
    L::Addr: Clone + Send + Sync + 'static,
{
    serve_http_with_limits(listener, router, stop, 1024, None).await;
}

pub(crate) async fn serve_http_with_limits<L>(
    mut listener: L,
    router: Router,
    stop: CancellationToken,
    max_connections: usize,
    ops: Option<std::sync::Arc<crate::ops::Operations>>,
) where
    L: Listener,
    L::Addr: Clone + Send + Sync + 'static,
{
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            (io, peer) = listener.accept(), if connections.len() < max_connections.clamp(1, 8192) => {
                let stop = stop.clone();
                let router = router.clone();
                let ops = ops.clone();
                connections.spawn(async move {
                    let _connection = ops.as_ref().map(|ops|ops.connection());
                    let service = service_fn(move |request: Request<Incoming>| {
                        let router = router.clone();
                        let mut request = request.map(Body::new);
                        request.extensions_mut().insert(ConnectInfo(peer.clone()));
                        router.oneshot(request)
                    });
                    let mut builder = http1::Builder::new();
                    builder.half_close(true).timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10));
                    let connection = builder.serve_connection(TokioIo::new(WriteDeadline::new(io)), service);
                    tokio::pin!(connection);
                    tokio::select! {
                        _ = &mut connection => {},
                        _ = stop.cancelled() => {
                            connection.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(Duration::from_secs(5), &mut connection).await;
                        }
                    }
                });
            }
        }
    }
    while connections.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn stalled_writes_time_out_and_progress_clears_the_deadline() {
        let (socket, mut reader) = tokio::io::duplex(1);
        let mut writer = WriteDeadline::new(socket);
        writer.idle = Duration::from_secs(2);
        writer.write_all(b"a").await.unwrap();

        // Poll while the receive buffer is full, without consuming the error deadline.
        {
            let mut write = Box::pin(writer.write_all(b"b"));
            assert!(futures_util::poll!(&mut write).is_pending());
        }
        assert!(writer.deadline.is_some());
        assert_eq!(reader.read_u8().await.unwrap(), b'a');
        writer.write_all(b"b").await.unwrap();
        assert!(writer.deadline.is_none());

        writer.idle = Duration::from_millis(10);
        let error = tokio::time::timeout(Duration::from_secs(2), writer.write_all(b"c"))
            .await
            .expect("stalled write remained pending")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
