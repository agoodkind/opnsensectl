use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;

#[derive(Debug, Clone)]
pub struct Options {
    pub(crate) vmid: u32,
    pub(crate) state_dir: PathBuf,
    pub(crate) ping_target_ipv4: Ipv4Addr,
    pub(crate) ping_target_ipv6: Ipv6Addr,
    pub egress_interface: Option<String>,
    pub target: String,
    pub exec_timeout: Duration,
    pub upgrade_timeout: Duration,
    pub post_rollback_wait: Duration,
    pub gc_older_than: Duration,
    pub dry_run_execute: bool,
    pub dry_run_gc: bool,
    pub use_boot_environment: bool,
    pub accept_partial: bool,
    pub keep_snapshot: bool,
    pub reset_confirm: bool,
}

impl Options {
    pub fn new(
        vmid: u32,
        state_dir: PathBuf,
        ping_target_ipv4: &str,
        ping_target_ipv6: &str,
    ) -> Result<Self> {
        ensure!(
            (100..=999_999_999).contains(&vmid),
            "Set vmid to a Proxmox VM ID between 100 and 999999999."
        );
        ensure!(
            state_dir.is_absolute(),
            "Set state_dir to an absolute directory path."
        );
        Ok(Self {
            vmid,
            state_dir,
            ping_target_ipv4: ping_target_ipv4
                .parse()
                .context("Set ping_target_ipv4 to an IPv4 address.")?,
            ping_target_ipv6: ping_target_ipv6
                .parse()
                .context("Set ping_target_ipv6 to an IPv6 address.")?,
            egress_interface: None,
            target: String::new(),
            exec_timeout: Duration::from_secs(3600),
            upgrade_timeout: Duration::from_secs(1800),
            post_rollback_wait: Duration::from_secs(300),
            gc_older_than: Duration::from_secs(7 * 24 * 3600),
            dry_run_execute: false,
            dry_run_gc: false,
            use_boot_environment: false,
            accept_partial: false,
            keep_snapshot: false,
            reset_confirm: false,
        })
    }

    pub fn validate(&self) -> Result<()> {
        for (key, value) in [
            ("exec_timeout", self.exec_timeout),
            ("upgrade_timeout", self.upgrade_timeout),
            ("post_rollback_wait", self.post_rollback_wait),
            ("gc_older_than", self.gc_older_than),
        ] {
            ensure!(!value.is_zero(), "Set {key} to a positive duration.");
        }
        if let Some(interface) = &self.egress_interface {
            ensure!(
                interface.starts_with(|c: char| c.is_ascii_alphabetic())
                    && interface
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
                "Set egress_interface to an OPNsense interface name."
            );
        }
        if !self.target.is_empty() {
            let valid = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            let (version, revision) = self
                .target
                .split_once('_')
                .map_or((self.target.as_str(), None), |(v, r)| (v, Some(r)));
            ensure!(
                version.contains('.')
                    && version.split('.').all(valid)
                    && revision.is_none_or(valid),
                "Set target to an OPNsense release such as 26.7."
            );
        }
        Ok(())
    }
}
