//! Select a verified worker executable with one durable deployment record.
#[cfg(feature = "vm-validation")]
mod barrier;
mod files;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;

pub use files::Releases;
pub use files::file_digest;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Verified,
    Pending,
    Trying,
    Blocked,
}

impl Health {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Pending => "pending",
            Self::Trying => "trying",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub active: String,
    pub previous: Option<String>,
    pub health: Health,
    pub deployed_at: u64,
}

/// Keep deployment state locked while selecting, verifying and publishing a worker.
trait Repository {
    fn read(&self) -> Result<Option<Record>>;
    fn write(&self, record: &Record) -> Result<()>;
    fn verify(&self, digest: &str) -> Result<PathBuf>;
    fn install(&self, path: &Path, expected: &str) -> Result<()>;
}

fn current(repo: &impl Repository) -> Result<Record> {
    repo.read()?
        .context("Install an opnsensed worker before starting supervision")
}

fn publish(repo: &impl Repository, record: Record) -> Result<Record> {
    repo.write(&record)
        .context("Persist the worker selection and health")?;
    Ok(record)
}

fn check_activation(old: &Record) -> Result<()> {
    ensure!(
        matches!(old.health, Health::Verified | Health::Blocked),
        "Confirm or revert the pending worker before activating another release"
    );
    Ok(())
}

fn activate(repo: &impl Repository, source: &Path, expected: &str, now: u64) -> Result<Record> {
    let prior = repo.read()?;
    if let Some(ref old) = prior {
        if old.active == expected && old.health == Health::Verified {
            repo.verify(expected)?;
            return Ok(old.clone());
        }
        check_activation(old)?;
        if old.health == Health::Verified {
            repo.verify(&old.active)?;
        }
    }
    repo.install(source, expected)?;
    repo.verify(expected)?;
    let previous = prior
        .filter(|r| r.health == Health::Verified)
        .map(|r| r.active);
    publish(
        repo,
        Record {
            active: expected.to_owned(),
            previous,
            health: Health::Pending,
            deployed_at: now,
        },
    )
}

fn revert(repo: &impl Repository, old: Record, now: u64) -> Result<Record> {
    let target = old
        .previous
        .context("Cannot revert without a verified previous release")?;
    repo.verify(&target)?;
    let previous = (old.health == Health::Verified).then_some(old.active);
    publish(
        repo,
        Record {
            active: target,
            previous,
            health: Health::Verified,
            deployed_at: now,
        },
    )
}

fn select(repo: &impl Repository, now: u64) -> Result<(Record, PathBuf)> {
    let mut record = current(repo)?;
    match record.health {
        Health::Blocked => bail!(
            "Worker {} failed verification. Install a verified release",
            record.active
        ),
        Health::Trying => {
            // A supervisor recorded the first attempt before starting this worker.
            // Another start before confirmation means the candidate failed.
            let previous = record
                .previous
                .as_deref()
                .context("Missing previous worker")
                .and_then(|hash| repo.verify(hash));
            if let Err(error) = previous {
                record.health = Health::Blocked;
                publish(repo, record)?;
                return Err(error.context("Cannot recover the worker. Install a verified release"));
            }
            record = revert(repo, record, now)?;
        }
        Health::Pending | Health::Verified => {}
    }
    let path = match repo.verify(&record.active) {
        Ok(path) => path,
        Err(error) if record.previous.is_some() => {
            eprintln!(
                "Worker failed integrity verification. Restoring previous release. {error:#}"
            );
            record.health = Health::Trying;
            record = revert(repo, record, now)?;
            repo.verify(&record.active)?
        }
        Err(error) => {
            record.health = Health::Blocked;
            publish(repo, record)?;
            return Err(error.context("Cannot start the worker. Install a verified release"));
        }
    };
    if record.health == Health::Pending {
        record.health = Health::Trying;
        record = publish(repo, record)?;
    }
    Ok((record, path))
}

fn confirm(repo: &impl Repository, running: &str, expected: &str) -> Result<Record> {
    let mut record = current(repo)?;
    ensure!(
        record.active == running && running == expected,
        "Confirmation requires the selected worker to be running"
    );
    ensure!(
        matches!(record.health, Health::Trying | Health::Verified),
        "Start the pending worker before confirming it"
    );
    repo.verify(running)?;
    if record.health == Health::Verified {
        return Ok(record);
    }
    record.health = Health::Verified;
    publish(repo, record)
}

#[cfg(test)]
mod tests;
