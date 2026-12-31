//! Check that stopping and starting OPNsense management replaces a single worker.
use crate::ownership::Owners;
use crate::process::CLI;
use crate::process::HELPER;
use crate::process::HOSTNAME;
use crate::process::guest;
use crate::process::host;
use crate::process::hostname_success;
use crate::process::output;
use crate::process::private_file;
use crate::services::Storage;
use crate::setup;
use crate::setup::Lab;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde_json::json;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

const SERVICE: &str = if cfg!(feature = "rust-services") {
    "transport_guest"
} else {
    "mwan_opnsense"
};
const READER: &str = if cfg!(feature = "rust-services") {
    "/usr/local/sbin/transport-guest"
} else {
    "/usr/local/sbin/mwan-opnsense.current"
};

trait Management {
    fn owners(&mut self) -> Result<Owners>;
    fn stop(&mut self) -> Result<()>;
    fn start(&mut self) -> Result<()>;
    fn confirm(&mut self) -> Result<()>;
}

fn running(ids: &Owners) -> Result<u32> {
    let supervisor = ids
        .supervisor
        .context("Missing management supervisor PID")?;
    let worker = ids.worker.context("Missing management worker PID")?;
    ensure!(
        ids.parent == Some(supervisor) && ids.manager.as_deref() == Some("/usr/sbin/daemon"),
        "A different process owns the supervisor PID"
    );
    ensure!(
        ids.executable.as_deref() == Some(READER)
            || (!cfg!(feature = "rust-services")
                && ids.executable.as_deref() == Some("/usr/local/sbin/mwan-opnsense")),
        "Unexpected management executable: {:?}",
        ids.executable
    );
    ensure!(
        ids.agent.len() == 1 && !ids.agent.contains(&worker),
        "Check the independent guest agent port"
    );
    ensure!(
        ids.management.len() == 1 && ids.management.contains(&worker),
        "Expected one supervised serial reader"
    );
    Ok(worker)
}

fn restart(service: &mut impl Management) -> Result<()> {
    let before = service.owners()?;
    let worker = running(&before)?;
    service.stop()?;
    let idle = service.owners()?;
    ensure!(
        idle.management.is_empty(),
        "A reader still owns the serial port after stop"
    );
    ensure!(
        idle.worker.is_none() && idle.supervisor.is_none(),
        "Service stop left stale process records"
    );
    ensure!(
        idle.device == before.device && idle.agent == before.agent,
        "Guest devices changed during shutdown"
    );
    service.start()?;
    service.confirm()?;
    let after = service.owners()?;
    ensure!(
        running(&after)? != worker,
        "Start did not replace the previous worker"
    );
    ensure!(
        before.agent == after.agent && before.device == after.device,
        "Guest devices changed during startup"
    );
    Ok(())
}

struct Router<'a> {
    lab: &'a Lab,
    version: String,
    log: File,
    start: Instant,
}

impl Router<'_> {
    fn record(&mut self, stage: &str, details: impl serde::Serialize) -> Result<()> {
        let elapsed = self.start.elapsed().as_secs_f64();
        writeln!(
            self.log,
            "{}",
            json!({"stage":stage,"elapsed":elapsed,"data":details})
        )?;
        Ok(())
    }
}

impl Management for Router<'_> {
    fn owners(&mut self) -> Result<Owners> {
        let ids: Owners = serde_json::from_str(&guest(&[HELPER, "owners"])?)?;
        self.record("ownership", &ids)?;
        Ok(ids)
    }

    fn stop(&mut self) -> Result<()> {
        self.record("stop requested", ())?;
        let status = guest(&["/usr/sbin/service", SERVICE, "stop"])?;
        self.record("stop returned", status)
    }

    fn start(&mut self) -> Result<()> {
        self.record("start requested", ())?;
        let status = guest(&["/usr/sbin/service", SERVICE, "start"])?;
        self.record("start returned", status)
    }

    fn confirm(&mut self) -> Result<()> {
        let start = Instant::now();
        loop {
            let reply = output(2, HOSTNAME)?;
            let ok = hostname_success(&reply, &self.lab.hostname);
            self.record("hostname", json!({"success":ok,"exit":reply.status.code()}))?;
            if ok {
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(60),
                "Serial commands did not recover within one minute"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let version = host(&[CLI, "daemon", "version"])?;
        ensure!(
            version == self.version,
            "A different daemon build answered after start"
        );
        self.record("version", version.trim())
    }
}

pub fn cycles(dir: &Path, count: usize) -> Result<()> {
    ensure!(count > 0, "Specify at least one stop and start");
    let lab = Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    setup::verify_inputs(dir)?;
    let version = host(&[CLI, "daemon", "version"])?;
    ensure!(!version.trim().is_empty(), "Missing guest version");
    fs::write(dir.join("version"), &version)?;
    for number in 1..=count {
        let log = private_file(&dir.join(format!("cycle-{number}.jsonl")))?;
        let mut router = Router {
            lab: &lab,
            version: version.clone(),
            log,
            start: Instant::now(),
        };
        if let Err(error) = restart(&mut router) {
            router.record("failure", format!("{error:#}"))?;
            return Err(error.context(format!("Stop and start {number}")));
        }
        router.record("complete", number)?;
        println!("Cycle {number} verified release of the serial port and one new worker.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::collections::VecDeque;
    #[derive(Default)]
    struct Simulated {
        observations: VecDeque<Owners>,
        stopped: bool,
        started: bool,
        confirmed: bool,
    }
    impl Management for Simulated {
        fn owners(&mut self) -> Result<Owners> {
            self.observations.pop_front().context("Unexpected check")
        }
        fn stop(&mut self) -> Result<()> {
            self.stopped = true;
            Ok(())
        }
        fn start(&mut self) -> Result<()> {
            self.started = true;
            Ok(())
        }
        fn confirm(&mut self) -> Result<()> {
            self.confirmed = true;
            Ok(())
        }
    }

    fn observed(worker: Option<u32>) -> Owners {
        let supervisor = worker.map(|pid| pid + 10);
        Owners {
            device: "test".into(),
            management: worker.into_iter().collect(),
            agent: BTreeSet::from([2]),
            worker,
            supervisor,
            parent: supervisor,
            executable: worker.map(|_| READER.into()),
            manager: worker.map(|_| "/usr/sbin/daemon".into()),
        }
    }

    #[test]
    fn reject_unrelated_process_before_stop() {
        let mut wrong = observed(Some(3));
        wrong.manager = Some("unrelated".into());
        let mut service = Simulated {
            observations: [wrong].into(),
            ..Simulated::default()
        };
        assert!(restart(&mut service).is_err());
        assert!(!service.stopped);
    }

    #[test]
    fn never_start_over_an_abandoned_reader() {
        let mut idle = observed(None);
        idle.management.insert(3);
        let mut service = Simulated {
            observations: [observed(Some(3)), idle].into(),
            ..Simulated::default()
        };
        assert!(restart(&mut service).is_err());
        assert!(service.stopped && !service.started);
    }

    #[test]
    fn confirm_new_reader_and_original_agent() -> Result<()> {
        let mut service = Simulated {
            observations: [observed(Some(3)), observed(None), observed(Some(4))].into(),
            ..Simulated::default()
        };
        restart(&mut service)?;
        assert!(service.stopped && service.started && service.confirmed);
        Ok(())
    }
}
