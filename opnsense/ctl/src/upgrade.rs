use super::command;
use super::notify::Notifications;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Subcommand;
use opnsense_proto::Client;
use opnsense_upgrade::Engine;
use opnsense_upgrade::Guest;
use opnsense_upgrade::Options;
use opnsense_upgrade::Output;
use opnsense_upgrade::Proxmox;
use opnsense_upgrade::SystemClock;
use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    state_dir: PathBuf,
    ping_target_ipv4: String,
    ping_target_ipv6: String,
    egress_interface: Option<String>,
    target: Option<String>,
    exec_timeout_ms: Option<u64>,
    upgrade_timeout_ms: Option<u64>,
    post_rollback_wait_ms: Option<u64>,
    gc_older_than_ms: Option<u64>,
    #[serde(default)]
    dry_run_execute: bool,
    #[serde(default)]
    use_boot_environment: bool,
    #[serde(default)]
    accept_partial: bool,
    #[serde(default)]
    keep_snapshot: bool,
}

#[derive(Subcommand)]
pub enum Phase {
    /// Save router settings, firmware details and a Proxmox snapshot.
    Prepare,
    /// Apply a prepared firmware upgrade.
    Execute,
    /// Check network connectivity, command execution and daemon identity.
    Validate,
    /// Restore OPNsense from a recovery snapshot.
    Rollback,
    /// Accept a validated upgrade.
    Commit,
    /// Prepare, execute and validate an upgrade with automatic recovery.
    Run,
    /// Remove expired snapshots that recovery no longer needs.
    Gc {
        #[arg(long)]
        dry_run: bool,
    },
    /// Preview recovery steps or apply them with --confirm.
    Reset {
        #[arg(long)]
        confirm: bool,
    },
    /// Print saved upgrade state for this VM.
    State,
}

struct Router {
    socket: PathBuf,
    timeout: Duration,
    client: Option<Client>,
}
impl Router {
    async fn client(&mut self) -> Result<&Client> {
        if self.client.is_none() {
            self.reconnect().await?;
        }
        self.client.as_ref().context("Connect to the router")
    }
}

impl Guest for Router {
    async fn exec(&mut self, command: &str, args: &[&str], timeout: Duration) -> Result<Output> {
        let response = command::execute(
            self.client().await?,
            command.into(),
            args.iter().map(ToString::to_string).collect(),
            Vec::new(),
            false,
            timeout,
        )
        .await?;
        let exit = response.exit;
        Ok(Output {
            exit_code: exit.code,
            stdout: response.stdout,
            stderr: response.stderr,
            timed_out: exit.timed_out,
            truncated: exit.stdout_truncated || exit.stderr_truncated || exit.output_incomplete,
        })
    }
    async fn version(&mut self) -> Result<String> {
        self.reconnect().await?;
        Ok(self.client().await?.identity().version.clone())
    }
    async fn reconnect(&mut self) -> Result<()> {
        self.client = None;
        self.client = Some(Client::connect(&self.socket, self.timeout).await?);
        Ok(())
    }
}

pub async fn run(settings: super::Settings, phase: Phase) -> Result<()> {
    let timeout = settings.limit();
    let upgrade = settings.upgrade.context("Configure the upgrade section")?;
    let mut options = Options::new(
        settings.vmid,
        upgrade.state_dir,
        &upgrade.ping_target_ipv4,
        &upgrade.ping_target_ipv6,
    )?;
    options.egress_interface = upgrade.egress_interface;
    if let Some(target) = upgrade.target {
        options.target = target;
    }
    for (duration, value) in [
        (&mut options.exec_timeout, upgrade.exec_timeout_ms),
        (&mut options.upgrade_timeout, upgrade.upgrade_timeout_ms),
        (
            &mut options.post_rollback_wait,
            upgrade.post_rollback_wait_ms,
        ),
        (&mut options.gc_older_than, upgrade.gc_older_than_ms),
    ] {
        if let Some(ms) = value {
            *duration = Duration::from_millis(ms);
        }
    }
    options.dry_run_execute = upgrade.dry_run_execute;
    options.dry_run_gc = matches!(phase, Phase::Gc { dry_run: true });
    options.reset_confirm = matches!(phase, Phase::Reset { confirm: true });
    options.use_boot_environment = upgrade.use_boot_environment;
    options.keep_snapshot = upgrade.keep_snapshot;
    options.accept_partial = upgrade.accept_partial;
    let router = Router {
        socket: settings.socket,
        timeout,
        client: None,
    };
    let host = Proxmox::new("/usr/sbin/qm", "/usr/bin/pvesh", "/usr/bin/systemd-run")?;
    let mut engine = Engine::new(
        options,
        router,
        host,
        Notifications::new(settings.email)?,
        SystemClock,
    )?;
    let state = match phase {
        Phase::Prepare => engine.prepare().await?,
        Phase::Execute => engine.execute().await?,
        Phase::Validate => {
            let (state, report) = engine.validate().await?;
            println!("{}", serde_json::to_string(&report)?);
            ensure!(
                report.all_pass || report.partial && upgrade.accept_partial,
                "Router validation failed"
            );
            state
        }
        Phase::Commit => engine.commit().await?,
        Phase::Rollback => engine.rollback().await?,
        Phase::Run => {
            let result = engine.run().await?;
            if let Some(report) = result.validation {
                println!("{}", serde_json::to_string(&report)?);
            }
            ensure!(
                !result.auto_rollback,
                "Upgrade failed and rollback restored the router"
            );
            result.state
        }
        Phase::Gc { .. } => {
            let result = engine.gc().await?;
            println!("deleted={:?} skipped={:?}", result.deleted, result.skipped);
            return Ok(());
        }
        Phase::Reset { .. } => {
            let result = engine.reset().await?;
            println!(
                "applied={} rollback_target={} snapshots={:?}",
                result.applied, result.rollback_target, result.snapshots_to_delete
            );
            return Ok(());
        }
        Phase::State => engine
            .state()?
            .context("The VM does not have an upgrade record")?,
    };
    println!("{}", serde_json::to_string(&state)?);
    Ok(())
}
