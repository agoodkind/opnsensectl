use std::time::Duration;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use tokio::time::sleep;
use tokio::time::timeout;

use super::Commands;
use super::Runner;
use super::TASK_WAIT;
use super::config::Config;
use crate::snapshots::upgrade_timestamp;

#[derive(Deserialize)]
struct Task {
    upid: String,
}

#[derive(Deserialize)]
struct Status {
    status: String,
    exitstatus: Option<String>,
}

#[derive(Deserialize)]
struct LogLine {
    t: String,
}

impl<R: Runner> Commands<R> {
    async fn tasks(&self, vmid: &str, source: &str, limit: &str) -> Result<Vec<Task>> {
        let node = self.runner.node()?;
        self.get(
            &format!("/nodes/{node}/tasks"),
            &["--source", source, "--vmid", vmid, "--limit", limit],
        )
        .await
    }

    pub(super) async fn idle(&self, vmid: &str) -> Result<Config> {
        let config = self.config(vmid).await?;
        ensure!(
            self.tasks(vmid, "active", "0").await?.is_empty(),
            "VM {vmid} has an active Proxmox task. Wait for the task to finish."
        );
        if let Some(lock) = &config.lock {
            bail!(
                "VM {vmid} retains the {lock} lock without an active task. Inspect the abandoned lock before retrying."
            );
        }
        Ok(config)
    }

    pub(super) async fn failed(&self, vmid: &str, cause: Error) -> Result<()> {
        match self.idle(vmid).await {
            Ok(_) => Err(cause),
            Err(error) => Err(cause).context(format!(
                "Proxmox could not confirm that VM {vmid} is idle. {error:#}"
            )),
        }
    }

    pub(super) async fn create(&self, vmid: &str, name: &str) -> Result<()> {
        ensure!(
            upgrade_timestamp(name).is_some(),
            "Supply a valid upgrade snapshot name."
        );
        let config = self.idle(vmid).await?;
        if config.agent {
            ensure!(
                !self.frozen(vmid).await?,
                "VM {vmid} already has a frozen filesystem. Check the active operation."
            );
        }
        let node = self.runner.node()?;
        let path = format!("/nodes/{node}/qemu/{vmid}/snapshot");
        let response = self
            .scoped(
                &self.pvesh,
                &[
                    "create",
                    &path,
                    "--snapname",
                    name,
                    "--vmstate",
                    "0",
                    "--output-format",
                    "json",
                ],
            )
            .await;
        let mut failed_task = None;
        let result = match response {
            Ok(raw) => {
                self.finish_snapshot(&node, vmid, &raw, &mut failed_task)
                    .await
            }
            Err(error) => Err(error),
        };
        if config.agent {
            let recovery = self.check_freeze(vmid, failed_task.as_deref()).await;
            if let Err(error) = recovery {
                return match result {
                    Err(cause) => {
                        Err(cause).context(format!("Filesystem recovery failed. {error:#}"))
                    }
                    Ok(()) => Err(error),
                };
            }
        }
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.failed(vmid, error).await,
        }
    }

    async fn finish_snapshot(
        &self,
        node: &str,
        vmid: &str,
        raw: &str,
        failed_task: &mut Option<String>,
    ) -> Result<()> {
        // pvesh writes snapshot progress before the JSON result when it starts a local worker.
        let reply = raw
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .context("Proxmox did not return a snapshot task ID.")?;
        let upid: String =
            serde_json::from_str(reply).context("Proxmox did not return a snapshot task ID.")?;
        let parts: Vec<_> = upid.split(':').collect();
        ensure!(
            parts.len() == 9
                && parts[0] == "UPID"
                && parts[1] == node
                && parts[5] == "qmsnapshot"
                && parts[6] == vmid
                && !upid.contains('/')
                && !upid.contains(char::is_whitespace),
            "Proxmox returned a task for a different snapshot operation."
        );
        let path = format!("/nodes/{node}/tasks/{upid}/status");
        let status = timeout(TASK_WAIT, async {
            loop {
                let status: Status = self.get(&path, &[]).await?;
                match status.status.as_str() {
                    "running" => sleep(Duration::from_secs(2)).await,
                    "stopped" => {
                        break status
                            .exitstatus
                            .context("Proxmox omitted the snapshot task exit status.");
                    }
                    _ => bail!("Proxmox returned an unknown snapshot task status."),
                }
            }
        })
        .await
        .context("The wait for the Proxmox snapshot task expired.")??;
        if status != "OK" {
            *failed_task = Some(upid);
            bail!("The snapshot task failed. {status}");
        }
        Ok(())
    }

    async fn frozen(&self, vmid: &str) -> Result<bool> {
        let status = self.qm(&["guest", "cmd", vmid, "fsfreeze-status"]).await?;
        match status.as_str() {
            "thawed" | "\"thawed\"" => Ok(false),
            "frozen" | "\"frozen\"" => Ok(true),
            _ => bail!("QEMU Guest Agent returned an unknown filesystem state."),
        }
    }

    async fn check_freeze(&self, vmid: &str, failed_task: Option<&str>) -> Result<()> {
        if !self.frozen(vmid).await? {
            return Ok(());
        }
        let upid = failed_task.context(
            "The filesystem remains frozen. Proxmox did not confirm which task owns the freeze.",
        )?;
        let node = self.runner.node()?;
        let log: Vec<LogLine> = self
            .get(
                &format!("/nodes/{node}/tasks/{upid}/log"),
                &["--limit", "0"],
            )
            .await?;
        let froze = log.iter().any(|line| {
            matches!(
                line.t.trim().to_ascii_lowercase().as_str(),
                "guest filesystem frozen" | "guest-agent fs-freeze command succeeded"
            )
        });
        let thawed = log.iter().any(|line| {
            let text = line.t.to_ascii_lowercase();
            text.contains("fs-thaw") || text.contains("filesystem thawed")
        });
        ensure!(
            froze && !thawed,
            "The filesystem remains frozen. The task log does not establish ownership of this freeze."
        );
        let newest = self.tasks(vmid, "all", "1").await?;
        ensure!(
            matches!(newest.as_slice(), [task] if task.upid == upid),
            "Another task may own the filesystem freeze."
        );
        self.idle(vmid).await?;
        self.qm(&["guest", "cmd", vmid, "fsfreeze-thaw"]).await?;
        ensure!(
            !self.frozen(vmid).await?,
            "QEMU Guest Agent did not restore filesystem writes."
        );
        Ok(())
    }
}
