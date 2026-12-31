use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_package::execute;
use serde::Deserialize;
use std::fs;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use tempfile::NamedTempFile;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pair {
    supervisor: u32,
    child: u32,
}

pub(super) struct Service {
    pub name: &'static str,
    pub definition: &'static str,
    command: &'static str,
    pair: Option<Pair>,
}

#[derive(Deserialize)]
struct Transport {
    device: PathBuf,
}

const MANAGEMENT: &str =
    "/usr/local/sbin/opnsensed --config /usr/local/etc/opnsensed.toml supervise";

fn query(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program).args(args).output()?;
    ensure!(
        output.status.success(),
        "{program} returned {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn processes() -> Result<String> {
    query(
        "/bin/ps",
        &[
            "-axww", "-o", "pid=", "-o", "ppid=", "-o", "uid=", "-o", "args=",
        ],
    )
}

fn verify_executable(pid: u32, path: &str) -> Result<()> {
    let listing = query("/usr/bin/procstat", &["-b", &pid.to_string()])?;
    let mut rows = listing.lines().skip(1);
    let mut fields = rows
        .next()
        .with_context(|| format!("FreeBSD cannot verify {path} for process {pid}"))?
        .split_whitespace();
    ensure!(
        fields
            .next()
            .context("Missing process ID")?
            .parse::<u32>()?
            == pid
            && fields.last() == Some(path)
            && rows.next().is_none(),
        "Process {pid} does not run {path}"
    );
    Ok(())
}

fn identify(command: &str, listing: &str) -> Result<Option<Pair>> {
    let program = command
        .split_whitespace()
        .next()
        .context("Missing service program")?;
    let title = format!("daemon: {program}[");
    let mut supervisor = None;
    let mut child = None;
    for line in listing.lines() {
        if !line.contains(program) {
            continue;
        }
        let mut fields = line.split_whitespace();
        let pid = fields.next().context("Missing PID")?.parse::<u32>()?;
        let parent = fields
            .next()
            .context("Missing parent PID")?
            .parse::<u32>()?;
        let uid = fields.next().context("Missing user ID")?;
        let args = fields.collect::<Vec<_>>().join(" ");
        if let Some(rest) = args.strip_prefix(&title) {
            ensure!(
                uid == "0" && pid > 1 && supervisor.is_none(),
                "Ambiguous supervisor for {program}"
            );
            let (number, _) = rest.split_once(']').context("Missing supervised PID")?;
            supervisor = Some(Pair {
                supervisor: pid,
                child: number.parse()?,
            });
        } else if args == command {
            ensure!(
                uid == "0" && pid > 1 && child.is_none(),
                "Ambiguous worker for {program}"
            );
            child = Some(Pair {
                supervisor: parent,
                child: pid,
            });
        }
    }
    ensure!(
        supervisor == child,
        "Cannot identify a single supervisor and worker for {program}"
    );
    Ok(child)
}

fn check_port(listing: &str, pair: Option<Pair>) -> Result<()> {
    let mut rows = listing.lines();
    let column = rows
        .next()
        .and_then(|line| line.split_whitespace().position(|field| field == "PID"))
        .context("Missing fstat PID column")?;
    for row in rows {
        let owner = row
            .split_whitespace()
            .nth(column)
            .context("Missing serial owner")?
            .parse::<u32>()?;
        ensure!(
            Some(owner) == pair.map(|p| p.child),
            "Another process owns the configured serial device (PID {owner})"
        );
    }
    Ok(())
}

fn recorded(path: &Path) -> Result<Option<u32>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "Invalid supervisor record {}",
                path.display()
            );
            let text = fs::read_to_string(path)?;
            let pid = text
                .trim()
                .parse::<u32>()
                .with_context(|| format!("Read {}", path.display()))?;
            ensure!(pid > 1, "Invalid PID in {}", path.display());
            Ok(Some(pid))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Service {
    fn pidfile(&self) -> PathBuf {
        Path::new("/var/run").join(format!("{}.pid", self.name))
    }

    fn inspect(
        name: &'static str,
        definition: &'static str,
        command: &'static str,
        listing: &str,
    ) -> Result<Self> {
        let pair = identify(command, listing)?;
        let service = Self {
            name,
            definition,
            command,
            pair,
        };
        if let Some(pair) = pair {
            verify_executable(pair.supervisor, "/usr/sbin/daemon")?;
            verify_executable(
                pair.child,
                command
                    .split_whitespace()
                    .next()
                    .context("Missing service path")?,
            )?;
            if let Some(pid) = recorded(&service.pidfile())? {
                ensure!(
                    pid == pair.supervisor,
                    "Supervisor record conflicts with running {name}"
                );
            }
        }
        Ok(service)
    }

    pub(super) fn check_started(&self) -> Result<()> {
        let supervisor = recorded(&self.pidfile())?;
        let child = recorded(&Path::new("/var/run").join(format!("{}.service.pid", self.name)))?;
        self.check_records(&processes()?, supervisor, child)
    }

    fn check_records(
        &self,
        listing: &str,
        supervisor: Option<u32>,
        child: Option<u32>,
    ) -> Result<()> {
        let pair = identify(self.command, listing)?
            .with_context(|| format!("Missing {} processes after startup", self.name))?;
        ensure!(
            supervisor == Some(pair.supervisor) && child == Some(pair.child),
            "Process records do not match running {} services",
            self.name
        );
        Ok(())
    }

    pub(super) fn stop_running(&self) -> Result<()> {
        let path = self.pidfile();
        self.stop_with(
            &path,
            || {
                Ok(Command::new("/usr/sbin/service")
                    .args([self.name, "onestatus"])
                    .status()?
                    .code())
            },
            processes,
            |pair| {
                verify_executable(pair.supervisor, "/usr/sbin/daemon")?;
                execute("/usr/sbin/service", &[self.name, "stop"])
            },
        )
    }

    fn stop_with(
        &self,
        path: &Path,
        status: impl FnOnce() -> Result<Option<i32>>,
        list: impl FnOnce() -> Result<String>,
        stop: impl FnOnce(Pair) -> Result<()>,
    ) -> Result<()> {
        with_record(path, self.pair, || {
            let code = status()?;
            ensure!(
                identify(self.command, &list()?)? == self.pair,
                "Service {} changed during installation",
                self.name
            );
            match (code, self.pair) {
                (Some(0), Some(pair)) => {
                    ensure!(
                        recorded(path)? == Some(pair.supervisor),
                        "Supervisor record changed for {}",
                        self.name
                    );
                    stop(pair)
                }
                (Some(1), None) => Ok(()),
                _ => anyhow::bail!(
                    "Cannot confirm {} identity. service returned {code:?}",
                    self.name
                ),
            }
        })
    }
}

// FreeBSD needs a supervisor PID for status and stop. After a restart,
// daemon creates and locks its own supervisor and child records.
fn with_record(
    path: &Path,
    pair: Option<Pair>,
    operation: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(pair) = pair else { return operation() };
    if let Some(pid) = recorded(path)? {
        ensure!(
            pid == pair.supervisor,
            "Supervisor record changed at {}",
            path.display()
        );
        return operation();
    }
    let file = publish_record(path, pair.supervisor)?;
    let result = operation();
    let original = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(now) => {
            ensure!(
                now.dev() == original.dev() && now.ino() == original.ino(),
                "Another process replaced {}",
                path.display()
            );
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    result
}

fn publish_record(path: &Path, pid: u32) -> Result<File> {
    let directory = path.parent().context("Missing PID directory")?;
    let mut candidate = NamedTempFile::new_in(directory)?;
    candidate.as_file().try_lock()?;
    writeln!(candidate, "{pid}")?;
    candidate.as_file().sync_all()?;
    Ok(candidate.persist_noclobber(path)?)
}

pub(super) fn inspect_services() -> Result<[Service; 2]> {
    let listing = processes()?;
    let management = Service::inspect(
        "opnsensed",
        include_str!("../../../../packaging/freebsd/rc.d/opnsensed"),
        MANAGEMENT,
        &listing,
    )?;
    let transport = Service::inspect(
        "transport_guest",
        include_str!("../../../../packaging/freebsd/rc.d/transport_guest"),
        "/usr/local/sbin/transport-guest --config /usr/local/etc/transport-guest.toml",
        &listing,
    )?;
    let config: Transport =
        toml::from_str(&fs::read_to_string("/usr/local/etc/transport-guest.toml")?)?;
    let device = config
        .device
        .to_str()
        .context("Invalid transport device path")?;
    ensure!(
        config.device.is_absolute(),
        "Set an absolute transport device path"
    );
    check_port(&query("/usr/bin/fstat", &[device])?, transport.pair)?;
    Ok([management, transport])
}

pub(super) fn check_first_start(control: &Path) -> Result<()> {
    let guard = match File::open(control) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(file) = &guard {
        file.try_lock()
            .context("An active supervisor owns the pending installation")?;
    }
    require_idle(&processes()?)
}

fn require_idle(listing: &str) -> Result<()> {
    ensure!(
        identify(MANAGEMENT, listing)?.is_none()
            && !listing.lines().any(|row| row
                .trim_end()
                .ends_with(" --config /usr/local/etc/opnsensed.toml worker")),
        "Confirm or revert the pending worker before reinstalling"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
