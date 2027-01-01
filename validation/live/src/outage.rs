//! Keep the management bridge offline through the full recovery deadline.
use crate::experiment::Probe;
use crate::experiment::probe_recovery;
use crate::process::HOSTNAME;
use crate::process::host;
use crate::process::hostname_success;
use crate::process::output;
use crate::process::private_file;
use crate::services::BRIDGE;
use crate::services::Storage;
use crate::setup;
use crate::trial::WINDOW;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

fn observe(dir: &Path, hostname: &str) -> Result<serde_json::Value> {
    let mut samples = private_file(&dir.join("probes.jsonl"))?;
    let start = Instant::now();
    let mut probes = 0;
    let mut previous = Duration::ZERO;
    let mut longest = Duration::ZERO;
    let result = probe_recovery(|kind| {
        ensure!(
            matches!(kind, Probe::Hostname),
            "Unexpected configuration probe"
        );
        let reply = output(3, HOSTNAME)?;
        let at = start.elapsed();
        ensure!(
            !hostname_success(&reply, hostname) && !reply.status.success(),
            "The bridge answered during the outage"
        );
        host(&["qm", "agent", "162", "ping"])
            .context("The independent guest agent stopped answering")?;
        longest = longest.max(at - previous);
        previous = at;
        probes += 1;
        writeln!(
            samples,
            "{}",
            json!({"elapsed":at.as_secs_f64(), "agent":true, "serial":false})
        )?;
        if at.as_secs_f64() < WINDOW {
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok((at, false))
    })?;
    samples.sync_all()?;
    ensure!(
        result.recovery.is_none() && previous.as_secs_f64() >= WINDOW,
        "The recovery check ended before its deadline"
    );
    ensure!(
        longest <= crate::trial::MAX_AGENT_GAP,
        "The runner stopped probing during the outage"
    );
    Ok(
        json!({"failed_serial_probes":probes, "successful_agent_checks":probes,
        "final_probe_seconds":previous.as_secs_f64(),"largest_gap_seconds":longest.as_secs_f64()}),
    )
}

pub fn run(dir: &Path) -> Result<()> {
    let lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let unit = format!("oss162-outage-{}", std::process::id());
    host(&[
        "systemd-run",
        "--collect",
        "--on-active=240s",
        "--unit",
        &unit,
        "/usr/bin/systemctl",
        "start",
        BRIDGE,
    ])?;
    host(&["systemctl", "stop", BRIDGE])?;
    let trial = observe(dir, &lab.hostname);
    host(&["systemctl", "start", BRIDGE]).context("Restart the management bridge")?;
    let start = Instant::now();
    loop {
        if lab.check_connection().is_ok() {
            break;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(30),
            "The bridge did not recover"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    host(&["systemctl", "stop", &format!("{unit}.timer")])?;
    let mut report = trial?;
    report["recovered"] = true.into();
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &report)?;
    println!("{report}");
    Ok(())
}
