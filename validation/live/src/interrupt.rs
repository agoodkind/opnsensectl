//! Interrupt the isolated router while a specific transfer frame is incomplete.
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
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use transport_core::Decoder;
use transport_core::Event;
use transport_local::Listener;
use v1::upload_request::Body as Request;
use v1::upload_response::Body as Reply;

const MANAGEMENT: &str = "/run/transport-host-162/opnsense.sock";
const DRAINER: &str = "/run/transport-drain-162/bridge.sock";
const WAIT: Duration = Duration::from_secs(25);
const TOTAL: u64 = 256 * 1024 * 1024;
// Leave half a credit block outstanding at the next frame's header.
const FIRST: usize = 14 * 1024;
const SECOND: usize = 12288;
const BLOCK: usize = 4096;
const TRANSPORT_PID: &str = "/var/run/transport_guest.service.pid";
const WORKER_PID: &str = "/var/run/opnsensed.child.pid";

fn pid(file: &str) -> Result<u32> {
    let raw = guest(&["/usr/bin/pgrep", "-F", file])?;
    let value = raw.trim().parse::<u32>()?;
    ensure!(value > 1, "Expected a service process in {file}");
    Ok(value)
}

fn transport() -> Result<u32> {
    let reader = pid(TRANSPORT_PID)?;
    let info = guest(&["/usr/bin/procstat", "-b", &reader.to_string()])?;
    ensure!(
        info.split_whitespace().last() == Some("/usr/local/sbin/transport-guest"),
        "The guest transport PID identifies a different program"
    );
    Ok(reader)
}

// Only a prefix of the second gRPC message enters the bridge. A subsequent status
// RPC on a separate HTTP/2 stream proves the worker processed the preceding bytes.
async fn partial_chunk(
    listener: Listener,
    sample: Vec<u8>,
    reached: oneshot::Sender<Value>,
) -> Result<()> {
    let mut client = listener.accept().await?;
    let mut bridge = UnixStream::connect(MANAGEMENT).await?;
    let (mut request, mut response) = client.split();
    let (mut reply, mut upstream) = bridge.split();
    let forward = async {
        let mut preface = [0; 24];
        request.read_exact(&mut preface).await?;
        upstream.write_all(&preface).await?;
        let mut header = [0; 9];
        loop {
            request.read_exact(&mut header).await?;
            let size = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            ensure!(size <= 65536, "Unexpected HTTP/2 frame size");
            let mut frame = vec![0; size];
            request.read_exact(&mut frame).await?;
            if header[3] == 0 && frame.ends_with(&sample) {
                ensure!(
                    header[4] == 0,
                    "Expected an unpadded, nonterminal upload frame"
                );
                let sent = size - sample.len() / 2;
                header[..3].copy_from_slice(&(sent as u32).to_be_bytes()[1..]);
                upstream.write_all(&header).await?;
                upstream.write_all(&frame[..sent]).await?;
                reached.send(json!({"chunk_bytes": sample.len(), "forwarded_chunk_bytes": sample.len()/2}))
                    .map_err(|_| anyhow::anyhow!("The upload test stopped"))?;
                break;
            }
            upstream.write_all(&header).await?;
            upstream.write_all(&frame).await?;
        }
        tokio::io::copy(&mut request, &mut upstream).await?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = forward => result,
        result = tokio::io::copy(&mut reply, &mut response) => result.map(|_| ()).map_err(Into::into)
    }
}

#[derive(Default)]
struct Frames {
    decoder: Decoder,
    header: [u8; 12],
    used: usize,
    length: usize,
    remaining: usize,
    start: usize,
    wire: usize,
}

impl Frames {
    // A Yamux header has a payload length only for DATA frames.
    fn consume(&mut self, byte: u8, armed: bool) -> Result<bool> {
        self.wire += 1;
        match self.decoder.feed(byte)? {
            Some(Event::Start(_)) => {
                self.wire = 0;
                self.used = 0;
                self.remaining = 0;
            }
            Some(Event::Data(data)) if self.remaining == 0 => {
                self.header[self.used] = data;
                self.used += 1;
                if self.used == self.header.len() {
                    self.used = 0;
                    ensure!(
                        self.header[0] == 0 && self.header[1] <= 3,
                        "Invalid Yamux header"
                    );
                    if self.header[1] == 0 {
                        self.length = u32::from_be_bytes(self.header[8..].try_into()?) as usize;
                        self.remaining = self.length;
                        self.start = self.wire;
                    }
                }
            }
            Some(Event::Data(_)) => {
                self.remaining -= 1;
                return Ok(armed
                    && self.length >= BLOCK
                    && self.remaining == self.length / 2
                    && self.wire / BLOCK > self.start / BLOCK);
            }
            Some(Event::Acknowledged) => bail!("Unexpected host acknowledgment"),
            None => {}
        }
        Ok(false)
    }
}

async fn first_session(
    mut bridge: UnixStream,
    mut drain: UnixStream,
    mut armed: oneshot::Receiver<()>,
    reached: oneshot::Sender<Value>,
) -> Result<()> {
    let mut frames = Frames::default();
    let mut responses = Decoder::default();
    let mut replies = [0; 8192];
    let mut requests = [0; 8192];
    let mut active = false;
    let mut held = false;
    let mut confirmed = 0;
    let mut signal = Some(reached);
    loop {
        tokio::select! {
            biased;
            ready = &mut armed, if !active => {
                ready?;
                active = true;
            }
            count = drain.read(&mut replies) => {
                let n = count?;
                ensure!(n > 0, "Drainer disconnected");
                for byte in &replies[..n] {
                    match responses.feed(*byte)? {
                        Some(Event::Start(_)) => confirmed = 0,
                        Some(Event::Acknowledged) => confirmed += BLOCK,
                        _ => {}
                    }
                }
                bridge.write_all(&replies[..n]).await?;
                if held && confirmed > frames.start && let Some(signal) = signal.take() {
                    ensure!(confirmed <= frames.wire, "The guest acknowledged bytes beyond the held frame");
                    signal.send(json!({"yamux_data_bytes":frames.length,
                        "forwarded_payload_bytes":frames.length - frames.remaining,
                        "frame_payload_wire_start":frames.start,
                        "acknowledged_wire_bytes":confirmed, "forwarded_wire_bytes":frames.wire}))
                        .map_err(|_| anyhow::anyhow!("The frame test stopped"))?;
                }
            }
            count = bridge.read(&mut requests) => {
                let n = count?;
                if n == 0 { return Ok(()); }
                if held { continue; }
                let mut length = n;
                for (index, byte) in requests[..n].iter().enumerate() {
                    if frames.consume(*byte, active)? {
                        length = index + 1;
                        held = true;
                        break;
                    }
                }
                drain.write_all(&requests[..length]).await?;
            }
        }
    }
}

async fn serial_relay(
    listener: Listener,
    armed: oneshot::Receiver<()>,
    reached: oneshot::Sender<Value>,
) -> Result<()> {
    let bridge = listener.accept().await?;
    let drain = UnixStream::connect(DRAINER).await?;
    if let Err(error) = first_session(bridge, drain, armed, reached).await {
        eprintln!("The measured serial session closed. {error:#}");
    }
    loop {
        let mut bridge = listener.accept().await?;
        let mut drain = UnixStream::connect(DRAINER).await?;
        if let Err(error) = tokio::io::copy_bidirectional(&mut bridge, &mut drain).await {
            eprintln!("The recovery session closed. {error}");
        }
    }
}

async fn identify(path: &Path) -> Result<Client> {
    let start = tokio::time::Instant::now();
    while !path.try_exists()? {
        ensure!(
            start.elapsed() < WAIT,
            "The bridge did not create {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Client::connect(path, WAIT.saturating_sub(start.elapsed())).await
}

async fn progress(replies: &mut tonic::Streaming<v1::UploadResponse>) -> Result<v1::Progress> {
    let Some(Reply::Progress(progress)) = timeout(WAIT, replies.message())
        .await??
        .and_then(|reply| reply.body)
    else {
        bail!("Missing upload progress");
    };
    Ok(progress)
}

fn interrupt(case: &str, worker: u32, reader: u32) -> Result<()> {
    ensure!(
        pid(WORKER_PID)? == worker && transport()? == reader,
        "The guest identities changed before interruption"
    );
    let signal = |pid: u32, name: &str| guest(&["/bin/kill", name, &pid.to_string()]);
    match case {
        "transport" => {
            signal(reader, "-KILL")?;
        }
        "worker" => {
            signal(worker, "-KILL")?;
        }
        "joint" => {
            // Keep the worker unavailable across the complete host bridge restart.
            signal(worker, "-STOP")?;
            let restart = host(&["systemctl", "restart", BRIDGE]);
            if let Err(error) = signal(worker, "-KILL") {
                signal(worker, "-CONT")
                    .context("Resume the paused worker after a failed interruption")?;
                return Err(error);
            }
            restart?;
        }
        _ => bail!("Unknown interruption"),
    }
    Ok(())
}

struct Trial {
    case: String,
    target: String,
    id: Option<String>,
    before: v1::IdentifyResponse,
    reader: u32,
    data: Vec<u8>,
}

impl Trial {
    async fn exercise(&mut self, dir: &Path) -> Result<Value> {
        let observed = services::resources()?;
        let mut temporary = None;
        let mut arm = None;
        let (signal, reached) = oneshot::channel();
        let local = dir.join("application.sock");
        let relay = if self.case == "transport" {
            let path = dir.join("serial.sock");
            let listener = Listener::bind(&path)?;
            let (enable, armed) = oneshot::channel();
            arm = Some(enable);
            let config = dir.join("host.toml");
            let profile =
                json!({"bridge_socket":path,"services":[{"id":"opnsense","socket":local}]});
            private_file(&config)?.write_all(toml::to_string(&profile)?.as_bytes())?;
            host(&["systemctl", "stop", BRIDGE])?;
            let child = Command::new("/usr/local/bin/transport-host")
                .args(["--config"])
                .arg(config)
                .stderr(private_file(&dir.join("bridge.log"))?)
                .kill_on_drop(true)
                .spawn()?;
            temporary = Some(child);
            tokio::spawn(serial_relay(listener, armed, signal))
        } else {
            let listener = Listener::bind(&local)?;
            tokio::spawn(partial_chunk(listener, self.data[FIRST..].to_vec(), signal))
        };
        let result = self.transfer(&local, arm, reached).await;
        relay.abort();
        if let Ok(Err(error)) = relay.await {
            eprintln!("Transfer relay ended. {error:#}");
        }
        if let Some(mut child) = temporary {
            let live = child.try_wait()?.is_none();
            if live {
                child.kill().await?;
            }
            host(&["systemctl", "start", BRIDGE])?;
            ensure!(
                live,
                "The measured bridge stopped before the recovery check"
            );
        }
        let mut report = result?;
        let after = services::resources()?;
        ensure!(
            observed[1].pid == after[1].pid,
            "The drainer restarted unexpectedly"
        );
        if self.case != "transport" {
            ensure!(
                (observed[0].pid != after[0].pid) == (self.case == "joint"),
                "Unexpected host bridge PID after interruption"
            );
        }
        report["drainer_pid"] = after[1].pid.into();
        report["original_bridge_pid"] = observed[0].pid.into();
        report["restored_bridge_pid"] = after[0].pid.into();
        Ok(report)
    }

    async fn transfer(
        &mut self,
        socket: &Path,
        arm: Option<oneshot::Sender<()>>,
        reached: oneshot::Receiver<Value>,
    ) -> Result<Value> {
        let client = identify(socket).await?;
        ensure!(
            client.identity() == &self.before,
            "A different worker answered"
        );
        let (tx, rx) = mpsc::channel(2);
        let send = |body| tx.send(v1::UploadRequest { body: Some(body) });
        send(Request::Start(v1::Upload {
            target: Some(v1::upload::Target::File(self.target.clone())),
            total_bytes: TOTAL,
            mode: 0o600,
            ..Default::default()
        }))
        .await?;
        let mut replies = timeout(WAIT, client.transfers().upload(ReceiverStream::new(rx)))
            .await??
            .into_inner();
        let initial = progress(&mut replies).await?;
        ensure!(
            initial.received_offset == 0 && initial.total_bytes == TOTAL,
            "Unexpected starting offset"
        );
        let id = initial.transfer_id;
        self.id = Some(id.clone());
        send(Request::Chunk(v1::Chunk {
            offset: 0,
            data: self.data[..FIRST].to_vec(),
        }))
        .await?;
        let first = progress(&mut replies).await?;
        ensure!(
            first.transfer_id == id && first.received_offset == FIRST as u64,
            "The first upload chunk did not reach the guest"
        );
        if let Some(arm) = arm {
            arm.send(())
                .map_err(|_| anyhow::anyhow!("The serial session ended early"))?;
        }
        send(Request::Chunk(v1::Chunk {
            offset: FIRST as u64,
            data: self.data[FIRST..].to_vec(),
        }))
        .await?;
        let evidence = timeout(WAIT, reached)
            .await
            .context("The upload did not reach the required frame boundary")??;
        if self.case != "transport" {
            let current = timeout(
                WAIT,
                client.transfers().status(v1::StatusRequest {
                    transfer_id: id.clone(),
                }),
            )
            .await??
            .into_inner();
            let status = current
                .progress
                .context("Missing status during partial upload")?;
            ensure!(
                current.path == self.target
                    && status.transfer_id == id
                    && status.received_offset == FIRST as u64,
                "The worker accepted the unfinished chunk"
            );
        }
        interrupt(&self.case, self.before.process_id, self.reader)?;
        let outcome = timeout(WAIT, replies.message()).await?;
        ensure!(
            !matches!(outcome, Ok(Some(_))),
            "The interrupted upload made unexpected progress"
        );
        let path = if self.case == "transport" {
            socket
        } else {
            Path::new(MANAGEMENT)
        };
        let current = identify(path).await?;
        let new_reader = transport()?;
        ensure!(
            (new_reader != self.reader) == (self.case == "transport"),
            "Unexpected serial reader after restart"
        );
        let new_worker = current.identity().process_id;
        ensure!(
            (new_worker == self.before.process_id) == (self.case == "transport")
                && new_worker == pid(WORKER_PID)?
                && current.identity().executable_sha256 == self.before.executable_sha256,
            "The replacement worker identity did not match"
        );
        Ok(
            json!({"case":self.case, "first_chunk_acknowledged":FIRST, "barrier":evidence,
            "before_worker":self.before.process_id, "after_worker":new_worker,
            "before_reader":self.reader, "after_reader":new_reader}),
        )
    }

    async fn cleanup(&self, lab: &setup::Lab) -> Result<()> {
        if self.case == "transport" || self.case == "joint" {
            host(&["systemctl", "start", BRIDGE])?;
        }
        let restored = identify(Path::new(MANAGEMENT)).await?;
        ensure!(
            restored.identity().executable_sha256 == self.before.executable_sha256,
            "The original release did not recover"
        );
        if let Some(id) = &self.id {
            timeout(
                WAIT,
                restored.transfers().cancel(v1::CancelRequest {
                    transfer_id: id.clone(),
                }),
            )
            .await??;
        }
        guest(&["/bin/test", "!", "-e", &self.target])?;
        lab.check_connection()?;
        ensure!(
            services::stored()?,
            "The drainer lost its saved QEMU socket"
        );
        Ok(())
    }
}

pub fn run(dir: &Path, case: &str) -> Result<()> {
    ensure!(
        matches!(case, "transport" | "worker" | "joint"),
        "Choose transport, worker or joint"
    );
    let lab = setup::Lab::open(Storage::Protected)?;
    ensure!(
        dir.parent() == Some(Path::new("/var/lib/oss162")),
        "Use a fresh direct subdirectory of /var/lib/oss162"
    );
    setup::new_dir(dir)?;
    let mut source = fs::File::open(setup::local(256))?;
    ensure!(
        source.metadata()?.len() == TOTAL,
        "Prepare the 256 MiB upload input"
    );
    let mut data = vec![0; FIRST + SECOND];
    source.read_exact(&mut data)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let client = runtime.block_on(identify(Path::new(MANAGEMENT)))?;
    ensure!(
        client.identity().process_id == pid(WORKER_PID)?,
        "Worker identity disagrees with FreeBSD"
    );
    let mut trial = Trial {
        case: case.to_owned(),
        target: format!("/tmp/oss162-interrupt-{}", std::process::id()),
        id: None,
        before: client.identity().clone(),
        reader: transport()?,
        data,
    };
    drop(client);
    guest(&["/bin/test", "!", "-e", &trial.target])?;
    let result = runtime.block_on(trial.exercise(dir));
    let cleanup = runtime.block_on(trial.cleanup(&lab));
    if let Err(error) = cleanup {
        if let Err(original) = result {
            return Err(original).context(format!("Recovery failed. {error:#}"));
        }
        return Err(error);
    }
    let record = result?;
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &record)?;
    println!("{record}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use transport_core::ACK;
    use transport_core::SessionId;
    use transport_core::encode;
    use transport_core::marker;

    fn frame(length: usize, payload: u8) -> Vec<u8> {
        let mut bytes = vec![0; 12];
        bytes[7] = 1;
        bytes[8..].copy_from_slice(&(length as u32).to_be_bytes());
        bytes.resize(length + 12, payload);
        let mut encoded = Vec::new();
        encode(&bytes, &mut encoded);
        encoded
    }

    #[tokio::test]
    async fn require_a_guest_credit_inside_the_interrupted_frame() -> Result<()> {
        let (mut bridge, relay) = UnixStream::pair()?;
        let (drain, mut guest) = UnixStream::pair()?;
        let (enable, arm) = oneshot::channel();
        let (signal, mut reached) = oneshot::channel();
        let handler = tokio::spawn(first_session(relay, drain, arm, signal));
        let start = marker(SessionId::from_bytes([7; 16]));
        let mut initial = start.to_vec();
        // Escaping the payload takes two wire bytes per input byte.
        initial.extend(frame(BLOCK / 4, 255));
        bridge.write_all(&initial).await?;
        let mut delivered = vec![0; initial.len()];
        guest.read_exact(&mut delivered).await?;
        assert_eq!(delivered, initial);
        guest.write_all(&start).await?;
        let mut echoed = [0; 37];
        bridge.read_exact(&mut echoed).await?;
        assert_eq!(echoed, start);
        enable
            .send(())
            .map_err(|_| anyhow::anyhow!("The relay stopped"))?;
        let target = frame(BLOCK, 1);
        let prefix = target.len() - BLOCK / 2;
        bridge.write_all(&target[..10]).await?;
        let mut header = [0; 10];
        guest.read_exact(&mut header).await?;
        bridge.write_all(&target[10..]).await?;
        let mut half = vec![0; prefix - header.len()];
        guest.read_exact(&mut half).await?;
        assert_eq!(&half, &target[10..prefix]);
        assert!(matches!(
            reached.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        guest.write_all(&ACK).await?;
        let evidence = timeout(Duration::from_secs(2), reached).await??;
        assert_eq!(evidence["forwarded_payload_bytes"], BLOCK / 2);
        assert_eq!(evidence["acknowledged_wire_bytes"], BLOCK);
        assert_eq!(
            evidence["forwarded_wire_bytes"],
            initial.len() - start.len() + prefix
        );
        bridge.shutdown().await?;
        handler.await??;
        let mut tail = Vec::new();
        guest.read_to_end(&mut tail).await?;
        assert!(tail.is_empty());
        Ok(())
    }

    #[test]
    fn a_midpoint_without_a_new_block_cannot_trigger_the_interruption() -> Result<()> {
        let mut parser = Frames::default();
        let prefix = marker(SessionId::from_bytes([3; 16]));
        for byte in prefix.into_iter().chain(frame(BLOCK, 42)) {
            assert!(!parser.consume(byte, true)?);
        }
        Ok(())
    }
}
