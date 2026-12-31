//! Let the VM 162 trial runner interrupt a release change under the deployment lock.
use crate::transfer::atomic_write;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde_json::json;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

const STATE: &str = "/tmp/oss162-validation/deployment/state";
const RELEASES: &str = "/tmp/oss162-validation/deployment/releases";
const LIMIT: Duration = Duration::from_secs(45);

pub(super) fn pause(state: &Path, binaries: &Path, when: &str, operation: &str) -> Result<()> {
    if state != Path::new(STATE) || binaries != Path::new(RELEASES) {
        return Ok(());
    }
    ensure!(
        state.canonicalize()? == state && binaries.canonicalize()? == binaries,
        "Use real directories for the deployment trial"
    );
    let boundary = format!("{when} {operation}");
    if !claim(state, &boundary)? {
        return Ok(());
    }
    let deadline = Instant::now() + LIMIT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        std::thread::park_timeout(remaining);
    }
    fs::rename(state.join("reached.json"), state.join("expired.json"))?;
    bail!("VM 162 did not interrupt deployment at {boundary} within {LIMIT:?}")
}

fn claim(state: &Path, boundary: &str) -> Result<bool> {
    let arm = state.join("arm");
    let file = match super::files::regular(&arm) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= 64,
        "Invalid deployment trial marker"
    );
    let mut requested = String::new();
    file.take(65).read_to_string(&mut requested)?;
    let requested = requested.trim();
    ensure!(
        matches!(
            requested.split_once(' '),
            Some((
                "before" | "after",
                "install" | "pending" | "trying" | "verified"
            ))
        ),
        "Unknown deployment trial boundary"
    );
    if requested != boundary {
        return Ok(false);
    }
    let report = state.join("reached.json");
    ensure!(
        !report.try_exists()?,
        "Collect the previous deployment trial report before arming another trial"
    );
    let reached = json!({"boundary":boundary, "pid":std::process::id()});
    fs::remove_file(arm).context("Consume the deployment trial marker")?;
    atomic_write(&report, &serde_json::to_vec(&reached)?, 0o600)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consume_only_the_requested_boundary_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path();
        let arm = state.join("arm");
        fs::write(&arm, "after install\n")?;
        pause(state, &state.join("releases"), "after", "install")?;
        assert!(arm.exists());
        assert!(!claim(state, "before install")?);
        assert!(claim(state, "after install")?);
        assert!(!claim(state, "after install")?);
        let report = fs::read(state.join("reached.json"))?;
        let actual: serde_json::Value = serde_json::from_slice(&report)?;
        assert_eq!(
            actual,
            json!({"boundary":"after install", "pid":std::process::id()})
        );
        fs::write(&arm, "after verified")?;
        assert!(claim(state, "after verified").is_err());
        assert!(arm.exists());
        Ok(())
    }
}
