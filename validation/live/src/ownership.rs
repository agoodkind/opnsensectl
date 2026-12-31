//! Inspect the named serial ports on FreeBSD without opening either device.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;

const MANAGEMENT: &str = "/dev/vtcon/io.goodkind.mwan-opnsense.0";
const AGENT: &str = "/dev/vtcon/org.qemu.guest_agent.0";
const SUPERVISOR: &str = if cfg!(feature = "rust-services") {
    "/var/run/transport_guest.pid"
} else {
    "/var/run/mwan_opnsense.pid"
};
const WORKER: &str = if cfg!(feature = "rust-services") {
    "/var/run/transport_guest.service.pid"
} else {
    "/var/run/mwan_opnsense.child.pid"
};

#[derive(Serialize, Deserialize, Debug)]
pub struct Owners {
    pub device: PathBuf,
    pub management: BTreeSet<u32>,
    pub agent: BTreeSet<u32>,
    pub supervisor: Option<u32>,
    pub worker: Option<u32>,
    pub parent: Option<u32>,
    pub executable: Option<String>,
    pub manager: Option<String>,
}

fn query(program: &str, args: &[&str]) -> Result<String> {
    let reply = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("Run {program}"))?;
    ensure!(
        reply.status.success(),
        "{program} returned {}: {}",
        reply.status,
        String::from_utf8_lossy(&reply.stderr)
    );
    Ok(String::from_utf8(reply.stdout)?.trim().to_owned())
}

fn pid_file(path: &str) -> Result<Option<u32>> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let pid = data
        .trim()
        .parse::<u32>()
        .with_context(|| format!("Parse {path}"))?;
    ensure!(pid > 1, "Invalid process ID in {path}");
    Ok(Some(pid))
}

fn owner_ids(rows: &str) -> Result<BTreeSet<u32>> {
    let mut lines = rows.lines();
    let position = lines
        .next()
        .context("Missing fstat heading")?
        .split_whitespace()
        .position(|key| key == "PID")
        .context("Missing PID column in fstat output")?;
    let mut owners = BTreeSet::new();
    for row in lines {
        let raw = row
            .split_whitespace()
            .nth(position)
            .context("Incomplete fstat row")?;
        owners.insert(raw.parse()?);
    }
    Ok(owners)
}

fn executable(pid: u32) -> Result<String> {
    let text = query("/usr/bin/procstat", &["-b", &pid.to_string()])?;
    executable_path(pid, &text)
}

fn executable_path(pid: u32, output: &str) -> Result<String> {
    // FreeBSD truncates the command name. Only PATH identifies the full executable.
    let mut lines = output.lines();
    let header = lines.next().context("Missing procstat header")?;
    ensure!(
        header
            .split_whitespace()
            .eq(["PID", "COMM", "OSREL", "PATH"]),
        "Unexpected procstat columns"
    );
    let row = lines.next().context("Process no longer exists")?;
    let fields = row.split_whitespace().collect::<Vec<_>>();
    ensure!(
        fields.len() == 4 && fields[0].parse::<u32>()? == pid && lines.next().is_none(),
        "Expected one process with PID {pid}"
    );
    Ok(fields[3].to_owned())
}

fn parent(pid: u32) -> Result<u32> {
    let value = query("/bin/ps", &["-p", &pid.to_string(), "-o", "ppid="])?;
    Ok(value.parse()?)
}

pub fn snapshot() -> Result<Owners> {
    let path = fs::canonicalize(MANAGEMENT)?;
    let serial = fs::metadata(&path)?;
    let agent = fs::metadata(AGENT)?;
    ensure!(
        serial.file_type().is_char_device() && agent.file_type().is_char_device(),
        "Expected two character devices"
    );
    ensure!(
        serial.rdev() != agent.rdev(),
        "Management and QEMU Guest Agent share a port"
    );
    let supervisor = pid_file(SUPERVISOR)?;
    let worker = pid_file(WORKER)?;
    Ok(Owners {
        device: path,
        management: owner_ids(&query("/usr/bin/fstat", &[MANAGEMENT])?)?,
        agent: owner_ids(&query("/usr/bin/fstat", &[AGENT])?)?,
        supervisor,
        worker,
        manager: supervisor.map(executable).transpose()?,
        parent: worker.map(parent).transpose()?,
        executable: worker.map(executable).transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_full_path_when_freebsd_shortens_the_command() -> Result<()> {
        let output = "PID COMM OSREL PATH\n12 mwan-opnsense.curre 1203000 /usr/local/sbin/mwan-opnsense.current";
        assert_eq!(
            executable_path(12, output)?,
            "/usr/local/sbin/mwan-opnsense.current"
        );
        assert!(executable_path(13, output).is_err());
        Ok(())
    }
    #[test]
    fn count_processes_instead_of_open_file_descriptors() -> Result<()> {
        let owners =
            owner_ids("USER CMD PID FD\nroot worker 5 3\nroot worker 5 7\nroot other 9 5")?;
        assert_eq!(owners, BTreeSet::from([5, 9]));
        assert!(owner_ids("USER CMD PID FD")?.is_empty());
        assert!(owner_ids("USER CMD FD\nroot server 4").is_err());
        Ok(())
    }
}
