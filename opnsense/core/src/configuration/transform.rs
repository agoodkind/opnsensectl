use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use xpath::Document;

use super::validate;
use super::xml::Action;
use super::xml::rewrite;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Substitutions {
    device_names: Vec<Mapping>,
    xpath_sets: Vec<Set>,
    remove_elements: Vec<Remove>,
    insert_elements: Vec<Insert>,
    text_literals: Vec<Mapping>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mapping {
    name: Option<String>,
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Set {
    name: Option<String>,
    xpath: String,
    new_value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    name: Option<String>,
    xpath: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Insert {
    name: Option<String>,
    parent_xpath: String,
    xml: String,
}

/// Apply ordered substitutions to an OPNsense configuration without modifying the source.
pub fn transform(xml: &[u8], substitutions_yaml: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        !substitutions_yaml.trim_ascii().is_empty(),
        "Supply a YAML substitution table."
    );
    let substitutions: Substitutions = yaml_serde::from_slice(substitutions_yaml)
        .context("Cannot parse the YAML substitution table.")?;
    let mut output = str::from_utf8(xml)?.to_owned();
    let mut devices = HashMap::new();
    let mut targets = HashSet::new();
    for mapping in &substitutions.device_names {
        let from = mapping.from.trim();
        let to = mapping.to.trim();
        ensure!(
            !from.is_empty() && !to.is_empty(),
            "Supply both device names for {}.",
            mapping.name.as_deref().unwrap_or("the mapping")
        );
        ensure!(
            devices.insert(from, to).is_none(),
            "Device {from} has multiple mappings."
        );
        ensure!(targets.insert(to), "Multiple devices map to {to}.");
    }
    rewrite(&mut output, "//if", Action::Devices(&devices))?;
    for set in substitutions.xpath_sets {
        rewrite(&mut output, &set.xpath, Action::Set(&set.new_value)).with_context(|| {
            format!(
                "Cannot apply {}.",
                set.name.as_deref().unwrap_or("the XPath assignment")
            )
        })?;
    }
    for removal in substitutions.remove_elements {
        rewrite(&mut output, &removal.xpath, Action::Delete).with_context(|| {
            format!(
                "Cannot remove {}.",
                removal.name.as_deref().unwrap_or("the selected elements")
            )
        })?;
    }
    for insertion in substitutions.insert_elements {
        let fragment = insertion.xml.trim();
        let document = Document::parse(fragment).context("Cannot parse the XML fragment.")?;
        ensure!(
            document.root_element().range() == (0..fragment.len()),
            "Supply a single XML element without a declaration."
        );
        rewrite(
            &mut output,
            &insertion.parent_xpath,
            Action::Append(fragment),
        )
        .with_context(|| {
            format!(
                "Cannot insert {}.",
                insertion.name.as_deref().unwrap_or("the XML fragment")
            )
        })?;
    }
    for literal in substitutions.text_literals {
        ensure!(
            !literal.from.is_empty(),
            "Supply a source literal for {}.",
            literal.name.as_deref().unwrap_or("the replacement")
        );
        // A prior XPath assignment may already include the new domain prefix.
        output = if literal.to.contains(&literal.from) {
            output
                .split(&literal.to)
                .map(|part| part.replace(&literal.from, &literal.to))
                .collect::<Vec<_>>()
                .join(&literal.to)
        } else {
            output.replace(&literal.from, &literal.to)
        };
    }
    validate(output.as_bytes())?;
    Ok(output.into_bytes())
}
