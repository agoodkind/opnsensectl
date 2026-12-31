//! Interrupt deployment in the validation-only FreeBSD supervisor or its worker.
use crate::process;
use crate::process::CLI;
use crate::process::CONFIG_PATH;
use crate::process::guest;
use crate::process::private_file;
use crate::services::Storage;
use crate::setup;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_proto::Client;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use tokio::runtime::Runtime;

const ROOT: &str = "/tmp/oss162-validation/deployment";
const CONFIG: &str = "/tmp/oss162-validation/deployment/config.toml";
const EXECUTABLE: &str = "/tmp/oss162-validation/deployment/opnsensed";
const STAGED: &str = "/tmp/oss162-validation/deployment/opnsensed.staged";
const RELEASES: &str = "/tmp/oss162-validation/deployment/releases";
const STATE: &str = "/tmp/oss162-validation/deployment/state";
const SELECTION: &str = "/tmp/oss162-validation/deployment/state/selection.json";
const SUPERVISOR: &str = "/tmp/oss162-validation/deployment/supervisor.pid";
const WORKER: &str = "/tmp/oss162-validation/deployment/control.child.pid";
const SOCKET: &str = "/run/transport-host-162/opnsense.sock";
const LIMIT: Duration = Duration::from_secs(25);

#[derive(Deserialize, Serialize, PartialEq)]
struct Marker {
    pid: u32,
    boundary: String,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
struct Selection {
    active: String,
    previous: Option<String>,
    health: String,
}

#[derive(Serialize)]
struct Observation {
    supervisor: u32,
    worker: u32,
    selection: Selection,
}

fn read(path: &str) -> Result<String> {
    Ok(guest(&["/bin/cat", path])?.trim().to_owned())
}

fn digest(path: &str) -> Result<String> {
    let result = guest(&["/sbin/sha256", "-q", path])?.trim().to_owned();
    ensure!(
        result.len() == 64 && result.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid SHA-256 result for {path}"
    );
    Ok(result)
}

fn boot_id() -> Result<String> {
    let id = guest(&["/sbin/sysctl", "-nx", "kern.boot_id"])?;
    ensure!(id.contains("Dump:0x"), "FreeBSD omitted its boot ID");
    Ok(id.trim().to_owned())
}

fn wait_file(directory: &str, name: &str, present: bool) -> Result<()> {
    let started = Instant::now();
    loop {
        let listing = guest(&["/bin/ls", "-1A", directory])?;
        if listing.lines().any(|entry| entry == name) == present {
            return Ok(());
        }
        ensure!(
            started.elapsed() < LIMIT,
            "Timed out waiting for {directory}/{name} to change"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pid(path: &str) -> Result<u32> {
    let pid = read(path)?.parse()?;
    ensure!(pid > 1, "Invalid PID in {path}");
    Ok(pid)
}

fn verify_process(id: u32, program: &str, role: &str, parent: Option<u32>) -> Result<()> {
    let id = id.to_string();
    let binary = guest(&["/usr/bin/procstat", "-b", &id])?;
    ensure!(
        binary.split_whitespace().last() == Some(program),
        "Process {id} runs a different executable"
    );
    let listing = guest(&["/bin/ps", "-ww", "-p", &id, "-o", "ppid=", "-o", "command="])?;
    ensure!(
        matches_command(&listing, program, role, parent),
        "Process {id} does not match the isolated {role}"
    );
    Ok(())
}

fn matches_command(listing: &str, program: &str, role: &str, parent: Option<u32>) -> bool {
    let mut fields = listing.split_whitespace();
    let Some(ppid) = fields.next().and_then(|field| field.parse::<u32>().ok()) else {
        return false;
    };
    parent.is_none_or(|expected| ppid == expected)
        && fields.take(4).eq([program, "--config", CONFIG, role])
}

fn signal(id: u32, action: &str) -> Result<()> {
    guest(&["/bin/kill", action, &id.to_string()])?;
    Ok(())
}

fn write_input(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let file = dir.join(name);
    private_file(&file)?.write_all(bytes)?;
    let target = format!("{STATE}/{name}");
    let temporary = format!("{target}.input");
    let output = process::run_with_input(
        25,
        &[
            "qm",
            "guest",
            "exec",
            "162",
            "--timeout",
            "20",
            "--pass-stdin",
            "1",
            "--",
            "/usr/bin/tee",
            &temporary,
        ],
        &file,
    )?;
    ensure!(
        process::decode_reply(output.as_bytes())?.as_bytes() == bytes,
        "Guest received different fixture bytes for {name}"
    );
    guest(&["/bin/chmod", "600", &temporary])?;
    guest(&["/bin/mv", &temporary, &target])?;
    Ok(())
}

fn preflight() -> Result<()> {
    let config: toml::Table = read(CONFIG)?.parse()?;
    for (name, expected) in [
        ("control", "/tmp/oss162-validation/deployment/control.lock"),
        ("socket", "/var/run/opnsensed.sock"),
        ("executable", EXECUTABLE),
        ("state_dir", STATE),
        ("releases_dir", RELEASES),
    ] {
        ensure!(
            config.get(name).and_then(toml::Value::as_str) == Some(expected),
            "Check the test profile's {name}"
        );
    }
    ensure!(
        config
            .get("verification_timeout_ms")
            .and_then(toml::Value::as_integer)
            .is_some_and(|value| value >= 60_000),
        "Allow at least 60 seconds for candidate verification"
    );
    for path in [ROOT, CONFIG, EXECUTABLE] {
        ensure!(
            guest(&["/bin/realpath", path])?.trim() == path,
            "Unexpected test path {path}"
        );
    }
    for file in [
        SUPERVISOR,
        WORKER,
        STAGED,
        "/var/run/opnsensed.child.pid",
        "/var/run/opnsensed.sock",
    ] {
        guest(&["/bin/test", "!", "-e", file])
            .with_context(|| format!("Remove the existing test conflict at {file}"))?;
    }
    guest(&["/bin/mkdir", "-p", "-m", "700", STATE, RELEASES])?;
    for path in [STATE, RELEASES] {
        ensure!(
            guest(&["/bin/realpath", path])?.trim() == path
                && guest(&["/bin/ls", "-1A", path])?.trim().is_empty(),
            "Use an empty, private directory at {path}"
        );
    }
    Ok(())
}

struct Trial<'a> {
    dir: &'a Path,
    original: String,
    candidate: String,
    supervisor: Option<u32>,
    runtime: Runtime,
}

impl Trial<'_> {
    fn prepare(&mut self) -> Result<()> {
        guest(&[
            "/usr/bin/install",
            "-m",
            "500",
            EXECUTABLE,
            &format!("{RELEASES}/{}", self.original),
        ])?;
        guest(&["/usr/bin/install", "-m", "600", EXECUTABLE, STAGED])?;
        guest(&["/usr/bin/truncate", "-s", "+1", STAGED])?;
        self.candidate = digest(STAGED)?;
        ensure!(
            self.candidate != self.original,
            "The staged build has the original digest"
        );
        let selection =
            json!({"active":self.original,"previous":null,"health":"verified","deployed_at":1});
        write_input(self.dir, "selection.json", &serde_json::to_vec(&selection)?)?;
        self.launch()
    }

    fn launch(&mut self) -> Result<()> {
        guest(&[
            "/usr/sbin/daemon",
            "-f",
            "-p",
            SUPERVISOR,
            EXECUTABLE,
            "--config",
            CONFIG,
            "supervise",
        ])?;
        wait_file(ROOT, "supervisor.pid", true)?;
        let supervisor = pid(SUPERVISOR)?;
        self.supervisor = Some(supervisor);
        verify_process(supervisor, EXECUTABLE, "supervise", None)?;
        Ok(())
    }

    fn supervisor(&self) -> Result<u32> {
        let supervisor = self
            .supervisor
            .context("The test supervisor did not start")?;
        ensure!(
            pid(SUPERVISOR)? == supervisor,
            "The test supervisor PID changed"
        );
        verify_process(supervisor, EXECUTABLE, "supervise", None)?;
        Ok(supervisor)
    }

    fn worker(&self, id: u32, hash: &str) -> Result<()> {
        ensure!(id == pid(WORKER)?, "The worker PID file changed");
        verify_process(id, &format!("{RELEASES}/{hash}"), "worker", self.supervisor)
    }

    fn observe(&self, expected: &str, health: &str, previous: Option<u32>) -> Result<Observation> {
        let start = Instant::now();
        let worker = loop {
            let client = self
                .runtime
                .block_on(Client::connect(Path::new(SOCKET), LIMIT))?;
            let identity = client.identity();
            if Some(identity.process_id) != previous {
                ensure!(
                    identity.executable_sha256 == expected,
                    "A different executable answered after restart"
                );
                break identity.process_id;
            }
            ensure!(
                start.elapsed() < LIMIT,
                "The previous worker still answers requests"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let supervisor = self.supervisor()?;
        self.worker(worker, expected)?;
        let selection: Selection = serde_json::from_str(&read(SELECTION)?)?;
        let recovery = (expected == self.candidate).then_some(self.original.as_str());
        ensure!(
            selection.active == expected
                && selection.previous.as_deref() == recovery
                && selection.health == health,
            "Unexpected deployment record: {selection:?}"
        );
        ensure!(
            digest(&format!("{RELEASES}/{}", self.original))? == self.original,
            "The recovery executable changed"
        );
        if expected == self.candidate {
            ensure!(
                digest(&format!("{RELEASES}/{expected}"))? == expected,
                "The selected candidate changed"
            );
        }
        Ok(Observation {
            supervisor,
            worker,
            selection,
        })
    }

    fn stage(&self) -> Result<()> {
        let outcome = process::run(20, &[CLI, "daemon", "stage", &self.candidate])?;
        ensure!(
            outcome.trim() == format!("active={}", self.candidate),
            "Unexpected activation receipt"
        );
        Ok(())
    }

    fn restart(&self) -> Result<()> {
        process::run(20, &[CLI, "daemon", "restart"])?;
        Ok(())
    }

    fn exercise(&mut self, boundary: &str) -> Result<serde_json::Value> {
        let original = self.observe(&self.original, "verified", None)?;
        let boot = boot_id()?;
        let operation = boundary.split_once(' ').context("Missing operation")?.1;
        let mut current = original.worker;
        if matches!(operation, "trying" | "verified") {
            self.stage()?;
        }
        if operation == "verified" {
            self.restart()?;
            current = self
                .observe(&self.candidate, "trying", Some(current))?
                .worker;
        }
        write_input(self.dir, "arm", boundary.as_bytes())?;
        let action = match operation {
            "trying" => vec![CLI, "daemon", "restart"],
            "verified" => vec![CLI, "daemon", "mark-healthy"],
            _ => vec![CLI, "daemon", "stage", &self.candidate],
        };
        let mut command = process::Client::start(
            &action,
            &self.dir.join("interrupted.log"),
            Path::new(CONFIG_PATH),
        )?;
        wait_file(STATE, "reached.json", true)?;
        let marker: Marker = serde_json::from_str(&read(&format!("{STATE}/reached.json"))?)?;
        ensure!(
            marker.boundary == boundary,
            "The guest stopped at a different deployment boundary"
        );
        let supervisor = self.supervisor()?;
        if operation == "trying" {
            ensure!(
                marker.pid == supervisor,
                "Only the supervisor can select the worker"
            );
        } else {
            ensure!(
                marker.pid == current,
                "The test marker did not identify the expected worker"
            );
            self.worker(
                current,
                if operation == "verified" {
                    &self.candidate
                } else {
                    &self.original
                },
            )?;
        }
        let candidate_path = format!("{RELEASES}/{}", self.candidate);
        if boundary == "before install" {
            guest(&["/bin/test", "!", "-e", &candidate_path])?;
        } else {
            ensure!(
                digest(&candidate_path)? == self.candidate,
                "The installed candidate digest differs at the boundary"
            );
        }
        let selection_at_cut: Selection = serde_json::from_str(&read(SELECTION)?)?;
        let expected_health = match boundary {
            "before install" | "after install" | "before pending" | "after verified" => "verified",
            "after pending" | "before trying" => "pending",
            _ => "trying",
        };
        let old_selected = matches!(
            boundary,
            "before install" | "after install" | "before pending"
        );
        let expected = if old_selected {
            &self.original
        } else {
            &self.candidate
        };
        let recovery = (!old_selected).then_some(self.original.as_str());
        ensure!(
            selection_at_cut.active == *expected
                && selection_at_cut.health == expected_health
                && selection_at_cut.previous.as_deref() == recovery,
            "Unexpected release at interruption: {selection_at_cut:?}"
        );
        let live: Marker = serde_json::from_str(&read(&format!("{STATE}/reached.json"))?)?;
        ensure!(
            live == marker,
            "The deployment marker changed during verification"
        );
        signal(marker.pid, "-KILL")?;
        let start = Instant::now();
        let exit = loop {
            if let Some(status) = command.poll()? {
                break status;
            }
            ensure!(start.elapsed() < LIMIT, "The interrupted CLI did not exit");
            std::thread::sleep(Duration::from_millis(50));
        };
        if operation == "trying" {
            ensure!(exit.success(), "The restart RPC failed");
            wait_file(ROOT, "supervisor.pid", false)?;
            self.supervisor = None;
            self.launch()?;
        } else {
            ensure!(!exit.success(), "The interrupted RPC reported success");
        }
        let recovered = match boundary {
            "after pending" | "before trying" => {
                self.observe(&self.candidate, "trying", Some(current))?
            }
            "after verified" => self.observe(&self.candidate, "verified", Some(current))?,
            _ => self.observe(&self.original, "verified", Some(current))?,
        };
        let mut retry = None;
        if boundary == "after install" {
            self.stage()?;
            self.restart()?;
            let next = self.observe(&self.candidate, "trying", Some(recovered.worker))?;
            process::run(20, &[CLI, "daemon", "mark-healthy"])?;
            let verified = self.observe(&self.candidate, "verified", None)?;
            ensure!(
                next.worker == verified.worker,
                "Health confirmation changed the worker"
            );
            retry = Some(verified);
        }
        verify_hostname()?;
        ensure!(
            boot_id()? == boot,
            "The VM rebooted during the interruption"
        );
        Ok(
            json!({"boundary": boundary, "marker":marker, "original":original, "candidate_sha256":self.candidate,
            "selection_at_cut":selection_at_cut,"recovered":recovered,"activation_retry":retry,
            "boot_id":boot,"same_boot":true,"hostname_verified":true,"cli_exit_code":exit.code()}),
        )
    }

    fn cleanup(&mut self) -> Result<()> {
        if self.supervisor.is_some() {
            let id = self.supervisor()?;
            signal(id, "-TERM")?;
            wait_file(ROOT, "supervisor.pid", false)?;
            wait_file(ROOT, "control.child.pid", false)?;
        }
        let mut files = vec![STAGED.to_owned(), format!("{RELEASES}/{}", self.original)];
        if !self.candidate.is_empty() {
            files.push(format!("{RELEASES}/{}", self.candidate));
        }
        for name in [
            "arm",
            "arm.input",
            "selection.json",
            "selection.json.input",
            "reached.json",
            "expired.json",
        ] {
            files.push(format!("{STATE}/{name}"));
        }
        let mut remove = vec!["/bin/rm", "-f"];
        remove.extend(files.iter().map(String::as_str));
        guest(&remove)?;
        Ok(())
    }
}

fn verify_hostname() -> Result<()> {
    let expected = guest(&["/bin/hostname"])?;
    let output = process::output(15, process::HOSTNAME)?;
    ensure!(
        process::hostname_success(&output, expected.trim()),
        "The recovered worker did not execute the hostname command"
    );
    Ok(())
}

pub fn run(dir: &Path, boundary: &str) -> Result<()> {
    ensure!(
        matches!(
            boundary.split_once('-'),
            Some((
                "before" | "after",
                "install" | "pending" | "trying" | "verified"
            ))
        ),
        "Choose before or after install, pending, trying or verified"
    );
    let _lock = setup::Lab::lock_vm(Storage::Protected)?;
    setup::new_dir(dir)?;
    preflight()?;
    let mut trial = Trial {
        dir,
        original: digest(EXECUTABLE)?,
        candidate: String::new(),
        supervisor: None,
        runtime: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
    };
    let outcome = trial
        .prepare()
        .and_then(|()| trial.exercise(&boundary.replace('-', " ")));
    let cleaned = trial.cleanup();
    let evidence = match (outcome, cleaned) {
        (Ok(evidence), Ok(())) => evidence,
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("Deployment cleanup failed. {cleanup:#}"));
        }
    };
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &evidence)?;
    println!("{evidence}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_a_different_service_before_sending_a_signal() {
        let executable = format!("{RELEASES}/{}", "a".repeat(64));
        let command = format!("  43 {executable} --config {CONFIG} worker (shortened)");
        assert!(matches_command(&command, &executable, "worker", Some(43)));
        assert!(!matches_command(&command, &executable, "worker", Some(44)));
        assert!(!matches_command(&command, &executable, "supervise", None));
        assert!(!matches_command(&command, EXECUTABLE, "worker", Some(43)));
        let other = command.replace(CONFIG, "/usr/local/etc/opnsensed.toml");
        assert!(!matches_command(&other, &executable, "worker", Some(43)));
    }
}
