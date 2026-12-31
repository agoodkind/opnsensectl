use std::collections::HashMap;
use std::ops::Range;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use xpath::Document;
use xpath::NodeType;
use xpath::XPath;
use xpath::XPathNode;
use xpath::roxmltree::Node;

use super::Edit;

/// Check the final assignments after every substitution, including removals.
pub fn validate(xml: &[u8]) -> Result<()> {
    let document = parse(str::from_utf8(xml)?)?;
    let mut devices = HashMap::new();
    for binding in XPath::compile("/opnsense/interfaces/*/if")?.nodes(&document)? {
        let interface = binding
            .parent()
            .context("The interface requires a parent.")?;
        let value = binding.string_value();
        let device = value.trim();
        if device.is_empty() {
            continue;
        }
        if let Some(previous) = devices.insert(device.to_owned(), interface.local_name()) {
            bail!(
                "Interfaces {previous} and {} both use device {device}.",
                interface.local_name()
            );
        }
    }
    Ok(())
}

fn parse(xml: &str) -> Result<Document<'_>> {
    let document = Document::parse(xml).context("Cannot parse the configuration XML.")?;
    ensure!(
        document.root_element().has_tag_name("opnsense"),
        "The configuration requires an <opnsense> root element."
    );
    Ok(document)
}

pub(super) fn query(xml: &str, expression: &str) -> Result<Vec<String>> {
    let document = parse(xml)?;
    let matches = XPath::compile(expression)?.nodes(&document)?;
    Ok(matches
        .into_iter()
        .map(|item| match (item.node_type(), item.as_node()) {
            (NodeType::Text, _) | (_, None) => item.string_value().into_owned(),
            (_, Some(node)) => xml[node.range()].to_owned(),
        })
        .collect())
}

pub(super) fn edit(xml: &mut String, edit: &Edit) -> Result<u64> {
    match edit {
        Edit::Set { xpath, value } => rewrite(xml, xpath, Action::Set(value)),
        Edit::Delete(xpath) => rewrite(xml, xpath, Action::Delete),
        Edit::StripGatewayV6 => rewrite(xml, "/opnsense/interfaces/wan/gatewayv6", Action::Delete),
        Edit::InjectGatewayV6(name) => {
            ensure!(!name.trim().is_empty(), "Supply an IPv6 gateway name.");
            let element = format!("<gatewayv6>{}</gatewayv6>", escape(name));
            rewrite(
                xml,
                "/opnsense/interfaces/wan[not(gatewayv6)]",
                Action::Append(&element),
            )
        }
    }
}

pub(super) enum Action<'a> {
    Set(&'a str),
    Delete,
    Append(&'a str),
    Devices(&'a HashMap<&'a str, &'a str>),
}

/// Apply source ranges so unrelated XML keeps its original spelling and whitespace.
pub(super) fn rewrite(xml: &mut String, expression: &str, action: Action<'_>) -> Result<u64> {
    let document = parse(xml)?;
    let matches = XPath::compile(expression)?.nodes(&document)?;
    let mut patches = Vec::new();
    let mut count = 0;
    for item in matches {
        match action {
            Action::Set(value) => set(&mut patches, item, value)?,
            Action::Delete => {
                let range = match item.attribute() {
                    Some(attribute) => attribute.range(),
                    None => {
                        let node = item.as_node().context("Cannot delete a namespace.")?;
                        ensure!(!node.is_root(), "Cannot delete the document.");
                        if node.is_text() {
                            text_range(node)?
                        } else {
                            node.range()
                        }
                    }
                };
                patches.push((range, String::new()));
            }
            Action::Append(fragment) => {
                let parent = item
                    .as_node()
                    .filter(Node::is_element)
                    .context("Insertions require an element as the parent.")?;
                patches.push(append(parent, fragment)?);
            }
            Action::Devices(devices) => {
                let Some(device) = devices.get(item.string_value().trim()) else {
                    continue;
                };
                set(&mut patches, item, device)?;
            }
        }
        count += 1;
    }
    if !patches.is_empty() {
        patches.sort_by_key(|(range, _)| range.start);
        let mut output = String::with_capacity(xml.len());
        let mut cursor = 0;
        for (range, replacement) in patches {
            if range.start < cursor {
                // Deleting an ancestor already removes every matching descendant.
                ensure!(
                    matches!(action, Action::Delete) && range.end <= cursor,
                    "The XPath expression selected overlapping changes."
                );
                continue;
            }
            output.push_str(&xml[cursor..range.start]);
            output.push_str(&replacement);
            cursor = range.end;
        }
        output.push_str(&xml[cursor..]);
        *xml = output;
    }
    Ok(count)
}

fn set(
    patches: &mut Vec<(Range<usize>, String)>,
    item: XPathNode<'_, '_>,
    value: &str,
) -> Result<()> {
    let text = escape(value);
    if let Some(attribute) = item.attribute() {
        let attribute_text = text
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
            .replace('\n', "&#10;")
            .replace('\t', "&#9;");
        patches.push((attribute.range_value(), attribute_text));
        return Ok(());
    }
    let node = item.as_node().context("Cannot set a namespace.")?;
    if node.is_text() {
        patches.push((text_range(node)?, text));
    } else {
        ensure!(
            node.is_element(),
            "Set requires an element, attribute or text node."
        );
        for child in node.children().filter(Node::is_text) {
            patches.push((text_range(child)?, String::new()));
        }
        patches.push(append(node, &text)?);
    }
    Ok(())
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

fn closing_tag(node: Node<'_, '_>) -> Result<usize> {
    let range = node.range();
    let offset = node.document().input_text()[range.clone()]
        .rfind("</")
        .context("The element requires a closing tag.")?;
    Ok(range.start + offset)
}

// roxmltree combines adjacent CDATA and text but reports only the first range.
fn text_range(node: Node<'_, '_>) -> Result<Range<usize>> {
    let end = match node.next_sibling() {
        Some(next) => next.range().start,
        None => closing_tag(
            node.parent()
                .context("The text requires a parent element.")?,
        )?,
    };
    Ok(node.range().start..end)
}

fn append(node: Node<'_, '_>, contents: &str) -> Result<(Range<usize>, String)> {
    let range = node.range();
    let element = &node.document().input_text()[range.clone()];
    if element.ends_with("/>") {
        let name = element[1..]
            .split([' ', '\t', '\r', '\n', '/'])
            .next()
            .context("The element requires a name.")?;
        return Ok((range.end - 2..range.end, format!(">{contents}</{name}>")));
    }
    let offset = closing_tag(node)?;
    Ok((offset..offset, contents.to_owned()))
}
