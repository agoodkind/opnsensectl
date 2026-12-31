//! Measure interrupted replies on the real VM 162 transport without recording payloads.
use crate::process::guest;
use crate::process::host;
use crate::process::private_file;
use crate::services;
use crate::services::BRIDGE;
use crate::services::Storage;
use crate::setup;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use opnsense_proto::Client;
use opnsense_proto::v1;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::collections::VecDeque;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::task::Poll;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::ReadBuf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use transport_core::ServiceId;
use transport_local::Listener;
use transport_serial::run_host;
use v1::download_response::Body as Download;
use v1::upload_request::Body as Upload;
use v1::upload_response::Body as Ack;

const MANAGEMENT: &str = "/run/transport-host-162/opnsense.sock";
const DRAINER: &str = "/run/transport-drain-162/bridge.sock";
const WAIT: Duration = Duration::from_secs(20);
const SERIAL_READ: usize = 3;

async fn connect() -> Result<Client> {
    Client::connect(Path::new(MANAGEMENT), WAIT).await
}

// Capture the actual session challenge or the expected SHA-256 text as it
// arrives. Never give the serial decoder the final byte until the check permits it.
struct SerialPort {
    socket: UnixStream,
    target: Vec<u8>,
    challenge: bool,
    recent: VecDeque<u8>,
    reads: usize,
    reached: Option<oneshot::Sender<usize>>,
    release: Option<oneshot::Receiver<()>>,
    withheld: VecDeque<u8>,
}

impl SerialPort {
    fn new(
        socket: UnixStream,
        digest: Option<&str>,
        reached: oneshot::Sender<usize>,
        release: oneshot::Receiver<()>,
    ) -> Self {
        Self {
            socket,
            target: digest.map(str::as_bytes).unwrap_or_default().to_vec(),
            challenge: digest.is_none(),
            recent: VecDeque::new(),
            reads: 0,
            reached: Some(reached),
            release: Some(release),
            withheld: VecDeque::new(),
        }
    }

    fn matches_reply(&mut self, byte: u8) -> bool {
        if self.reached.is_none() || self.target.is_empty() {
            return false;
        }
        if self.challenge {
            let size = transport_core::marker(transport_core::SessionId::from_bytes([0; 16])).len();
            if self.target.len() != size {
                return false;
            }
        }
        if self.recent.len() == self.target.len() {
            self.recent.pop_front();
        }
        self.recent.push_back(byte);
        self.recent == self.target
    }
}

impl AsyncRead for SerialPort {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let port = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if port.withheld.is_empty() {
            let mut bytes = [0; SERIAL_READ];
            let size = output.remaining().min(bytes.len());
            let mut packet = ReadBuf::new(&mut bytes[..size]);
            std::task::ready!(Pin::new(&mut port.socket).poll_read(cx, &mut packet))?;
            port.reads += 1;
            let received = packet.filled();
            for (index, byte) in received.iter().copied().enumerate() {
                if port.matches_reply(byte) {
                    port.withheld.extend(&received[index..]);
                    if let Some(signal) = port.reached.take() {
                        signal
                            .send(port.reads)
                            .map_err(|_| io::ErrorKind::BrokenPipe)?;
                    }
                    if index > 0 {
                        return Poll::Ready(Ok(()));
                    }
                    break;
                }
                output.put_slice(&[byte]);
            }
            if port.withheld.is_empty() {
                return Poll::Ready(Ok(()));
            }
        }
        if let Some(release) = port.release.as_mut() {
            std::task::ready!(Pin::new(release).poll(cx)).map_err(io::Error::other)?;
            port.release = None;
        }
        let count = output.remaining().min(port.withheld.len());
        output.put_slice(&port.withheld.make_contiguous()[..count]);
        port.withheld.drain(..count);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for SerialPort {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let port = self.get_mut();
        let sent = std::task::ready!(Pin::new(&mut port.socket).poll_write(cx, bytes))?;
        if port.challenge && port.reached.is_some() {
            port.target.extend_from_slice(&bytes[..sent]);
        }
        Poll::Ready(Ok(sent))
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

async fn receipt(
    socket: &Path,
    expected: v1::Receipt,
    reached: oneshot::Receiver<usize>,
    release: oneshot::Sender<()>,
) -> Result<Value> {
    let client = Client::connect(socket, WAIT).await?;
    let mut download = Box::pin(complete_download(client, expected));
    // The last chunk and receipt can share an HTTP/2 DATA frame.
    let reads = tokio::select! {
        biased;
        result = &mut download => bail!("The transfer finished before its last byte. {result:?}"),
        observed = reached => observed?,
    };
    tokio::select! {
        biased;
        result = &mut download => bail!("The receipt completed with a missing byte. {result:?}"),
        _ = std::future::ready(()) => {}
    }
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("The receipt relay disconnected"))?;
    let count = download.await?;
    Ok(
        json!({"serial_read_limit":SERIAL_READ, "serial_reads_at_barrier":reads,
        "payload_bytes":count, "pending_until_last_byte":true, "receipts":1, "clean_eof":true}),
    )
}

async fn complete_download(client: Client, expected: v1::Receipt) -> Result<u64> {
    let mut frames = client
        .transfers()
        .download(v1::DownloadRequest {
            source: Some(v1::download_request::Source::Configuration(true)),
        })
        .await?
        .into_inner();
    ensure!(
        matches!(frames.message().await?.and_then(|frame| frame.body),
            Some(Download::TotalBytes(size)) if size == expected.total_bytes),
        "The configuration size differs from the baseline"
    );
    let mut hash = Sha256::new();
    let mut count = 0;
    while count < expected.total_bytes {
        let Some(Download::Chunk(chunk)) = frames.message().await?.and_then(|frame| frame.body)
        else {
            bail!("The configuration ended before all its bytes arrived");
        };
        ensure!(
            chunk.offset == count && !chunk.data.is_empty(),
            "Invalid configuration offset"
        );
        hash.update(&chunk.data);
        count += chunk.data.len() as u64;
    }
    ensure!(
        count == expected.total_bytes && format!("{:x}", hash.finalize()) == expected.sha256,
        "The configuration changed during the transfer"
    );
    let last = frames.message().await?.and_then(|reply| reply.body);
    ensure!(
        last == Some(Download::Finish(expected)),
        "The final receipt did not match the guest configuration"
    );
    ensure!(
        frames.message().await?.is_none(),
        "The client received a duplicate completion"
    );
    Ok(count)
}

async fn serial(socket: &Path, expected: Option<v1::Receipt>) -> Result<Value> {
    let (signal, reached) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let port = SerialPort::new(
        UnixStream::connect(DRAINER).await?,
        expected.as_ref().map(|item| item.sha256.as_str()),
        signal,
        wait,
    );
    let descriptor = format!("/proc/self/fd/{}", port.socket.as_raw_fd());
    let (send, ready) = oneshot::channel();
    let mut session = Box::pin(run_host::<_, UnixStream>(port, |requests| {
        let _ = send.send(requests);
    }));
    let Some(expected) = expected else {
        let reads = tokio::select! {
            result = &mut session => bail!("Serial handshake ended early. {result:?}"),
            _ = ready => bail!("Host accepted a partial serial handshake"),
            seen = reached => seen?,
        };
        let start = Instant::now();
        drop(session);
        let elapsed = start.elapsed();
        ensure!(
            !Path::new(&descriptor).try_exists()? && elapsed < Duration::from_millis(250),
            "Cancelling the handshake did not release the serial connection promptly"
        );
        return Ok(
            json!({"serial_reads_at_barrier":reads, "matching_guest_challenge":true,
            "last_byte_withheld":true, "descriptor_closed":true, "cancel_us":elapsed.as_micros()}),
        );
    };
    let listener = Listener::bind(socket)?;
    let bridge = async {
        let requests = ready.await?;
        let service = ServiceId::try_from("opnsense".to_owned())?;
        let local = listener.accept().await?;
        requests
            .send(transport_serial::Client { service, local })
            .await
            .map_err(|_| anyhow::anyhow!("The private serial bridge stopped"))?;
        std::future::pending::<Result<()>>().await
    };
    tokio::select! {
        result = &mut session => bail!("Serial session closed before the receipt. {result:?}"),
        result = bridge => bail!("Test bridge stopped before transfer completion. {result:?}"),
        result = receipt(socket,expected,reached,release) => result,
    }
}

async fn restore(lab: &setup::Lab, original: &v1::IdentifyResponse) -> Result<()> {
    host(&["systemctl", "start", BRIDGE])?;
    timeout(WAIT, async {
        while !Path::new(MANAGEMENT).try_exists()? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, io::Error>(())
    })
    .await
    .context("The standard bridge did not create its socket")??;
    ensure!(
        connect().await?.identity() == original,
        "The standard bridge returned a different worker"
    );
    lab.check_connection()?;
    ensure!(services::stored()?, "The drainer lost its saved descriptor");
    Ok(())
}

async fn serial_case(
    lab: &setup::Lab,
    path: &Path,
    case: &str,
    identity: &v1::IdentifyResponse,
) -> Result<Value> {
    let expected = if case == "B03" {
        let (receipt, total_bytes) = lab.config()?;
        let sha256 = receipt
            .split_once(" sha256=")
            .context("Missing configuration digest")?
            .1
            .to_owned();
        Some(v1::Receipt {
            total_bytes,
            sha256,
        })
    } else {
        None
    };
    let result = async {
        host(&["systemctl", "stop", BRIDGE])?;
        timeout(WAIT, serial(path, expected))
            .await
            .context("The serial observation timed out")?
    }
    .await;
    if let Err(error) = restore(lab, identity).await {
        if let Err(failure) = result {
            return Err(failure).context(format!("Standard bridge recovery failed. {error:#}"));
        }
        return Err(error);
    }
    result
}

// Pass requests directly to the installed bridge. Hold exactly the DATA frame
// containing the current guest identity or a specific upload's next progress.
async fn relay(
    listener: &Listener,
    marker: Arc<OnceLock<String>>,
    reached: oneshot::Sender<usize>,
    release: oneshot::Receiver<()>,
) -> Result<()> {
    let mut client = listener.accept().await?;
    let mut guest = UnixStream::connect(MANAGEMENT).await?;
    let (mut requests, mut output) = client.split();
    let (mut input, mut upstream) = guest.split();
    let replies = async {
        let mut header = [0_u8; 9];
        loop {
            input.read_exact(&mut header).await?;
            let size = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            ensure!(size <= 65536, "Unexpected HTTP/2 frame size");
            let mut payload = vec![0; size];
            input.read_exact(&mut payload).await?;
            if header[3] == 0
                && marker.get().is_some_and(|needle| {
                    !needle.is_empty()
                        && payload
                            .windows(needle.len())
                            .any(|part| part == needle.as_bytes())
                })
            {
                reached
                    .send(size)
                    .map_err(|_| anyhow::anyhow!("Reply observer stopped"))?;
                release.await?;
                output.write_all(&header).await?;
                output.write_all(&payload).await?;
                return Ok::<_, anyhow::Error>(tokio::io::copy(&mut input, &mut output).await?);
            }
            output.write_all(&header).await?;
            output.write_all(&payload).await?;
        }
    };
    tokio::select! {
        result = tokio::io::copy(&mut requests, &mut upstream) => { result?; }
        result = replies => { result?; }
    }
    Ok(())
}

async fn delayed_ack(
    path: &Path,
    lab: &setup::Lab,
    marker: Arc<OnceLock<String>>,
    reached: oneshot::Receiver<usize>,
    release: oneshot::Sender<()>,
) -> Result<Value> {
    let target = format!("/tmp/oss162-ack-{}", std::process::id());
    guest(&["/bin/test", "!", "-e", &target])?;
    let client = Client::connect(path, WAIT).await?;
    let (send, frames) = mpsc::channel(2);
    let data = vec![42; 4096];
    let total = data.len() as u64;
    let header = v1::Upload {
        target: Some(v1::upload::Target::File(target.clone())),
        total_bytes: total,
        sha256: format!("{:x}", Sha256::digest(&data)),
        mode: 0o600,
        resume_id: None,
    };
    send.send(v1::UploadRequest {
        body: Some(Upload::Start(header)),
    })
    .await?;
    let mut stream = client
        .transfers()
        .upload(ReceiverStream::new(frames))
        .await?
        .into_inner();
    let Some(Ack::Progress(start)) = stream.message().await?.and_then(|item| item.body) else {
        bail!("Missing initial upload progress");
    };
    ensure!(
        start.received_offset == 0 && !start.transfer_id.is_empty(),
        "Invalid initial progress"
    );
    let id = start.transfer_id;
    marker
        .set(id.clone())
        .map_err(|_| anyhow::anyhow!("Duplicate upload marker"))?;
    send.send(v1::UploadRequest {
        body: Some(Upload::Chunk(v1::Chunk { offset: 0, data })),
    })
    .await?;
    let size = reached.await?;
    let cancel = async {
        let peer = connect().await?;
        let result = peer
            .transfers()
            .cancel(v1::CancelRequest {
                transfer_id: id.clone(),
            })
            .await?;
        ensure!(
            result.into_inner().removed,
            "The guest did not cancel the upload"
        );
        Ok(())
    };
    let hostname = async {
        let peer = connect().await?;
        let command = v1::Command {
            program: "/bin/hostname".into(),
            timeout_ms: 5000,
            ..Default::default()
        };
        let request = v1::ExecuteRequest {
            body: Some(v1::execute_request::Body::Command(command)),
        };
        let mut replies = peer
            .commands()
            .execute(tokio_stream::iter([request]))
            .await?
            .into_inner();
        let mut bytes = Vec::new();
        let mut exited = false;
        while let Some(reply) = replies.message().await? {
            ensure!(!exited, "Unexpected command data after exit");
            match reply.body {
                Some(v1::execute_response::Body::Stdout(data)) => bytes.extend(data),
                Some(v1::execute_response::Body::Exit(status))
                    if status.code == 0
                        && !status.timed_out
                        && !status.stdout_truncated
                        && !status.output_incomplete =>
                {
                    exited = true
                }
                _ => bail!("Unexpected hostname response"),
            }
        }
        ensure!(
            exited && std::str::from_utf8(&bytes)?.trim() == lab.hostname,
            "The two hostname probes disagree"
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(cancel, hostname)?;
    tokio::select! {
        biased;
        _ = stream.message() => bail!("The upload client received the held acknowledgment"),
        _ = std::future::ready(()) => {}
    }
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("The relay discarded progress before release"))?;
    let reply = stream.message().await?.and_then(|item| item.body);
    ensure!(
        matches!(reply,Some(Ack::Progress(progress)) if progress.transfer_id == id && progress.received_offset == total),
        "The delayed upload progress did not match the original transfer"
    );
    drop(send);
    guest(&["/bin/test", "!", "-e", &target])?;
    Ok(
        json!({"acknowledged_bytes":total,"held_response_bytes":size,
        "cancelled_before_release":true,"hostname_matched_before_release":true}),
    )
}

async fn application_case(
    path: &Path,
    lab: &setup::Lab,
    case: &str,
    expected: &v1::IdentifyResponse,
) -> Result<Value> {
    let listener = Listener::bind(path)?;
    if case == "12" {
        let mut stopped = false;
        let observation = timeout(WAIT, reconnect(path, &listener, expected, &mut stopped))
            .await
            .context("The retry observation timed out")
            .and_then(|result| result);
        if stopped {
            guest(&["/usr/sbin/service", "transport_guest", "start"])
                .context("Restart the FreeBSD serial endpoint after the retry trial")?;
            ensure!(
                connect().await?.identity() == expected,
                "Unexpected worker after the serial endpoint restarted"
            );
            lab.check_connection()?;
        }
        let mut report = observation?;
        if let Ok(unexpected) = timeout(Duration::from_millis(200), listener.accept()).await {
            unexpected?;
            bail!("The cancelled client reconnected when the bridge returned");
        }
        let new_reader = guest_reader()?;
        ensure!(
            report["reader_before_stop"] != new_reader,
            "The old serial owner survived its service stop"
        );
        report["reader_after_start"] = new_reader.into();
        report["post_restore_observation_ms"] = 200.into();
        return Ok(report);
    }
    let marker = Arc::new(OnceLock::new());
    let (signal, reached) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let forward = relay(&listener, marker.clone(), signal, wait);
    let operation = async {
        if case == "B04" {
            return delayed_ack(path, lab, marker.clone(), reached, release).await;
        }
        marker
            .set(expected.executable_sha256.clone())
            .map_err(|_| anyhow::anyhow!("Repeated identity marker"))?;
        let mut pending = Box::pin(Client::connect(path, WAIT));
        let held = tokio::select! {
            _ = &mut pending => bail!("The first identity request ended before the guest reply"),
            result = reached => result?,
        };
        let second = connect().await?;
        ensure!(
            second.identity() == expected,
            "The second client reached a different worker"
        );
        tokio::select! {
            biased;
            _ = &mut pending => bail!("The held connection completed before release"),
            _ = std::future::ready(()) => {}
        }
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("The first client disconnected unexpectedly"))?;
        ensure!(
            pending.await?.identity() == expected,
            "The first identity changed after release"
        );
        Ok(
            json!({"held_response_bytes":held,"version":expected.version,
            "second_completed_before_release":true,"first_completed_after_release":true}),
        )
    };
    let outcome = tokio::select! {
        result = forward => result.and_then(|()| anyhow::bail!("The client disconnected before completing the observation")),
        result = operation => result,
        _ = tokio::time::sleep(WAIT) => Err(anyhow::anyhow!("The response observation timed out")),
    };
    let error = match outcome {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    if case == "B04"
        && let Some(id) = marker.get()
    {
        let cleanup = connect()
            .await?
            .transfers()
            .cancel(v1::CancelRequest {
                transfer_id: id.to_owned(),
            })
            .await;
        if let Err(cleanup) = cleanup {
            return Err(error).context(format!(
                "Cannot cancel the incomplete test upload. {cleanup}"
            ));
        }
    }
    Err(error)
}

fn guest_reader() -> Result<u32> {
    let reader = guest(&[
        "/usr/bin/pgrep",
        "-F",
        "/var/run/transport_guest.service.pid",
    ])?;
    let reader = reader.trim().parse::<u32>()?;
    ensure!(reader > 1, "Invalid guest transport worker");
    Ok(reader)
}

async fn reconnect(
    path: &Path,
    listener: &Listener,
    expected: &v1::IdentifyResponse,
    stopped: &mut bool,
) -> Result<Value> {
    let (observed, mut retries) = mpsc::unbounded_channel();
    let mut client = Box::pin(Client::connect_with_retry_observer(
        path,
        WAIT,
        |duration| {
            let _ = observed.send((duration, Instant::now()));
        },
    ));
    let marker = Arc::new(OnceLock::from(expected.executable_sha256.clone()));
    let mut responses = Vec::new();
    let mut delays = Vec::new();
    let mut delay = Duration::ZERO;
    let reader = guest_reader()?;
    for attempt in 1..=2 {
        let (signal, held) = oneshot::channel();
        let (_release, wait) = oneshot::channel();
        let mut connection = Box::pin(relay(listener, marker.clone(), signal, wait));
        let result = tokio::select! {
            biased;
            outcome = &mut client => {
                outcome.context("Identity failed before the retry")?;
                bail!("Identity succeeded before the interrupted reply");
            },
            result = &mut connection => {
                result?;
                bail!("Connection closed before a guest reply");
            }
            response = held => response?,
        };
        responses.push(result);
        if attempt == 2 {
            guest(&["/usr/sbin/service", "transport_guest", "stop"])?;
            *stopped = true;
            let listing = guest(&["/usr/bin/fstat", "/dev/vtcon/io.goodkind.mwan-opnsense.0"])?;
            ensure!(
                listing.lines().count() == 1 && listing.contains("PID"),
                "The management port still has an owner"
            );
        }
        drop(connection);
        let (interval, start) = tokio::select! {
            biased;
            outcome = &mut client => {
                outcome.context("The retrying client exited before cancellation")?;
                bail!("Identity succeeded before cancellation");
            },
            accepted = listener.accept() => {accepted?;bail!("Unexpected attempt before backoff")},
            retry = retries.recv() => retry.context("Missing retry notification")?,
        };
        delays.push(interval.as_millis());
        delay = start.elapsed();
        ensure!(
            delay < interval,
            "The client finished waiting before observation"
        );
    }
    drop(client);
    let observe = Duration::from_millis(200);
    if let Ok(accepted) = timeout(observe, listener.accept()).await {
        accepted?;
        bail!("The cancelled client opened another connection");
    }
    Ok(
        json!({"reader_before_stop":reader,"port_released_before_backoff":true,
        "attempts_before_cancellation":responses.len(),"held_identity_bytes":responses,
        "retry_delays_ms":delays,"cancellation_after_backoff_started_us":delay.as_micros(),"observation_ms":observe.as_millis(),
        "attempts_after_cancellation":0}),
    )
}

pub fn run(dir: &Path, case: &str) -> Result<()> {
    ensure!(
        matches!(case, "B03" | "B04" | "11" | "12" | "79"),
        "Choose B03, B04, 11, 12 or 79"
    );
    ensure!(
        dir.parent() == Some(Path::new("/var/lib/oss162")),
        "Supply a new case directory inside /var/lib/oss162"
    );
    let lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let path = dir.join("evidence.sock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut result = runtime.block_on(async {
        let expected = connect().await?.identity().clone();
        let reported: u32 = guest(&["/usr/bin/pgrep", "-F", "/var/run/opnsensed.child.pid"])?
            .trim()
            .parse()?;
        ensure!(
            reported == expected.process_id,
            "The guest agent and serial client reported different workers"
        );
        let mut result = if matches!(case, "B03" | "11") {
            serial_case(&lab, &path, case, &expected).await?
        } else {
            application_case(&path, &lab, case, &expected).await?
        };
        ensure!(
            connect().await?.identity() == &expected,
            "The original application worker did not recover"
        );
        result["worker_pid"] = expected.process_id.into();
        Ok::<_, anyhow::Error>(result)
    })?;
    result["case"] = case.into();
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &result)?;
    println!("{result}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use transport_core::SessionId;
    use transport_core::marker;

    #[tokio::test]
    async fn receipt_barrier_preserves_the_remaining_wire_bytes() -> Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (signal, reached) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let mut port = SerialPort::new(socket, Some("1234567"), signal, wait);
        peer.write_all(b"1234567xy").await?;
        let mut prefix = [0; 6];
        port.read_exact(&mut prefix).await?;
        assert_eq!(&prefix, b"123456");
        tokio::select! {
            _ = port.read_u8() => bail!("The serial reader received the final byte early"),
            reads = reached => ensure!(reads? >= 3, "The reader bypassed the fragment limit"),
        }
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("Missing serial reader"))?;
        assert_eq!(port.read_u8().await?, b'7');
        assert_eq!(port.read_u8().await?, b'x');
        assert_eq!(port.read_u8().await?, b'y');
        Ok(())
    }

    #[tokio::test]
    async fn a_stale_session_marker_cannot_trigger_handshake_cancellation() -> Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (signal, reached) = oneshot::channel();
        let (_release, wait) = oneshot::channel();
        let port = SerialPort::new(socket, None, signal, wait);
        let mut session = Box::pin(run_host::<_, UnixStream>(port, |_| {
            panic!("The host accepted a partial handshake");
        }));
        let traffic = async {
            let mut challenge = marker(SessionId::from_bytes([0; 16]));
            peer.read_exact(&mut challenge).await?;
            let stale = marker(SessionId::from_bytes([0; 16]));
            peer.write_all(&stale).await?;
            peer.write_all(&challenge).await?;
            let reads = reached.await?;
            ensure!(
                reads >= (challenge.len() + stale.len()).div_ceil(SERIAL_READ),
                "The barrier accepted the stale session announcement"
            );
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            outcome = &mut session => bail!("Serial host ended early. {outcome:?}"),
            result = traffic => result?,
        }
        drop(session);
        assert_eq!(peer.read(&mut [0; 1]).await?, 0);
        Ok(())
    }
}
