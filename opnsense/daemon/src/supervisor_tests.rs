use super::stop_child;
use super::supervise;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use futures::poll;
use opnsense_core::deployment::file_digest;
use opnsensed::config::Config;
use rustix::io::Errno;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use rustix::process::test_kill_process;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::pin::pin;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::ChildStdout;
use tokio::process::Command;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::advance;
use tokio_util::sync::CancellationToken;

const WORKER_ENV: &str = "OPNSENSED_SUPERVISOR_TEST_WORKER";
const WORKER_READY: &str = "worker ready";
const LIMIT: Duration = Duration::from_secs(5);

#[tokio::test]
#[ignore = "Run by the supervisor tests as a worker process"]
async fn worker_ignoring_term() -> Result<()> {
    if std::env::var_os(WORKER_ENV).is_none() {
        return Ok(());
    }
    let mut terminate = signal(SignalKind::terminate())?;
    println!("{WORKER_READY}");
    io::stdout().flush()?;
    while terminate.recv().await.is_some() {}
    Ok(())
}

fn worker() -> io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "supervisor::tests::worker_ignoring_term",
            "--ignored",
            "--nocapture",
        ])
        .env(WORKER_ENV, "1")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

fn process(child: &Child) -> io::Result<Pid> {
    child
        .id()
        .and_then(|pid| Pid::from_raw(pid as i32))
        .ok_or_else(|| io::Error::other("Missing worker process ID"))
}

fn output(child: &mut Child) -> io::Result<ChildStdout> {
    child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Missing worker stdout"))
}

async fn ready(output: ChildStdout) -> Result<()> {
    let mut lines = BufReader::new(output).lines();
    while let Some(line) = lines.next_line().await? {
        if line == WORKER_READY {
            return Ok(());
        }
    }
    bail!("The worker exited before installing its termination handler")
}

#[tokio::test(start_paused = true)]
async fn force_stop_waits_for_the_deadline_and_reaps_the_worker() -> Result<()> {
    let mut child = worker()?;
    let pid = process(&child)?;
    ready(output(&mut child)?).await?;

    let start = Instant::now();
    {
        let mut stop = pin!(stop_child(&mut child, LIMIT));
        assert!(poll!(&mut stop).is_pending());
        advance(LIMIT - Duration::from_millis(10)).await;
        assert!(poll!(&mut stop).is_pending());
        test_kill_process(pid)?;
        advance(Duration::from_millis(10)).await;
        stop.await?;
    }

    let status = child
        .try_wait()?
        .context("The supervisor did not reap the worker")?;
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    assert!(Instant::now().duration_since(start) >= LIMIT);
    assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn supervisor_restarts_a_crash_but_exits_after_a_forced_stop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = verified_worker_config(temp.path())?;
    let pid_file = config.control.with_extension("child.pid");
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let (started, mut events) = mpsc::unbounded_channel();
    let token = stop.clone();
    let supervisor = tokio::spawn(async move {
        supervise(&config, token, |_| {
            let mut child = worker()?;
            started
                .send((process(&child)?, output(&mut child)?))
                .map_err(io::Error::other)?;
            Ok(child)
        })
        .await
    });

    let (first, stdout) = events
        .recv()
        .await
        .context("The first worker did not start")?;
    ready(stdout).await?;
    assert_eq!(
        fs::read_to_string(&pid_file)?.trim(),
        first.as_raw_nonzero().get().to_string()
    );
    kill_process(first, Signal::KILL)?;

    let (replacement, stdout) = events
        .recv()
        .await
        .context("The supervisor did not replace the crashed worker")?;
    ready(stdout).await?;
    assert_ne!(first, replacement);
    assert_eq!(test_kill_process(first), Err(Errno::SRCH));
    assert_eq!(
        fs::read_to_string(&pid_file)?.trim(),
        replacement.as_raw_nonzero().get().to_string()
    );

    stop.cancel();
    supervisor.await??;
    assert_eq!(test_kill_process(replacement), Err(Errno::SRCH));
    assert!(!pid_file.try_exists()?);
    assert!(events.recv().await.is_none());
    Ok(())
}

fn verified_worker_config(root: &Path) -> Result<Config> {
    let config = Config {
        socket: root.join("app"),
        control: root.join("control"),
        executable: root.join("opnsensed"),
        releases_dir: root.join("releases"),
        state_dir: root.join("state"),
        transfer_dir: root.join("transfer"),
        configuration: root.join("config.xml"),
        backup_dir: root.join("backup"),
        read_roots: Vec::new(),
        write_roots: Vec::new(),
        transfer_timeout_ms: 1000,
        verification_timeout_ms: 1000,
        shutdown_timeout_ms: LIMIT.as_millis().try_into()?,
    };
    // The test launcher supplies the real child instead of executing this release slot.
    fs::write(&config.executable, b"verified worker fixture")?;
    let digest = file_digest(&config.executable)?;
    let releases = config.releases()?;
    releases.activate(&config.executable, &digest)?;
    releases.select()?;
    releases.confirm(&digest, &digest)?;
    Ok(config)
}
