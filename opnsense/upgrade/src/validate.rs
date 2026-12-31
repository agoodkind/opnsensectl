use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Serialize;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio::time::timeout_at;

use crate::Clock;
use crate::Engine;
use crate::Guest;
use crate::Host;
use crate::Level;
use crate::Observer;
use crate::Phase;
use crate::State;
use crate::engine::Commands;
use crate::engine::VALIDATE;
use crate::firmware::Firmware;
use crate::firmware::Installed;
use crate::firmware::Plan;
use crate::state::read_json;
use crate::state::write_json;

const RPC: Duration = Duration::from_secs(30);
const EGRESS: Duration = Duration::from_secs(60);

#[derive(Serialize, Debug)]
pub struct Check {
    pub name: &'static str,
    pub pass: bool,
    pub note: String,
}

impl Check {
    fn new(name: &'static str, result: Result<String>) -> Self {
        Self {
            name,
            pass: result.is_ok(),
            note: result.unwrap_or_else(|error| format!("{error:#}")),
        }
    }
}

#[derive(Serialize, Debug)]
pub struct Validation {
    pub checks: Vec<Check>,
    pub all_pass: bool,
    pub any_fail: bool,
    pub partial: bool,
}

impl Validation {
    fn new(checks: Vec<Check>) -> Self {
        let any_fail = checks.iter().any(|check| !check.pass);
        let any_pass = checks.iter().any(|check| check.pass);
        Self {
            checks,
            all_pass: any_pass && !any_fail,
            any_fail,
            partial: any_pass && any_fail,
        }
    }
}

impl<G: Guest, H: Host, O: Observer, C: Clock> Engine<G, H, O, C> {
    pub(crate) async fn validate_phase(&mut self) -> Result<(State, Validation)> {
        let mut state = self.store.current()?;
        state.require(
            "validate",
            &[Phase::Executed, Phase::ExecuteFailed, Phase::RolledBack],
        )?;
        ensure!(
            !state.failing_check.iter().any(|name| name == "hardware")
                || state.phase == Phase::RolledBack,
            "Resolve the network hardware mismatch before validating the upgrade."
        );
        let dir = self.store.root.join(&state.deploy_id);
        let daemon = daemon_checks(&mut self.guest).await;
        let mut checks = self.egress().await;
        checks.extend(daemon);
        if state.phase == Phase::Executed {
            let plan: Plan = read_json(&dir.join("firmware.plan.json"))?;
            if !plan.dry_run && plan.pending() {
                let result = timeout(RPC, verify_install(&mut self.guest, &dir, &plan))
                    .await
                    .context("Reading the installed firmware timed out.")
                    .and_then(|result| result);
                checks.push(Check::new("firmware", result));
            }
        } else if state.phase == Phase::ExecuteFailed {
            checks.push(Check {
                name: "firmware",
                pass: false,
                note: state
                    .error
                    .clone()
                    .unwrap_or_else(|| "Firmware execution failed.".to_owned()),
            });
        }
        let report = Validation::new(checks);
        write_json(&dir.join("validate.json"), &report)?;
        ensure!(
            state.phase != Phase::RolledBack || report.all_pass,
            "OPNsense failed validation after rollback."
        );
        state.failing_check = report
            .checks
            .iter()
            .filter(|check| !check.pass)
            .map(|check| check.name.to_owned())
            .collect();
        let (phase, level) = if report.all_pass {
            (Phase::ValidatedPass, Level::Info)
        } else if report.partial && self.options.accept_partial {
            (Phase::ValidatedPartial, Level::Warn)
        } else {
            (Phase::ValidatedFail, Level::Error)
        };
        state.phase = phase;
        self.store.save(&mut state, self.clock.now())?;
        let message = if report.all_pass {
            "OPNsense passed all validation checks.".to_owned()
        } else {
            format!("OPNsense failed {}.", state.failing_check.join(", "))
        };
        self.emit(VALIDATE, level, message, report.all_pass).await;
        Ok((state, report))
    }

    async fn egress(&mut self) -> Vec<Check> {
        let targets = [
            ("egress_ipv4", IpAddr::V4(self.options.ping_target_ipv4)),
            ("egress_ipv6", IpAddr::V6(self.options.ping_target_ipv6)),
        ];
        let mut checks = targets.map(|(name, target)| Check {
            name,
            pass: false,
            note: format!("The ping to {target} timed out."),
        });
        let end = Instant::now() + EGRESS;
        while Instant::now() < end {
            for (index, (_, target)) in targets.iter().enumerate() {
                if checks[index].pass || Instant::now() >= end {
                    continue;
                }
                let deadline = end.min(Instant::now() + Duration::from_secs(20));
                let result = timeout_at(
                    deadline,
                    guest_ping(
                        &mut self.guest,
                        *target,
                        self.options.egress_interface.as_deref(),
                    ),
                )
                .await
                .with_context(|| format!("The router probe to {target} timed out."))
                .and_then(|result| result);
                checks[index] = Check::new(checks[index].name, result);
            }
            if checks.iter().all(|check| check.pass) || Instant::now() >= end {
                break;
            }
            sleep(Duration::from_secs(2).min(end.saturating_duration_since(Instant::now()))).await;
        }
        Vec::from(checks)
    }
}

async fn guest_ping<G: Guest>(
    guest: &mut G,
    target: IpAddr,
    expected_interface: Option<&str>,
) -> Result<String> {
    let target_address = target.to_string();
    let (family, ping) = if target.is_ipv4() {
        ("-inet", "/sbin/ping")
    } else {
        ("-inet6", "/sbin/ping6")
    };
    let mut commands = Commands {
        guest,
        limit: Duration::from_secs(10),
        log: None,
    };
    let expected = match expected_interface {
        Some(interface) => interface.to_owned(),
        None => route_interface(&mut commands, family, "default").await?,
    };
    let actual = route_interface(&mut commands, family, &target_address).await?;
    ensure!(
        actual == expected,
        "The router uses {actual} to reach {target}. Expected {expected}."
    );
    commands
        .output(ping, &["-n", "-c", "1", "-t", "5", &target_address])
        .await
        .with_context(|| format!("The router ping to {target} over {actual} failed."))?;
    Ok(format!(
        "{target} answered a ping from the router over {actual}."
    ))
}

async fn route_interface<G: Guest>(
    commands: &mut Commands<'_, G>,
    family: &str,
    destination: &str,
) -> Result<String> {
    let route = commands
        .value("/sbin/route", &["-n", "get", family, destination])
        .await
        .with_context(|| format!("Cannot read the router's {family} route to {destination}."))?;
    route
        .lines()
        .find_map(|line| line.trim().strip_prefix("interface:"))
        .map(str::trim)
        .filter(|interface| !interface.is_empty())
        .map(str::to_owned)
        .with_context(|| {
            format!("The router's route to {destination} did not report an interface.")
        })
}

async fn daemon_checks<G: Guest>(guest: &mut G) -> [Check; 2] {
    let connected = timeout(RPC, guest.reconnect())
        .await
        .context("Opening the serial connection timed out.")
        .and_then(|result| result);
    if let Err(error) = connected {
        return ["daemon_version", "exec_hostname"].map(|name| Check {
            name,
            pass: false,
            note: format!("Cannot open a serial connection. {error:#}"),
        });
    }
    let version = timeout(RPC, guest.version())
        .await
        .context("opnsensectl timed out waiting for opnsensed to report its version.")
        .and_then(|result| result)
        .and_then(|version| {
            ensure!(
                !version.trim().is_empty(),
                "opnsensed returned an empty version."
            );
            Ok(version)
        });
    let mut commands = Commands {
        guest,
        limit: RPC,
        log: None,
    };
    let hostname = commands.value("/bin/hostname", &[]).await;
    [
        Check::new("daemon_version", version),
        Check::new("exec_hostname", hostname),
    ]
}

async fn verify_install<G: Guest>(guest: &mut G, dir: &Path, plan: &Plan) -> Result<String> {
    let installed: Installed = read_json(&dir.join("firmware.post.json"))?;
    let mut commands = Commands {
        guest,
        limit: RPC,
        log: None,
    };
    let current = Firmware::read(&mut commands).await?;
    plan.verify(&installed, &current)?;
    Ok("The running firmware matches the upgrade plan.".to_owned())
}
