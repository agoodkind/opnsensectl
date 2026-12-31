use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;

use crate::Machine;

#[derive(Default)]
pub(super) struct Config {
    pub lock: Option<String>,
    pub agent: bool,
    network: BTreeMap<String, String>,
    passthrough: BTreeMap<String, String>,
}

impl Config {
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(
            !raw.trim().is_empty(),
            "Proxmox returned an empty VM configuration."
        );
        let mut config = Self::default();
        for line in raw.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            let indexed = |prefix: &str| {
                key.strip_prefix(prefix)
                    .is_some_and(|index| index.parse::<u32>().is_ok())
            };
            match key {
                "lock" => config.lock = Some(value.to_owned()),
                "agent" => {
                    config.agent = value
                        .split(',')
                        .any(|value| matches!(value, "1" | "enabled=1"))
                }
                _ if indexed("net") => {
                    let device = value
                        .split(',')
                        .next()
                        .context("The network device lacks its model and MAC address.")?;
                    ensure!(
                        config
                            .network
                            .insert(key.to_owned(), device.to_ascii_lowercase())
                            .is_none(),
                        "Proxmox repeated {key}."
                    );
                }
                _ if indexed("hostpci") => {
                    let pci = value
                        .split(',')
                        .next()
                        .context("The PCI device lacks a bus address.")?;
                    config.passthrough.insert(key.to_owned(), pci.to_owned());
                }
                _ => {}
            }
        }
        Ok(config)
    }

    pub fn machine(self) -> Result<Machine> {
        self.machine_from(Path::new("/sys/bus/pci/devices"))
    }

    fn machine_from(self, devices: &Path) -> Result<Machine> {
        let mut pci_network = BTreeMap::new();
        for (key, value) in self.passthrough {
            let host = value.strip_prefix("host=").unwrap_or(&value);
            for address in host.split(';') {
                ensure!(
                    address.contains(':')
                        && address
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.')),
                    "Cannot identify a physical PCI address for {key}."
                );
                let full = if address.matches(':').count() == 1 {
                    format!("0000:{address}")
                } else {
                    address.to_owned()
                };
                let mut found = false;
                for entry in fs::read_dir(devices)? {
                    let entry = entry?;
                    let function = entry.file_name();
                    let Some(function) = function.to_str() else {
                        continue;
                    };
                    if function != full
                        && !function
                            .strip_prefix(&full)
                            .is_some_and(|s| s.starts_with('.'))
                    {
                        continue;
                    }
                    found = true;
                    let read = |file| {
                        fs::read_to_string(entry.path().join(file))
                            .map(|text| text.trim().to_ascii_lowercase())
                    };
                    if read("class")?.starts_with("0x02") {
                        let ids = format!("{}:{}", read("vendor")?, read("device")?);
                        pci_network.insert(format!("{key}/{function}"), ids);
                    }
                }
                ensure!(found, "Proxmox cannot identify PCI device {key} at {full}.");
            }
        }
        Ok(Machine {
            network: self.network,
            pci_network,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g30_read_proxmox_virtual_and_passed_through_devices() -> Result<()> {
        let devices = tempfile::tempdir()?;
        for (slot, class) in [("0000:01:00.0", "0x020000"), ("0000:01:00.1", "0x030000")] {
            let path = devices.path().join(slot);
            fs::create_dir(&path)?;
            fs::write(path.join("class"), class)?;
            if class == "0x020000" {
                fs::write(path.join("vendor"), "0x8086\n")?;
                fs::write(path.join("device"), "0x1521\n")?;
            }
        }
        let config =
            Config::parse("net0: virtio=00:11:22:33:44:55,bridge=vmbr0\nhostpci0: 01:00,pcie=1")?;
        let machine = config.machine_from(devices.path())?;
        assert_eq!(machine.network["net0"], "virtio=00:11:22:33:44:55");
        assert_eq!(machine.pci_network.len(), 1);
        assert_eq!(
            machine.pci_network["hostpci0/0000:01:00.0"],
            "0x8086:0x1521"
        );
        let missing = Config::parse("hostpci0: 01:01")?;
        assert!(missing.machine_from(devices.path()).is_err());
        Ok(())
    }
}
