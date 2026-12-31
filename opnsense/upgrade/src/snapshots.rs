use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;

pub(crate) const PREFIX: &str = "pre-upgrade-26x-";

pub(crate) fn upgrade_timestamp(name: &str) -> Option<u64> {
    let tail = name.strip_prefix(PREFIX)?;
    if !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tail.parse().ok()
}

fn watchdog(name: &str) -> bool {
    ["known-good-", "pre-deploy-"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|suffix| !suffix.is_empty())
    })
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Proxmox supplies explicit parent references in its snapshot API.
#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub name: String,
    pub parent: Option<String>,
    pub vmstate: Option<u8>,
}

pub(crate) struct Tree {
    nodes: BTreeMap<String, Snapshot>,
}

impl Tree {
    pub fn new(entries: Vec<Snapshot>) -> Result<Self> {
        let mut nodes = BTreeMap::new();
        for entry in entries {
            ensure!(
                valid_name(&entry.name),
                "Proxmox returned an invalid snapshot name."
            );
            ensure!(
                nodes.insert(entry.name.clone(), entry).is_none(),
                "Proxmox returned duplicate snapshot names."
            );
        }
        ensure!(
            nodes.contains_key("current"),
            "The snapshot listing lacks the current VM state."
        );
        let tree = Self { nodes };
        let roots = tree.nodes.values().filter(|n| n.parent.is_none()).count();
        ensure!(roots == 1, "The snapshot listing has ambiguous ancestry.");
        for name in tree.nodes.keys() {
            tree.ancestors(name)?;
        }
        Ok(tree)
    }

    fn ancestors(&self, name: &str) -> Result<Vec<&str>> {
        let mut node = self
            .nodes
            .get(name)
            .with_context(|| format!("Proxmox cannot find snapshot {name}."))?;
        let mut result = Vec::new();
        let mut visited = BTreeSet::new();
        while let Some(parent) = &node.parent {
            ensure!(
                parent != "current" && visited.insert(parent),
                "The snapshot listing has a cycle or an invalid parent."
            );
            node = self
                .nodes
                .get(parent)
                .with_context(|| format!("The snapshot listing lacks parent {parent}."))?;
            result.push(node.name.as_str());
        }
        Ok(result)
    }

    pub fn require_baseline(&self, name: &str) -> Result<()> {
        let snapshot = self
            .nodes
            .get(name)
            .with_context(|| format!("Proxmox cannot find recovery snapshot {name}."))?;
        ensure!(
            snapshot.vmstate == Some(0),
            "Recovery requires a disk-only snapshot. Check vmstate for {name}."
        );
        Ok(())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.nodes.contains_key(name)
    }

    pub fn upgrade_names(&self) -> impl Iterator<Item = (&str, u64)> {
        self.nodes
            .keys()
            .filter_map(|name| upgrade_timestamp(name).map(|ts| (name.as_str(), ts)))
    }

    pub fn current_branch(&self) -> Result<Vec<&str>> {
        self.ancestors("current")
    }

    pub fn descendants(&self, target: &str, reset: bool) -> Result<Vec<String>> {
        self.require_baseline(target)?;
        let mut children = Vec::new();
        for name in self.nodes.keys() {
            if !watchdog(name) && !(reset && upgrade_timestamp(name).is_some()) {
                continue;
            }
            let ancestors = self.ancestors(name)?;
            if ancestors.contains(&target) {
                children.push((ancestors.len(), name.clone()));
            }
        }
        children.sort_unstable();
        Ok(children.into_iter().rev().map(|(_, name)| name).collect())
    }
}
