//! Count serial reads and writes in FreeBSD syscall traces without recording payloads.
use crate::ownership;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Serialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::BufRead;
use std::io::BufReader;
use std::process::Command;
use std::process::Stdio;

pub fn descriptor() -> Result<()> {
    let owners = ownership::snapshot()?;
    let worker = owners.worker.context("Missing serial transport worker")?;
    ensure!(
        owners.management.len() == 1 && owners.management.contains(&worker),
        "Expected a single supervised owner of the management port"
    );
    let output = Command::new("/usr/bin/procstat")
        .args(["-f", &worker.to_string()])
        .output()?;
    ensure!(
        output.status.success(),
        "procstat returned {}",
        output.status
    );
    let listing = std::str::from_utf8(&output.stdout)?;
    let path = owners
        .device
        .to_str()
        .context("Invalid serial device path")?;
    let rows = listing
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields.last() == Some(&path)).then_some(fields)
        })
        .collect::<Vec<_>>();
    let [row] = rows.as_slice() else {
        anyhow::bail!("Expected one descriptor for {path}");
    };
    let fd: u32 = row.get(2).context("Missing descriptor column")?.parse()?;
    println!("{}", json!({"device": path, "pid": worker, "fd": fd}));
    Ok(())
}

#[derive(Default, Serialize)]
struct Counts {
    reads: u64,
    read_bytes: u64,
    writes: u64,
    written_bytes: u64,
}

pub fn count(trace: &str, process: u32, fd: u32) -> Result<()> {
    let mut decoder = Command::new("/usr/bin/kdump")
        .args([
            "-H",
            "-d",
            "-t",
            "c",
            "-p",
            &process.to_string(),
            "-f",
            trace,
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let output = decoder
        .stdout
        .take()
        .context("Missing trace decoder output")?;
    let result = count_calls(BufReader::new(output), fd);
    let status = decoder.wait()?;
    ensure!(status.success(), "kdump returned {status}");
    println!("{}", serde_json::to_string(&result?)?);
    Ok(())
}

fn count_calls(reader: impl BufRead, fd: u32) -> Result<Counts> {
    let mut totals = Counts::default();
    let mut pending = HashMap::<u32, bool>::new();
    for line in reader.lines() {
        let line = line?;
        let mut fields = line.split_whitespace();
        let [
            Some(_pid),
            Some(thread),
            Some(_command),
            Some(event),
            Some(call),
        ] = [
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ]
        else {
            continue;
        };
        let thread: u32 = thread.parse()?;
        match event {
            "CALL" => {
                pending.remove(&thread);
                if let Some((method, arguments)) = call.split_once('(')
                    && matches!(method, "read" | "write")
                    && arguments
                        .split(',')
                        .next()
                        .and_then(|word| word.parse().ok())
                        == Some(fd)
                {
                    pending.insert(thread, method == "read");
                }
            }
            "RET" => {
                let Some(read) = pending.remove(&thread) else {
                    continue;
                };
                if (read && call != "read") || (!read && call != "write") {
                    continue;
                }
                let bytes = fields
                    .next()
                    .and_then(|word| word.split('/').next())
                    .and_then(|word| word.parse::<u64>().ok());
                if let Some(bytes) = bytes.filter(|bytes| *bytes > 0) {
                    if read {
                        totals.reads += 1;
                        totals.read_bytes += bytes;
                    } else {
                        totals.writes += 1;
                        totals.written_bytes += bytes;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(totals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_only_completed_io_on_the_serial_descriptor() -> Result<()> {
        let sample = b"12 31 worker CALL read(4,1000,8192)\n\
            12 32 worker CALL read(10,8000,8192)\n\
            12 31 worker RET read 19/0x13\n\
            12 32 worker RET read 34/0x22\n\
            12 31 worker CALL write(10,1000,80)\n\
            12 31 worker RET write -1 errno 35 Resource temporarily unavailable\n\
            12 31 worker CALL write(10,1000,80)\n\
            12 31 worker RET write 72/0x48\n";
        let totals = count_calls(sample.as_slice(), 10)?;
        assert_eq!(
            (
                totals.reads,
                totals.read_bytes,
                totals.writes,
                totals.written_bytes
            ),
            (1, 34, 1, 72)
        );
        Ok(())
    }
}
