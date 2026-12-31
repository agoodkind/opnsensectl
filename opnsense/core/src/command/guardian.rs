//! Keep pending FreeBSD commands under a separate process reaper.
use super::MAX_INPUT;
use super::Output;
use super::Request;
use super::process;
use rustix::fs::OFlags;
use rustix::io::Errno;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::WaitOptions;
use rustix::process::getppid;
use rustix::process::kill_process;
use rustix::process::reaper_kill;
use rustix::process::set_parent_process_death_signal;
use rustix::process::set_reaper_status;
use rustix::process::wait;
use serde::Deserialize;
use serde::Serialize;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::process::Child;
use tokio::process::ChildStdin;
use tokio::process::Command;
use tokio::signal::unix::Signal as SignalStream;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::sleep_until;
use tokio::time::timeout;
use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;

const GUARDIAN: &str = "command-guardian";
const MAX_REPLY: usize = 16 * 1024;
const LOCK_RETRY: Duration = Duration::from_millis(25);

#[derive(Clone)]
pub(super) struct Launcher {
    pub program: PathBuf,
    pub control: PathBuf,
    pub shutdown_limit: Duration,
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Command cancelled")
}

fn interrupted_guardian() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "Command guardian exited without a result",
    )
}

fn protected_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32);
    options
}

fn open_lock(control: &Path) -> io::Result<File> {
    let path = control.with_extension("commands.lock");
    let file = protected_file().create(true).open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular command guardian lock"));
    }
    Ok(file)
}

fn cleanup_failure(control: &Path, error: &io::Error) -> io::Result<()> {
    let path = control.with_extension("commands.failed");
    match protected_file().create_new(true).open(&path) {
        Ok(mut file) => {
            writeln!(file, "{error}")?;
            file.sync_all()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Wait for the preceding worker's command guardians before starting a replacement.
pub async fn wait_for_guardians(control: &Path, limit: Duration) -> io::Result<()> {
    let file = open_lock(control)?;
    timeout(limit, async {
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => sleep(LOCK_RETRY).await,
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        let path = control.with_extension("commands.failed");
        match path.symlink_metadata() {
            Ok(_) => Err(io::Error::other(format!(
                "Command guardian cleanup failed. Inspect {} before starting another worker",
                path.display()
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Command guardians did not finish cleanup",
        )
    })?
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Exited(i32),
    SpawnFailed { errno: Option<i32>, detail: String },
    Failed(String),
}

impl Reply {
    fn status(self, program: &str) -> io::Result<ExitStatus> {
        match self {
            Self::Exited(raw) => Ok(ExitStatus::from_raw(raw)),
            Self::SpawnFailed { errno, detail } => {
                let kind = errno.map_or(io::ErrorKind::Other, |errno| {
                    io::Error::from_raw_os_error(errno).kind()
                });
                Err(io::Error::new(kind, format!("Start {program}. {detail}")))
            }
            Self::Failed(detail) => Err(io::Error::other(detail)),
        }
    }
}

async fn write_reply(socket: &mut (impl AsyncWrite + Unpin), reply: Reply) -> io::Result<()> {
    let bytes = serde_json::to_vec(&reply)?;
    if bytes.len() > MAX_REPLY {
        return Err(io::Error::other("Command guardian reply exceeds its limit"));
    }
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await
}

async fn read_reply(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<Reply> {
    let size = socket.read_u32().await? as usize;
    if size > MAX_REPLY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Command guardian reply exceeds its limit",
        ));
    }
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn command_exit(
    mut child: Child,
    mut read: impl AsyncRead + Unpin,
    program: &str,
    deadline: Instant,
    stop: CancellationToken,
    limit: Duration,
) -> io::Result<(ExitStatus, bool)> {
    let reply = read_reply(&mut read);
    tokio::pin!(reply);
    let timed_out = tokio::select! {
        biased;
        result = &mut reply => {
            timeout(limit, child.wait()).await??;
            return Ok((result?.status(program)?, false));
        }
        _ = stop.cancelled() => false,
        _ = sleep_until(deadline) => true,
    };
    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32)) {
        match kill_process(pid, Signal::TERM) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let status = timeout(limit, async {
        let reply = reply.await;
        let status = child.wait().await?;
        match reply {
            Ok(reply) => reply.status(program),
            Err(error)
                if error.kind() == io::ErrorKind::UnexpectedEof
                    && status.signal() == Some(Signal::TERM.as_raw()) =>
            {
                // The guardian exited before it could start a command.
                Ok(status)
            }
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Command guardian did not finish cleanup",
        )
    })??;
    if timed_out {
        Ok((status, true))
    } else {
        Err(cancelled())
    }
}

impl Launcher {
    pub(super) async fn run(self, request: Request, stop: CancellationToken) -> io::Result<Output> {
        if stop.is_cancelled() {
            return Err(cancelled());
        }
        let started = Instant::now();
        let (control, guardian) = StdUnixStream::pair()?;
        control.set_nonblocking(true)?;
        let control = UnixStream::from_std(control)?;
        let stdio = Stdio::from(OwnedFd::from(guardian));
        let mut guardian = Command::new(self.program);
        guardian
            .args([GUARDIAN, "--worker", &std::process::id().to_string()])
            .arg("--control")
            .arg(self.control)
            .args([
                "--shutdown-timeout-ms",
                &self.shutdown_limit.as_millis().to_string(),
            ])
            .args(["--input-bytes", &request.stdin.len().to_string()]);
        if request.sudo {
            guardian.arg("--sudo");
        }
        let mut child = guardian
            .arg("--")
            .arg(&request.program)
            .args(request.args)
            .stdin(stdio)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or_else(interrupted_guardian)?;
        let stderr = child.stderr.take().ok_or_else(interrupted_guardian)?;
        let (read, mut write) = control.into_split();
        let input = async {
            match process::feed(&mut write, &request.stdin).await {
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => Ok(()),
                result => result,
            }
        };
        process::finish(
            command_exit(
                child,
                read,
                &request.program,
                started + request.timeout,
                stop,
                self.shutdown_limit,
            ),
            input,
            stdout,
            stderr,
            started,
        )
        .await
    }
}

async fn forward_input(
    incoming: &mut (impl AsyncRead + Unpin),
    mut input: ChildStdin,
) -> io::Result<()> {
    if let Err(error) = tokio::io::copy(incoming, &mut input).await {
        if error.kind() != io::ErrorKind::BrokenPipe {
            return Err(error);
        }
        tokio::io::copy(incoming, &mut tokio::io::sink()).await?;
    }
    Ok(())
}

fn cleanup_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Timed out reaping the command tree",
    )
}

async fn terminate_tree(child: &mut Child, pid: Pid, mut exits: SignalStream) -> io::Result<()> {
    match reaper_kill(None, Signal::KILL, false, Some(pid)) {
        Ok(result) if result.first_failed.is_none() => {}
        Ok(result) => {
            return Err(io::Error::other(format!(
                "Cannot terminate command descendant {:?}",
                result.first_failed
            )));
        }
        Err(Errno::SRCH) => {}
        Err(error) => return Err(error.into()),
    }
    child.wait().await?;
    // Tokio no longer owns a pending wait for the command. Only adopted children remain.
    loop {
        match wait(WaitOptions::NOHANG) {
            Ok(Some(_)) | Err(Errno::INTR) => {}
            Ok(None) => {
                exits.recv().await.ok_or_else(interrupted_guardian)?;
            }
            Err(Errno::CHILD) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Run the command guardian in its own FreeBSD process.
pub async fn run_guardian(
    worker: u32,
    control: &Path,
    limit: Duration,
    input_size: usize,
    program: &str,
    args: &[String],
    sudo: bool,
) -> io::Result<()> {
    let worker = Pid::from_raw(i32::try_from(worker).map_err(io::Error::other)?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid worker process ID"))?;
    if !control.is_absolute() || limit.is_zero() || input_size > MAX_INPUT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid command guardian settings",
        ));
    }
    let mut parent_death = signal(SignalKind::user_defined1())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let exits = signal(SignalKind::child())?;
    if getppid() != Some(worker) {
        return Err(interrupted_guardian());
    }
    set_parent_process_death_signal(Some(Signal::USR1))?;
    if getppid() != Some(worker) {
        return Err(interrupted_guardian());
    }
    let lock = open_lock(control)?;
    lock.try_lock_shared().map_err(io::Error::other)?;
    if getppid() != Some(worker) {
        return Err(interrupted_guardian());
    }
    let socket = StdUnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    socket.peer_addr()?;
    socket.set_nonblocking(true)?;
    let mut socket = UnixStream::from_std(socket)?;
    let (read, mut write) = socket.split();
    let mut incoming = read.take(input_size as u64);
    set_reaper_status(true)?;
    let mut child = match process::command(program, args, sudo)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            timeout(
                limit,
                tokio::io::copy(&mut incoming, &mut tokio::io::sink()),
            )
            .await??;
            return write_reply(
                &mut write,
                Reply::SpawnFailed {
                    errno: error.raw_os_error(),
                    detail: error.to_string(),
                },
            )
            .await;
        }
    };
    let pid = child
        .id()
        .and_then(|id| Pid::from_raw(id as i32))
        .ok_or_else(interrupted_guardian)?;
    let input = child.stdin.take().ok_or_else(interrupted_guardian)?;
    let mut cleanup_deadline = None;
    let outcome = {
        let input = async {
            forward_input(&mut incoming, input).await?;
            if incoming.limit() != 0 {
                return Ok(());
            }
            let mut unexpected = [0];
            if incoming.get_mut().read(&mut unexpected).await? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unexpected bytes on guardian control socket",
                ));
            }
            Ok(())
        };
        tokio::pin!(input);
        tokio::select! {
            biased;
            _ = parent_death.recv() => Ok(None),
            status = child.wait() => status.map(Some),
            _ = terminate.recv() => {
                let deadline = Instant::now() + limit;
                cleanup_deadline = Some(deadline);
                match process::kill_group(&child) {
                    Ok(()) => tokio::select! {
                        biased;
                        _ = parent_death.recv() => Ok(None),
                        status = timeout_at(deadline, child.wait()) => {
                            status.map_err(|_| cleanup_timeout()).and_then(|result| result.map(Some))
                        }
                    },
                    Err(error) => Err(error),
                }
            }
            result = &mut input => result.map(|()| None),
        }
    };
    match outcome {
        Ok(Some(status)) => {
            set_reaper_status(false)?;
            // The command may have exited before consuming all of its input.
            timeout(
                limit,
                tokio::io::copy(&mut incoming, &mut tokio::io::sink()),
            )
            .await??;
            write_reply(&mut write, Reply::Exited(status.into_raw())).await
        }
        outcome => {
            let deadline = cleanup_deadline.unwrap_or_else(|| Instant::now() + limit);
            let cleanup = timeout_at(deadline, terminate_tree(&mut child, pid, exits))
                .await
                .map_err(|_| cleanup_timeout())
                .and_then(|result| result);
            if let Err(error) = cleanup {
                cleanup_failure(control, &error)?;
                return Err(error);
            }
            if let Err(error) = outcome {
                write_reply(&mut write, Reply::Failed(error.to_string())).await
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn replacement_waits_for_the_guardian_and_checks_cleanup_failure() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let control = directory.path().join("supervisor");
        let guardian = open_lock(&control)?;
        guardian.lock_shared()?;
        let limit = Duration::from_secs(1);
        let start = Instant::now();
        let error = wait_for_guardians(&control, limit).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(start.elapsed(), limit);
        drop(guardian);
        wait_for_guardians(&control, limit).await?;

        cleanup_failure(&control, &io::Error::other("Could not reap the command"))?;
        let error = wait_for_guardians(&control, limit).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Command guardian cleanup failed")
        );
        Ok(())
    }

    #[tokio::test]
    async fn command_status_does_not_share_stdout_or_stderr() -> io::Result<()> {
        let (mut worker, mut guardian) = UnixStream::pair()?;
        for status in [0, 42 << 8, Signal::KILL.as_raw()] {
            write_reply(&mut guardian, Reply::Exited(status)).await?;
            assert_eq!(
                read_reply(&mut worker).await?.status("test")?.into_raw(),
                status
            );
        }
        Ok(())
    }
}
