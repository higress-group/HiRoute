use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// Opaque TLS bytes still terminate at the real Redis server. Only reply forwarding is held.
pub(crate) struct Proxy {
    pub(crate) endpoint: String,
    pub(crate) hold: Arc<AtomicBool>,
    pub(crate) held: Arc<Notify>,
    release: Arc<Notify>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    pub(crate) async fn start(target: std::net::SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "rediss://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let hold = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let stop = CancellationToken::new();
        let signals = (hold.clone(), held.clone(), release.clone(), stop.clone());
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = signals.3.cancelled() => break,
                    accepted = listener.accept() => {
                        let (downstream, _) = accepted.unwrap();
                        let signals = signals.clone();
                        connections.spawn(async move {
                            let upstream = TcpStream::connect(target).await?;
                            let (mut client_read, mut client_write) = downstream.into_split();
                            let (mut server_read, mut server_write) = upstream.into_split();
                            let send = tokio::io::copy(&mut client_read, &mut server_write);
                            let receive = async {
                                let mut buffer = [0; 16 * 1024];
                                loop {
                                    let size = server_read.read(&mut buffer).await?;
                                    if size == 0 { return Ok::<(), std::io::Error>(()); }
                                    if signals.0.load(Ordering::Acquire) {
                                        signals.1.notify_one();
                                        signals.2.notified().await;
                                    }
                                    client_write.write_all(&buffer[..size]).await?;
                                }
                            };
                            tokio::select! {
                                _ = signals.3.cancelled() => {},
                                _ = send => {},
                                _ = receive => {},
                            }
                            Ok::<(), std::io::Error>(())
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Self {
            endpoint,
            hold,
            held,
            release,
            stop,
            task,
        }
    }

    pub(crate) fn resume(&self) {
        self.hold.store(false, Ordering::Release);
        self.release.notify_waiters();
    }

    pub(crate) async fn shutdown(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}
