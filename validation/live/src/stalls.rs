//! Measure file transfer deadlines while the isolated router's daemon is paused.
use crate::process::CLI;
use crate::process::CONFIG_PATH;
use crate::process::Client;
use crate::process::guest;
use crate::process::host;
use crate::process::private_file;
use crate::services::Storage;
use crate::setup::Lab;
use crate::setup::{self};
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use opnsense_proto::Client as ProtocolClient;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::io::{self};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use transport_local::Listener;

const SOCKET: &str = "/run/transport-host-162/opnsense.sock";
const DAEMON_CONFIG: &str = "/usr/local/etc/opnsensed.toml";
const PID_FILE: &str = "/var/run/opnsensed.child.pid";
const VERSION: &[&str] = &[CLI, "daemon", "version"];
const STATE: &[&str] = &[CLI, "daemon", "state"];
const MIB: u64 = 1024 * 1024;
const FILE_SIZE: u64 = 256 * MIB;
const EXECUTABLE_SIZE: u64 = 17 * MIB;
const STALL: Duration = Duration::from_secs(4);
const DEPLOYMENT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);
const TIMING_SLACK: Duration = Duration::from_secs(1);

struct Pause {
    worker: String,
    timer: String,
    stopped: bool,
}

impl Pause {
    fn arm(worker: u32, case: &str) -> Result<Self> {
        let unit = format!("oss162-thaw-{}-{case}", std::process::id());
        let worker = worker.to_string();
        // Keep a rescue timer outside this process for an interrupted experiment.
        host(&[
            "/usr/bin/systemd-run",
            "--collect",
            "--on-active=30s",
            "--unit",
            &unit,
            "/usr/sbin/qm",
            "guest",
            "exec",
            "162",
            "--timeout",
            "10",
            "--",
            "/bin/kill",
            "-CONT",
            &worker,
        ])?;
        Ok(Self {
            worker,
            timer: format!("{unit}.timer"),
            stopped: false,
        })
    }

    fn stop(&mut self) -> Result<()> {
        self.stopped = true;
        guest(&["/bin/kill", "-STOP", &self.worker])?;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.stopped {
            guest(&["/bin/kill", "-CONT", &self.worker])?;
            self.stopped = false;
        }
        Ok(())
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        if let Err(error) = self.resume() {
            eprintln!(
                "Cannot resume the OPNsense worker. The rescue timer remains active. {error:#}"
            );
        } else if let Err(error) = host(&["/usr/bin/systemctl", "stop", &self.timer]) {
            eprintln!("Cannot stop the OPNsense worker rescue timer. {error:#}");
        }
    }
}

fn worker_pid(runtime: &Runtime) -> Result<u32> {
    let worker = guest(&["/usr/bin/pgrep", "-F", PID_FILE])?
        .trim()
        .parse::<u32>()?;
    let identity = runtime.block_on(ProtocolClient::connect(
        Path::new(SOCKET),
        Duration::from_secs(5),
    ))?;
    ensure!(
        worker == identity.identity().process_id,
        "Guest and serial management reported different worker PIDs"
    );
    Ok(worker)
}

fn profile(dir: &Path, socket: &Path, deadline: Duration) -> Result<PathBuf> {
    let mut settings: toml::Table = fs::read_to_string(CONFIG_PATH)?.parse()?;
    settings.insert(
        "socket".into(),
        toml::Value::String(
            socket
                .to_str()
                .context("Expected a UTF-8 socket path")?
                .into(),
        ),
    );
    settings.insert(
        "transfer_timeout_ms".into(),
        toml::Value::Integer(deadline.as_millis().try_into()?),
    );
    let path = dir.join("client.toml");
    private_file(&path)?.write_all(toml::to_string(&settings)?.as_bytes())?;
    Ok(path)
}

fn deployment_relay(runtime: &Runtime, socket: &Path) -> Result<()> {
    let listener = {
        let _guard = runtime.enter();
        Listener::bind(socket)?
    };
    runtime.spawn(async move {
        while let Ok(client) = listener.accept().await {
            tokio::spawn(async move {
                let host = UnixStream::connect(SOCKET).await?;
                let (client_read, mut client_write) = client.into_split();
                let (mut host_read, host_write) = host.into_split();
                tokio::select! {
                    result = forward_request_prefix(client_read, host_write, MIB) => result,
                    result = tokio::io::copy(&mut host_read, &mut client_write) => result.map(|_| ()),
                }
            });
        }
    });
    Ok(())
}

struct ReplyGate {
    close: oneshot::Sender<()>,
    last_reply: mpsc::Receiver<Option<Instant>>,
}

impl ReplyGate {
    fn start(runtime: &Runtime, socket: &Path) -> Result<Self> {
        let listener = {
            let _guard = runtime.enter();
            Listener::bind(socket)?
        };
        let (close, close_requested) = oneshot::channel();
        let (stopped, last_reply) = mpsc::channel();
        runtime.spawn(async move {
            let outcome = async {
                let client = listener.accept().await?;
                let upstream = UnixStream::connect(SOCKET).await?;
                let (mut requests, replies) = client.into_split();
                let (upstream_read, mut upstream_write) = upstream.into_split();
                tokio::select! {
                    result = tokio::io::copy(&mut requests, &mut upstream_write) => result.map(|_| ()),
                    result = gate_replies(upstream_read, replies, close_requested, stopped) => result,
                }
            }
            .await;
            if let Err(error) = outcome {
                eprintln!("Cannot forward workload replies. {error}");
            }
        });
        Ok(Self { close, last_reply })
    }

    fn hold(self) -> Result<Instant> {
        self.close
            .send(())
            .map_err(|()| anyhow::anyhow!("The reply relay closed before the pause"))?;
        self.last_reply
            .recv_timeout(Duration::from_secs(1))?
            .context("The workload had not received any replies")
    }
}

async fn gate_replies(
    mut upstream: impl AsyncRead + Unpin,
    mut client: impl AsyncWrite + Unpin,
    mut close_requested: oneshot::Receiver<()>,
    stopped: mpsc::Sender<Option<Instant>>,
) -> io::Result<()> {
    let mut frame = [0; 8192];
    let mut last_reply = None;
    loop {
        let count = tokio::select! {
            biased;
            requested = &mut close_requested => {
                requested.map_err(io::Error::other)?;
                stopped.send(last_reply).map_err(io::Error::other)?;
                // The watchdog still needs an open connection with no new replies.
                return std::future::pending().await;
            }
            count = upstream.read(&mut frame) => count?,
        };
        if count == 0 {
            return Ok(());
        }
        client.write_all(&frame[..count]).await?;
        last_reply = Some(Instant::now());
    }
}

async fn forward_request_prefix(
    mut client: impl AsyncRead + Unpin,
    mut host: impl AsyncWrite + Unpin,
    byte_limit: u64,
) -> io::Result<()> {
    // Keep the connection open after the prefix. Discard the remaining requests
    // and close the guest connection when the CLI exits.
    tokio::io::copy(&mut (&mut client).take(byte_limit), &mut host).await?;
    tokio::io::copy(&mut client, &mut tokio::io::sink()).await?;
    Ok(())
}

fn deployment_binary(input: &Path, dir: &Path) -> Result<PathBuf> {
    ensure!(
        input.is_absolute(),
        "Supply an absolute path to the FreeBSD opnsensed executable"
    );
    let mut source = fs::File::open(input).context("Open the packaged opnsensed executable")?;
    let metadata = source.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.len() <= EXECUTABLE_SIZE
            && metadata.permissions().mode() & 0o111 != 0,
        "Supply an executable from the FreeBSD package that fits in 17 MiB"
    );
    let mut header = [0; 20];
    source.read_exact(&mut header)?;
    ensure!(
        header[..4] == *b"\x7fELF"
            && header[4] == 2
            && header[5] == 1
            && header[7] == 9
            && u16::from_le_bytes([header[18], header[19]]) == 62,
        "Supply the packaged FreeBSD amd64 ELF executable"
    );
    source.rewind()?;
    let path = dir.join("candidate");
    let mut destination = private_file(&path)?;
    std::io::copy(&mut source, &mut destination)?;
    destination.set_len(EXECUTABLE_SIZE)?;
    destination.set_permissions(fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

fn transfer_id(log: &Path) -> Result<Option<String>> {
    let output = fs::read_to_string(log)?;
    let lines = output
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'));
    for line in lines {
        if let Some(rest) = line.strip_prefix("transfer_id=")
            && let Some((id, offset)) = rest.split_once(" committed_offset=")
        {
            ensure!(
                id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) && offset == "0",
                "Unexpected initial upload acknowledgment: {line}"
            );
            return Ok(Some(id.to_owned()));
        }
    }
    Ok(None)
}

fn pending_download(dir: &Path) -> Result<Option<(PathBuf, u64)>> {
    let mut received = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".opnsense."))
            .and_then(|name| name.strip_suffix(".tmp"))
        else {
            continue;
        };
        ensure!(
            id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) && received.is_none(),
            "Unexpected temporary download"
        );
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_file(), "Expected a regular temporary download");
        received = Some((entry.path(), metadata.len()));
    }
    Ok(received)
}

fn download_bytes(dir: &Path) -> Result<u64> {
    Ok(pending_download(dir)?.map_or(0, |(_, bytes)| bytes))
}

fn receive_until<T>(
    client: &mut Client,
    duration: Duration,
    mut event: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let start = Instant::now();
    loop {
        if let Some(observed) = event()? {
            return Ok(observed);
        }
        ensure!(
            client.poll()?.is_none(),
            "Workload exited before observable progress"
        );
        if start.elapsed() >= duration {
            bail!("Workload did not report progress within {duration:?}");
        }
        thread::sleep(POLL);
    }
}

enum Workload<'a> {
    Upload {
        source: &'a str,
        destination: &'a str,
    },
    Download {
        source: &'a str,
        destination: &'a str,
    },
    Deployment {
        binary: &'a str,
        staged: &'a str,
    },
}

impl Workload<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Upload { .. } => "upload",
            Self::Download { .. } => "download",
            Self::Deployment { .. } => "deployment",
        }
    }

    fn args(&self) -> Vec<&str> {
        match self {
            Self::Upload {
                source,
                destination,
            } => {
                vec![CLI, "file", "push", source, destination]
            }
            Self::Download {
                source,
                destination,
            } => {
                vec![CLI, "file", "pull", source, destination]
            }
            Self::Deployment { binary, .. } => {
                vec![
                    "timeout",
                    "--kill-after=2",
                    "5",
                    CLI,
                    "daemon",
                    "push",
                    binary,
                ]
            }
        }
    }

    fn validate_target(&self, dir: &Path) -> Result<()> {
        match self {
            Self::Upload { destination, .. } => {
                guest(&["/bin/test", "!", "-e", destination])?;
            }
            Self::Download { destination, .. } => {
                ensure!(
                    !Path::new(destination).try_exists()? && download_bytes(dir)? == 0,
                    "A timed-out download must discard its temporary file"
                );
            }
            Self::Deployment { .. } => {}
        }
        Ok(())
    }
}

fn progress(workload: &Workload<'_>, client: &mut Client, log: &Path, dir: &Path) -> Result<Value> {
    match workload {
        Workload::Download { .. } => receive_until(client, STALL, || {
            let bytes = download_bytes(dir)?;
            ensure!(bytes < FILE_SIZE, "Download finished before the pause");
            Ok((bytes > 0).then(|| json!({ "download_bytes": bytes })))
        }),
        Workload::Upload { .. } | Workload::Deployment { .. } => {
            let id = receive_until(client, STALL, || transfer_id(log))?;
            Ok(json!({ "transfer_id": id }))
        }
    }
}

fn wait_for_exit(
    workload: &Workload<'_>,
    client: &mut Client,
    log: &Path,
    timer: Instant,
) -> Result<(Duration, i32)> {
    let deployment = matches!(workload, Workload::Deployment { .. });
    let deadline = if deployment { DEPLOYMENT } else { STALL };
    loop {
        if let Some(status) = client.poll()? {
            let elapsed = timer.elapsed();
            let output = fs::read_to_string(log)?;
            if deployment {
                ensure!(
                    status.code() == Some(124),
                    "Expected the executable deadline. Exit {status}. {output}"
                );
            } else {
                ensure!(
                    status.code() == Some(1)
                        && output.contains(&format!("The transfer stalled for {STALL:?}.")),
                    "Expected the Rust transfer watchdog. Exit {status}. {output}"
                );
            }
            ensure!(
                elapsed >= deadline.saturating_sub(TIMING_SLACK)
                    && elapsed <= deadline + TIMING_SLACK,
                "Workload exited after {elapsed:?}; expected {deadline:?}"
            );
            return Ok((elapsed, if deployment { 124 } else { 1 }));
        }
        if timer.elapsed() > deadline + TIMING_SLACK {
            bail!(
                "Workload kept waiting {:#?} after the measured deadline started. {}",
                timer.elapsed(),
                fs::read_to_string(log)?
            );
        }
        thread::sleep(POLL);
    }
}

fn staged_file(workload: &Workload<'_>) -> Result<Option<(u64, String)>> {
    let Workload::Deployment { staged, .. } = workload else {
        return Ok(None);
    };
    let found = guest(&[
        "/usr/bin/find",
        "/usr/local/sbin",
        "-maxdepth",
        "1",
        "-name",
        "opnsensed.staged",
        "-print",
    ])?;
    if found.trim().is_empty() {
        return Ok(None);
    }
    ensure!(found.trim() == *staged, "Unexpected staged executable path");
    let stat = guest(&["/usr/bin/stat", "-f", "%HT %z", staged])?;
    let bytes = stat
        .trim()
        .strip_prefix("Regular File ")
        .context("Expected a regular staged executable")?
        .parse::<u64>()?;
    let digest = guest(&["/sbin/sha256", "-q", staged])?.trim().to_owned();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid staged executable digest"
    );
    Ok(Some((bytes, digest)))
}

fn preserve_failure<T, U>(
    operation: Result<T>,
    followup: Result<U>,
    activity: &str,
) -> Result<(T, U)> {
    match (operation, followup) {
        (Ok(value), Ok(next)) => Ok((value, next)),
        (Err(error), Err(other)) => bail!("{error:#}\n{activity} also failed. {other:#}"),
        (Err(error), Ok(_)) => Err(error),
        (Ok(_), Err(error)) => Err(error).context(activity.to_owned()),
    }
}

fn cleanup(workload: &Workload<'_>, dir: &Path, log: &Path) -> Result<()> {
    let transfer = (|| {
        if let Some(id) = transfer_id(log)? {
            let response = host(&[CLI, "file", "cancel", &id])?;
            ensure!(
                matches!(response.trim(), "removed=true" | "removed=false"),
                "Unexpected upload cleanup response: {response}"
            );
        }
        Ok(())
    })();
    let files = (|| {
        match workload {
            Workload::Upload { destination, .. } => {
                guest(&["/bin/rm", "-f", destination])?;
            }
            Workload::Download { .. } => {
                if let Some((path, _)) = pending_download(dir)? {
                    fs::remove_file(path)?;
                }
            }
            Workload::Deployment { .. } => {}
        }
        Ok(())
    })();
    preserve_failure(transfer, files, "Remove temporary transfer files")?;
    Ok(())
}

fn check_workload(
    dir: &Path,
    profile: &Path,
    workload: Workload<'_>,
    known_worker: u32,
    runtime: &Runtime,
    gate: Option<ReplyGate>,
) -> Result<()> {
    workload.validate_target(dir)?;
    let version = host(VERSION)?;
    let deployment = matches!(workload, Workload::Deployment { .. });
    let prior_state = if deployment { Some(host(STATE)?) } else { None };
    let prior_staged = staged_file(&workload)?;
    let mut pause = Pause::arm(known_worker, workload.name())?;
    let log = dir.join("workload.log");
    let started = Instant::now();
    let mut client = Client::start(&workload.args(), &log, profile)?;
    let result = (|| {
        let observed = progress(&workload, &mut client, &log, dir)?;
        ensure!(
            client.poll()?.is_none(),
            "Workload completed before the worker pause"
        );
        pause.stop()?;
        let timer = match gate {
            Some(gate) => gate.hold()?,
            None => started,
        };
        ensure!(
            client.poll()?.is_none(),
            "Workload ended before the harness confirmed the pause"
        );
        let (elapsed, code) = wait_for_exit(&workload, &mut client, &log, timer)?;
        Ok((observed, elapsed, code))
    })();
    let cancellation = if result.is_err() {
        client.cancel().map(|_| ())
    } else {
        Ok(())
    };
    let recovery = pause.resume().and_then(|()| {
        let verified = (|| {
            let reported_version = host(VERSION)?;
            ensure!(
                version == reported_version,
                "The running daemon changed during the deadline test"
            );
            let state = if let Some(prior) = prior_state {
                let state = host(STATE)?;
                ensure!(
                    prior == state,
                    "Abandoning the upload changed the deployment state"
                );
                Some(state.trim().to_owned())
            } else {
                None
            };
            workload.validate_target(dir)?;
            ensure!(
                worker_pid(runtime)? == known_worker,
                "The daemon restarted during the deadline test"
            );
            ensure!(
                prior_staged == staged_file(&workload)?,
                "Abandoning the upload changed the staged executable"
            );
            Ok((reported_version, state))
        })();
        let cleaned = cleanup(&workload, dir, &log);
        preserve_failure(verified, cleaned, "Clean up after the interrupted transfer")
            .map(|(details, ())| details)
    });
    let result =
        preserve_failure(result, cancellation, "Reap the workload").map(|(result, ())| result);
    let ((observed, elapsed, code), (reported_version, state)) =
        preserve_failure(result, recovery, "Resume and verify the OPNsense daemon")?;
    let evidence = json!({
        "case": workload.name(),
        "progress_before_pause": observed,
        "deadline": if deployment { "command" } else { "progress" },
        "elapsed_ms": elapsed.as_millis(),
        "exit_code": code,
        "version_after_resume": reported_version.trim(),
        "deployment_state": state,
        "worker_pid": known_worker,
        "candidate_bytes": deployment.then_some(EXECUTABLE_SIZE),
        "staged_executable": prior_staged.map(|(bytes, sha256)| json!({ "bytes": bytes, "sha256": sha256 })),
    });
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &evidence)?;
    println!("{evidence}");
    Ok(())
}

pub fn run(dir: &Path, case: &str, executable: Option<&Path>) -> Result<()> {
    let _lab = Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let worker = worker_pid(&runtime)?;
    match (case, executable) {
        ("upload", None) => {
            let source = setup::local(256);
            let metadata = fs::symlink_metadata(&source)?;
            ensure!(
                metadata.is_file() && metadata.len() == FILE_SIZE,
                "Prepare the 256 MiB upload fixture"
            );
            let destination = format!("/tmp/oss162-stall-{}", std::process::id());
            let socket = dir.join("stall.sock");
            let gate = ReplyGate::start(&runtime, &socket)?;
            let profile = profile(dir, &socket, STALL)?;
            check_workload(
                dir,
                &profile,
                Workload::Upload {
                    source: &source,
                    destination: &destination,
                },
                worker,
                &runtime,
                Some(gate),
            )
        }
        ("download", None) => {
            let source = setup::remote(256);
            let stat = guest(&["/usr/bin/stat", "-f", "%HT %z", &source])?;
            ensure!(
                stat.trim()
                    .strip_prefix("Regular File ")
                    .and_then(|size| size.parse::<u64>().ok())
                    == Some(FILE_SIZE),
                "Prepare the 256 MiB download fixture"
            );
            let destination = dir.join("received");
            let socket = dir.join("stall.sock");
            let gate = ReplyGate::start(&runtime, &socket)?;
            let profile = profile(dir, &socket, STALL)?;
            check_workload(
                dir,
                &profile,
                Workload::Download {
                    source: &source,
                    destination: destination
                        .to_str()
                        .context("Expected a UTF-8 download path")?,
                },
                worker,
                &runtime,
                Some(gate),
            )
        }
        ("deployment", Some(executable)) => {
            let configuration: toml::Table = guest(&["/bin/cat", DAEMON_CONFIG])?.parse()?;
            ensure!(
                configuration
                    .get("executable")
                    .and_then(toml::Value::as_str)
                    == Some("/usr/local/sbin/opnsensed"),
                "Expected the packaged guest executable path before testing deployment"
            );
            let candidate = deployment_binary(executable, dir)?;
            let socket = dir.join("pending.sock");
            deployment_relay(&runtime, &socket)?;
            let profile = profile(dir, &socket, Duration::from_secs(30))?;
            check_workload(
                dir,
                &profile,
                Workload::Deployment {
                    binary: candidate
                        .to_str()
                        .context("Expected a UTF-8 executable path")?,
                    staged: "/usr/local/sbin/opnsensed.staged",
                },
                worker,
                &runtime,
                None,
            )
        }
        _ => {
            bail!("Use stalls DIR upload, stalls DIR download or stalls DIR deployment EXECUTABLE")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::Poll;
    use tokio::io::ReadBuf;

    #[tokio::test]
    async fn deployment_relay_discards_requests_beyond_the_prefix() -> io::Result<()> {
        let (mut client, incoming) = tokio::io::duplex(16);
        let (outgoing, mut host) = tokio::io::duplex(16);
        let send = async {
            client.write_all(b"abcdefgh").await?;
            client.shutdown().await
        };
        let receive = async {
            let mut requests = Vec::new();
            host.read_to_end(&mut requests).await?;
            assert_eq!(requests, b"abcd");
            Ok(())
        };
        tokio::try_join!(send, forward_request_prefix(incoming, outgoing, 4), receive)?;
        Ok(())
    }

    #[tokio::test]
    async fn reply_gate_reports_progress_and_withholds_the_next_reply() -> Result<()> {
        let (mut guest, upstream) = tokio::io::duplex(16);
        let (downstream, mut client) = tokio::io::duplex(16);
        let (close, close_requested) = oneshot::channel();
        let (stopped, last_reply) = mpsc::channel();
        let relay = tokio::spawn(gate_replies(upstream, downstream, close_requested, stopped));
        guest.write_all(b"first").await?;
        let mut observed = [0; 5];
        client.read_exact(&mut observed).await?;
        assert_eq!(&observed, b"first");
        assert!(close.send(()).is_ok());
        let timestamp = tokio::task::spawn_blocking(move || last_reply.recv()).await??;
        assert!(timestamp.is_some());
        guest.write_all(b"second").await?;
        let mut buffer = ReadBuf::new(&mut observed);
        let reply = std::future::poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut client).poll_read(cx, &mut buffer))
        })
        .await;
        assert!(reply.is_pending());
        relay.abort();
        Ok(())
    }
}
