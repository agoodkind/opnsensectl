use std::fmt;
use std::fs;
use std::fs::DirBuilder;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::snapshots::upgrade_timestamp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    Executing,
    Executed,
    ExecuteFailed,
    ExecuteHung,
    ValidatedPass,
    ValidatedPartial,
    ValidatedFail,
    RolledBack,
    RollbackFailed,
    Committed,
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = serde_json::to_value(self).map_err(|_| fmt::Error)?;
        f.write_str(value.as_str().ok_or(fmt::Error)?)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct State {
    pub vmid: String,
    pub deploy_id: String,
    pub target: String,
    pub snapshot: String,
    pub phase: Phase,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_check: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl State {
    pub(crate) fn require(&self, action: &str, allowed: &[Phase]) -> Result<()> {
        ensure!(
            allowed.contains(&self.phase),
            "Cannot {action} an upgrade in phase {}.",
            self.phase
        );
        Ok(())
    }
}

pub(crate) struct Store {
    pub root: PathBuf,
    pub vmid: u32,
}

impl Store {
    pub fn lock(&self) -> Result<File> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o750)
            .create(&self.root)
            .with_context(|| format!("Cannot create {}.", self.root.display()))?;
        let file = File::open(&self.root)?;
        file.try_lock()
            .with_context(|| format!("Cannot lock upgrade state for VM {}.", self.vmid))?;
        Ok(file)
    }

    pub fn path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    pub fn load(&self) -> Result<Option<State>> {
        let path = self.path();
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot read {}.", path.display()));
            }
        };
        let state: State = serde_json::from_slice(&data)
            .with_context(|| format!("Cannot parse {}.", path.display()))?;
        ensure!(
            state.vmid == self.vmid.to_string(),
            "The upgrade record identifies a different VM."
        );
        ensure!(
            !state.deploy_id.is_empty()
                && state
                    .deploy_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "The upgrade record contains an invalid deployment ID."
        );
        ensure!(
            upgrade_timestamp(&state.snapshot).is_some(),
            "The upgrade record lacks a valid recovery snapshot."
        );
        Ok(Some(state))
    }

    pub fn current(&self) -> Result<State> {
        self.load()?
            .context("Prepare an upgrade before running this phase.")
    }

    pub fn save(&self, state: &mut State, now: SystemTime) -> Result<()> {
        state.updated_at = now.into();
        write_json(&self.path(), state)
    }

    pub fn create_deployment(&self) -> Result<(String, PathBuf)> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| anyhow::anyhow!("Cannot generate a deployment ID. {error}"))?;
        let id = format!("{:032x}", u128::from_be_bytes(bytes));
        let dir = self.root.join(&id);
        DirBuilder::new().mode(0o750).create(&dir)?;
        Ok((id, dir))
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("Cannot read {}.", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("Cannot parse {}.", path.display()))
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write(path, &serde_json::to_vec_pretty(value)?)
}

pub(crate) fn write(path: &Path, content: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .context("The upgrade artifact requires a parent directory.")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(content)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("Cannot replace {}.", path.display()))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
