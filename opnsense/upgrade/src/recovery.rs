use std::fs;
use std::fs::File;
use std::path::PathBuf;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde_json::json;
use tokio::time::sleep;
use tokio::time::timeout;

use crate::Clock;
use crate::Engine;
use crate::Guest;
use crate::Host;
use crate::Level;
use crate::Observer;
use crate::Phase;
use crate::State;
use crate::engine::COMMIT;
use crate::engine::Commands;
use crate::engine::ROLLBACK;
use crate::engine::ROLLBACK_FAILED;
use crate::engine::VALIDATE;
use crate::snapshots::Tree;
use crate::snapshots::upgrade_timestamp;
use crate::state::write_json;

#[derive(Debug, Default)]
pub struct GcResult {
    pub deleted: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Default)]
pub struct ResetPlan {
    pub vmid: String,
    pub deploy_id: String,
    pub snapshots_to_delete: Vec<String>,
    pub rollback_target: String,
    pub state_path: PathBuf,
    pub nothing_to_do: bool,
    pub applied: bool,
}

impl<G: Guest, H: Host, O: Observer, C: Clock> Engine<G, H, O, C> {
    pub async fn commit(&mut self) -> Result<State> {
        let _lock = self.store.lock()?;
        let mut state = self.store.current()?;
        if state.phase == Phase::Committed {
            return Ok(state);
        }
        state.require("commit", &[Phase::ValidatedPass, Phase::RolledBack])?;
        if !self.options.keep_snapshot {
            self.tree().await?.require_baseline(&state.snapshot)?;
            self.delete(&state.snapshot).await?;
        }
        state.phase = Phase::Committed;
        self.store.save(&mut state, self.clock.now())?;
        self.emit(
            COMMIT,
            Level::Info,
            "opnsensectl committed the firmware upgrade.".to_owned(),
            false,
        )
        .await;
        for kind in [ROLLBACK, VALIDATE] {
            self.emit(
                kind,
                Level::Info,
                "Commit closed the upgrade cycle.".to_owned(),
                true,
            )
            .await;
        }
        Ok(state)
    }

    pub async fn gc(&mut self) -> Result<GcResult> {
        let _lock = self.store.lock()?;
        let state = self.store.load()?;
        let active = state
            .as_ref()
            .filter(|state| state.phase != Phase::Committed);
        let tree = self.tree().await?;
        if let Some(state) = active {
            tree.require_baseline(&state.snapshot)?;
        }
        let now = self.clock.now().duration_since(UNIX_EPOCH)?;
        let mut result = GcResult::default();
        for (name, timestamp) in tree.upgrade_names() {
            let age = now.saturating_sub(Duration::from_secs(timestamp));
            if active.is_some_and(|state| state.snapshot == name)
                || age < self.options.gc_older_than
            {
                result.skipped.push(name.to_owned());
                continue;
            }
            if !self.options.dry_run_gc {
                self.delete(name).await?;
            }
            result.deleted.push(name.to_owned());
        }
        Ok(result)
    }

    pub async fn reset(&mut self) -> Result<ResetPlan> {
        let _lock = self.store.lock()?;
        let state = self.store.load()?;
        ensure!(
            !state
                .as_ref()
                .is_some_and(|state| state.phase == Phase::ValidatedPass),
            "Cannot reset an upgrade that passed validation. Commit the upgrade first."
        );
        let tree = self.tree().await?;
        let mut plan = ResetPlan {
            vmid: self.options.vmid.to_string(),
            ..ResetPlan::default()
        };
        if let Some(state) = &state {
            plan.deploy_id.clone_from(&state.deploy_id);
            plan.state_path = self.store.path();
            if state.phase != Phase::Committed {
                plan.rollback_target.clone_from(&state.snapshot);
            }
        }
        plan.snapshots_to_delete = if plan.rollback_target.is_empty() {
            tree.current_branch()?
                .into_iter()
                .filter(|name| upgrade_timestamp(name).is_some())
                .map(str::to_owned)
                .collect()
        } else {
            tree.descendants(&plan.rollback_target, true)?
        };
        plan.nothing_to_do = plan.rollback_target.is_empty() && plan.snapshots_to_delete.is_empty();
        if plan.nothing_to_do || !self.options.reset_confirm {
            return Ok(plan);
        }
        if let Err(error) = self.apply_reset(&plan).await {
            let dir = self.store.root.join(&plan.deploy_id);
            let failure = json!({
                "vmid": plan.vmid, "deploy_id": plan.deploy_id, "rollback_target": plan.rollback_target,
                "error": format!("{error:#}"),
            });
            write_json(&dir.join("reset-failure.json"), &failure)
                .with_context(|| format!("Cannot record the reset failure. {error:#}"))?;
            return Err(error);
        }
        plan.applied = true;
        Ok(plan)
    }

    async fn apply_reset(&mut self, plan: &ResetPlan) -> Result<()> {
        for name in &plan.snapshots_to_delete {
            self.delete(name).await?;
        }
        if !plan.rollback_target.is_empty() {
            self.restore(&plan.rollback_target).await?;
        }
        if !plan.state_path.as_os_str().is_empty() {
            fs::remove_file(&plan.state_path)
                .context("Cannot remove the upgrade record after reset.")?;
            File::open(&self.store.root)?.sync_all()?;
        }
        Ok(())
    }

    pub(crate) async fn rollback_phase(&mut self) -> Result<State> {
        let mut state = self.store.current()?;
        state.require(
            "roll back",
            &[
                Phase::Prepared,
                Phase::Executed,
                Phase::ExecuteFailed,
                Phase::ExecuteHung,
                Phase::ValidatedPartial,
                Phase::ValidatedFail,
            ],
        )?;
        let tree = self.tree().await?;
        for name in tree.descendants(&state.snapshot, false)? {
            self.delete(&name).await?;
        }
        if let Err(error) = self.restore(&state.snapshot).await {
            state.phase = Phase::RollbackFailed;
            let message = format!("Rollback failed. {error:#}");
            state.error = Some(message.clone());
            self.store.save(&mut state, self.clock.now())?;
            self.emit(ROLLBACK_FAILED, Level::Error, message, false)
                .await;
            return Err(error);
        }
        state.phase = Phase::RolledBack;
        self.store.save(&mut state, self.clock.now())?;
        self.emit(
            ROLLBACK,
            Level::Warn,
            format!("Proxmox restored snapshot {}.", state.snapshot),
            false,
        )
        .await;
        Ok(state)
    }

    async fn restore(&mut self, snapshot: &str) -> Result<()> {
        let vmid = self.options.vmid;
        self.host
            .rollback(vmid, snapshot)
            .await
            .with_context(|| format!("Proxmox could not roll back to {snapshot}."))?;
        if !self.host.running(vmid).await? {
            self.host
                .start(vmid)
                .await
                .context("Proxmox could not start the restored router.")?;
        }
        let probe_timeout = Duration::from_secs(30);
        timeout(self.options.post_rollback_wait, async {
            loop {
                let probe = async {
                    self.guest.reconnect().await?;
                    let mut commands = Commands {
                        guest: &mut self.guest,
                        limit: probe_timeout,
                        log: None,
                    };
                    commands.output("/usr/bin/true", &[]).await
                };
                if let Ok(Ok(_)) = timeout(probe_timeout, probe).await {
                    break;
                }
                sleep(Duration::from_secs(2)).await;
            }
        })
        .await
        .context("The restored router did not accept a command over a new serial connection.")
    }

    async fn tree(&mut self) -> Result<Tree> {
        Tree::new(self.host.snapshots(self.options.vmid).await?)
    }

    async fn delete(&mut self, name: &str) -> Result<()> {
        self.host
            .delete(self.options.vmid, name)
            .await
            .with_context(|| format!("Proxmox could not delete snapshot {name}."))
    }
}
