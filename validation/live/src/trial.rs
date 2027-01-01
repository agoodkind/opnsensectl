use serde::Deserialize;
use serde::Serialize;
use std::time::Duration;

pub const PROBES: usize = 50;
pub const TARGET: f64 = 5.0;
pub const WINDOW: f64 = 180.0;
pub(crate) const MAX_SAMPLE_GAP: Duration = Duration::from_secs(3);
pub(crate) const MAX_AGENT_GAP: Duration = Duration::from_secs(15);
pub(crate) const PROBE_TIMEOUT: u32 = 2;
pub const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Pull,
    Output,
    Config,
    Push,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    BridgeRestart,
    BridgeKill,
    DrainRestart,
    DrainKill,
    BothRestart,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    pub number: usize,
    pub series: String,
    pub activity: Activity,
    pub action: Action,
    pub size: u64,
    pub cut: u64,
}

// Keep an unprotected measurement outside the numbered comparison.
pub fn control() -> Trial {
    Trial {
        number: 0,
        series: "control".into(),
        activity: Activity::Pull,
        action: Action::DrainKill,
        size: 256,
        cut: 64,
    }
}

pub fn schedule() -> Vec<Trial> {
    use Action::*;
    use Activity::*;
    let actions = [
        BridgeRestart,
        BridgeKill,
        DrainRestart,
        DrainKill,
        BothRestart,
    ];
    let mut trials = Vec::new();
    let mut add = |series: &str, activity, action, size, cut| {
        trials.push(Trial {
            number: trials.len() + 1,
            series: series.into(),
            activity,
            action,
            size,
            cut,
        });
    };
    for workload in [Pull, Output, Config, Push] {
        for action in actions {
            for _ in 0..5 {
                add("survival", workload, action, 64, 16);
            }
        }
    }
    for workload in [Pull, Push] {
        for action in actions {
            for _ in 0..30 {
                add("sustained", workload, action, 256, 64);
            }
        }
    }
    for workload in [Pull, Push] {
        for _ in 0..6 {
            add("recovery", workload, DrainKill, 256, 64);
        }
    }
    let rotation = [BridgeRestart, DrainRestart, DrainKill, BothRestart];
    for action in rotation.into_iter().cycle().take(150) {
        add("accumulation", Push, action, 256, 64);
    }
    trials
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Recovery {
    pub first_reply: Option<f64>,
    pub recovery: Option<f64>,
    pub consecutive: usize,
    pub relapses: usize,
    candidate: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed_probes: Vec<f64>,
}

impl Recovery {
    pub fn observe(&mut self, elapsed: f64, success: bool) {
        if !success {
            if self.candidate.take().is_some() {
                self.relapses += 1;
            }
            self.consecutive = 0;
            return;
        }
        self.first_reply.get_or_insert(elapsed);
        self.candidate.get_or_insert(elapsed);
        self.consecutive += 1;
        // Confirm 50 successful commands with a separate configuration read.
        if self.consecutive == PROBES + 1 {
            self.recovery = self.candidate;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestAgent {
    Responsive,
    Unavailable,
    Unknown,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Evidence {
    pub inflight: u8,
    pub elapsed: f64,
    pub handoff: u8,
    /// Historic reports use this field for a successful worker PID query.
    pub agent_alive: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qga_status: Option<GuestAgent>,
    pub agent_samples: usize,
    pub samples: usize,
    pub hits: usize,
    pub tail: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) cpu_match_times: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) agent_outage_times: Vec<f64>,
    #[serde(flatten)]
    pub replies: Recovery,
}

// Times use the monotonic clock from the interruption. Preserve only a final
// uninterrupted run. A later success invalidates earlier outage evidence.
pub(crate) fn observe_run(times: &mut Vec<f64>, elapsed: f64, matches: bool) {
    if matches {
        times.push(elapsed);
    } else {
        times.clear();
    }
}

impl Evidence {
    fn sustained_stall(&self) -> bool {
        let cpu = &self.cpu_match_times;
        let agent = &self.agent_outage_times;
        let probes = &self.replies.failed_probes;
        let Some(&first_failure) = probes.first() else {
            return false;
        };
        if self.tail != cpu.len()
            || self.agent_samples < agent.len()
            || self.replies.consecutive != 0
            || probes.last().is_none_or(|&time| time < WINDOW)
            || self
                .replies
                .first_reply
                .is_some_and(|time| !time.is_finite() || time < 0.0 || time >= first_failure)
        {
            return false;
        }

        // Serial polling stops at the deadline. Both observers run until join.
        let series = [
            (cpu, MAX_SAMPLE_GAP, 3, self.elapsed),
            (agent, MAX_AGENT_GAP, 2, self.elapsed),
            (probes, MAX_SAMPLE_GAP, 2, WINDOW),
        ];
        let mut start: f64 = 0.0;
        let mut end = WINDOW;
        for (times, gap, _, cutoff) in series {
            let Some(&last) = times.last() else {
                return false;
            };
            let limit = gap.as_secs_f64();
            if times[0] < 0.0
                || times.iter().any(|t| !t.is_finite())
                || times.windows(2).any(|w| w[1] <= w[0])
                || last > self.elapsed
                || cutoff - last > limit
            {
                return false;
            }
            // Late successes veto a stall. Late failures cannot extend its duration.
            let Some(&last_in_window) = times.iter().rev().find(|&&t| t <= WINDOW) else {
                return false;
            };
            if WINDOW - last_in_window > limit {
                return false;
            }
            // Only samples since the last gap describe continuous observation.
            let first = times
                .windows(2)
                .rfind(|pair| pair[1] - pair[0] > limit)
                .map_or(times[0], |pair| pair[1]);
            start = start.max(first);
            end = end.min(last_in_window);
        }
        // Require repeated observations spanning at least one serial timeout.
        end - start >= f64::from(PROBE_TIMEOUT)
            && series.iter().all(|(times, _, minimum, _)| {
                times.iter().filter(|&&t| t >= start && t <= end).count() >= *minimum
            })
    }

    pub fn verdict(&self) -> &'static str {
        if !self.elapsed.is_finite()
            || self.elapsed < 0.0
            || self.inflight != 1
            || self.samples == 0
            || self.agent_samples == 0
            || self.hits > self.samples
            || self.tail > self.hits
            || self.agent_alive > 1
            || (self.replies.recovery.is_some() && !self.replies.failed_probes.is_empty())
            || self
                .replies
                .failed_probes
                .windows(2)
                .any(|pair| pair[0] >= WINDOW)
            || (self.agent_alive == 1
                && self
                    .qga_status
                    .is_some_and(|status| status != GuestAgent::Responsive))
        {
            return "invalid";
        }
        match self.replies.recovery {
            None if self.elapsed < WINDOW => "incomplete",
            None if self.agent_alive == 1 => "channel-stall",
            None if self.qga_status == Some(GuestAgent::Responsive) => "worker-unconfirmed",
            None if self.qga_status == Some(GuestAgent::Unknown) => "observer-error",
            None if self.qga_status == Some(GuestAgent::Unavailable) && self.sustained_stall() => {
                "kernel-stall"
            }
            None => "unclassified-outage",
            Some(_) if self.agent_alive != 1 => "observer-error",
            Some(_) if self.handoff != 1 => "handoff-failed",
            Some(t) if t > TARGET => "late",
            Some(_) if self.hits > 0 => "transient",
            Some(_) => "clean",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_confirmation_requires_a_new_sequence() {
        let mut events = Recovery::default();
        for _ in 0..50 {
            events.observe(0.214, true);
        }
        assert!(events.recovery.is_none());
        events.observe(2.0, false);
        for _ in 0..51 {
            events.observe(5.1, true);
        }
        assert_eq!(events.first_reply, Some(0.214));
        assert_eq!(events.recovery, Some(5.1));
        assert_eq!(events.relapses, 1);
    }

    #[test]
    fn correlate_a_continuous_tail_after_an_earlier_probe_gap() {
        let mut event = Evidence {
            samples: 21,
            hits: 21,
            tail: 21,
            cpu_match_times: (160..=180).map(f64::from).collect(),
            agent_samples: 3,
            agent_outage_times: vec![160., 170., 180.],
            inflight: 1,
            elapsed: 181.,
            qga_status: Some(GuestAgent::Unavailable),
            replies: Recovery {
                failed_probes: std::iter::once(155.9)
                    .chain((160..=180).step_by(2).map(f64::from))
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(event.verdict(), "kernel-stall");
        event.replies.failed_probes.insert(0, 156.);
        assert_eq!(event.verdict(), "unclassified-outage");
        event.replies.failed_probes.remove(0);
        event.replies.failed_probes.push(181.);
        assert_eq!(event.verdict(), "invalid");
        event.replies.failed_probes.pop();
        event.replies.recovery = Some(1.);
        assert_eq!(event.verdict(), "invalid");
    }

    #[test]
    fn reject_stale_missing_or_inconsistent_terminal_observations() {
        let confirmed = || Evidence {
            samples: 3400,
            hits: 9,
            tail: 6,
            cpu_match_times: vec![175., 176., 177., 178., 179., 180.],
            agent_samples: 20,
            agent_outage_times: vec![175., 177., 179.],
            inflight: 1,
            elapsed: 181.,
            qga_status: Some(GuestAgent::Unavailable),
            replies: Recovery {
                failed_probes: vec![175., 177., 179., 181.],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(confirmed().verdict(), "kernel-stall");
        for invalid in [
            vec![],
            vec![179.],
            vec![175., 181.],
            vec![160., 162., 164.],
            vec![158., 178., 179.],
            vec![175., 178., 177.],
            vec![175., 175., 179.],
            vec![175., f64::NAN, 179.],
            vec![175., 177., 182.],
        ] {
            let mut evidence = confirmed();
            evidence.agent_outage_times = invalid;
            assert_eq!(evidence.verdict(), "unclassified-outage");
        }
        let mut evidence = confirmed();
        evidence.cpu_match_times = vec![172., 173., 174., 175., 179., 180.];
        assert_eq!(evidence.verdict(), "unclassified-outage");
        evidence = confirmed();
        evidence.replies.failed_probes.pop();
        assert_eq!(evidence.verdict(), "unclassified-outage");
        evidence = confirmed();
        evidence.replies.observe(179., true);
        assert_eq!(evidence.verdict(), "unclassified-outage");
        evidence = confirmed();
        evidence.elapsed = f64::NAN;
        assert_eq!(evidence.verdict(), "invalid");
    }

    #[test]
    fn distinguish_stalls_from_bad_observations() {
        let mut event = Evidence {
            samples: 1200,
            agent_samples: 10,
            agent_alive: 1,
            hits: 4,
            inflight: 1,
            handoff: 1,
            elapsed: 60.0,
            ..Default::default()
        };
        assert_eq!(event.verdict(), "incomplete");
        event.elapsed = 181.0;
        event.samples = 3600;
        event.agent_samples = 30;
        assert_eq!(event.verdict(), "channel-stall");
        event.agent_alive = 0;
        event.tail = 4;
        assert_eq!(event.verdict(), "unclassified-outage");
        event.qga_status = Some(GuestAgent::Responsive);
        assert_eq!(event.verdict(), "worker-unconfirmed");
        event.qga_status = Some(GuestAgent::Unknown);
        assert_eq!(event.verdict(), "observer-error");
        event.qga_status = Some(GuestAgent::Unavailable);
        assert_eq!(event.verdict(), "unclassified-outage");
        event.tail = 2;
        assert_eq!(event.verdict(), "unclassified-outage");
        event.tail = 5;
        assert_eq!(event.verdict(), "invalid");
        event.tail = 3;
        event.hits = 3601;
        assert_eq!(event.verdict(), "invalid");
        event.hits = 4;
        event.agent_alive = 1;
        assert_eq!(event.verdict(), "invalid");
        event.qga_status = Some(GuestAgent::Responsive);
        event.tail = 0;
        for index in 0..=PROBES {
            event.replies.observe(3.0 + index as f64 * 0.05, true);
        }
        assert_eq!(event.verdict(), "transient");
        event.handoff = 0;
        assert_eq!(event.verdict(), "handoff-failed");
        event.inflight = 0;
        assert_eq!(event.verdict(), "invalid");
    }
}
