//! Real prior-knowledge H2 peer for downstream completion acceptance.
use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Error = Box<dyn std::error::Error + Send + Sync>;

fn argument(name: &str) -> Option<String> {
    let args = std::env::args().collect::<Vec<_>>();
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}
fn required(name: &str) -> Result<String, Error> {
    argument(name).ok_or_else(|| format!("missing {name}").into())
}
fn reset_requested(control: &Path, id: u32) -> bool {
    control.join(format!("reset-{id}")).exists()
}

async fn request(
    mut sender: h2::client::SendRequest<Bytes>,
    ordinal: u8,
    address: String,
    input: PathBuf,
    session: String,
    output: PathBuf,
    control: PathBuf,
) -> Result<(), Error> {
    let bytes = std::fs::read(input)?;
    std::future::poll_fn(|context| sender.poll_ready(context)).await?;
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("http://{address}/v1/responses"))
        .header("authorization", "Bearer enterprise-client-v1")
        .header("content-type", "application/json")
        .header("content-length", bytes.len())
        .header("session-id", &session)
        .header("thread-id", &session)
        .body(())?;
    let (response, mut sending) = sender.send_request(request, false)?;
    let id = sending.stream_id().as_u32();
    sending.send_data(Bytes::from(bytes), true)?;
    println!("{{\"event\":\"request_sent\",\"request_ordinal\":{ordinal},\"stream_id\":{id}}}");
    let mut response = std::pin::pin!(response);
    let mut reset = false;
    let reset_after = argument(&format!("--reset-after-bytes-{id}"))
        .map(|value| value.parse::<usize>())
        .transpose()?;
    let response = loop {
        tokio::select! {
            result = &mut response => break result,
            _ = tokio::time::sleep(Duration::from_millis(5)) => {
                if !reset && reset_requested(&control, id) {
                    sending.send_reset(h2::Reason::CANCEL);
                    reset = true;
                    println!("{{\"event\":\"reset_sent\",\"stream_id\":{id}}}");
                }
            }
        }
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            println!(
                "{{\"event\":\"stream_failed\",\"stream_id\":{id},\"reset\":{},\"before_headers\":true}}",
                error.is_reset()
            );
            std::fs::write(output.join(format!("stream-{id}.body")), [])?;
            return Ok(());
        }
    };
    let status = response.status().as_u16();
    println!("{{\"event\":\"response_headers\",\"stream_id\":{id},\"status\":{status}}}");
    let mut body = response.into_body();
    let mut received = Vec::new();
    let mut ended = false;
    let mut released_before_reset = 0usize;
    loop {
        tokio::select! {
            chunk = body.data() => {
                match chunk {
                    Some(Ok(bytes)) => {
                        received.extend_from_slice(&bytes);
                        if !reset && reset_after.is_some_and(|threshold| received.len() >= threshold) {
                            // Withhold this chunk's credit before resetting; the large
                            // terminal cannot finish through the remaining H2 window.
                            sending.send_reset(h2::Reason::CANCEL);
                            reset = true;
                            println!("{{\"event\":\"reset_sent\",\"stream_id\":{id},\"during_data\":true,\"initial_stream_window\":65535,\"released_before_reset\":{released_before_reset},\"total_bytes\":{}}}", received.len());
                        } else {
                            body.flow_control().release_capacity(bytes.len())?;
                            if !reset { released_before_reset += bytes.len(); }
                        }
                        println!("{{\"event\":\"response_data\",\"stream_id\":{id},\"bytes\":{},\"total_bytes\":{}}}", bytes.len(), received.len());
                    }
                    Some(Err(error)) => {
                        println!("{{\"event\":\"stream_failed\",\"stream_id\":{id},\"reset\":{},\"before_headers\":false}}", error.is_reset());
                        break;
                    }
                    None => {
                        let _ = body.trailers().await?;
                        ended = true;
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(5)) => {
                if !reset && reset_requested(&control, id) {
                    sending.send_reset(h2::Reason::CANCEL);
                    reset = true;
                    println!("{{\"event\":\"reset_sent\",\"stream_id\":{id}}}");
                }
            }
        }
    }
    std::fs::write(output.join(format!("stream-{id}.body")), &received)?;
    let hash = Sha256::digest(&received);
    println!(
        "{{\"event\":\"stream_complete\",\"stream_id\":{id},\"status\":{status},\"end_stream_observed\":{ended},\"bytes\":{},\"sha256\":\"{hash:x}\"}}",
        received.len()
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let address = required("--address")?;
    let first = PathBuf::from(required("--request1")?);
    let output = PathBuf::from(required("--output")?);
    let control = PathBuf::from(required("--control")?);
    std::fs::create_dir_all(&output)?;
    std::fs::create_dir_all(&control)?;
    let keep_alive = argument("--keep-alive-ms")
        .map(|value| value.parse::<u64>())
        .transpose()?
        .unwrap_or(10_000);
    let socket = tokio::net::TcpStream::connect(&address).await?;
    let mut builder = h2::client::Builder::new();
    builder.initial_window_size(65_535);
    let (sender, connection) = builder.handshake(socket).await?;
    println!("{{\"event\":\"connection_ready\",\"initial_stream_window\":65535}}");
    let driver = tokio::spawn(connection);
    let first = request(
        sender.clone(),
        1,
        address.clone(),
        first,
        argument("--session1").unwrap_or_else(|| "t31-stream-1".into()),
        output.clone(),
        control.clone(),
    );
    let result = {
        let work = async {
            if let Some(second) = argument("--request2") {
                // Both streams share this connection; report the actual ID allocation.
                let second = request(
                    sender.clone(),
                    2,
                    address.clone(),
                    PathBuf::from(second),
                    argument("--session2").unwrap_or_else(|| "t31-stream-3".into()),
                    output.clone(),
                    control.clone(),
                );
                let (a, b) = tokio::join!(first, second);
                a?;
                b?;
            } else {
                first.await?;
            }
            Ok::<(), Error>(())
        };
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => break result,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    if control.join("close-connection").exists() {
                        driver.abort();
                        println!("{{\"event\":\"connection_closed_by_control\"}}");
                        return Ok(());
                    }
                }
            }
        }
    };
    result?;
    println!("{{\"event\":\"all_streams_complete_connection_held\"}}");
    let deadline = Instant::now() + Duration::from_millis(keep_alive);
    while Instant::now() < deadline && !control.join("close-connection").exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(sender);
    driver.abort();
    let _ = driver.await;
    println!("{{\"event\":\"connection_closed_after_streams\"}}");
    Ok(())
}
