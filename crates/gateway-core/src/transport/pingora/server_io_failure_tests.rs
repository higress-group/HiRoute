//! Real TCP peers exercise the production connection owner after a writer fault.
use super::*;
use pingora_core::protocols::l4::{stream::Stream as L4Stream, virt};
use std::sync::atomic::{AtomicBool, AtomicUsize};

const UNARMED: usize = usize::MAX;
const PREFIX: &[u8] = b"accepted prefix";

#[derive(Debug)]
struct Fault {
    budget: AtomicUsize,
    flush: bool,
    observed: AtomicBool,
}
#[derive(Debug)]
struct FaultSocket {
    socket: tokio::net::TcpStream,
    fault: Arc<Fault>,
}
impl AsyncRead for FaultSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_read(cx, buf)
    }
}
impl FaultSocket {
    fn failure(&self) -> io::Error {
        self.fault.observed.store(true, Ordering::Release);
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "controlled real-socket writer failure",
        )
    }
}
impl AsyncWrite for FaultSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let budget = this.fault.budget.load(Ordering::Acquire);
        if !this.fault.flush && budget == 0 {
            return Poll::Ready(Err(this.failure()));
        }
        let limit = if this.fault.flush {
            bytes.len()
        } else {
            bytes.len().min(budget)
        };
        match Pin::new(&mut this.socket).poll_write(cx, &bytes[..limit]) {
            Poll::Ready(Ok(n)) => {
                if budget != UNARMED && !this.fault.flush {
                    this.fault.budget.fetch_sub(n, Ordering::AcqRel);
                }
                Poll::Ready(Ok(n))
            }
            result => result,
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.fault.flush && this.fault.budget.load(Ordering::Acquire) != UNARMED {
            return Poll::Ready(Err(this.failure()));
        }
        Pin::new(&mut this.socket).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_shutdown(cx)
    }
}
impl virt::VirtualSocket for FaultSocket {
    fn set_socket_option(&self, _: virt::VirtualSockOpt) -> io::Result<()> {
        Ok(())
    }
}

struct Lifecycle {
    terminal: Arc<tokio::sync::Notify>,
    proof: Arc<AtomicU8>,
}
#[async_trait]
impl GatewayLifecycle for Lifecycle {
    async fn process(
        &self,
        session: &mut dyn GatewaySession,
    ) -> Result<SessionReuse, TransportError> {
        while session.read_request_body().await?.is_some() {}
        session
            .write_response_head(GatewayResponseHead {
                status: StatusCode::OK,
                headers: http::HeaderMap::new(),
            })
            .await?;
        session
            .write_response_body(Bytes::from_static(PREFIX), false)
            .await?;
        self.terminal.notified().await;
        let queued = session
            .write_response_body(Bytes::from(vec![b'x'; 4096]), true)
            .await;
        let completed = if queued.is_ok() {
            session
                .response_write_completion()
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };
        self.proof
            .store(if completed { 1 } else { 2 }, Ordering::Release);
        Ok(SessionReuse::Close)
    }
}

async fn connection_fault(flush: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fault = Arc::new(Fault {
        budget: AtomicUsize::new(UNARMED),
        flush,
        observed: AtomicBool::new(false),
    });
    let terminal = Arc::new(tokio::sync::Notify::new());
    let proof = Arc::new(AtomicU8::new(0));
    let app = Arc::new(GatewayHttpApp::new(Lifecycle {
        terminal: terminal.clone(),
        proof: proof.clone(),
    }));
    let (_shutdown, shutdown) = tokio::sync::watch::channel(false);
    let server_fault = fault.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let stream = L4Stream::from(virt::VirtualSocketStream::new(Box::new(FaultSocket {
            socket,
            fault: server_fault,
        })));
        assert!(
            ServerApp::process_new(&app, Box::new(stream), &shutdown)
                .await
                .is_none()
        );
    });
    let socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = h2::client::handshake(socket).await.unwrap();
    let client = tokio::spawn(connection);
    let (response, _) = sender
        .send_request(
            http::Request::builder()
                .uri("http://gateway.test/")
                .body(())
                .unwrap(),
            true,
        )
        .unwrap();
    let mut body = response.await.unwrap().into_body();
    let first = body.data().await.unwrap().unwrap();
    assert_eq!(first.as_ref(), PREFIX);
    body.flow_control().release_capacity(first.len()).unwrap();
    // The next frame's header plus a small payload prefix reach the real TCP
    // peer before write failure; the peer must never see a complete terminal.
    fault.budget.store(20, Ordering::Release);
    terminal.notify_one();
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(chunk) = body.data().await {
            match chunk {
                Ok(bytes) => body.flow_control().release_capacity(bytes.len()).unwrap(),
                Err(_) => return false,
            }
        }
        true
    })
    .await
    .expect("writer failure left the real TCP peer waiting");
    if !flush {
        assert!(!ended, "a partial END_STREAM cannot complete the response");
    }
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while proof.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("H2 request cleanup did not finish after connection retirement");
    assert!(fault.observed.load(Ordering::Acquire));
    assert_eq!(
        proof.load(Ordering::Acquire),
        2,
        "a failed writer cannot supply delivery proof"
    );
    drop(sender);
    client.abort();
    let _ = client.await;
}

#[tokio::test]
async fn partial_h2_write_failure_retires_real_tcp_connection_and_rejects_completion() {
    tokio::time::timeout(Duration::from_secs(5), connection_fault(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn h2_flush_failure_retires_real_tcp_connection_without_confirming_delivery() {
    tokio::time::timeout(Duration::from_secs(5), connection_fault(true))
        .await
        .unwrap();
}
