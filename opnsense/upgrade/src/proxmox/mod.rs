mod config;
mod task;
#[cfg(test)]
mod tests;

use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::de::DeserializeOwned;
use tokio::process::Command;
use tokio::time::timeout;

use self::config::Config;
use crate::Host;
use crate::Machine;
use crate::Snapshot;
use crate::snapshots::valid_name;

const PROBE: Duration = Duration::from_secs(10);
const TASK_WAIT: Duration = Duration::from_secs(75 * 60);

trait Runner {
    fn node(&self) -> Result<String>;
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        wait: Duration,
        detached: bool,
    ) -> Result<String>;
}

struct Local;

impl Runner for Local {
    fn node(&self) -> Result<String> {
        let local =
            fs::read_link("/etc/pve/local").context("Cannot identify the local Proxmox node.")?;
        let node = local
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid Proxmox node name.")?;
        ensure!(
            node.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
                && !node.starts_with('.'),
            "Invalid Proxmox node name."
        );
        Ok(node.to_owned())
    }

    async fn run(
        &self,
        program: &str,
        args: &[&str],
        wait: Duration,
        detached: bool,
    ) -> Result<String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(!detached);
        let output = timeout(wait, command.output())
            .await
            .with_context(|| format!("The wait for {program} exceeded {wait:?}."))?
            .with_context(|| format!("Cannot run {program}."))?;
        ensure!(
            output.status.success(),
            "{program} failed with {}. {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
}

struct Commands<R> {
    runner: R,
    qm: String,
    pvesh: String,
    scope: String,
}

pub struct Proxmox {
    commands: Commands<Local>,
}

impl Proxmox {
    pub fn new(qm: &str, pvesh: &str, systemd_run: &str) -> Result<Self> {
        for path in [qm, pvesh, systemd_run] {
            ensure!(
                Path::new(path).is_absolute(),
                "Supply an absolute Proxmox command path."
            );
        }
        Ok(Self {
            commands: Commands {
                runner: Local,
                qm: qm.to_owned(),
                pvesh: pvesh.to_owned(),
                scope: systemd_run.to_owned(),
            },
        })
    }
}

impl<R: Runner> Commands<R> {
    async fn qm(&self, args: &[&str]) -> Result<String> {
        self.runner.run(&self.qm, args, PROBE, false).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, params: &[&str]) -> Result<T> {
        let mut args = vec!["get", path, "--output-format", "json"];
        args.extend_from_slice(params);
        let raw = self.runner.run(&self.pvesh, &args, PROBE, false).await?;
        serde_json::from_str(&raw)
            .with_context(|| format!("Proxmox returned invalid JSON for {path}."))
    }

    async fn scoped(&self, program: &str, args: &[&str]) -> Result<String> {
        let mut command = vec!["--scope", "--quiet", "--collect", program];
        command.extend_from_slice(args);
        // An expired controller wait must let Proxmox finish its own task and release its lock.
        self.runner
            .run(&self.scope, &command, TASK_WAIT, true)
            .await
    }

    async fn config(&self, vmid: &str) -> Result<Config> {
        let raw = self.qm(&["config", vmid]).await?;
        Config::parse(&raw)
    }

    async fn change(&self, vmid: &str, verb: &str, name: &str) -> Result<()> {
        ensure!(
            valid_name(name) && name != "current",
            "Invalid snapshot name."
        );
        self.idle(vmid).await?;
        if let Err(error) = self.scoped(&self.qm, &[verb, vmid, name]).await {
            return self.failed(vmid, error).await;
        }
        Ok(())
    }
}

fn id(vmid: u32) -> Result<String> {
    ensure!(
        (100..=999_999_999).contains(&vmid),
        "Supply a valid Proxmox VM ID."
    );
    Ok(vmid.to_string())
}

impl Host for Proxmox {
    async fn machine(&mut self, vmid: u32) -> Result<Machine> {
        self.commands.idle(&id(vmid)?).await?.machine()
    }

    async fn snapshots(&mut self, vmid: u32) -> Result<Vec<Snapshot>> {
        let node = self.commands.runner.node()?;
        let path = format!("/nodes/{node}/qemu/{}/snapshot", id(vmid)?);
        self.commands.get(&path, &[]).await
    }

    async fn snapshot(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.commands.create(&id(vmid)?, name).await
    }

    async fn delete(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.commands.change(&id(vmid)?, "delsnapshot", name).await
    }

    async fn rollback(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.commands.change(&id(vmid)?, "rollback", name).await
    }

    async fn running(&mut self, vmid: u32) -> Result<bool> {
        match self.commands.qm(&["status", &id(vmid)?]).await?.as_str() {
            "status: running" => Ok(true),
            "status: stopped" => Ok(false),
            _ => bail!("Proxmox returned an unknown VM status."),
        }
    }

    async fn start(&mut self, vmid: u32) -> Result<()> {
        self.commands
            .runner
            .run(
                &self.commands.qm,
                &["start", &id(vmid)?],
                Duration::from_secs(60),
                false,
            )
            .await?;
        Ok(())
    }

    async fn ping(&mut self, target: IpAddr) -> Result<()> {
        let family = if target.is_ipv4() { "-4" } else { "-6" };
        self.commands
            .runner
            .run(
                "/usr/bin/ping",
                &[family, "-c", "2", "-W", "3", &target.to_string()],
                Duration::from_secs(20),
                false,
            )
            .await?;
        Ok(())
    }
}
