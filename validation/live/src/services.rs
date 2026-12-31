//! Inspect Linux services and verify that the drainer reuses its open serial socket.
use crate::process::host;
use crate::trial::Action;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Serialize;
use std::fs;

pub const BRIDGE: &str = if cfg!(feature = "rust-services") {
    "transport-host@162.service"
} else {
    "mwan-opnsense-host.service"
};
pub const DRAIN: &str = if cfg!(feature = "rust-services") {
    "transport-drain@162.service"
} else {
    "mwan-opnsense-drain.service"
};

pub fn command(action: Action) -> Vec<&'static str> {
    let restart = |unit| vec!["systemctl", "restart", unit];
    let kill = |unit| {
        vec![
            "systemctl",
            "kill",
            "--kill-whom=main",
            "--signal=KILL",
            unit,
        ]
    };
    match action {
        Action::BridgeRestart => restart(BRIDGE),
        Action::BridgeKill => kill(BRIDGE),
        Action::DrainRestart => restart(DRAIN),
        Action::DrainKill => kill(DRAIN),
        Action::BothRestart => vec!["systemctl", "restart", BRIDGE, DRAIN],
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub enum Storage {
    Protected,
    Disabled,
}

impl Storage {
    fn parse(text: &str) -> Result<Self> {
        let field = |name: &str| {
            text.lines()
                .find_map(|l| {
                    l.split_once('=')
                        .filter(|(key, _)| *key == name)
                        .map(|(_, value)| value)
                })
                .with_context(|| format!("Missing systemd property {name}"))
        };
        let capacity = field("FileDescriptorStoreMax")?.parse::<u32>()?;
        let saved = field("NFileDescriptorStore")?.parse::<u32>()?;
        let preserve = field("FileDescriptorStorePreserve")?;
        match (capacity, saved, preserve) {
            (0, 0, _) => Ok(Self::Disabled),
            (1.., 1, "yes") => Ok(Self::Protected),
            _ => anyhow::bail!(
                "Unexpected drainer storage settings: capacity {capacity}, saved {saved}, preservation {preserve}"
            ),
        }
    }

    pub fn read() -> Result<Self> {
        let text = host(&[
            "systemctl",
            "show",
            "-p",
            "NFileDescriptorStore,FileDescriptorStoreMax,FileDescriptorStorePreserve",
            DRAIN,
        ])?;
        Self::parse(&text)
    }
}

pub fn stored() -> Result<bool> {
    let count = host(&[
        "systemctl",
        "show",
        "-p",
        "NFileDescriptorStore",
        "--value",
        DRAIN,
    ])?;
    Ok(count.trim().parse::<u32>()? == 1)
}

pub fn handoff(action: Action, log: &str, retained: bool) -> bool {
    let drain_changed = !matches!(action, Action::BridgeRestart | Action::BridgeKill);
    retained
        && !log.contains("dialed chardev")
        && (!drain_changed || log.contains("adopted reclaimed chardev fd"))
}

#[derive(Debug, Serialize)]
pub struct Service {
    pub unit: &'static str,
    pub pid: u32,
    pub rss_kib: u64,
    pub descriptors: usize,
}

fn counter(pid: u32, file: &str, key: &str) -> Result<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/{file}"))?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|suffix| suffix.split_whitespace().next())
        .with_context(|| format!("Missing {key} for process {pid}"))?;
    Ok(value.parse()?)
}

#[cfg(not(feature = "rust-services"))]
pub fn written(pid: u32) -> Result<u64> {
    counter(pid, "io", "wchar:")
}

fn service(unit: &'static str) -> Result<Service> {
    let pid = host(&["systemctl", "show", "-p", "MainPID", "--value", unit])?
        .trim()
        .parse::<u32>()?;
    ensure!(pid > 0, "{unit} stopped");
    let rss_kib = counter(pid, "status", "VmRSS:")?;
    let mut descriptors = 0;
    for file in fs::read_dir(format!("/proc/{pid}/fd"))? {
        file?;
        descriptors += 1;
    }
    ensure!(descriptors > 0, "Missing open files for {unit}");
    Ok(Service {
        unit,
        pid,
        rss_kib,
        descriptors,
    })
}

pub fn resources() -> Result<[Service; 2]> {
    Ok([service(BRIDGE)?, service(DRAIN)?])
}

pub fn restarted(action: Action, before: &[Service; 2], after: &[Service; 2]) -> bool {
    let bridge = before[0].pid != after[0].pid;
    let drain = before[1].pid != after[1].pid;
    match action {
        Action::BothRestart => bridge && drain,
        Action::DrainRestart | Action::DrainKill => drain,
        Action::BridgeRestart | Action::BridgeKill => bridge,
    }
}

pub fn journal(start: f64, elapsed: f64) -> Result<String> {
    journal_with(start, elapsed, host)
}

fn journal_with(
    start: f64,
    elapsed: f64,
    read: impl FnOnce(&[&str]) -> Result<String>,
) -> Result<String> {
    let end = start + elapsed;
    ensure!(
        start.is_finite() && start > 0.0 && end.is_finite() && end > start,
        "Specify a positive trial interval"
    );
    read(&[
        "journalctl",
        "--since",
        &format!("@{start:.6}"),
        "--until",
        &format!("@{end:.6}"),
        "--no-pager",
        "-u",
        BRIDGE,
        "-u",
        DRAIN,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguish_disabled_storage_from_a_missing_descriptor() -> Result<()> {
        let normal =
            "FileDescriptorStoreMax=4\nNFileDescriptorStore=1\nFileDescriptorStorePreserve=yes";
        assert_eq!(Storage::parse(normal)?, Storage::Protected);
        let missing = normal.replace("Store=1", "Store=0");
        assert!(Storage::parse(&missing).is_err());
        assert!(Storage::parse(&normal.replace("yes", "no")).is_err());
        assert_eq!(
            Storage::parse(&missing.replace("Max=4", "Max=0"))?,
            Storage::Disabled
        );
        Ok(())
    }

    #[test]
    fn delayed_journal_lookup_excludes_restarts_after_observation() -> Result<()> {
        let log = journal_with(1000.25, 2.5, |args| {
            let since = args
                .iter()
                .position(|v| *v == "--since")
                .context("Missing start")?;
            let until = args
                .iter()
                .position(|v| *v == "--until")
                .context("Missing end")?;
            let start = args[since + 1].trim_start_matches('@').parse::<f64>()?;
            let end = args[until + 1].trim_start_matches('@').parse::<f64>()?;
            let entries = [
                (999.0, "dialed chardev"),
                (1000.5, "adopted reclaimed chardev fd"),
                (1003.0, "dialed chardev"),
            ];
            Ok(entries
                .into_iter()
                .filter(|(time, _)| (start..=end).contains(time))
                .map(|(_, l)| l)
                .collect::<Vec<_>>()
                .join("\n"))
        })?;
        assert!(handoff(Action::DrainKill, &log, true));
        Ok(())
    }

    #[test]
    fn new_connection_does_not_prove_descriptor_reuse() {
        assert!(handoff(
            Action::DrainKill,
            "adopted reclaimed chardev fd",
            true
        ));
        assert!(!handoff(
            Action::DrainKill,
            "adopted reclaimed chardev fd\ndialed chardev",
            true
        ));
        assert!(!handoff(Action::DrainKill, "dialed chardev", true));
        assert!(!handoff(Action::BridgeKill, "", false));
    }
}
