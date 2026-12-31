use std::collections::BTreeMap;
use std::future::pending;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use tempfile::TempDir;

use crate::*;

mod execution;
mod recovery;
mod validation;

const INITIAL: &str = "26.7.3_8";
const HOTFIX: &str = "26.7.3_11";
const SETS: &str = "26.7.3";
const NEW_SETS: &str = "26.7.4";
const UPGRADE: &str = "/usr/local/sbin/opnsense-update";
const BOOT: &str = "/sbin/sysctl";
const SHUTDOWN: &str = "/sbin/shutdown";
const INTERFACES: &str =
    "vtnet0: flags=1\n\tether 00:00:00:00:00:01\nvtnet1: flags=1\n\tether 00:00:00:00:00:02\n";
const EXTRA: &str = "vtnet2: flags=1\n\tether 00:00:00:00:00:03\n";
const BASELINE: &str = "pre-upgrade-26x-1700000000";
const VMID: u32 = 162;

struct FakeClock;

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }
}

#[derive(Default)]
struct Router {
    commands: Vec<(String, Vec<String>, Duration)>,
    core: String,
    desired: String,
    base: String,
    kernel: String,
    available_sets: String,
    staged: String,
    major: bool,
    reboot: bool,
    new_boot: bool,
    delayed_shutdown: usize,
    clock_steps: usize,
    stale_component: &'static str,
    fail: &'static str,
    hang: &'static str,
    long_upgrade: bool,
    always_reboot: bool,
    extra: bool,
    extra_after_update: bool,
    reconnects: usize,
    offline: usize,
    probes: usize,
    target_interface: Option<&'static str>,
}

impl Router {
    fn calls(&self, command: &str, args: &[&str]) -> usize {
        self.commands
            .iter()
            .filter(|(name, argv, _)| name == command && argv == args)
            .count()
    }

    fn boot_id(&mut self) -> String {
        if self.reboot && self.delayed_shutdown > 0 {
            self.delayed_shutdown -= 1;
            self.clock_steps += 1;
        } else if self.reboot && !self.new_boot {
            self.new_boot = true;
            if self.major && self.stale_component != "core" {
                self.core.clone_from(&self.staged);
            }
            if !self.staged.is_empty() {
                if self.stale_component != "base" {
                    self.base.clone_from(&self.staged);
                }
                if self.stale_component != "kernel" {
                    self.kernel.clone_from(&self.staged);
                }
            }
        }
        format!(
            "Format: Length:16 Dump:0x{:032x}",
            u8::from(self.new_boot) + 1
        )
    }
}

impl Guest for Router {
    async fn exec(&mut self, command: &str, args: &[&str], limit: Duration) -> Result<Output> {
        assert!(command.starts_with('/'));
        self.commands.push((
            command.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
            limit,
        ));
        if self.hang == command {
            return pending().await;
        }
        if self.fail == command {
            bail!("The simulated guest command failed.");
        }
        let mut status = 0;
        let output = match (command, args) {
            ("/bin/cat", ["/conf/config.xml"]) => "<opnsense><interfaces/></opnsense>\n".to_owned(),
            ("/usr/local/sbin/opnsense-version", ["-n"]) => "opnsense".to_owned(),
            ("/usr/local/sbin/opnsense-version", []) => self.core.clone(),
            ("/usr/local/sbin/pkg", ["query", "%v", "opnsense"]) => self.core.clone(),
            ("/usr/local/sbin/pkg", ["query", "%n-%v"]) => format!("opnsense-{}", self.core),
            ("/usr/local/sbin/pkg", ["update"]) => String::new(),
            ("/usr/local/sbin/pkg", ["rquery", "%v", "opnsense"]) => self.desired.clone(),
            ("/usr/local/sbin/pkg", ["rquery", "%v", "opnsense-update"]) => {
                format!("{}_1", self.available_sets)
            }
            ("/usr/local/sbin/pkg", ["version", "-t", left, right]) => {
                if left == right {
                    "=".to_owned()
                } else {
                    "<".to_owned()
                }
            }
            (UPGRADE, ["-vb"]) => self.base.clone(),
            (UPGRADE, ["-vk"]) => self.kernel.clone(),
            (UPGRADE, ["-v"]) if self.stale_component == "base" => self.base.clone(),
            (UPGRADE, ["-v"]) => self.available_sets.clone(),
            (UPGRADE, ["-u", "-r", release]) => {
                self.major = true;
                self.staged = (*release).to_owned();
                String::new()
            }
            (UPGRADE, ["-p", "-t", "opnsense"]) => {
                if self.long_upgrade {
                    tokio::time::advance(Duration::from_secs(301)).await;
                }
                if self.stale_component != "core" {
                    self.core.clone_from(&self.desired);
                }
                String::new()
            }
            (UPGRADE, ["-bk", "-c"]) => {
                status = i32::from(
                    self.base == self.available_sets && self.kernel == self.available_sets,
                );
                String::new()
            }
            (UPGRADE, ["-bk"]) => {
                self.staged.clone_from(&self.available_sets);
                String::new()
            }
            ("/usr/local/sbin/pluginctl", ["-g", "system.firmware.reboot"]) => {
                u8::from(self.always_reboot).to_string()
            }
            ("/usr/local/etc/rc.restart_webgui", []) => String::new(),
            ("/sbin/ifconfig", ["-av"])
                if self.extra || (self.extra_after_update && !self.staged.is_empty()) =>
            {
                format!("{INTERFACES}{EXTRA}")
            }
            ("/sbin/ifconfig", ["-av"]) => INTERFACES.to_owned(),
            ("/usr/bin/netstat", ["-rn", "-f", "inet" | "inet6"]) => "routes".to_owned(),
            ("/usr/local/bin/vtysh", ["-c", "show bgp summary json"]) => "{}".to_owned(),
            ("/sbin/bectl", ["create", _]) => String::new(),
            (BOOT, ["-nx", "kern.boot_id"]) => self.boot_id(),
            (SHUTDOWN, ["-r", "+0"]) => {
                self.reboot = true;
                String::new()
            }
            ("/usr/bin/true", []) => {
                assert!(self.reconnects > 0);
                self.probes += 1;
                String::new()
            }
            ("/sbin/route", ["-n", "get", "-inet" | "-inet6", destination]) => {
                let interface = if *destination == "default" {
                    "vtnet1"
                } else {
                    self.target_interface.unwrap_or("vtnet1")
                };
                format!("  interface: {interface}\n")
            }
            ("/sbin/ping" | "/sbin/ping6", ["-n", "-c", "1", "-t", "5", target]) => {
                let check = if target.contains(':') {
                    "egress_ipv6"
                } else {
                    "egress_ipv4"
                };
                status = i32::from(self.fail == check);
                String::new()
            }
            ("/bin/hostname", []) => "router".to_owned(),
            _ => panic!("Unexpected serial command {command} {args:?}"),
        };
        Ok(Output {
            exit_code: status,
            stdout: output.into_bytes(),
            ..Output::default()
        })
    }

    async fn reconnect(&mut self) -> Result<()> {
        self.reconnects += 1;
        if self.offline > 0 {
            self.offline -= 1;
            bail!("The serial service is starting.");
        }
        Ok(())
    }

    async fn version(&mut self) -> Result<String> {
        if self.hang == "version" {
            return pending().await;
        }
        ensure!(
            self.fail != "version",
            "opnsensed could not report its version."
        );
        Ok("test daemon".to_owned())
    }
}

fn snapshot(name: &str, parent: Option<&str>) -> Snapshot {
    Snapshot {
        name: name.to_owned(),
        parent: parent.map(str::to_owned),
        vmstate: Some(0),
    }
}

#[derive(Default)]
struct Hypervisor {
    devices: BTreeMap<String, String>,
    tree: Vec<Snapshot>,
    actions: Vec<String>,
    fail: &'static str,
    running: bool,
}

impl Hypervisor {
    fn record(&mut self, vmid: u32, action: &str) -> Result<()> {
        assert_eq!(vmid, VMID);
        self.actions.push(action.to_owned());
        ensure!(
            self.fail != action,
            "The simulated {action} operation failed."
        );
        Ok(())
    }
}

impl Host for Hypervisor {
    async fn machine(&mut self, vmid: u32) -> Result<Machine> {
        self.record(vmid, "config")?;
        Ok(Machine {
            network: self.devices.clone(),
            pci_network: BTreeMap::new(),
        })
    }

    async fn snapshots(&mut self, vmid: u32) -> Result<Vec<Snapshot>> {
        self.record(vmid, "list")?;
        Ok(self.tree.clone())
    }

    async fn snapshot(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.record(vmid, "snapshot")?;
        let current = self.tree.iter_mut().find(|s| s.name == "current").unwrap();
        let previous = current.parent.replace(name.to_owned());
        self.tree.push(snapshot(name, previous.as_deref()));
        Ok(())
    }

    async fn delete(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.record(vmid, &format!("delete {name}"))?;
        let index = self.tree.iter().position(|s| s.name == name).unwrap();
        let removed = self.tree.remove(index);
        for child in &mut self.tree {
            if child.parent.as_deref() == Some(name) {
                child.parent.clone_from(&removed.parent);
            }
        }
        Ok(())
    }

    async fn rollback(&mut self, vmid: u32, name: &str) -> Result<()> {
        self.record(vmid, &format!("rollback {name}"))?;
        self.running = false;
        Ok(())
    }

    async fn running(&mut self, vmid: u32) -> Result<bool> {
        self.record(vmid, "running")?;
        Ok(self.running)
    }

    async fn start(&mut self, vmid: u32) -> Result<()> {
        self.record(vmid, "start")?;
        self.running = true;
        Ok(())
    }
}

#[derive(Default)]
struct Alerts(Vec<(&'static str, Level, bool)>);

impl Observer for Alerts {
    fn event(&mut self, event: &Event) {
        assert_eq!(event.vmid, VMID.to_string());
        assert!(!event.message.is_empty());
    }

    async fn notify(&mut self, event: &Event) -> Result<()> {
        self.0.push((event.kind, event.level, event.resolve));
        Ok(())
    }
}

type TestEngine = Engine<Router, Hypervisor, Alerts, FakeClock>;

fn setup() -> Result<(TempDir, TestEngine)> {
    let temp = tempfile::tempdir()?;
    let options = Options::new(VMID, temp.path().to_path_buf(), "192.0.2.1", "2001:db8::1")?;
    let router = Router {
        core: INITIAL.to_owned(),
        desired: HOTFIX.to_owned(),
        base: SETS.to_owned(),
        kernel: SETS.to_owned(),
        available_sets: SETS.to_owned(),
        ..Router::default()
    };
    let host = Hypervisor {
        devices: BTreeMap::from([
            ("net0".to_owned(), "virtio=00:00:00:00:00:01".to_owned()),
            ("net1".to_owned(), "virtio=00:00:00:00:00:02".to_owned()),
        ]),
        tree: vec![snapshot("current", None)],
        running: true,
        ..Hypervisor::default()
    };
    Ok((
        temp,
        Engine::new(options, router, host, Alerts::default(), FakeClock)?,
    ))
}
