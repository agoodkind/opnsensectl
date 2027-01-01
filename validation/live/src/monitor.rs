//! Sample OPNsense virtual CPUs through the independent QEMU monitor.
use crate::trial::MAX_SAMPLE_GAP as MAX_GAP;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::ops::Range;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const QMP: &str = "/run/qemu-server/162.qmp";
const SAMPLE_PERIOD: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct Symbols {
    poll: Range<u64>,
    delay: Range<u64>,
}

fn symbol(text: &str, name: &str) -> Result<Range<u64>> {
    let mut rows = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| fields.last() == Some(&name));
    let row = rows
        .next()
        .with_context(|| format!("Missing kernel symbol {name}"))?;
    ensure!(rows.next().is_none(), "Ambiguous kernel symbol {name}");
    ensure!(
        row.len() == 4 && matches!(row[2], "T" | "t") && row[0].len() == 16,
        "Invalid symbol {name}"
    );
    let start = u64::from_str_radix(row[0], 16)?;
    let size = u64::from_str_radix(row[1], 16)?;
    ensure!(size > 0, "Missing size for {name}");
    Ok(start..start.checked_add(size).context("Invalid symbol range")?)
}

fn register<'a>(line: &'a str, field: &str) -> Result<&'a str> {
    line.split_whitespace()
        .find_map(|value| value.strip_prefix(field))
        .with_context(|| format!("Missing {field} in a CPU sample"))
}

type Cpu<'a> = (&'a str, &'a str, &'a str);

impl Symbols {
    pub fn parse(text: &str) -> Result<Self> {
        let poll = symbol(text, "virtqueue_poll")?;
        let delay = symbol(text, "lock_delay")?;
        ensure!(
            poll.end <= delay.start || delay.end <= poll.start,
            "Kernel functions overlap"
        );
        Ok(Self { poll, delay })
    }

    fn inspect<'a>(&self, trace: &'a str) -> Result<(bool, Vec<Cpu<'a>>)> {
        let mut cpus = Vec::new();
        let (mut polling, mut waiting) = (false, false);
        for line in trace.lines().filter(|line| line.contains("RIP=")) {
            let address = register(line, "RIP=")?;
            let level = register(line, "CPL=")?;
            let halted = register(line, "HLT=")?;
            ensure!(
                address.len() == 16
                    && matches!(halted, "0" | "1")
                    && matches!(level, "0" | "1" | "2" | "3"),
                "Malformed register sample"
            );
            let pc = u64::from_str_radix(address, 16)?;
            cpus.push((address, level, halted));
            if level == "0" && halted == "0" {
                polling |= self.poll.contains(&pc);
                waiting |= self.delay.contains(&pc);
            }
        }
        ensure!(cpus.len() == 2, "Expected two virtual CPU samples");
        Ok((polling && waiting, cpus))
    }
}

struct Monitor(BufReader<UnixStream>);

impl Monitor {
    fn connect() -> Result<Self> {
        let stream = UnixStream::connect(QMP).context("Connect to VM 162 through QMP")?;
        stream.set_read_timeout(Some(MAX_GAP))?;
        stream.set_write_timeout(Some(MAX_GAP))?;
        let mut socket = Self(BufReader::new(stream));
        ensure!(
            socket.response()?.get("QMP").is_some(),
            "Missing QMP greeting"
        );
        socket.request(json!({"execute":"qmp_capabilities"}))?;
        let kvm = socket.request(json!({"execute":"query-kvm"}))?;
        ensure!(
            kvm["enabled"] == true,
            "Enable hardware acceleration for VM 162"
        );
        Ok(socket)
    }

    fn response(&mut self) -> Result<Value> {
        let start = Instant::now();
        loop {
            ensure!(start.elapsed() < MAX_GAP, "QMP reply timed out");
            let mut line = String::new();
            ensure!(self.0.read_line(&mut line)? > 0, "QMP disconnected");
            let reply: Value = serde_json::from_str(&line)?;
            if let Some(error) = reply.get("error") {
                bail!("QMP rejected request: {}", error["desc"]);
            }
            if reply.get("event").is_none() {
                return Ok(reply);
            }
        }
    }

    fn request(&mut self, request: Value) -> Result<Value> {
        writeln!(self.0.get_mut(), "{request}")?;
        self.response()?
            .get_mut("return")
            .map(Value::take)
            .context("Missing monitor response")
    }
}

pub fn timestamp() -> Result<f64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64())
}

struct Trace {
    socket: Monitor,
    symbols: Symbols,
    log: File,
    samples: Vec<(Instant, bool)>,
    saved: bool,
}

impl Trace {
    fn sample(&mut self, dir: &Path) -> Result<()> {
        let reply = self.socket.request(json!({
            "execute":"human-monitor-command","arguments":{"command-line":"info registers -a"}
        }))?;
        let now = Instant::now();
        if let Some((previous, _)) = self.samples.last() {
            ensure!(
                now.duration_since(*previous) <= MAX_GAP,
                "CPU sampling gap exceeded three seconds"
            );
        }
        let raw = reply.as_str().context("Expected monitor register output")?;
        let (hit, cpus) = self.symbols.inspect(raw)?;
        writeln!(self.log, "{}", json!([timestamp()?, u8::from(hit), cpus]))?;
        if hit && !self.saved {
            fs::write(dir.join("first-match"), raw)?;
            self.saved = true;
        }
        self.samples.push((now, hit));
        Ok(())
    }
}

#[derive(Default)]
pub struct Counts {
    pub samples: usize,
    pub hits: usize,
    pub tail: usize,
    pub(crate) cpu_match_times: Vec<f64>,
}

impl Counts {
    fn since(start: Instant, samples: impl IntoIterator<Item = (Instant, bool)>) -> Self {
        let mut counts = Self::default();
        for (time, hit) in samples {
            if time < start {
                continue;
            }
            counts.samples += 1;
            counts.hits += usize::from(hit);
            crate::trial::observe_run(
                &mut counts.cpu_match_times,
                (time - start).as_secs_f64(),
                hit,
            );
            counts.tail = counts.cpu_match_times.len();
        }
        counts
    }
}

pub struct Sampler {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<Result<Trace>>>,
}

impl Sampler {
    pub fn start(dir: &Path, symbols: Symbols) -> Result<Self> {
        let mut trace = Trace {
            socket: Monitor::connect()?,
            symbols,
            log: File::create_new(dir.join("registers.jsonl"))?,
            samples: Vec::new(),
            saved: false,
        };
        trace.sample(dir)?;
        let (stop, rx) = mpsc::channel();
        let dir = dir.to_owned();
        let worker = thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(SAMPLE_PERIOD) {
                trace.sample(&dir)?;
            }
            Ok(trace)
        });
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    fn join(&mut self) -> Result<Trace> {
        let worker = self.worker.take().context("Monitor already stopped")?;
        // A monitor error closes the receiver before join reports its cause.
        let _ = self.stop.send(());
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Monitor thread panicked"))?
    }

    pub fn check(&mut self) -> Result<()> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.join()?;
            bail!("Monitor stopped before interruption");
        }
        Ok(())
    }

    pub fn finish(mut self, start: Instant) -> Result<Counts> {
        let trace = self.join()?;
        Ok(Counts::since(start, trace.samples))
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        if self.worker.is_some()
            && let Err(error) = self.join()
        {
            eprintln!("Monitor stopped while closing trial: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trial::Evidence;
    use crate::trial::GuestAgent;
    use crate::trial::WINDOW;

    #[test]
    fn require_a_final_run_of_cpu_matches_and_an_independent_agent_outage() -> Result<()> {
        let symbols = Symbols::parse(
            "ffffffff81001000 10 T virtqueue_poll\nffffffff82001000 20 T lock_delay",
        )?;
        let trace = "RIP=ffffffff8100100f CPL=0 HLT=0\nRIP=ffffffff82001001 CPL=0 HLT=0";
        let matching = symbols.inspect(trace)?.0;
        let other = symbols.inspect(&trace.replacen("CPL=0", "CPL=3", 1))?.0;
        let start = Instant::now();
        let end = start + Duration::from_secs_f64(WINDOW);
        let mut samples = vec![(start - SAMPLE_PERIOD, matching)];
        let mut time = start + SAMPLE_PERIOD;
        while time <= end {
            samples.push((
                time,
                if time == start + SAMPLE_PERIOD || end - time < 3 * SAMPLE_PERIOD {
                    matching
                } else {
                    other
                },
            ));
            time += SAMPLE_PERIOD;
        }
        let counts = Counts::since(start, samples);
        assert_eq!((counts.samples, counts.hits, counts.tail), (3600, 4, 3));
        let mut evidence = Evidence {
            samples: counts.samples,
            hits: counts.hits,
            tail: counts.tail,
            cpu_match_times: counts.cpu_match_times,
            agent_samples: 30,
            inflight: 1,
            elapsed: WINDOW,
            qga_status: Some(GuestAgent::Unavailable),
            ..Evidence::default()
        };
        assert_eq!(evidence.verdict(), "unclassified-outage");
        evidence.qga_status = Some(GuestAgent::Responsive);
        assert_eq!(evidence.verdict(), "worker-unconfirmed");
        Ok(())
    }

    #[test]
    fn require_joint_cpu_agent_and_serial_evidence_through_the_deadline() -> Result<()> {
        use crate::experiment::probe_recovery;
        use crate::trial::observe_run;
        let start = Instant::now();
        let counts = Counts::since(
            start,
            (0..=120).map(|i| (start + Duration::from_secs(174) + SAMPLE_PERIOD * i, true)),
        );
        let mut probes = [174, 176, 178, 180].into_iter();
        let replies = probe_recovery(|_| Ok((Duration::from_secs(probes.next().unwrap()), false)))?;
        let mut evidence = Evidence {
            samples: counts.samples,
            hits: counts.hits,
            tail: counts.tail,
            cpu_match_times: counts.cpu_match_times,
            agent_samples: 4,
            agent_outage_times: vec![174., 176., 178., 180.],
            inflight: 1,
            elapsed: WINDOW,
            qga_status: Some(GuestAgent::Unavailable),
            replies,
            ..Evidence::default()
        };
        assert_eq!(evidence.verdict(), "kernel-stall");

        observe_run(&mut evidence.agent_outage_times, 180.1, false);
        observe_run(&mut evidence.agent_outage_times, 180.2, true);
        evidence.elapsed = 180.2;
        assert_eq!(evidence.verdict(), "unclassified-outage");

        evidence.agent_outage_times = vec![174., 176., 178., 180.];
        evidence.cpu_match_times.retain(|&at| at >= 179.9);
        evidence.tail = evidence.cpu_match_times.len();
        assert_eq!(evidence.tail, 3);
        assert_eq!(evidence.verdict(), "unclassified-outage");
        Ok(())
    }

    #[test]
    fn require_running_kernel_code_on_distinct_cpus() -> Result<()> {
        let symbols = Symbols::parse(
            "ffffffff81001000 10 T virtqueue_poll\nffffffff82001000 20 T lock_delay",
        )?;
        let trace = "RIP=ffffffff8100100f CPL=0 HLT=0\nRIP=ffffffff82001001 CPL=0 HLT=0";
        assert!(symbols.inspect(trace)?.0);
        assert!(!symbols.inspect(&trace.replace("100f", "1010"))?.0);
        assert!(!symbols.inspect(&trace.replacen("HLT=0", "HLT=1", 1))?.0);
        assert!(!symbols.inspect(&trace.replacen("CPL=0", "CPL=3", 1))?.0);
        assert!(symbols.inspect("RIP=ffffffff81001001 CPL=0 HLT=0").is_err());
        Ok(())
    }
}
