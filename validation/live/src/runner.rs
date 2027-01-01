//! Connect the interruption experiment to Linux services, QEMU and the OPNsense CLI.
use crate::experiment::Outcome;
use crate::experiment::Probe;
use crate::experiment::Progress;
use crate::experiment::Station;
use crate::experiment::Workload;
use crate::experiment::conduct;
use crate::guest::Upload;
use crate::monitor::Sampler;
use crate::monitor::Symbols;
use crate::monitor::timestamp;
use crate::process::AGENT;
use crate::process::CLI;
use crate::process::CONFIG;
use crate::process::Client;
use crate::process::HELPER;
use crate::process::HOSTNAME;
use crate::process::decode_reply;
use crate::process::guest;
use crate::process::host;
use crate::process::hostname_success;
use crate::process::output;
use crate::process::private_file;
use crate::services;
use crate::services::Service;
use crate::services::Storage;
use crate::setup;
use crate::setup::Lab;
use crate::trial::Action;
use crate::trial::Activity;
use crate::trial::Evidence;
use crate::trial::GuestAgent;
use crate::trial::Recovery;
use crate::trial::Trial;
use crate::trial::schedule;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Serialize;
use serde_json::json;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::Output;
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

#[derive(Serialize)]
struct AgentSample {
    worker_alive: bool,
    qga_status: GuestAgent,
    reply: Result<u32, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ping_error: Option<String>,
}

fn agent_sample(run: impl Fn(u32, &[&str]) -> Result<Output>) -> Result<AgentSample> {
    let out = run(7, AGENT)?;
    let worker = (|| -> Result<u32> {
        ensure!(
            out.status.success(),
            "Worker query returned {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let pid = decode_reply(&out.stdout)?.trim().parse::<u32>()?;
        ensure!(pid > 0, "Invalid guest worker PID");
        Ok(pid)
    })();
    let mut sample = AgentSample {
        worker_alive: worker.is_ok(),
        qga_status: GuestAgent::Responsive,
        reply: worker.map_err(|error| format!("{error:#}")),
        ping_error: None,
    };
    if sample.worker_alive {
        return Ok(sample);
    }

    // A missing PID file can make the worker lookup fail on a responsive router.
    let ping = run(7, &["qm", "agent", "162", "ping"])?;
    if !ping.status.success() {
        let diagnostic = String::from_utf8_lossy(&ping.stderr);
        let diagnostic = diagnostic.trim();
        sample.ping_error = Some(format!("{}: {diagnostic}", ping.status));
        sample.qga_status = if !out.status.success()
            && ping.status.code() == Some(255)
            && diagnostic == "QEMU guest agent is not running"
        {
            GuestAgent::Unavailable
        } else {
            GuestAgent::Unknown
        };
    }
    Ok(sample)
}

/// Report the worker and guest agent independently, even when serial commands fail.
pub fn agent_status() -> Result<bool> {
    let _lock = Lab::lock_vm(Storage::Protected)?;
    let sample = agent_sample(output)?;
    println!("{}", serde_json::to_string(&sample)?);
    Ok(sample.worker_alive)
}

struct AgentHistory {
    samples: usize,
    last: AgentSample,
    outage: Vec<f64>,
}

struct Agent {
    stop: mpsc::Sender<()>,
    task: Option<JoinHandle<Result<AgentHistory>>>,
}

impl Agent {
    fn start(start: Instant, dir: &Path) -> Result<Self> {
        let mut log = private_file(&dir.join("agent.jsonl"))?;
        let (stop, rx) = mpsc::channel();
        let task = thread::spawn(move || {
            let mut samples = 0;
            let mut outage = Vec::new();
            loop {
                let sample = agent_sample(output)?;
                samples += 1;
                let mut row = serde_json::to_value(&sample)?;
                let at = start.elapsed().as_secs_f64();
                crate::trial::observe_run(
                    &mut outage,
                    at,
                    sample.qga_status == GuestAgent::Unavailable,
                );
                row["at"] = at.into();
                writeln!(log, "{row}")?;
                match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => continue,
                    _ => {
                        return Ok(AgentHistory {
                            samples,
                            last: sample,
                            outage,
                        });
                    }
                }
            }
        });
        Ok(Self {
            stop,
            task: Some(task),
        })
    }

    fn finish(&mut self) -> Result<AgentHistory> {
        let task = self.task.take().context("Agent observer already stopped")?;
        // Join reports a guest agent error even if the observer already stopped.
        let _ = self.stop.send(());
        task.join()
            .map_err(|_| anyhow::anyhow!("Agent observer panicked"))?
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if self.task.is_some()
            && let Err(e) = self.finish()
        {
            eprintln!("Guest agent observation failed: {e:#}");
        }
    }
}

struct Run<'a> {
    lab: &'a Lab,
    expected: String,
    config_bytes: u64,
    symbols: Symbols,
}

#[derive(Serialize)]
struct Trigger<'a> {
    #[serde(flatten)]
    trial: &'a Trial,
    storage: Storage,
    upload_key: u64,
    progress: u64,
    size_bytes: u64,
    trigger: f64,
    resources_before: [Service; 2],
}

#[derive(Serialize)]
struct Measurement<'a> {
    #[serde(flatten)]
    trigger: Trigger<'a>,
    #[serde(flatten)]
    evidence: Evidence,
    verdict: &'static str,
    resources_after: Option<[Service; 2]>,
    service_error: Option<String>,
    client_status: Vec<String>,
}

struct Live<'a> {
    run: &'a Run<'a>,
    dir: &'a Path,
    clients: Vec<Client>,
    #[cfg(not(feature = "rust-services"))]
    baseline: u64,
    #[cfg(feature = "rust-services")]
    meter: Option<crate::meter::Meter>,
    begin: Instant,
    trigger: Trigger<'a>,
    interrupted: Option<Instant>,
    monitor: Sampler,
    observer: Option<Agent>,
    health: File,
}

impl<'a> Live<'a> {
    fn start(
        run: &'a Run<'a>,
        trial: &'a Trial,
        dir: &'a Path,
        key: u64,
        work: Workload,
    ) -> Result<Self> {
        ensure!(
            Storage::read()? == run.lab.storage,
            "Drainer storage changed between trials"
        );
        let resources_before = services::resources()?;
        let monitor = Sampler::start(dir, run.symbols.clone())?;
        let destination = dir.join("download");
        let download = destination.to_str().context("Invalid download path")?;
        let remote = setup::remote(trial.size);
        let local = setup::local(trial.size);
        let target = format!("/tmp/oss162-trial-{key}");
        let command: &[&str] = match trial.activity {
            Activity::Pull => &[CLI, "file", "pull", &remote, download],
            Activity::Push => &[CLI, "file", "push", &local, &target],
            Activity::Output => &[CLI, "exec", "/bin/dd", "if=/dev/zero", "bs=1m", "count=3"],
            Activity::Config => CONFIG,
        };
        #[cfg(not(feature = "rust-services"))]
        let baseline = services::written(resources_before[0].pid)?;
        #[cfg(feature = "rust-services")]
        let meter = matches!(trial.activity, Activity::Config | Activity::Output)
            .then(|| crate::meter::Meter::start(dir))
            .transpose()?;
        let profile = Path::new(crate::process::CONFIG_PATH);
        #[cfg(feature = "rust-services")]
        let profile = meter
            .as_ref()
            .map_or(profile, |meter| meter.config.as_path());
        let mut clients = Vec::new();
        for n in 1..=work.clients {
            clients.push(Client::start(
                command,
                &dir.join(format!("client-{n}.log")),
                profile,
            )?);
        }
        let trigger = Trigger {
            trial,
            storage: run.lab.storage,
            upload_key: key,
            progress: 0,
            size_bytes: work.bytes_per_client,
            trigger: 0.0,
            resources_before,
        };
        Ok(Self {
            run,
            dir,
            clients,
            #[cfg(not(feature = "rust-services"))]
            baseline,
            #[cfg(feature = "rust-services")]
            meter,
            begin: Instant::now(),
            trigger,
            interrupted: None,
            monitor,
            observer: None,
            health: private_file(&dir.join("health.jsonl"))?,
        })
    }

    fn finish(mut self, replies: Recovery) -> Result<()> {
        let start = self.interrupted.context("Missing interruption time")?;
        let agent = self
            .observer
            .as_mut()
            .context("Missing worker observer")?
            .finish()?;
        let counts = self.monitor.finish(start)?;
        let elapsed = start.elapsed().as_secs_f64();
        let mut status = Vec::new();
        let mut interrupted = false;
        for client in &mut self.clients {
            let result = client.finish()?;
            ensure!(
                !matches!(result.code(), Some(125..=127)),
                "Cannot execute a workload client"
            );
            interrupted |= !result.success() && result.code() != Some(124);
            status.push(result.to_string());
        }
        let journal = services::journal(self.trigger.trigger, elapsed)?;
        fs::write(self.dir.join("services.log"), &journal)?;
        let action = self.trigger.trial.action;
        let retained = services::stored()?;
        let handoff = services::handoff(action, &journal, retained);
        let after = services::resources();
        let service_error = after.as_ref().err().map(|e| format!("{e:#}"));
        if let Ok(resources) = &after {
            interrupted &= services::restarted(action, &self.trigger.resources_before, resources);
        }
        let evidence = Evidence {
            inflight: u8::from(interrupted),
            elapsed,
            handoff: u8::from(handoff),
            agent_alive: u8::from(agent.last.worker_alive),
            qga_status: Some(agent.last.qga_status),
            agent_samples: agent.samples,
            agent_outage_times: agent.outage,
            cpu_match_times: counts.cpu_match_times,
            samples: counts.samples,
            hits: counts.hits,
            tail: counts.tail,
            replies,
        };
        let verdict = if service_error.is_some() && evidence.replies.recovery.is_some() {
            "observer-error"
        } else {
            evidence.verdict()
        };
        let trial = self.trigger.trial;
        let key = self.trigger.upload_key;
        let result = Measurement {
            trigger: self.trigger,
            evidence,
            verdict,
            resources_after: after.ok(),
            service_error,
            client_status: status,
        };
        let mut file = private_file(&self.dir.join("result.json"))?;
        serde_json::to_writer(&mut file, &result)?;
        file.sync_all()?;
        match result.evidence.replies.recovery {
            Some(seconds) => println!(
                "Trial {} recorded {verdict} recovery after {seconds:.3} seconds.",
                trial.number
            ),
            None => println!(
                "Trial {} recorded {verdict} without recovery.",
                trial.number
            ),
        }
        if result.trigger.storage == Storage::Disabled {
            ensure!(
                result.resources_after.is_some()
                    && !retained
                    && journal.contains("dialed chardev")
                    && !journal.contains("adopted reclaimed chardev fd"),
                "Missing evidence that a replacement drainer opened a new connection"
            );
            ensure!(
                verdict == "kernel-stall",
                "Control did not reproduce a sustained kernel stall. Inspect {}",
                self.dir.display()
            );
            return Ok(());
        }
        ensure!(
            matches!(verdict, "clean" | "transient" | "late"),
            "Inspect {} before resuming",
            self.dir.display()
        );
        if trial.activity == Activity::Push {
            retire(self.dir, key)?;
        }
        if trial.activity == Activity::Pull {
            if cfg!(feature = "rust-services") {
                ensure!(
                    !self.dir.join("download").try_exists()? && download_bytes(self.dir)? == 0,
                    "Interrupted download left a file"
                );
            } else {
                fs::remove_file(self.dir.join("download"))?;
            }
        }
        Ok(())
    }
}

// Rust publishes the destination only after a verified download completes.
fn download_bytes(dir: &Path) -> Result<u64> {
    let mut bytes = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(".opnsense."))
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            continue;
        };
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && bytes.is_none(),
            "Unexpected temporary download"
        );
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(metadata.is_file(), "Expected a regular download file");
        bytes = Some(metadata.len());
    }
    Ok(bytes.unwrap_or_default())
}

pub(crate) fn upload_progress(reply: &[u8]) -> Result<Upload> {
    Ok(serde_json::from_str(&decode_reply(reply)?)?)
}

impl Station for Live<'_> {
    fn progress(&mut self) -> Result<Progress> {
        self.monitor.check()?;
        let activity = self.trigger.trial.activity;
        let interval = if activity == Activity::Config {
            500
        } else {
            10_000
        };
        thread::sleep(Duration::from_micros(interval));
        let bytes = match activity {
            Activity::Pull if cfg!(feature = "rust-services") => download_bytes(self.dir)?,
            Activity::Pull => match fs::metadata(self.dir.join("download")) {
                Ok(meta) => meta.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e.into()),
            },
            Activity::Push => {
                let response = crate::process::guest_reply(&[
                    HELPER,
                    "progress",
                    &self.trigger.upload_key.to_string(),
                ])?;
                upload_progress(response.as_bytes())?.bytes
            }
            #[cfg(feature = "rust-services")]
            Activity::Config | Activity::Output => self
                .meter
                .as_ref()
                .context("Missing workload measurement socket")?
                .progress()?,
            #[cfg(not(feature = "rust-services"))]
            Activity::Config | Activity::Output => {
                services::written(self.trigger.resources_before[0].pid)?
                    .checked_sub(self.baseline)
                    .context("Bridge write counter reset")?
            }
        };
        self.trigger.progress = bytes;
        let (mut running, mut failed) = (false, false);
        for client in &mut self.clients {
            match client.poll()? {
                None => running = true,
                Some(status) => failed |= !status.success(),
            }
        }
        Ok(Progress {
            bytes,
            running,
            failed,
            elapsed: self.begin.elapsed(),
        })
    }

    fn interrupt(&mut self, action: Action, bytes: u64) -> Result<()> {
        self.monitor.check()?;
        let cmd = services::command(action);
        self.trigger.progress = bytes;
        self.trigger.trigger = timestamp()?;
        let start = Instant::now();
        self.interrupted = Some(start);
        let operation = output(10, &cmd);
        fs::write(
            self.dir.join("trigger.json"),
            serde_json::to_vec(&self.trigger)?,
        )?;
        let operation = operation?;
        fs::write(self.dir.join("action.log"), &operation.stderr)?;
        ensure!(
            operation.status.success(),
            "Service intervention failed: {}",
            operation.status
        );
        self.observer = Some(Agent::start(start, self.dir)?);
        Ok(())
    }

    fn probe(&mut self, kind: Probe) -> Result<(Duration, bool)> {
        self.monitor.check()?;
        let start = self.interrupted.context("Missing interruption time")?;
        let cmd = match kind {
            Probe::Hostname => HOSTNAME,
            Probe::Configuration => CONFIG,
        };
        let response = output(crate::trial::PROBE_TIMEOUT, cmd)?;
        let elapsed = start.elapsed();
        let success = match kind {
            Probe::Hostname => hostname_success(&response, &self.run.lab.hostname),
            Probe::Configuration => {
                response.status.success()
                    && std::str::from_utf8(&response.stdout)?.trim() == self.run.expected
            }
        };
        writeln!(
            self.health,
            "{}",
            json!({"at":elapsed.as_secs_f64(),"command":cmd[1],
            "status":response.status.to_string(),"ok":success,"error":String::from_utf8_lossy(&response.stderr)})
        )?;
        if !success {
            thread::sleep(Duration::from_millis(100));
        }
        Ok((elapsed, success))
    }
}

fn retire(dir: &Path, key: u64) -> Result<()> {
    let key = key.to_string();
    let response = guest(&[HELPER, "inspect", &key])?;
    let measurement: Upload = serde_json::from_str(&response)?;
    let mut record = private_file(&dir.join("upload.json"))?;
    record.write_all(response.as_bytes())?;
    record.sync_all()?;
    if measurement.transfer_id.is_some() {
        guest(&[HELPER, "retire", &key, response.trim()])?;
    }
    Ok(())
}

fn attempt(run: &Run<'_>, trial: &Trial, dir: &Path, key: u64) -> Result<Option<&'static str>> {
    let work = trial.workload(run.config_bytes);
    let mut station = Live::start(run, trial, dir, key, work)?;
    match conduct(&mut station, work, trial.action)? {
        Outcome::Missed(reason) => {
            fs::write(
                dir.join("before-interruption.json"),
                serde_json::to_vec(&station.trigger)?,
            )?;
            Ok(Some(reason))
        }
        Outcome::Measured(replies) => {
            station.finish(replies)?;
            Ok(None)
        }
    }
}

pub fn run(dir: &Path, first: usize, last: usize) -> Result<()> {
    let plan = schedule();
    ensure!(
        first >= 1 && first <= last && last <= plan.len(),
        "Choose a trial range within 1 through {}",
        plan.len()
    );
    execute(dir, &plan[first - 1..last], Storage::Protected)
}

pub fn control(dir: &Path) -> Result<()> {
    execute(dir, &[crate::trial::control()], Storage::Disabled)
}

fn execute(dir: &Path, plan: &[Trial], storage: Storage) -> Result<()> {
    let lab = Lab::open(storage)?;
    setup::new_dir(dir)?;
    setup::verify_inputs(dir)?;
    let version = host(&[CLI, "daemon", "version"])?;
    ensure!(!version.trim().is_empty(), "Missing guest version");
    fs::write(dir.join("version"), version)?;
    let (expected, config_bytes) = lab.config()?;
    fs::write(dir.join("configuration"), &expected)?;
    let symbols = guest(&[HELPER, "symbols"])?;
    fs::write(dir.join("symbols"), &symbols)?;
    let run = Run {
        lab: &lab,
        expected,
        config_bytes,
        symbols: Symbols::parse(&symbols)?,
    };
    let date = timestamp()? as u64;
    for trial in plan {
        for n in 1..=3 {
            let folder = dir.join(format!("{}-{n}", trial.number));
            setup::new_dir(&folder)?;
            let key = date * 10_000 + (trial.number as u64) * 10 + n;
            match attempt(&run, trial, &folder, key) {
                Ok(None) => break,
                Ok(Some(reason)) => {
                    fs::write(folder.join("failure"), reason)?;
                    eprintln!("{}: {reason}", folder.display());
                    if n == 3 {
                        bail!("Failed to start trial {} three times", trial.number);
                    }
                    lab.check_connection()?;
                    if trial.activity == Activity::Push {
                        retire(&folder, key)?;
                    }
                }
                Err(error) => {
                    fs::write(folder.join("failure"), format!("{error:#}"))?;
                    return Err(error.context(format!(
                        "Trial {} in {}",
                        trial.number,
                        folder.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod agent_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn reply(code: i32, stdout: &[u8], stderr: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    #[test]
    fn a_running_worker_already_proves_agent_availability() -> Result<()> {
        let sample = agent_sample(|_, command| {
            assert_eq!(command, AGENT);
            Ok(reply(
                0,
                br#"{"exited":1,"exitcode":0,"out-data":"125"}"#,
                b"",
            ))
        })?;
        assert!(sample.worker_alive);
        assert_eq!(sample.qga_status, GuestAgent::Responsive);
        assert_eq!(sample.reply.unwrap(), 125);
        Ok(())
    }

    #[test]
    fn check_the_agent_after_a_failed_worker_lookup() -> Result<()> {
        let absent = b"QEMU guest agent is not running\n";
        let failed = br#"{"exited":1,"exitcode":1}"#;
        for (worker, ping, expected) in [
            (
                reply(0, failed, b""),
                reply(0, b"", b""),
                GuestAgent::Responsive,
            ),
            (
                reply(0, failed, b""),
                reply(255, b"", absent),
                GuestAgent::Unknown,
            ),
            (
                reply(255, b"", absent),
                reply(255, b"", absent),
                GuestAgent::Unavailable,
            ),
            (
                reply(255, b"", absent),
                reply(124, b"", b""),
                GuestAgent::Unknown,
            ),
            (
                reply(255, b"", absent),
                reply(255, b"", b"permission denied"),
                GuestAgent::Unknown,
            ),
        ] {
            let sample = agent_sample(|_, command| {
                if command == AGENT {
                    return Ok(worker.clone());
                }
                assert_eq!(command, ["qm", "agent", "162", "ping"]);
                Ok(ping.clone())
            })?;
            assert!(!sample.worker_alive);
            assert!(sample.reply.is_err());
            assert_eq!(sample.qga_status, expected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;
    #[test]
    fn measure_only_the_active_partial_download() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("download"), b"old")?;
        assert_eq!(download_bytes(dir.path())?, 0);
        fs::write(
            dir.path().join(format!(".opnsense.{}.tmp", "a".repeat(32))),
            b"new data",
        )?;
        assert_eq!(download_bytes(dir.path())?, 8);
        fs::write(
            dir.path().join(format!(".opnsense.{}.tmp", "b".repeat(32))),
            b"ambiguous",
        )?;
        assert!(download_bytes(dir.path()).is_err());
        Ok(())
    }
}
