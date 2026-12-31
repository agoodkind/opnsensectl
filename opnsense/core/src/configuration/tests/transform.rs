use xpath::Document;
use xpath::XPath;

use crate::configuration::transform;

const CAPTURE: &[u8] =
    include_bytes!("../../../../../internal/configxform/testdata/capture/prod-config-redacted.xml");
const SUBSTITUTIONS: &[u8] =
    include_bytes!("../../../../../internal/configxform/testdata/capture/substitutions.yaml");
const MINIMAL: &[u8] =
    include_bytes!("../../../../../internal/configxform/testdata/minimal-config.xml");

fn values(document: &Document<'_>, expression: &str) -> Vec<String> {
    XPath::compile(expression)
        .unwrap()
        .nodes(document)
        .unwrap()
        .into_iter()
        .map(|item| item.string_value().into_owned())
        .collect()
}

#[test]
fn transforms_the_redacted_capture_with_the_committed_substitutions() {
    let bytes = transform(CAPTURE, SUBSTITUTIONS).unwrap();
    let xml = str::from_utf8(&bytes).unwrap();
    let document = Document::parse(xml).unwrap();
    for (selector, expected) in [
        ("/opnsense/system/hostname", "router"),
        ("/opnsense/system/domain", "suburban.goodkind.io"),
        ("/opnsense/interfaces/opt6/if", "vtnet0"),
        ("/opnsense/interfaces/opt6/ipaddr", "10.240.4.1"),
        ("/opnsense/interfaces/opt6/ipaddrv6", "3d06:bad:b01:210::1"),
        ("/opnsense/interfaces/lan/ipaddrv6", "3d06:bad:b01:211::1"),
        ("/opnsense/interfaces/opt4/ipaddrv6", "3d06:bad:b01:212::1"),
        ("/opnsense/interfaces/wan/if", "vtnet1"),
        ("/opnsense/interfaces/wan/ipaddr", "10.240.240.2"),
        ("/opnsense/interfaces/wan/ipaddrv6", "3d06:bad:b01:201::2"),
        ("/opnsense/interfaces/opt8/ipaddrv6", "3d06:bad:b01:264::1"),
        (
            "/opnsense/OPNsense/tayga/general/v6prefix",
            "3d06:bad:b01:2664::/96",
        ),
    ] {
        assert_eq!(values(&document, selector), [expected], "{selector}");
    }
    assert_eq!(values(&document, "/opnsense/vlans/vlan/if"), ["vtnet0"; 4]);
    assert_eq!(
        values(
            &document,
            "/opnsense/filter/rule[starts-with(descr, 'VMNET to transit:')]/ipprotocol"
        ),
        ["inet6", "inet"]
    );
    for selector in [
        "/opnsense/cert",
        "/opnsense/OPNsense/wireguard/client/clients/client",
        "/opnsense/OPNsense/wireguard/server/servers/server",
        "//if[.='iavf0']",
    ] {
        assert!(values(&document, selector).is_empty(), "{selector}");
    }
    for stale in [
        "opt9",
        "10.250.250.",
        "10.250.0.",
        "10.250.1.",
        "10.250.2.",
        "10.250.3.",
        "10.250.4.",
        "3d06:bad:b01:21::",
        "3d06:bad:b01:22::",
        "3d06:bad:b01:23::",
        "3d06:bad:b01:204::",
        "3d06:bad:b01:200::",
        "test.home.goodkind.io",
        "suburban.suburban.goodkind.io",
        "3d06:bad:b01:210::53",
    ] {
        assert!(!xml.contains(stale), "{stale}");
    }
}

#[test]
fn overlapping_hostname_and_domain_assignments_apply_each_prefix_once() {
    let yaml = br#"
xpath_sets:
  - {xpath: /opnsense/system/hostname, new_value: test-router}
  - {xpath: /opnsense/system/domain, new_value: test.home.goodkind.io}
text_literals:
  - {from: home.goodkind.io, to: test.home.goodkind.io}
"#;
    let bytes = transform(CAPTURE, yaml).unwrap();
    let xml = str::from_utf8(&bytes).unwrap();
    let document = Document::parse(xml).unwrap();
    assert_eq!(
        values(&document, "/opnsense/system/hostname"),
        ["test-router"]
    );
    assert_eq!(
        values(&document, "/opnsense/system/domain"),
        ["test.home.goodkind.io"]
    );
    assert_eq!(
        values(&document, "/opnsense/system/dnssearchdomain"),
        ["test.home.goodkind.io"]
    );
    assert!(!xml.contains("test.test.home.goodkind.io"));
}

#[test]
fn rejects_the_minimal_fixture_collision_and_accepts_distinct_devices() {
    let mappings = r#"
device_names:
  - {from: iavf0, to: vtnet0}
remove_elements:
  - {xpath: /opnsense/interfaces/opt9}
"#;
    let error = transform(MINIMAL, mappings.as_bytes())
        .err()
        .unwrap()
        .to_string();
    for detail in ["wan", "opt6", "vtnet0"] {
        assert!(error.contains(detail), "{error}");
    }
    let corrected =
        format!("{mappings}\nxpath_sets:\n  - {{xpath: //wan/if, new_value: vtnet1}}\n");
    let bytes = transform(MINIMAL, corrected.as_bytes()).unwrap();
    let document = Document::parse(str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(values(&document, "//interfaces/*/if"), ["vtnet1", "vtnet0"]);
    assert_eq!(values(&document, "//vlan/if"), ["vtnet0"; 4]);
}

#[test]
fn transformations_evaluate_each_selector_against_the_previous_result() {
    let xml = b"<opnsense><filter/><filter/><source>old</source></opnsense>";
    let yaml = br#"
xpath_sets:
  - {xpath: //source, new_value: new}
  - {xpath: //absent, new_value: ignored}
remove_elements:
  - {xpath: "//source[.='new']"}
insert_elements:
  - {parent_xpath: //filter, xml: "<rule>first</rule>"}
text_literals:
  - {from: first, to: second}
  - {from: second, to: third}
"#;
    let bytes = transform(xml, yaml).unwrap();
    let document = Document::parse(str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(values(&document, "//filter/rule"), ["third", "third"]);
    assert!(values(&document, "//source").is_empty());
}

#[test]
fn malformed_tables_fragments_and_results_fail_before_import() {
    for yaml in [
        "",
        "unknown: true",
        "xpath_sets: [",
        "xpath_sets: [{xpath: '//a', typo: 1}]",
        "xpath_sets: [{xpath: '', new_value: x}]",
        "device_names: [{from: '', to: b}]",
        "device_names: [{from: a, to: b}, {from: a, to: c}]",
        "device_names: [{from: a, to: b}, {from: c, to: b}]",
        "insert_elements: [{parent_xpath: '//opnsense', xml: '<broken>'}]",
        "insert_elements: [{parent_xpath: '//opnsense', xml: '<a/><b/>'}]",
        "insert_elements: [{parent_xpath: '//opnsense', xml: '<?xml version=\"1.0\"?><a/>'}]",
        "text_literals: [{from: opnsense, to: ''}]",
    ] {
        assert!(
            transform(b"<opnsense/>", yaml.as_bytes()).is_err(),
            "{yaml}"
        );
    }
    assert!(transform(b"<opnsense>", b"{}").is_err());
}
