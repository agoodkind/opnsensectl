//! Decide when to interrupt a workload and when serial commands work again.
use crate::trial::Action;
use crate::trial::Activity;
use crate::trial::MIB;
use crate::trial::PROBES;
use crate::trial::Recovery;
use crate::trial::Trial;
use crate::trial::WINDOW;
use anyhow::Result;
use anyhow::ensure;
use std::time::Duration;

pub const CLIENT_FAILURE: &str = "A client failed before interruption";
pub const START_LIMIT: Duration = Duration::from_secs(240);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Hostname,
    Configuration,
}

#[derive(Debug, Clone, Copy)]
pub struct Workload {
    pub clients: u64,
    pub threshold: u64,
    pub bytes_per_client: u64,
}

impl Trial {
    pub fn workload(&self, config_bytes: u64) -> Workload {
        match self.activity {
            Activity::Pull | Activity::Push => Workload {
                clients: 1,
                threshold: self.cut * MIB,
                bytes_per_client: self.size * MIB,
            },
            Activity::Output => Workload {
                clients: 1,
                threshold: MIB / 4,
                bytes_per_client: 3 * MIB,
            },
            Activity::Config => Workload {
                clients: 16,
                threshold: 8192,
                bytes_per_client: config_bytes,
            },
        }
    }
}

#[derive(Debug)]
pub struct Progress {
    pub bytes: u64,
    pub running: bool,
    pub failed: bool,
    pub elapsed: Duration,
}

pub trait Station {
    fn progress(&mut self) -> Result<Progress>;
    fn interrupt(&mut self, action: Action, bytes: u64) -> Result<()>;
    fn probe(&mut self, kind: Probe) -> Result<(Duration, bool)>;
}

#[derive(Debug)]
pub enum Outcome {
    Missed(&'static str),
    Measured(Recovery),
}

pub fn conduct(station: &mut impl Station, work: Workload, action: Action) -> Result<Outcome> {
    let total = work
        .bytes_per_client
        .checked_mul(work.clients)
        .ok_or_else(|| anyhow::anyhow!("Workload exceeds byte counter"))?;
    ensure!(
        work.threshold < total,
        "Interruption requires a larger workload"
    );
    loop {
        let sample = station.progress()?;
        if sample.failed {
            return Ok(Outcome::Missed(CLIENT_FAILURE));
        }
        if !sample.running || sample.elapsed >= START_LIMIT || sample.bytes >= total {
            return Ok(Outcome::Missed(
                "Cannot confirm an active transfer before interruption",
            ));
        }
        if sample.bytes >= work.threshold {
            station.interrupt(action, sample.bytes)?;
            break;
        }
    }
    probe_recovery(|kind| station.probe(kind)).map(Outcome::Measured)
}

pub(crate) fn probe_recovery(
    mut probe: impl FnMut(Probe) -> Result<(Duration, bool)>,
) -> Result<Recovery> {
    let mut replies = Recovery::default();
    loop {
        let kind = if replies.consecutive == PROBES {
            Probe::Configuration
        } else {
            Probe::Hostname
        };
        let (elapsed, success) = probe(kind)?;
        let time = elapsed.as_secs_f64();
        crate::trial::observe_run(&mut replies.failed_probes, time, !success);
        if time >= WINDOW {
            break;
        }
        replies.observe(time, success);
        if replies.recovery.is_some() {
            break;
        }
    }
    Ok(replies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trial::schedule;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Lab {
        progress: VecDeque<Progress>,
        interruptions: Vec<(Action, u64)>,
        probes: Vec<Probe>,
        stalled: bool,
    }
    impl Station for Lab {
        fn progress(&mut self) -> Result<Progress> {
            Ok(self
                .progress
                .pop_front()
                .expect("Unexpected progress check"))
        }
        fn interrupt(&mut self, action: Action, bytes: u64) -> Result<()> {
            self.interruptions.push((action, bytes));
            Ok(())
        }
        fn probe(&mut self, kind: Probe) -> Result<(Duration, bool)> {
            self.probes.push(kind);
            if self.stalled {
                let seconds = [0, 59, 60, 61, 120, 179, 180];
                return Ok((Duration::from_secs(seconds[self.probes.len() - 1]), false));
            }
            let n = self.probes.len();
            Ok((Duration::from_millis(100 * n as u64), n != 2))
        }
    }
    fn active(bytes: u64) -> Progress {
        Progress {
            bytes,
            failed: false,
            running: true,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn interrupt_mid_upload_then_require_a_new_run_after_a_lost_reply() -> Result<()> {
        let trial = &schedule()[92];
        let mut lab = Lab {
            progress: [active(16 * MIB - 1), active(20_480_000)].into(),
            ..Lab::default()
        };
        let Outcome::Measured(replies) = conduct(&mut lab, trial.workload(0), trial.action)? else {
            panic!("Missing measurement")
        };
        assert_eq!(lab.interruptions, [(Action::DrainKill, 20_480_000)]);
        assert_eq!(replies.relapses, 1);
        assert_eq!(replies.first_reply, Some(0.1));
        assert_eq!(replies.recovery, Some(0.3));
        assert_eq!(lab.probes.len(), 53);
        assert!(lab.probes[..52].iter().all(|kind| *kind == Probe::Hostname));
        assert_eq!(lab.probes[52], Probe::Configuration);
        Ok(())
    }

    #[test]
    fn late_reply_vetoes_a_stall_without_counting_as_recovery() -> Result<()> {
        let mut probe = 0;
        let result = probe_recovery(|_| {
            probe += 1;
            let time = Duration::from_secs(129 + probe);
            Ok((time, true))
        })?;
        assert_eq!(probe, 51);
        assert_eq!(result.consecutive, 50);
        assert!(result.recovery.is_none());

        let mut replies = [(178, false), (179, false), (181, true)].into_iter();
        let result = probe_recovery(|_| {
            let (timestamp, success) = replies.next().unwrap();
            Ok((Duration::from_secs(timestamp), success))
        })?;
        assert!(result.failed_probes.is_empty());
        assert!(result.first_reply.is_none());
        Ok(())
    }

    #[test]
    fn withhold_interruption_for_completed_work_and_count_stalls() -> Result<()> {
        let trial = &schedule()[92];
        let mut lab = Lab {
            progress: [active(64 * MIB), active(16 * MIB)].into(),
            stalled: true,
            ..Lab::default()
        };
        assert!(matches!(
            conduct(&mut lab, trial.workload(0), trial.action)?,
            Outcome::Missed(_)
        ));
        assert!(lab.interruptions.is_empty());
        let Outcome::Measured(replies) = conduct(&mut lab, trial.workload(0), trial.action)? else {
            panic!("Missing outage")
        };
        assert!(replies.recovery.is_none());
        assert_eq!(lab.probes, [Probe::Hostname; 7]);
        assert_eq!(lab.interruptions.len(), 1);
        Ok(())
    }
}
