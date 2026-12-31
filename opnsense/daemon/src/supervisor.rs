use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
#[cfg(target_os = "freebsd")]
use opnsense_core::command::wait_for_guardians;
use opnsense_core::deployment::Health;
use opnsense_core::deployment::Record;
use opnsense_core::deployment::Releases;
use opnsense_core::transfer::atomic_write;
use opnsense_proto::Client;
use opnsensed::config::Config;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;

const RETRY: Duration = Duration::from_millis(100);

async fn stop_child(child: &mut Child, limit: Duration) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32)) {
        match kill_process(pid, Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => (),
            Err(error) => return Err(error.into()),
        }
    }
    match timeout(limit, child.wait()).await {
        Ok(status) => {
            status?;
        }
        Err(_) => child.kill().await.context("Stop the unresponsive worker")?,
    }
    Ok(())
}

async fn verify(config: &Config, releases: &Releases, record: &Record, pid: u32) -> Result<()> {
    loop {
        match Client::connect(&config.socket, Duration::from_secs(1)).await {
            Ok(client) => {
                let worker = client.identity();
                ensure!(
                    worker.process_id == pid && worker.executable_sha256 == record.active,
                    "A different worker answered the deployment health check"
                );
                if record.previous.is_none() {
                    releases.confirm(&worker.executable_sha256, &record.active)?;
                }
                break;
            }
            Err(_) => sleep(RETRY).await,
        }
    }
    // After an upgrade, opnsensectl must confirm worker health over the serial connection.
    loop {
        let state = releases.status()?;
        if state.health == Health::Verified || state.active != record.active {
            return Ok(());
        }
        sleep(RETRY).await;
    }
}

async fn monitor(
    config: &Config,
    releases: &Releases,
    record: &Record,
    mut child: Child,
    stop: &CancellationToken,
) -> Result<()> {
    let pid = child.id().context("Read the opnsensed worker process ID")?;
    let pid_file = config.control.with_extension("child.pid");
    atomic_write(&pid_file, format!("{pid}\n").as_bytes(), 0o600)?;
    let verify_limit = Duration::from_millis(config.verification_timeout_ms);
    let check = timeout(verify_limit, verify(config, releases, record, pid));
    tokio::pin!(check);
    let mut pending = record.health == Health::Trying;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                stop_child(&mut child,config.shutdown_limit()).await?;
                break;
            }
            result = child.wait() => {
                let status = result?;
                if !status.success() { eprintln!("Worker exited with {status}"); }
                break;
            }
            result = &mut check, if pending => {
                match result.context("Worker verification timed out").and_then(|r|r) {
                    Ok(()) => pending = false,
                    Err(error) => {
                        eprintln!("Cannot verify the selected worker. {error:#}");
                        stop_child(&mut child,config.shutdown_limit()).await?;
                        break;
                    }
                }
            }
        }
    }
    fs::remove_file(pid_file)?;
    Ok(())
}

pub async fn run(config: &Config, path: &Path, stop: CancellationToken) -> Result<()> {
    supervise(config, stop, |executable| {
        Command::new(executable)
            .arg("--config")
            .arg(path)
            .arg("worker")
            .kill_on_drop(true)
            .spawn()
    })
    .await
}

async fn supervise(
    config: &Config,
    stop: CancellationToken,
    mut spawn: impl FnMut(&Path) -> io::Result<Child>,
) -> Result<()> {
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&config.control)?;
    guard
        .try_lock()
        .context("Another supervisor owns the worker")?;
    let releases = config.releases()?;
    #[cfg(target_os = "freebsd")]
    wait_for_guardians(&config.control, config.shutdown_limit()).await?;
    while !stop.is_cancelled() {
        let (record, executable) = releases.select()?;
        match spawn(&executable) {
            Ok(child) => {
                let stopped = monitor(config, &releases, &record, child, &stop).await;
                #[cfg(target_os = "freebsd")]
                let settled = wait_for_guardians(&config.control, config.shutdown_limit()).await;
                stopped?;
                #[cfg(target_os = "freebsd")]
                settled?;
            }
            Err(error) if record.health == Health::Trying => {
                eprintln!("Cannot start candidate. {error}")
            }
            Err(error) => bail!("Cannot start verified worker. {error}"),
        }
        tokio::select! {
            _ = stop.cancelled()=>break,
            _ = sleep(RETRY)=>(),
        }
    }
    Ok(())
}
