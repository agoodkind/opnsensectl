//! Execute commands on the disposable Proxmox host and its guest agent.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use std::fs::File;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;

pub const CONFIG_PATH: &str = if cfg!(feature = "rust-services") {
    "/etc/opnsensectl/162.toml"
} else {
    "/etc/opnsensectl/config.toml"
};
pub const CLI: &str = "/usr/local/bin/opnsensectl";
pub const HOSTNAME: &[&str] = &[CLI, "exec", "/bin/hostname"];
pub const CONFIG: &[&str] = &[CLI, "config", "read"];
pub const HELPER: &str = "/tmp/oss162-validation/serial-guest";
pub const AGENT: &[&str] = &[
    "qm",
    "guest",
    "exec",
    "162",
    "--timeout",
    "4",
    "--",
    "/usr/bin/pgrep",
    "-F",
    if cfg!(feature = "rust-services") {
        "/var/run/opnsensed.child.pid"
    } else {
        "/var/run/mwan_opnsense.child.pid"
    },
];

pub fn private_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Create {}", path.display()))
}

fn timed(seconds: u32, argv: &[&str]) -> Command {
    let mut command = Command::new("timeout");
    command
        .env("OPNSENSECTL_CONFIG", CONFIG_PATH)
        .args(["--kill-after=2", &seconds.to_string()])
        .args(argv)
        .stdin(Stdio::null());
    command
}

pub fn output(seconds: u32, argv: &[&str]) -> Result<Output> {
    timed(seconds, argv)
        .output()
        .with_context(|| format!("Run {}", argv[0]))
}

pub fn run(seconds: u32, argv: &[&str]) -> Result<String> {
    require_success(argv, output(seconds, argv)?)
}

pub fn run_with_input(seconds: u32, argv: &[&str], input: &Path) -> Result<String> {
    let result = timed(seconds, argv)
        .stdin(File::open(input)?)
        .output()
        .with_context(|| format!("Run {}", argv[0]))?;
    require_success(argv, result)
}

fn require_success(argv: &[&str], out: Output) -> Result<String> {
    ensure!(
        out.status.success(),
        "{} returned {}: {}",
        argv[0],
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?)
}

pub fn host(argv: &[&str]) -> Result<String> {
    run(10, argv)
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Response {
    exited: u8,
    exitcode: Option<i32>,
    out_data: Option<String>,
    out_truncated: Option<u8>,
    err_data: Option<String>,
}

pub fn decode_reply(raw: &[u8]) -> Result<String> {
    let reply: Response = serde_json::from_slice(raw)?;
    ensure!(
        reply.exited == 1 && reply.exitcode == Some(0),
        "Guest command failed: {:?}",
        reply.err_data
    );
    ensure!(
        reply.out_truncated.is_none_or(|n| n == 0),
        "Guest agent truncated output"
    );
    Ok(reply.out_data.unwrap_or_default())
}

pub(crate) fn guest_reply(args: &[&str]) -> Result<String> {
    let mut request = vec!["qm", "guest", "exec", "162", "--timeout", "20", "--"];
    request.extend_from_slice(args);
    run(25, &request)
}

pub fn guest(args: &[&str]) -> Result<String> {
    let response = guest_reply(args)?;
    decode_reply(response.as_bytes()).with_context(|| format!("Run {} in VM 162", args[0]))
}

pub fn hostname_success(out: &Output, expected: &str) -> bool {
    if !out.status.success() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&out.stdout) else {
        return false;
    };
    let Some((status, stdout)) = text.split_once("\n---stdout---\n") else {
        return false;
    };
    let mut fields = status.split_whitespace();
    fields.next() == Some("exit_code=0")
        && fields.next().is_some_and(|s| s.starts_with("duration_ms="))
        && fields.next() == Some("timed_out=false")
        && fields.next().is_none()
        && !expected.is_empty()
        && stdout.trim() == expected
}

pub struct Client {
    child: Child,
    status: Option<ExitStatus>,
}

impl Client {
    pub fn start(command: &[&str], log: &Path, config: &Path) -> Result<Self> {
        Self::start_with_input(command, log, config, None)
    }

    pub fn start_with_input(
        command: &[&str],
        log: &Path,
        config: &Path,
        input: Option<&Path>,
    ) -> Result<Self> {
        let file = private_file(log)?;
        let mut supervisor = timed(300, command);
        if let Some(input) = input {
            supervisor.stdin(File::open(input)?);
        }
        let child = supervisor
            .env("OPNSENSECTL_CONFIG", config)
            .stdout(file.try_clone()?)
            .stderr(file)
            .spawn()
            .context("Start workload")?;
        Ok(Self {
            child,
            status: None,
        })
    }

    pub fn poll(&mut self) -> Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    pub fn cancel(&mut self) -> Result<ExitStatus> {
        if let Some(status) = self.poll()? {
            return Ok(status);
        }
        // GNU timeout forwards TERM to its client before reaping it.
        let signal = Command::new("/bin/kill")
            .args(["-TERM", "--", &self.child.id().to_string()])
            .status()?;
        ensure!(
            signal.success(),
            "Cannot stop workload supervisor: {signal}"
        );
        self.finish()
    }

    pub fn finish(&mut self) -> Result<ExitStatus> {
        let status = self.child.wait()?;
        self.status = Some(status);
        Ok(status)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.status.is_some() {
            return;
        }
        // GNU timeout forwards TERM to its client before reaping it.
        let result = Command::new("/bin/kill")
            .args(["-TERM", "--", &self.child.id().to_string()])
            .status();
        if !matches!(result,Ok(status) if status.success()) {
            eprintln!("Failed to stop workload supervisor: {result:?}");
        }
        if let Err(error) = self.child.wait() {
            eprintln!("Failed to reap workload supervisor: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_multiline_agent_replies_report_equal_upload_progress() -> Result<()> {
        let data = serde_json::json!({
            "bytes": 20_480_000,
            "transfer_id": null,
            "committed_offset": null,
        });
        for output in [
            serde_json::to_string(&data)?,
            serde_json::to_string_pretty(&data)?,
        ] {
            let reply = serde_json::json!({
                "exitcode":0, "exited":1, "out-data":output, "out-truncated":0,
            });
            for raw in [
                serde_json::to_vec(&reply)?,
                serde_json::to_vec_pretty(&reply)?,
            ] {
                let decoded = decode_reply(&raw)?;
                let upload: crate::guest::Upload = serde_json::from_str(&decoded)?;
                assert_eq!(upload.bytes, 20_480_000);
            }
        }
        Ok(())
    }

    #[test]
    fn ignore_output_from_failed_or_truncated_guest_measurements() -> Result<()> {
        let success = br#"{"exited":1,"exitcode":0,"out-data":"67890\n"}"#;
        assert_eq!(decode_reply(success)?.trim(), "67890");
        assert!(decode_reply(br#"{"exited":1,"exitcode":1,"out-data":"1"}"#).is_err());
        assert!(
            decode_reply(br#"{"exited":1,"exitcode":0,"out-truncated":1,"out-data":"1"}"#).is_err()
        );
        assert!(decode_reply(br#"{"exited":0}"#).is_err());
        Ok(())
    }
}
