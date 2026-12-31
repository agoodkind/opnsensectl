use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use tokio::time::error::Elapsed;
use tokio::time::sleep;
use tokio::time::timeout;

use crate::Clock;
use crate::Engine;
use crate::Guest;
use crate::HardwareMismatch;
use crate::Host;
use crate::Level;
use crate::Observer;
use crate::Phase;
use crate::State;
use crate::engine::Commands;
use crate::engine::EXECUTE;
use crate::hardware::Hardware;
use crate::snapshots::Tree;
use crate::state::read_json;
use crate::state::write_json;

pub(crate) const VERSION: &str = "/usr/local/sbin/opnsense-version";
const PKG: &str = "/usr/local/sbin/pkg";
const UPDATE: &str = "/usr/local/sbin/opnsense-update";
const PROBE: Duration = Duration::from_secs(30);
const REBOOT_WAIT: Duration = Duration::from_secs(600);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Firmware {
    core_package: String,
    core_version: String,
    base_version: String,
    kernel_version: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Update,
    Major,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Plan {
    mode: Mode,
    target: String,
    pub dry_run: bool,
    installed: Firmware,
    core_available: String,
    core_pending: bool,
    sets_available: String,
    base_pending: bool,
    kernel_pending: bool,
    always_reboot: bool,
    reboot_required: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Applied {
    sets_applied: bool,
    sets_release: String,
    packages_changed: bool,
    reboot_required: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Installed {
    #[serde(flatten)]
    applied: Applied,
    pub post: Firmware,
}

impl Firmware {
    pub async fn read<G: Guest>(commands: &mut Commands<'_, G>) -> Result<Self> {
        let core_package = commands.value(VERSION, &["-n"]).await?;
        ensure!(
            core_package.starts_with("opnsense")
                && core_package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "OPNsense reported an invalid core package."
        );
        Ok(Self {
            core_version: commands.value(PKG, &["query", "%v", &core_package]).await?,
            core_package,
            base_version: commands.value(UPDATE, &["-vb"]).await?,
            kernel_version: commands.value(UPDATE, &["-vk"]).await?,
        })
    }
}

fn series(version: &str) -> &str {
    let base = version
        .split_once('_')
        .map_or(version, |(release, _)| release);
    base.match_indices('.')
        .nth(1)
        .map_or(base, |(end, _)| &base[..end])
}

impl Plan {
    async fn create<G: Guest>(
        commands: &mut Commands<'_, G>,
        installed: Firmware,
        target: &str,
        dry_run: bool,
    ) -> Result<Self> {
        if !target.is_empty() && series(target) != series(&installed.core_version) {
            return Ok(Self {
                mode: Mode::Major,
                target: target.to_owned(),
                dry_run,
                installed,
                core_available: String::new(),
                core_pending: true,
                sets_available: target.to_owned(),
                base_pending: true,
                kernel_pending: true,
                always_reboot: false,
                reboot_required: true,
            });
        }

        commands.output(PKG, &["update"]).await?;
        let core_available = commands
            .value(PKG, &["rquery", "%v", &installed.core_package])
            .await?;
        let order = commands
            .value(
                PKG,
                &["version", "-t", &installed.core_version, &core_available],
            )
            .await?;
        ensure!(
            matches!(order.as_str(), "<" | "=" | ">"),
            "pkg returned an invalid version comparison."
        );
        let updater = commands
            .value(PKG, &["rquery", "%v", "opnsense-update"])
            .await?;
        let sets = updater
            .split_once('_')
            .map_or(updater.as_str(), |(value, _)| value);
        ensure!(
            !sets.is_empty(),
            "The repository did not report a base release."
        );
        let setting = commands
            .run(
                "/usr/local/sbin/pluginctl",
                &["-g", "system.firmware.reboot"],
            )
            .await?;
        let always_reboot = std::str::from_utf8(&setting.stdout)?.trim() == "1";
        let core_pending = order == "<";
        let base_pending = installed.base_version != sets;
        let kernel_pending = installed.kernel_version != sets;
        Ok(Self {
            mode: Mode::Update,
            target: target.to_owned(),
            installed,
            dry_run,
            core_available,
            core_pending,
            sets_available: sets.to_owned(),
            base_pending,
            kernel_pending,
            always_reboot,
            reboot_required: base_pending || kernel_pending || (always_reboot && core_pending),
        })
    }

    async fn apply<G: Guest>(&self, commands: &mut Commands<'_, G>) -> Result<Applied> {
        if self.mode == Mode::Major {
            commands.output(UPDATE, &["-u", "-r", &self.target]).await?;
            return Ok(Applied {
                sets_applied: true,
                sets_release: self.target.clone(),
                packages_changed: false,
                reboot_required: true,
            });
        }
        let before = if self.always_reboot {
            Some(commands.value(PKG, &["query", "%n-%v"]).await?)
        } else {
            None
        };
        let packages = commands
            .output(UPDATE, &["-p", "-t", &self.installed.core_package])
            .await;
        // Restart the OPNsense web interface even if the package update failed.
        let _restart = commands.run("/usr/local/etc/rc.restart_webgui", &[]).await;
        packages?;
        let mut applied = Applied::default();
        let check = commands.run(UPDATE, &["-bk", "-c"]).await?;
        match check.exit_code {
            0 => {
                applied.sets_release = commands.value(UPDATE, &["-v"]).await?;
                commands.output(UPDATE, &["-bk"]).await?;
                applied.sets_applied = true;
            }
            1 => {}
            status => bail!("The base and kernel check exited with status {status}."),
        }
        if let Some(before) = before {
            applied.packages_changed = commands.value(PKG, &["query", "%n-%v"]).await? != before;
        }
        applied.reboot_required = applied.sets_applied || applied.packages_changed;
        Ok(applied)
    }

    pub fn pending(&self) -> bool {
        self.core_pending || self.base_pending || self.kernel_pending
    }

    pub fn verify(&self, installed: &Installed, post: &Firmware) -> Result<()> {
        let mut failures = Vec::new();
        let mut check = |part: &str, actual: &str, expected: &str| {
            if actual != expected {
                failures.push(format!("{part} {actual}, expected {expected}"));
            }
        };
        check("package", &post.core_package, &self.installed.core_package);
        if self.mode == Mode::Major {
            for (part, value) in [
                ("core", &post.core_version),
                ("base", &post.base_version),
                ("kernel", &post.kernel_version),
            ] {
                check(part, series(value), series(&self.target));
            }
        } else {
            if self.core_pending {
                check("core", &post.core_version, &self.core_available);
            }
            let sets = if self.base_pending || self.kernel_pending {
                &self.sets_available
            } else {
                &installed.applied.sets_release
            };
            if self.base_pending || installed.applied.sets_applied {
                check("base", &post.base_version, sets);
            }
            if self.kernel_pending || installed.applied.sets_applied {
                check("kernel", &post.kernel_version, sets);
            }
        }
        ensure!(
            failures.is_empty(),
            "Firmware verification failed. {}.",
            failures.join(", ")
        );
        Ok(())
    }
}

impl<G: Guest, H: Host, O: Observer, C: Clock> Engine<G, H, O, C> {
    pub(crate) async fn execute_phase(&mut self) -> Result<State> {
        let mut state = self.store.current()?;
        state.require("execute", &[Phase::Prepared])?;
        ensure!(
            state.target == self.options.target,
            "The configured target differs from the prepared release."
        );
        let dir = self.store.root.join(&state.deploy_id);
        let hardware: Hardware = read_json(&dir.join("hardware.json"))?;
        let pre: Firmware = read_json(&dir.join("firmware.pre.json"))?;
        let tree = Tree::new(self.host.snapshots(self.options.vmid).await?)?;
        tree.require_baseline(&state.snapshot)?;
        state.phase = Phase::Executing;
        self.store.save(&mut state, self.clock.now())?;
        let result = self.install(&dir, &hardware, pre).await;
        let (level, message) = match &result {
            Ok(()) => {
                state.phase = Phase::Executed;
                let message = if self.options.dry_run_execute {
                    "The dry run saved the firmware plan."
                } else {
                    "OPNsense reports the requested firmware version."
                };
                (Level::Info, message.to_owned())
            }
            Err(error) => {
                state.phase = if error.is::<Elapsed>() {
                    Phase::ExecuteHung
                } else {
                    Phase::ExecuteFailed
                };
                let check = if error.is::<HardwareMismatch>() {
                    "hardware"
                } else {
                    "firmware"
                };
                state.failing_check = vec![check.to_owned()];
                let reason = format!("{error:#}");
                state.error = Some(reason.clone());
                (Level::Error, reason)
            }
        };
        self.store.save(&mut state, self.clock.now())?;
        self.emit(EXECUTE, level, message, false).await;
        result?;
        Ok(state)
    }

    async fn install(&mut self, dir: &Path, hardware: &Hardware, pre: Firmware) -> Result<()> {
        let log = dir.join("upgrade.log");
        let mut commands = Commands {
            guest: &mut self.guest,
            limit: self.options.upgrade_timeout,
            log: Some(&log),
        };
        let target = &self.options.target;
        let vmid = self.options.vmid;
        confirm_hardware(vmid, &mut self.host, &mut commands, hardware).await?;
        let (plan, applied) = timeout(self.options.upgrade_timeout, async {
            let plan =
                Plan::create(&mut commands, pre, target, self.options.dry_run_execute).await?;
            write_json(&dir.join("firmware.plan.json"), &plan)?;
            if plan.dry_run {
                return Ok::<_, anyhow::Error>((plan, Applied::default()));
            }
            let applied = plan.apply(&mut commands).await?;
            Ok((plan, applied))
        })
        .await
        .context("The firmware upgrade exceeded upgrade_timeout.")??;
        if plan.dry_run {
            return Ok(());
        }
        commands.limit = PROBE;
        if applied.reboot_required {
            let before = boot_id(&mut commands).await?;
            confirm_hardware(vmid, &mut self.host, &mut commands, hardware).await?;
            reboot(&mut commands, &before).await?;
        }
        let post = Firmware::read(&mut commands).await?;
        let installed = Installed { applied, post };
        write_json(&dir.join("firmware.post.json"), &installed)?;
        plan.verify(&installed, &installed.post)
    }
}

async fn confirm_hardware<G: Guest, H: Host>(
    vmid: u32,
    host: &mut H,
    commands: &mut Commands<'_, G>,
    hardware: &Hardware,
) -> Result<()> {
    if let Err(error) = Hardware::capture(vmid, host, commands, Some(hardware)).await {
        if error.is::<HardwareMismatch>() {
            return Err(error);
        }
        return Err(HardwareMismatch(format!("{error:#}")).into());
    }
    Ok(())
}

async fn boot_id<G: Guest>(commands: &mut Commands<'_, G>) -> Result<String> {
    let value = commands
        .value("/sbin/sysctl", &["-nx", "kern.boot_id"])
        .await?;
    let id = value
        .strip_prefix("Format: Length:16 Dump:0x")
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .context("FreeBSD returned an invalid kernel boot ID.")?;
    Ok(id.to_ascii_lowercase())
}

async fn reboot<G: Guest>(commands: &mut Commands<'_, G>, before: &str) -> Result<()> {
    // Shutdown can close the serial connection before it reports its exit status.
    if let Ok(output) = commands.run("/sbin/shutdown", &["-r", "+0"]).await {
        output.success("/sbin/shutdown")?;
    }
    timeout(REBOOT_WAIT, async {
        loop {
            let probe = async {
                commands.guest.reconnect().await?;
                boot_id(commands).await
            };
            if let Ok(Ok(id)) = timeout(PROBE, probe).await
                && id != before
            {
                break;
            }
            sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .context("FreeBSD did not report a new kernel boot ID within 10 minutes.")
}
