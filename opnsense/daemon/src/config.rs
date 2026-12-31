use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::deployment::Releases;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub socket: PathBuf,
    pub control: PathBuf,
    pub executable: PathBuf,
    pub releases_dir: PathBuf,
    pub state_dir: PathBuf,
    pub transfer_dir: PathBuf,
    pub configuration: PathBuf,
    pub backup_dir: PathBuf,
    pub read_roots: Vec<PathBuf>,
    pub write_roots: Vec<PathBuf>,
    pub transfer_timeout_ms: u64,
    pub verification_timeout_ms: u64,
    pub shutdown_timeout_ms: u64,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
        let config: Self =
            toml::from_str(&text).with_context(|| format!("Parse {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let mut paths = BTreeSet::new();
        for path in [
            &self.socket,
            &self.control,
            &self.executable,
            &self.releases_dir,
            &self.state_dir,
            &self.transfer_dir,
            &self.configuration,
            &self.backup_dir,
        ] {
            ensure!(
                path.is_absolute()
                    && path.file_name().is_some()
                    && !path.components().any(|p| p == Component::ParentDir),
                "Set an absolute path without parent references for {}",
                path.display()
            );
            ensure!(
                paths.insert(path),
                "Duplicate service path {}",
                path.display()
            );
        }
        for root in self.read_roots.iter().chain(&self.write_roots) {
            ensure!(
                root.is_absolute() && !root.components().any(|p| p == Component::ParentDir),
                "Set absolute transfer roots without parent references"
            );
        }
        for delay in [
            self.transfer_timeout_ms,
            self.verification_timeout_ms,
            self.shutdown_timeout_ms,
        ] {
            ensure!(
                (1..=3_600_000).contains(&delay),
                "Set service timeouts between 1 and 3600000 milliseconds"
            );
        }
        Ok(())
    }

    pub fn releases(&self) -> Result<Releases> {
        Releases::new(self.state_dir.clone(), self.releases_dir.clone())
    }

    pub fn stall_limit(&self) -> Duration {
        Duration::from_millis(self.transfer_timeout_ms)
    }

    pub fn shutdown_limit(&self) -> Duration {
        Duration::from_millis(self.shutdown_timeout_ms)
    }
}
