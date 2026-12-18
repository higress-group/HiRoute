//! A bounded internal scrape listener, independent of model admission and WAL ownership.
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hiroute_gateway::server::core_runtime::observation::wal::WalMetrics;

const REQUEST_LIMIT: usize = 8192;
const RESPONSE_LIMIT: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct WalMetricsListener {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    #[cfg(test)]
    address: SocketAddr,
}

impl WalMetricsListener {
    pub(crate) fn start(address: SocketAddr, metrics: Arc<WalMetrics>) -> io::Result<Self> {
        Self::start_renderer(address, move || metrics.render_prometheus())
    }

    fn start_renderer(
        address: SocketAddr,
        render: impl Fn() -> String + Send + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        #[cfg(test)]
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("wal-metrics-http".into())
            .spawn(move || {
                while !running.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = respond(stream, &render, &running);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(25));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            #[cfg(test)]
            address,
        })
    }
}

impl Drop for WalMetricsListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn expired(stop: &AtomicBool, deadline: Instant) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(())
    }
}

fn respond(
    mut stream: TcpStream,
    render: &impl Fn() -> String,
    stop: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    let status = loop {
        expired(stop, deadline)?;
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                request.extend_from_slice(&chunk[..count]);
                if request.len() > REQUEST_LIMIT {
                    break "431 Request Header Fields Too Large";
                }
                if request.windows(4).any(|value| value == b"\r\n\r\n") {
                    break match request.split(|byte| *byte == b'\r').next() {
                        Some(b"GET /metrics HTTP/1.1" | b"GET /metrics HTTP/1.0") => "200 OK",
                        Some(line) if line.starts_with(b"GET ") => "404 Not Found",
                        _ => "405 Method Not Allowed",
                    };
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    };
    let mut body = if status == "200 OK" {
        render()
    } else {
        String::new()
    };
    let status = if body.len() > RESPONSE_LIMIT {
        body.clear();
        "503 Service Unavailable"
    } else {
        status
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len(),
    );
    let mut remaining = response.as_bytes();
    while !remaining.is_empty() {
        expired(stop, deadline)?;
        match stream.write(remaining) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => remaining = &remaining[count..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn scrape(address: SocketAddr, request: &[u8]) -> String {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    fn private_listener_serves_only_metrics_and_closes_each_connection() {
        let renders = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&renders);
        let listener =
            WalMetricsListener::start_renderer("127.0.0.1:0".parse().unwrap(), move || {
                count.fetch_add(1, Ordering::Relaxed);
                "hiroute_wal_pending_records 2\n".into()
            })
            .unwrap();
        let result = scrape(
            listener.address,
            b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(result.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(result.contains("Content-Type: text/plain; version=0.0.4"));
        assert!(result.contains("Connection: close\r\n"));
        assert!(result.ends_with("hiroute_wal_pending_records 2\n"));
        assert!(
            scrape(listener.address, b"GET /v1/models HTTP/1.1\r\n\r\n")
                .starts_with("HTTP/1.1 404")
        );
        assert!(
            scrape(listener.address, b"POST /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405")
        );
        assert_eq!(renders.load(Ordering::Relaxed), 1);
        assert!(WalMetricsListener::start_renderer(listener.address, String::new).is_err());
    }

    #[test]
    fn partial_request_expires_and_shutdown_releases_the_bound_address() {
        let listener =
            WalMetricsListener::start_renderer("127.0.0.1:0".parse().unwrap(), String::new)
                .unwrap();
        let address = listener.address;
        let mut held = TcpStream::connect(address).unwrap();
        held.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        held.write_all(b"GET /metrics HTTP/1.1\r\n").unwrap();
        let mut byte = [0];
        assert_eq!(held.read(&mut byte).unwrap(), 0);
        assert!(scrape(address, b"GET /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
        let mut held = TcpStream::connect(address).unwrap();
        held.write_all(b"GET /").unwrap();
        let start = Instant::now();
        drop(listener);
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(held);
        drop(TcpListener::bind(address).unwrap());
    }

    #[test]
    fn oversized_input_and_output_do_not_publish_metrics() {
        let listener = WalMetricsListener::start_renderer("127.0.0.1:0".parse().unwrap(), || {
            "x".repeat(RESPONSE_LIMIT + 1)
        })
        .unwrap();
        assert!(
            scrape(listener.address, b"GET /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 503")
        );
        let mut request = b"GET /metrics HTTP/1.1\r\nX: ".to_vec();
        request.extend(vec![b'x'; REQUEST_LIMIT]);
        assert!(scrape(listener.address, &request).starts_with("HTTP/1.1 431"));
    }
}
