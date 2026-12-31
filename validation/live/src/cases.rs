//! Exercise byte preservation and configuration operations on the isolated VM.
use crate::process::CLI;
use crate::process::CONFIG;
use crate::process::guest;
use crate::process::run;
use crate::process::run_with_input;
use crate::services::Storage;
use crate::setup;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::fs;
use std::path::Path;

const VERSION: &[&str] = &[CLI, "daemon", "version"];
const GUEST_SHA256: &str = "/sbin/sha256";
const CONFIG_SIZE: usize = 99_750;
const STDIN_SIZE: usize = 219 * 1024;

fn setup_case(dir: &Path) -> Result<setup::Lab> {
    let lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    Ok(lab)
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub fn boundaries(dir: &Path) -> Result<()> {
    let _lab = setup_case(dir)?;
    let original = dir.join("payload");
    let round_trip = dir.join("received");
    let id = std::process::id();
    let target = format!("/tmp/oss162-case-{id}");
    let mut sizes = Vec::new();
    for center in [8192, 16384, 23040, 65536] {
        for size in [center - 1, center, center + 1] {
            let data = (0_u8..=255).cycle().take(size).collect::<Vec<_>>();
            fs::write(&original, &data)?;
            let result = run(
                25,
                &[
                    CLI,
                    "file",
                    "push",
                    original.to_str().context("Upload path")?,
                    &target,
                ],
            )?;
            ensure!(
                result.contains(&format!("bytes_written={size} ")),
                "Wrong guest receipt for {size} bytes"
            );
            let guest_hash = guest(&[GUEST_SHA256, "-q", &target])?;
            ensure!(
                guest_hash.trim() == digest(&data),
                "Guest digest differs after {size} bytes"
            );
            run(
                25,
                &[
                    CLI,
                    "file",
                    "pull",
                    &target,
                    round_trip.to_str().context("Download path")?,
                ],
            )?;
            ensure!(
                fs::read(&round_trip)? == data,
                "Round trip differs after {size} bytes"
            );
            sizes.push(size);
        }
    }
    guest(&["/bin/rm", &target])?;
    println!("{}", json!({"bytes_verified_in_both_directions": sizes}));
    Ok(())
}

fn write_config(file: &Path) -> Result<()> {
    run(
        25,
        &[
            CLI,
            "config",
            "write",
            file.to_str().context("Local configuration XML path")?,
        ],
    )?;
    Ok(())
}

pub fn configuration(dir: &Path, baseline: &Path) -> Result<()> {
    let _lab = setup_case(dir)?;
    let original = fs::read(baseline)?;
    let prior = run(25, CONFIG)?;
    ensure!(
        prior.contains(&digest(&original)),
        "Supply a copy of the current router configuration"
    );
    let candidate = dir.join("candidate.xml");
    let data = padded_xml(&original, CONFIG_SIZE)?;
    fs::write(&candidate, &data)?;
    let result =
        write_config(&candidate).and_then(|()| exercise_configuration(dir, &original, &data));
    write_config(baseline).context("Restore the original OPNsense configuration")?;
    ensure!(
        run(25, CONFIG)? == prior,
        "Restored router configuration does not match the original"
    );
    result
}

fn padded_xml(original: &[u8], size: usize) -> Result<Vec<u8>> {
    const OPEN: &[u8] = b"\n<!--";
    const CLOSE: &[u8] = b"-->\n";
    let padding = size
        .checked_sub(original.len() + OPEN.len() + CLOSE.len())
        .context("The configuration is too large for the requested fixture")?;
    let mut data = Vec::with_capacity(size);
    data.extend_from_slice(original);
    data.extend_from_slice(OPEN);
    data.resize(data.len() + padding, b'x');
    data.extend_from_slice(CLOSE);
    Ok(data)
}

fn exercise_configuration(dir: &Path, original: &[u8], candidate: &[u8]) -> Result<()> {
    let sha = digest(candidate);
    let expected = format!("config_bytes={CONFIG_SIZE} sha256={sha}");
    ensure!(
        run(25, CONFIG)?.trim() == expected,
        "Unexpected configuration reply"
    );
    let identity = run(10, VERSION)?;
    for _ in 0..50 {
        ensure!(
            run(25, CONFIG)?.trim() == expected,
            "Configuration changed during sequential reads"
        );
    }
    guest(&["/usr/sbin/service", "opnsensed", "stop"])?;
    let stopped = crate::process::output(4, VERSION)?;
    let restart = guest(&["/usr/sbin/service", "opnsensed", "start"]);
    restart?;
    ensure!(
        !stopped.status.success(),
        "Daemon still answered after the deliberate stop"
    );
    ensure!(
        run(25, VERSION)? == identity,
        "The restarted daemon did not report the original identity"
    );

    let xml = padded_xml(original, STDIN_SIZE)?;
    let source = dir.join("stdin.xml");
    fs::write(&source, &xml)?;
    let sha = digest(&xml);
    let response = run_with_input(25, &[CLI, "exec", "--stdin", GUEST_SHA256, "-q"], &source)?;
    ensure!(
        response.starts_with("exit_code=0 ") && response.contains(&sha),
        "Command input did not match the XML digest"
    );
    let target = format!("/tmp/oss162-configuration-{}.xml", std::process::id());
    let receipt = run(
        25,
        &[
            CLI,
            "file",
            "push",
            source.to_str().context("XML path")?,
            &target,
        ],
    )?;
    ensure!(
        receipt.contains(&sha),
        "Upload did not match the XML digest"
    );
    ensure!(
        guest(&[GUEST_SHA256, "-q", &target])?.trim() == sha,
        "Guest file differs from the command input"
    );
    guest(&["/bin/rm", &target])?;
    ensure!(
        run(10, VERSION)? == identity,
        "Follow-up identity did not match"
    );
    println!(
        "{}",
        json!({"config_bytes": CONFIG_SIZE, "sequential_config_reads": 50,
        "service_stopped_and_started": true, "identical_xml_via_stdin_and_upload_bytes": STDIN_SIZE})
    );
    Ok(())
}

pub fn cancel_command(dir: &Path, helper: &str) -> Result<()> {
    use crate::process::CONFIG_PATH;
    use crate::process::Client;
    use crate::process::output;
    use serde::Deserialize;
    use std::time::Duration;
    use std::time::Instant;

    #[derive(Deserialize)]
    struct Group {
        parent: u32,
        child: u32,
    }

    let _lab = setup_case(dir)?;
    ensure!(
        helper.starts_with("/tmp/oss162-validation/"),
        "Supply a guest test helper from the experiment directory"
    );
    let data = dir.join("unread-input");
    let bytes = 1024 * 1024;
    fs::write(&data, vec![b'x'; bytes])?;
    let marker = format!("/tmp/oss162-command-{}.json", std::process::id());
    let identity = run(10, VERSION)?;
    let mut invocation = Client::start_with_input(
        &[CLI, "exec", "--stdin", helper, "blocked-command", &marker],
        &dir.join("command.log"),
        Path::new(CONFIG_PATH),
        Some(&data),
    )?;
    let start = Instant::now();
    let group: Group = loop {
        match guest(&["/bin/cat", &marker]) {
            Ok(value) => break serde_json::from_str(&value)?,
            Err(error) if format!("{error:#}").contains("No such file or directory") => {
                ensure!(
                    invocation.poll()?.is_none() && start.elapsed() < Duration::from_secs(8),
                    "The guest command did not report both process IDs"
                );
            }
            Err(error) => return Err(error),
        }
    };
    let parent = group.parent.to_string();
    let child = group.child.to_string();
    let members = || guest(&[helper, "command-members", &parent, &child]);
    let active = members()?;
    ensure!(
        active.lines().count() == 2
            && active
                .lines()
                .all(|line| line.split_whitespace().nth(1) == Some(&parent)),
        "Expected the blocked command and child to share a process group"
    );
    ensure!(
        invocation.poll()?.is_none(),
        "The client finished before cancellation"
    );
    let cancelled = invocation.cancel()?;
    ensure!(
        !cancelled.success(),
        "The cancelled command returned success"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !members()?.trim().is_empty() {
        ensure!(
            Instant::now() < deadline,
            "A command process survived client cancellation"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    guest(&["/bin/rm", &marker])?;
    let missing = output(10, &[CLI, "exec", "/tmp/oss162-no-such-command"])?;
    ensure!(
        !missing.status.success()
            && String::from_utf8_lossy(&missing.stderr)
                .contains("Start /tmp/oss162-no-such-command"),
        "The guest did not identify the failed process launch"
    );
    ensure!(
        run(10, VERSION)? == identity,
        "The guest changed identity after the command errors"
    );
    println!(
        "{}",
        json!({"unread_stdin_bytes": bytes,
        "termination_resistant_descendant_reaped": true,
        "command_handler_error_reported": true, "follow_up_identity_matches": true})
    );
    Ok(())
}
