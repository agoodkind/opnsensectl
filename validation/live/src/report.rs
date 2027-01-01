use crate::experiment::CLIENT_FAILURE;
use crate::trial::Evidence;
use crate::trial::PROBES;
use crate::trial::Trial;
use crate::trial::schedule;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
struct Recorded {
    #[serde(flatten)]
    trial: Trial,
    #[serde(flatten)]
    evidence: Evidence,
    verdict: String,
}

#[derive(Default, Serialize)]
pub struct Summary {
    pub build: String,
    pub planned: usize,
    pub recorded: usize,
    pub first_missing: Option<usize>,
    pub series: BTreeMap<String, usize>,
    pub verdicts: BTreeMap<String, usize>,
    pub rejected: Vec<(PathBuf, String)>,
    pub failures: Vec<PathBuf>,
    pub failed_followups: BTreeMap<usize, PathBuf>,
    pub anomalies: BTreeMap<usize, (String, Option<f64>, Option<f64>, usize)>,
    pub max_recovery: Option<f64>,
    pub relapses: usize,
}

impl Summary {
    pub fn passed(&self) -> bool {
        self.first_missing.is_none()
            && self.rejected.is_empty()
            && self.failures.is_empty()
            && self.anomalies.is_empty()
    }
}

/// Read Proxmox logs for just one completed interruption, even hours later.
pub fn journal(directory: &std::path::Path) -> Result<String> {
    #[derive(Deserialize)]
    struct Interval {
        trigger: f64,
        elapsed: f64,
    }
    let path = directory.join("result.json");
    let interval: Interval = serde_json::from_slice(
        &fs::read(&path).with_context(|| format!("Read {}", path.display()))?,
    )?;
    crate::services::journal(interval.trigger, interval.elapsed)
}

// A failed recovery produces a trial result and a failure notice.
pub fn summarize(dirs: &[PathBuf]) -> Result<Summary> {
    ensure!(!dirs.is_empty(), "Supply one or more run directories");
    let trials = schedule();
    let mut seen = vec![false; trials.len()];
    let mut report = Summary {
        planned: trials.len(),
        ..Default::default()
    };
    for dir in dirs {
        let version = fs::read_to_string(dir.join("version"))
            .with_context(|| format!("Read build identity in {}", dir.display()))?;
        ensure!(!version.trim().is_empty(), "Missing build identity");
        if report.build.is_empty() {
            report.build = version.trim().to_owned();
        } else {
            ensure!(
                report.build.trim() == version.trim(),
                "Cannot combine different builds"
            );
        }
        // A separate run can start after manual recovery or a snapshot restore.
        let mut recovered = std::collections::BTreeSet::new();
        let mut starts = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let parts = name.to_str().context("Invalid trial name")?;
            let (number, attempt) = match parts.split_once('-') {
                Some((n, i)) => (n.parse::<usize>()?, i.parse::<usize>()?),
                None => (parts.parse::<usize>()?, 1),
            };
            ensure!(attempt > 0, "Invalid attempt number in {}", path.display());
            ensure!(
                number != 0,
                "Keep control results separate from the 562 protected trials"
            );
            ensure!(
                (1..=trials.len()).contains(&number),
                "Unknown trial {number}"
            );
            let failed = path.join("failure").try_exists()?;
            let record_path = path.join("result.json");
            if !record_path.try_exists()? {
                if failed && attempt == 1 {
                    let message = fs::read_to_string(path.join("failure"))?;
                    if matches!(
                        message.trim(),
                        "Workload failed before intervention" | CLIENT_FAILURE
                    ) {
                        starts.insert(number, path.clone());
                    }
                }
                let reason = if failed { "failed" } else { "unfinished" };
                report.rejected.push((path, reason.into()));
                continue;
            }
            let mut row: Recorded = serde_json::from_slice(&fs::read(&record_path)?)
                .with_context(|| format!("Read {}", record_path.display()))?;
            ensure!(
                row.trial == trials[number - 1],
                "Trial {number} differs from its schedule"
            );
            let evidence = row.evidence;
            let measured = evidence.verdict();
            if measured == "invalid" || row.verdict == "invalid" {
                report.rejected.push((path, "invalid".into()));
                continue;
            }
            // Earlier results lack the observation times needed to prove overlap.
            if matches!(
                evidence.qga_status,
                None | Some(crate::trial::GuestAgent::Unavailable)
            ) && evidence.cpu_match_times.is_empty()
                && evidence.agent_outage_times.is_empty()
                && evidence.replies.failed_probes.is_empty()
                && row.verdict == "kernel-stall"
                && evidence.tail >= 3
                && measured == "unclassified-outage"
            {
                row.verdict = measured.to_owned();
            }
            ensure!(
                row.verdict == measured || row.verdict == "observer-error",
                "Verdict disagrees with measurements for trial {number}"
            );
            if seen[number - 1] {
                bail!("Duplicate trial {number}");
            }
            if failed {
                report.failures.push(path);
            }
            seen[number - 1] = true;
            let replies = evidence.replies;
            if let Some(time) = replies.recovery {
                ensure!(
                    replies.consecutive == PROBES + 1
                        && replies
                            .first_reply
                            .is_some_and(|first| first >= 0.0 && first <= time)
                        && time <= evidence.elapsed,
                    "Trial {number} lacks a complete recovery sequence"
                );
                if matches!(row.verdict.as_str(), "clean" | "transient" | "late") {
                    recovered.insert(number);
                }
            }
            report.recorded += 1;
            *report.series.entry(row.trial.series).or_default() += 1;
            *report.verdicts.entry(row.verdict.clone()).or_default() += 1;
            report.relapses += replies.relapses;
            if let Some(t) = replies.recovery {
                report.max_recovery = Some(report.max_recovery.map_or(t, |max| max.max(t)));
            }
            if !matches!(row.verdict.as_str(), "clean" | "transient") || replies.relapses != 0 {
                report.anomalies.insert(
                    number,
                    (
                        row.verdict,
                        replies.first_reply,
                        replies.recovery,
                        replies.relapses,
                    ),
                );
            }
        }
        for (number, path) in starts {
            if recovered.contains(&(number - 1)) {
                report.failed_followups.insert(number, path);
            }
        }
    }
    report.first_missing = seen.iter().position(|v| !v).map(|i| i + 1);
    report.rejected.sort();
    report.failures.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identify_a_failed_workload_after_confirmed_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("version"), "test")?;
        let first = root.join("1-1");
        let second = root.join("2-1");
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        let mut result = json!({
            "number":1,"series":"survival","activity":"pull","action":"bridge_restart",
            "size":64,"cut":16,"inflight":1,"elapsed":6.0,"handoff":1,
            "agent_alive":1,"agent_samples":4,"samples":80,"hits":0,"tail":0,
            "verdict":"clean","first_reply":0.3,"recovery":0.3,"consecutive":51
        });
        fs::write(first.join("result.json"), result.to_string())?;
        fs::write(
            second.join("failure"),
            "Workload failed before intervention\n",
        )?;
        let dirs = [root.to_owned()];
        let report = summarize(&dirs)?;
        assert_eq!(report.recorded, 1);
        assert_eq!(report.first_missing, Some(2));
        assert_eq!(report.failed_followups[&2], second);
        assert!(!report.passed());
        fs::write(second.join("failure"), "Missed in-flight workload")?;
        assert!(summarize(&dirs)?.failed_followups.is_empty());
        result["consecutive"] = json!(50);
        fs::write(first.join("result.json"), result.to_string())?;
        assert!(summarize(&dirs).is_err());
        Ok(())
    }

    #[test]
    fn exclude_unprotected_controls() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("version"), "test")?;
        fs::create_dir(root.join("0-1"))?;
        let report = summarize(&[root.to_owned()]);
        assert!(
            report
                .err()
                .is_some_and(|e| e.to_string().contains("control results"))
        );
        Ok(())
    }

    #[test]
    fn older_worker_failures_cannot_confirm_guest_agent_outages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("version"), "older build")?;
        let trial = root.join("1-1");
        fs::create_dir(&trial)?;
        let mut result = json!({
            "number":1,"series":"survival","activity":"pull","action":"bridge_restart",
            "size":64,"cut":16,"inflight":1,"elapsed":181.0,"handoff":1,
            "agent_alive":0,"agent_samples":31,"samples":3400,"hits":4,"tail":3,
            "verdict":"kernel-stall"
        });
        let dirs = [root.to_owned()];
        let record = trial.join("result.json");
        fs::write(&record, result.to_string())?;
        let archived = summarize(&dirs)?;
        assert_eq!(archived.verdicts["unclassified-outage"], 1);
        assert_eq!(archived.anomalies[&1].0, "unclassified-outage");
        result["qga_status"] = json!("responsive");
        fs::write(&record, result.to_string())?;
        assert!(summarize(&dirs).is_err());
        result["qga_status"] = json!("unavailable");
        fs::write(&record, result.to_string())?;
        let without_times = summarize(&dirs)?;
        assert_eq!(without_times.verdicts["unclassified-outage"], 1);
        result["cpu_match_times"] = json!([177., 178., 179.]);
        result["agent_outage_times"] = json!([177., 179.]);
        result["failed_probes"] = json!([177., 179., 181.]);
        fs::write(&record, result.to_string())?;
        let confirmed = summarize(&dirs)?;
        assert_eq!(confirmed.verdicts["kernel-stall"], 1);
        assert!(!confirmed.passed());
        result["agent_outage_times"] = json!([179.]);
        fs::write(&record, result.to_string())?;
        assert!(summarize(&dirs).is_err());
        Ok(())
    }

    #[test]
    fn count_one_outage_and_keep_failed_start_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        fs::write(path.join("version"), "test")?;
        for attempt in ["93-1", "93-2"] {
            let folder = path.join(attempt);
            fs::create_dir(&folder)?;
            fs::write(folder.join("failure"), "failed")?;
        }
        let mut result = json!({
            "number":93,"series":"survival","activity":"push","action":"drain_kill",
            "size":64,"cut":16,"inflight":1,"elapsed":181.0,"handoff":1,
            "agent_alive":1,"agent_samples":69,"samples":3203,"hits":0,"tail":0,
            "verdict":"channel-stall"
        });
        fs::write(path.join("93-2/result.json"), result.to_string())?;
        let dirs = [path.to_owned()];
        let summary = summarize(&dirs)?;
        assert!(!summary.passed());
        assert_eq!(summary.recorded, 1);
        assert_eq!(summary.verdicts["channel-stall"], 1);
        assert_eq!(summary.failures, [path.join("93-2")]);
        assert_eq!(summary.rejected, [(path.join("93-1"), "failed".into())]);
        result["verdict"] = json!("clean");
        fs::write(path.join("93-2/result.json"), result.to_string())?;
        assert!(summarize(&dirs).is_err());
        Ok(())
    }
}
