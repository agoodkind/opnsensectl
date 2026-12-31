use serde::Deserialize;
use serde::Serialize;

pub const PROBES: usize = 50;
pub const TARGET: f64 = 5.0;
pub const WINDOW: f64 = 180.0;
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

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Evidence {
    pub inflight: u8,
    pub elapsed: f64,
    pub handoff: u8,
    pub agent_alive: u8,
    pub agent_samples: usize,
    pub samples: usize,
    pub hits: usize,
    pub tail: usize,
    #[serde(flatten)]
    pub replies: Recovery,
}

impl Evidence {
    pub fn verdict(&self) -> &'static str {
        if self.inflight != 1 || self.samples == 0 || self.agent_samples == 0 {
            return "invalid";
        }
        match self.replies.recovery {
            None if self.elapsed < WINDOW => "incomplete",
            None if self.agent_alive == 1 => "channel-stall",
            None if self.tail >= 3 => "kernel-stall",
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
    fn distinguish_stalls_from_bad_observations() {
        let mut event = Evidence {
            samples: 50,
            agent_samples: 3,
            agent_alive: 1,
            hits: 2,
            inflight: 1,
            handoff: 1,
            elapsed: 60.0,
            ..Default::default()
        };
        assert_eq!(event.verdict(), "incomplete");
        event.elapsed = 181.0;
        assert_eq!(event.verdict(), "channel-stall");
        event.agent_alive = 0;
        event.tail = 4;
        assert_eq!(event.verdict(), "kernel-stall");
        event.agent_alive = 1;
        event.tail = 0;
        event.replies.recovery = Some(3.0);
        assert_eq!(event.verdict(), "transient");
        event.handoff = 0;
        assert_eq!(event.verdict(), "handoff-failed");
        event.inflight = 0;
        assert_eq!(event.verdict(), "invalid");
    }
}
