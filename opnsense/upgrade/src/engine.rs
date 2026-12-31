use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use tokio::time::timeout;

use crate::Clock;
use crate::Event;
use crate::Guest;
use crate::Host;
use crate::Level;
use crate::Observer;
use crate::Options;
use crate::Output;
use crate::Phase;
use crate::State;
use crate::Validation;
use crate::state::Store;

pub(crate) const PREPARE: &str = "opnsense-upgrade-prepare";
pub(crate) const EXECUTE: &str = "opnsense-upgrade-execute";
pub(crate) const VALIDATE: &str = "opnsense-upgrade-validate";
pub(crate) const ROLLBACK: &str = "opnsense-upgrade-rollback";
pub(crate) const COMMIT: &str = "opnsense-upgrade-commit";
pub(crate) const ROLLBACK_FAILED: &str = "opnsense-upgrade-rollback-failed";
const RUN: &str = "opnsense-upgrade-run-complete";

pub struct Engine<G, H, O, C> {
    pub(crate) options: Options,
    pub(crate) store: Store,
    pub(crate) guest: G,
    pub(crate) host: H,
    pub(crate) observer: O,
    pub(crate) clock: C,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub state: State,
    pub validation: Option<Validation>,
    pub auto_rollback: bool,
    pub reached: Phase,
}

impl<G: Guest, H: Host, O: Observer, C: Clock> Engine<G, H, O, C> {
    pub fn new(options: Options, guest: G, host: H, observer: O, clock: C) -> Result<Self> {
        options.validate()?;
        let store = Store {
            root: options.state_dir.join(options.vmid.to_string()),
            vmid: options.vmid,
        };
        Ok(Self {
            options,
            store,
            guest,
            host,
            observer,
            clock,
        })
    }

    pub fn state(&self) -> Result<Option<State>> {
        self.store.load()
    }

    pub async fn prepare(&mut self) -> Result<State> {
        let _lock = self.store.lock()?;
        self.prepare_phase().await
    }

    pub async fn execute(&mut self) -> Result<State> {
        let _lock = self.store.lock()?;
        self.execute_phase().await
    }

    pub async fn validate(&mut self) -> Result<(State, Validation)> {
        let _lock = self.store.lock()?;
        self.validate_phase().await
    }

    pub async fn rollback(&mut self) -> Result<State> {
        let _lock = self.store.lock()?;
        self.rollback_phase().await
    }

    pub async fn run(&mut self) -> Result<RunOutcome> {
        let _lock = self.store.lock()?;
        let result = self.run_phases().await;
        let (level, message) = match &result {
            Ok(outcome) if outcome.auto_rollback => (
                Level::Error,
                "The upgrade failed. Rollback restored the router.".to_owned(),
            ),
            Ok(outcome) if outcome.reached == Phase::ValidatedPartial => (
                Level::Warn,
                "Some validation checks failed. Review the report.".to_owned(),
            ),
            Ok(outcome) => (
                Level::Info,
                format!("The upgrade ended in phase {}.", outcome.reached),
            ),
            Err(error) => (Level::Error, format!("The upgrade stopped. {error:#}")),
        };
        self.emit(RUN, level, message, false).await;
        result
    }

    async fn run_phases(&mut self) -> Result<RunOutcome> {
        self.prepare_phase().await?;
        let (state, validation, auto_rollback) = match self.execute_phase().await {
            Ok(state) if self.options.dry_run_execute => (state, None, false),
            Ok(_) => {
                let (state, report) = self.validate_phase().await?;
                if state.phase == Phase::ValidatedFail {
                    (self.rollback_phase().await?, Some(report), true)
                } else {
                    (state, Some(report), false)
                }
            }
            Err(error) => {
                let state = self.store.current()?;
                if self.options.dry_run_execute
                    || state.failing_check.iter().any(|c| c == "hardware")
                    || !matches!(state.phase, Phase::ExecuteFailed | Phase::ExecuteHung)
                {
                    return Err(error);
                }
                (
                    self.rollback_phase()
                        .await
                        .with_context(|| format!("Execution failed before rollback. {error:#}"))?,
                    None,
                    true,
                )
            }
        };
        Ok(RunOutcome {
            reached: state.phase,
            state,
            validation,
            auto_rollback,
        })
    }

    pub(crate) async fn emit(
        &mut self,
        kind: &'static str,
        level: Level,
        message: String,
        resolve: bool,
    ) {
        let event = Event {
            kind,
            vmid: self.options.vmid.to_string(),
            level,
            message,
            resolve,
        };
        self.observer.event(&event);
        let notified = timeout(Duration::from_secs(30), self.observer.notify(&event))
            .await
            .context("The upgrade notification timed out.")
            .and_then(|result| result);
        if let Err(error) = notified {
            self.observer.event(&Event {
                level: Level::Warn,
                message: format!("The upgrade notification failed. {error}"),
                resolve: false,
                ..event
            });
        }
    }
}

pub(crate) struct Commands<'a, G> {
    pub guest: &'a mut G,
    pub limit: Duration,
    pub log: Option<&'a Path>,
}

impl<G: Guest> Commands<'_, G> {
    pub async fn run(&mut self, command: &str, args: &[&str]) -> Result<Output> {
        let result = timeout(self.limit, self.guest.exec(command, args, self.limit)).await;
        if let Some(path) = self.log {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)?;
            let status = match &result {
                Ok(Ok(out)) => format!(
                    "exit={} timed_out={} truncated={}",
                    out.exit_code, out.timed_out, out.truncated
                ),
                Ok(Err(_)) => "serial error".to_owned(),
                Err(_) => "timeout".to_owned(),
            };
            writeln!(file, "{command} {args:?} {status}")?;
        }
        let out = result
            .with_context(|| format!("{command} timed out."))?
            .with_context(|| format!("The serial command {command} failed."))?;
        ensure!(!out.timed_out, "{command} timed out on the router.");
        ensure!(!out.truncated, "opnsensed truncated output from {command}.");
        Ok(out)
    }

    pub async fn output(&mut self, command: &str, args: &[&str]) -> Result<Vec<u8>> {
        self.run(command, args).await?.success(command)
    }

    pub async fn value(&mut self, command: &str, args: &[&str]) -> Result<String> {
        let bytes = self.output(command, args).await?;
        let value = std::str::from_utf8(&bytes)?.trim();
        ensure!(!value.is_empty(), "{command} returned empty output.");
        Ok(value.to_owned())
    }
}
