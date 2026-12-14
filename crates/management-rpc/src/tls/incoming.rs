use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, Stream};
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use super::TlsEvent;

/// Concurrent bounded handshakes. Dropping the stream drops pending handshake
/// futures and their sockets without leaving detached tasks behind.
pub struct TlsIncoming {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    pending: FuturesUnordered<BoxFuture<'static, io::Result<TlsStream<TcpStream>>>>,
    timeout: Duration,
    max_pending: usize,
    alerts: Arc<dyn Fn(TlsEvent) + Send + Sync>,
}

impl TlsIncoming {
    pub(super) fn new(
        listener: TcpListener,
        config: ServerConfig,
        timeout: Duration,
        max_pending: usize,
        alerts: Arc<dyn Fn(TlsEvent) + Send + Sync>,
    ) -> Self {
        Self {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            pending: FuturesUnordered::new(),
            timeout,
            max_pending,
            alerts,
        }
    }
}

impl Stream for TlsIncoming {
    type Item = io::Result<TlsStream<TcpStream>>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        // Bound work per poll while continuing to drive all existing handshakes.
        for _ in 0..32 {
            match Pin::new(&mut this.pending).poll_next(context) {
                Poll::Ready(Some(Ok(connection))) => return Poll::Ready(Some(Ok(connection))),
                Poll::Ready(Some(Err(_))) => {
                    (this.alerts)(TlsEvent::HandshakeRejected);
                    continue;
                }
                _ => {}
            }
            if this.pending.len() >= this.max_pending {
                return Poll::Pending;
            }
            match this.listener.poll_accept(context) {
                Poll::Ready(Ok((connection, _))) => {
                    let acceptor = this.acceptor.clone();
                    let timeout = this.timeout;
                    this.pending.push(Box::pin(async move {
                        tokio::time::timeout(timeout, acceptor.accept(connection))
                            .await
                            .map_err(|_| {
                                io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timeout")
                            })?
                    }));
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                Poll::Pending => return Poll::Pending,
            }
        }
        context.waker().wake_by_ref();
        Poll::Pending
    }
}
