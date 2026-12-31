use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;

use crate::Guest;
use crate::Host;
use crate::engine::Commands;

#[derive(Debug)]
pub struct HardwareMismatch(pub String);

impl fmt::Display for HardwareMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Cannot verify the router's network hardware. {}", self.0)
    }
}

impl std::error::Error for HardwareMismatch {}

#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    /// Each Proxmox net device specifies a model and MAC address.
    pub network: BTreeMap<String, String>,
    /// Each PCI network function specifies a vendor and device ID.
    pub pci_network: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hardware {
    machine: Machine,
    interfaces: BTreeMap<String, String>,
}

impl Hardware {
    pub async fn capture<G: Guest, H: Host>(
        vmid: u32,
        host: &mut H,
        commands: &mut Commands<'_, G>,
        baseline: Option<&Self>,
    ) -> Result<(Self, String)> {
        let machine = host.machine(vmid).await?;
        let listing = commands.value("/sbin/ifconfig", &["-av"]).await?;
        let pci = if machine.pci_network.is_empty() {
            String::new()
        } else {
            commands.value("/usr/sbin/pciconf", &["-l"]).await?
        };
        let hardware = Self::verify(machine, &listing, &pci)
            .map_err(|error| HardwareMismatch(format!("{error:#}")))?;
        if let Some(previous) = baseline
            && &hardware != previous
        {
            return Err(HardwareMismatch(format!(
                "Preparation recorded {previous:?}. OPNsense now reports {hardware:?}."
            ))
            .into());
        }
        Ok((hardware, listing))
    }

    fn verify(machine: Machine, listing: &str, pci: &str) -> Result<Self> {
        let interfaces = parse_interfaces(listing)?;
        let mut unmatched = interfaces.clone();
        for (device, declaration) in &machine.network {
            let (_, address) = declaration
                .split_once('=')
                .with_context(|| format!("{device} lacks a MAC address."))?;
            let guest = unmatched
                .iter()
                .find(|(_, mac)| mac.eq_ignore_ascii_case(address))
                .map(|(name, _)| name.clone())
                .with_context(|| {
                    format!("OPNsense does not report {device} with MAC address {address}.")
                })?;
            unmatched.remove(&guest);
        }

        let mut pci_devices = machine.pci_network.clone();
        for (name, mac) in unmatched {
            let ids = pci_identity(pci, &name).with_context(|| format!(
                "OPNsense reports extra interface {name} with MAC address {mac}. Check Proxmox network devices and PCI passthrough."
            ))?;
            let key = pci_devices
                .iter()
                .find(|(_, identity)| **identity == ids)
                .map(|(key, _)| key.clone())
                .with_context(|| {
                    format!("OPNsense reports undeclared PCI interface {name} ({ids}).")
                })?;
            pci_devices.remove(&key);
        }
        ensure!(
            pci_devices.is_empty(),
            "OPNsense does not list PCI network devices {pci_devices:?}."
        );
        Ok(Self {
            machine,
            interfaces,
        })
    }
}

fn parse_interfaces(listing: &str) -> Result<BTreeMap<String, String>> {
    let mut interfaces = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut current = None;
    for line in listing.lines() {
        if !line.starts_with(char::is_whitespace) {
            current = line.split_once(':').map(|(name, _)| name);
        }
        let Some(name) = current else {
            continue;
        };
        let mut fields = line.split_whitespace();
        let Some(label @ ("ether" | "hwaddr")) = fields.next() else {
            continue;
        };
        let driver = name.trim_end_matches(|c: char| c.is_ascii_digit());
        // FreeBSD gives logical interfaces link addresses from their physical ports.
        if name.contains('.')
            || matches!(
                driver,
                "bridge" | "lagg" | "vlan" | "tap" | "carp" | "epair" | "vxlan" | "ovpns" | "ovpnc"
            )
        {
            continue;
        }
        let address = fields
            .next()
            .context("An interface lacks its MAC address.")?;
        ensure!(
            address.len() == 17
                && address
                    .split(':')
                    .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit())),
            "OPNsense returned an invalid MAC address on {name}."
        );
        ensure!(
            seen.insert((name, label)),
            "OPNsense reported duplicate interface {name}."
        );
        if label == "hwaddr" || !interfaces.contains_key(name) {
            interfaces.insert(name.to_owned(), address.to_ascii_lowercase());
        }
    }
    ensure!(
        !interfaces.is_empty(),
        "OPNsense did not report any network hardware."
    );
    ensure!(
        interfaces.values().collect::<BTreeSet<_>>().len() == interfaces.len(),
        "OPNsense reported duplicate hardware MAC addresses."
    );
    Ok(interfaces)
}

fn pci_identity(pci: &str, name: &str) -> Option<String> {
    let line = pci.lines().find(|line| {
        line.split_once('@')
            .is_some_and(|(device, _)| device == name)
    })?;
    let attr = |key| {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(key))
    };
    if !attr("class=")?.starts_with("0x02") {
        return None;
    }
    Some(format!("{}:{}", attr("vendor=")?, attr("device=")?).to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g30_verify_physical_macs_pci_identity_and_logical_interfaces() -> Result<()> {
        let machine = Machine {
            network: BTreeMap::from([("net0".to_owned(), "virtio=00:11:22:33:44:55".to_owned())]),
            pci_network: BTreeMap::from([(
                "hostpci0/0000:01:00.0".to_owned(),
                "0x8086:0x1521".to_owned(),
            )]),
        };
        let interfaces = "vtnet0: flags=1\n\tether 02:11:22:33:44:55\n\thwaddr 00:11:22:33:44:55\n\
                          vlan1: flags=1\n\tether 02:11:22:33:44:55\n\
                          igb0: flags=1\n\tether 00:11:22:33:44:66\n";
        let pci = "igb0@pci0:2:0:0: class=0x020000 rev=0x01 vendor=0x8086 device=0x1521";
        let verified = Hardware::verify(machine.clone(), interfaces, pci)?;
        assert_eq!(verified.interfaces.len(), 2);
        assert!(
            Hardware::verify(machine.clone(), interfaces, &pci.replace("1521", "100e")).is_err()
        );
        assert!(Hardware::verify(machine, interfaces, "").is_err());
        Ok(())
    }
}
