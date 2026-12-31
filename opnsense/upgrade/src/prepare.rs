use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use chrono::DateTime;
use chrono::Utc;
use serde::Serialize;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use crate::Clock;
use crate::Engine;
use crate::Guest;
use crate::Host;
use crate::Level;
use crate::Observer;
use crate::Phase;
use crate::State;
use crate::engine::Commands;
use crate::engine::PREPARE;
use crate::firmware::Firmware;
use crate::firmware::VERSION;
use crate::hardware::Hardware;
use crate::snapshots::PREFIX;
use crate::snapshots::Tree;
use crate::state::write;
use crate::state::write_json;

#[derive(Serialize)]
struct Metadata<'a> {
    deploy_id: &'a str,
    vmid: &'a str,
    target: &'a str,
    snapshot: &'a str,
    started_at: DateTime<Utc>,
    use_boot_environment: bool,
    dry_run_execute: bool,
    diagnostics: BTreeMap<&'static str, String>,
}

impl<G: Guest, H: Host, O: Observer, C: Clock> Engine<G, H, O, C> {
    pub(crate) async fn prepare_phase(&mut self) -> Result<State> {
        let result = self.prepare_inner().await;
        let (level, message) = match &result {
            Ok(state) => (
                Level::Info,
                format!("Proxmox created recovery snapshot {}.", state.snapshot),
            ),
            Err(error) => (
                Level::Error,
                format!("Upgrade preparation failed. {error:#}"),
            ),
        };
        self.emit(PREPARE, level, message, false).await;
        result
    }

    async fn prepare_inner(&mut self) -> Result<State> {
        if let Some(previous) = self.store.load()? {
            previous.require("prepare", &[Phase::Committed, Phase::Prepared])?;
        }

        let vmid = self.options.vmid;
        let now = self.clock.now();
        let mut commands = Commands {
            guest: &mut self.guest,
            limit: self.options.exec_timeout,
            log: None,
        };
        let (hardware, interfaces) =
            Hardware::capture(vmid, &mut self.host, &mut commands, None).await?;
        let xml = commands
            .output("/bin/cat", &["/conf/config.xml"])
            .await
            .context("Cannot capture config.xml.")?;
        let document = roxmltree::Document::parse(std::str::from_utf8(&xml)?)
            .context("OPNsense returned invalid XML in config.xml.")?;
        ensure!(
            document.root_element().has_tag_name("opnsense"),
            "config.xml does not contain an opnsense root element."
        );
        let firmware = Firmware::read(&mut commands)
            .await
            .context("Cannot capture the installed firmware.")?;

        let tree = Tree::new(self.host.snapshots(vmid).await?)?;
        let mut timestamp = now.duration_since(UNIX_EPOCH)?.as_secs();
        while tree.contains(&format!("{PREFIX}{timestamp}")) {
            timestamp = timestamp
                .checked_add(1)
                .context("Cannot allocate a snapshot name.")?;
        }
        let snapshot = format!("{PREFIX}{timestamp}");
        let (deploy_id, dir) = self.store.create_deployment()?;
        write(&dir.join("config.xml.pre"), &xml)?;
        let digest = format!("{:x}  config.xml.pre\n", Sha256::digest(&xml));
        write(&dir.join("config.xml.pre.sha256"), digest.as_bytes())?;
        write_json(&dir.join("firmware.pre.json"), &firmware)?;
        write_json(&dir.join("hardware.json"), &hardware)?;

        self.host
            .snapshot(vmid, &snapshot)
            .await
            .with_context(|| format!("Cannot create recovery snapshot {snapshot}."))?;
        Tree::new(self.host.snapshots(vmid).await?)?.require_baseline(&snapshot)?;
        let mut state = State {
            vmid: vmid.to_string(),
            deploy_id,
            target: self.options.target.clone(),
            snapshot,
            phase: Phase::Prepared,
            updated_at: now.into(),
            failing_check: Vec::new(),
            error: None,
        };
        self.store.save(&mut state, self.clock.now())?;
        let mut metadata = Metadata {
            vmid: &state.vmid,
            deploy_id: &state.deploy_id,
            target: &state.target,
            snapshot: &state.snapshot,
            started_at: now.into(),
            use_boot_environment: self.options.use_boot_environment,
            dry_run_execute: self.options.dry_run_execute,
            diagnostics: BTreeMap::new(),
        };
        metadata.capture(&mut commands, &dir, &interfaces).await;
        write_json(&dir.join("metadata.json"), &metadata)?;
        Ok(state)
    }
}

impl Metadata<'_> {
    fn record<T>(&mut self, label: &'static str, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.diagnostics.insert(label, format!("{error:#}"));
                None
            }
        }
    }

    async fn capture<G: Guest>(
        &mut self,
        commands: &mut Commands<'_, G>,
        dir: &Path,
        interfaces: &str,
    ) {
        let version = self.record("version", commands.value(VERSION, &[]).await);
        if let Some(text) = version {
            self.record("version", write(&dir.join("version.txt"), text.as_bytes()));
        }
        let mut routes = json!({"ifconfig_av": interfaces});
        for (family, key) in [("inet", "netstat_rn_inet"), ("inet6", "netstat_rn_inet6")] {
            let response = commands
                .value("/usr/bin/netstat", &["-rn", "-f", family])
                .await;
            if let Some(text) = self.record(key, response) {
                routes[key] = json!(text);
            } else {
                routes[format!("{key}_err")] = json!(self.diagnostics[key]);
            }
        }
        self.record(
            "interfaces",
            write_json(&dir.join("interfaces.json"), &routes),
        );
        let bgp = commands
            .value("/usr/local/bin/vtysh", &["-c", "show bgp summary json"])
            .await;
        let status = match self.record("bgp_status", bgp) {
            Some(raw) => json!({"captured": true, "raw": raw}),
            None => json!({"captured": false, "reason": self.diagnostics["bgp_status"]}),
        };
        self.record(
            "bgp_status",
            write_json(&dir.join("bgp_status.json"), &status),
        );
        if self.use_boot_environment && !self.dry_run_execute {
            let name = format!("pre-mwan152-{}", self.started_at.timestamp());
            let result = commands.output("/sbin/bectl", &["create", &name]).await;
            let (file, body) = match self.record("bectl", result) {
                Some(_) => ("bectl.ok", name),
                None => ("bectl.err", self.diagnostics["bectl"].clone()),
            };
            self.record("bectl", write(&dir.join(file), body.as_bytes()));
        }
    }
}
