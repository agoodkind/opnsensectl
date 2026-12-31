use std::os::unix::fs::symlink;
use std::sync::Barrier;
use std::thread;
use std::time::UNIX_EPOCH;

use tempfile::TempDir;

use super::*;

mod interruptions;
mod transform;

const ORIGINAL: &str = "<opnsense><system><name>initial</name></system></opnsense>";
const UPDATED: &str = "<opnsense><system><name>updated</name></system></opnsense>";

fn fixture(xml: &str) -> (TempDir, ConfigStore) {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let path = base.join("config.xml");
    fs::write(&path, xml).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
    let store = ConfigStore::new(path, base.join("backup")).unwrap();
    (root, store)
}

fn set(xpath: &str, value: &str) -> Edit {
    Edit::Set {
        xpath: xpath.to_owned(),
        value: value.to_owned(),
    }
}

#[test]
fn xpath_selects_elements_text_and_attributes_in_document_order() {
    let first = "<rule id='a&amp;b'>one<![CDATA[ & two]]><port>22</port></rule>";
    let (_root, store) = fixture(&format!("<opnsense>{first}<rule id='second'/></opnsense>"));
    assert_eq!(store.query("//rule[port = 22]").unwrap(), [first]);
    assert_eq!(
        store.query("//rule/@id | //rule/text()").unwrap(),
        ["a&b", "one & two", "second"]
    );
    assert_eq!(
        store.query("//*[starts-with(@id, 'sec')]").unwrap(),
        ["<rule id='second'/>"]
    );
    assert!(store.query("//absent").unwrap().is_empty());
    for expression in ["", "//[", "count(//rule)"] {
        assert!(store.query(expression).is_err());
    }
}

#[test]
fn xpath_preserves_unselected_bytes_and_escapes_values() {
    let prefix = "<?xml version='1.0'?>\r\n<opnsense><!-- keep --><a value='same'>";
    let suffix = "</a><b id='1' /><b id='2' /></opnsense>\n";
    let (_root, store) = fixture(&format!("{prefix}a<![CDATA[b]]>c<keep/>tail{suffix}"));
    let change = store.edit(set("//a", "a < b & c"), || false).unwrap();
    assert_eq!(change.changed_count, 1);
    assert_eq!(
        fs::read_to_string(&store.path).unwrap(),
        format!("{prefix}<keep/>a &lt; b &amp; c{suffix}")
    );
    let value = "a'&\"\n\t\r<";
    store.edit(set("//a/@value", value), || false).unwrap();
    assert_eq!(store.query("//a/@value").unwrap(), [value]);
    store.edit(set("//a/text()", "text"), || false).unwrap();
    assert_eq!(store.query("//a/text()").unwrap(), ["text"]);
    assert_eq!(
        store
            .edit(set("//b", "both"), || false)
            .unwrap()
            .changed_count,
        2
    );
    assert_eq!(store.query("//b/text()").unwrap(), ["both", "both"]);
    let delete = Edit::Delete("//b[1] | //b[1]/text() | //b[2]/@id".into());
    store.edit(delete, || false).unwrap();
    assert_eq!(store.query("//b/text()").unwrap(), ["both"]);
    assert!(store.query("//b/@id").unwrap().is_empty());
}

#[test]
fn wan_gateway_changes_are_idempotent_and_leave_lan_intact() {
    let lan = "<lan><gatewayv6>other</gatewayv6></lan>";
    let (_root, store) = fixture(&format!(
        "<opnsense><interfaces><wan/>{lan}</interfaces></opnsense>"
    ));
    assert!(
        store
            .edit(Edit::InjectGatewayV6(String::new()), || false)
            .is_err()
    );
    for _ in 0..2 {
        for edit in [
            Edit::InjectGatewayV6("gateway & name".into()),
            Edit::StripGatewayV6,
        ] {
            let changed = store.edit(edit.clone(), || false).unwrap();
            assert_eq!(changed.changed_count, 1);
            assert!(changed.backup_path.unwrap().exists());
            let saved = fs::read(&store.path).unwrap();
            let unchanged = store.edit(edit.clone(), || false).unwrap();
            assert_eq!(unchanged.changed_count, 0);
            assert_eq!(unchanged.backup_path, None);
            assert_eq!(fs::read(&store.path).unwrap(), saved);
            let gateways = store.query("//wan/gatewayv6/text()").unwrap();
            if matches!(edit, Edit::StripGatewayV6) {
                assert!(gateways.is_empty());
            } else {
                assert_eq!(gateways, ["gateway & name"]);
            }
            assert_eq!(store.query("//lan").unwrap(), [lan]);
        }
    }
}

#[test]
fn invalid_configuration_or_missing_matches_cannot_modify_the_file() {
    let (_root, store) = fixture(ORIGINAL);
    for bytes in [
        "",
        "<opnsense>",
        "<opnsense/><opnsense/>",
        "<other/>",
        "<!DOCTYPE opnsense><opnsense/>",
        "<opnsense><interfaces><wan><if>a</if></wan><lan><if>a</if></lan></interfaces></opnsense>",
    ] {
        assert!(
            store
                .replace(bytes.as_bytes(), "invalid", || false)
                .is_err()
        );
    }
    assert!(
        store
            .edit(Edit::Delete("/opnsense".into()), || false)
            .is_err()
    );
    assert!(store.edit(set("//name", "\0"), || false).is_err());
    for edit in [
        set("//missing", "new"),
        Edit::Delete("//missing".into()),
        Edit::InjectGatewayV6("missing".into()),
    ] {
        assert_eq!(store.edit(edit, || false).unwrap().changed_count, 0);
    }
    assert_eq!(fs::read_to_string(&store.path).unwrap(), ORIGINAL);
    assert!(!store.backup_dir.exists());
}

#[test]
fn same_second_edits_keep_private_recovery_copies_and_preserve_the_live_mode() {
    let (_root, mut store) = fixture(ORIGINAL);
    if rustix::process::geteuid().is_root() {
        let file = File::open(&store.path).unwrap();
        rustix::fs::fchown(&file, Some(rustix::process::Uid::from_raw(1)), None).unwrap();
    }
    let before = fs::metadata(&store.path).unwrap();
    store.now = || UNIX_EPOCH;
    let first = store
        .edit(set("//name", "updated"), || false)
        .unwrap()
        .backup_path
        .unwrap();
    let second = store
        .edit(set("//name", "final"), || false)
        .unwrap()
        .backup_path
        .unwrap();
    let after = fs::metadata(&store.path).unwrap();
    assert_eq!((before.uid(), before.gid()), (after.uid(), after.gid()));
    assert_ne!(first, second);
    assert_eq!(fs::read_to_string(first).unwrap(), ORIGINAL);
    assert_eq!(fs::read_to_string(second).unwrap(), UPDATED);
    let backup = store.backup("../my test").unwrap();
    assert_eq!(backup.path.parent(), Some(store.backup_dir.as_path()));
    assert!(
        backup
            .path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("19700101-000000-___my_test-")
    );
    assert_eq!(backup.size, fs::metadata(&store.path).unwrap().len());
    assert_eq!(
        fs::metadata(&backup.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let previous = store
        .replace(ORIGINAL.as_bytes(), "rollback", || false)
        .unwrap();
    assert_eq!(
        fs::read(previous.path).unwrap(),
        fs::read(backup.path).unwrap()
    );
    assert_eq!(fs::read_to_string(&store.path).unwrap(), ORIGINAL);
    assert_eq!(
        fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn failed_backups_and_symbolic_links_cannot_redirect_updates() {
    let (root, store) = fixture(ORIGINAL);
    fs::write(&store.backup_dir, "occupied").unwrap();
    assert!(store.edit(set("//name", "changed"), || false).is_err());
    assert_eq!(fs::read_to_string(&store.path).unwrap(), ORIGINAL);
    let alias = root.path().join("alias");
    symlink(&store.path, &alias).unwrap();
    let linked = ConfigStore::new(alias.clone(), root.path().join("snapshots")).unwrap();
    assert!(linked.query("//name").is_err());
    assert!(
        linked
            .replace(UPDATED.as_bytes(), "test", || false)
            .is_err()
    );
    assert!(alias.is_symlink());
    let destination = root.path().join("other");
    fs::create_dir(&destination).unwrap();
    let backups = root.path().canonicalize().unwrap().join("linked-backups");
    symlink(&destination, &backups).unwrap();
    let redirected = ConfigStore::new(store.path.clone(), backups).unwrap();
    assert!(
        redirected
            .replace(UPDATED.as_bytes(), "test", || false)
            .is_err()
    );
    assert_eq!(fs::read_dir(destination).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(&store.path).unwrap(), ORIGINAL);
}

fn assert_original_and_backup(store: &ConfigStore) {
    assert_eq!(fs::read_to_string(&store.path).unwrap(), ORIGINAL);
    let mut backups = fs::read_dir(&store.backup_dir).unwrap();
    let backup = backups.next().unwrap().unwrap();
    assert_eq!(fs::read_to_string(backup.path()).unwrap(), ORIGINAL);
    assert!(backups.next().is_none());
    assert_eq!(fs::read_dir(store.parent().unwrap()).unwrap().count(), 2);
}

#[test]
fn cancellation_at_backup_and_immediately_before_rename_keeps_the_original() {
    for at_backup in [true, false] {
        let (_root, store) = fixture(ORIGINAL);
        let cancelled = || {
            if at_backup {
                store.backup_dir.exists()
            } else {
                fs::read_dir(store.parent().unwrap()).unwrap().any(|entry| {
                    let entry = entry.unwrap();
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "tmp")
                        && entry.metadata().unwrap().len() == UPDATED.len() as u64
                })
            }
        };
        let error = store.edit(set("//name", "updated"), cancelled).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_original_and_backup(&store);
    }
}

#[test]
fn partial_write_and_rename_failures_keep_the_original_and_backup() {
    for partial_write in [true, false] {
        let (_root, mut store) = fixture(ORIGINAL);
        if partial_write {
            store.write = |file, bytes| {
                file.write_all(&bytes[..8])?;
                Err(io::Error::other("injected write failure"))
            };
        } else {
            store.persist = |pending, target| pending.rename_synced(&target.directory.file("."));
        }
        assert!(
            store
                .replace(UPDATED.as_bytes(), "import", || false)
                .is_err()
        );
        assert_original_and_backup(&store);
    }
}

fn partial_chunk(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let meta = entry.unwrap().metadata().unwrap();
        meta.is_file() && meta.len() == crate::transfer::CHUNK_SIZE as u64
    })
}

#[test]
fn cancel_a_standalone_backup_during_write_without_publishing_partial_xml() {
    let xml = format!(
        "<opnsense><pad>{}</pad></opnsense>",
        "x".repeat(2 * crate::transfer::CHUNK_SIZE)
    );
    let (_dir, store) = fixture(&xml);
    let error = store
        .backup_while_active("test", || {
            store.backup_dir.is_dir() && partial_chunk(&store.backup_dir)
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(fs::read_dir(&store.backup_dir).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(&store.path).unwrap(), xml);
}

#[test]
fn cancellation_during_each_xml_write_keeps_live_bytes_and_one_complete_backup() {
    for edit in [
        set("//name", "changed"),
        Edit::Delete("//name".into()),
        Edit::StripGatewayV6,
        Edit::InjectGatewayV6("lab".into()),
    ] {
        let gateway = if matches!(edit, Edit::StripGatewayV6) {
            "<gatewayv6>lab</gatewayv6>"
        } else {
            ""
        };
        let padding = "x".repeat(2 * crate::transfer::CHUNK_SIZE);
        let xml = format!(
            "<opnsense><name>before</name><interfaces><wan>{gateway}</wan></interfaces><pad>{padding}</pad></opnsense>"
        );
        let (_dir, store) = fixture(&xml);
        let result = store.edit(edit, || partial_chunk(store.parent().unwrap()));
        assert!(result.is_err_and(|e| {
            e.downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::Interrupted)
        }));
        assert_eq!(fs::read_to_string(&store.path).unwrap(), xml);
        assert_eq!(fs::read_dir(store.parent().unwrap()).unwrap().count(), 2);
        let backups = fs::read_dir(&store.backup_dir)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(backups, [xml]);
    }
}

#[test]
fn concurrent_edits_deletion_queries_and_backup_keep_each_completed_change() {
    let fields = "<field>old</field>".repeat(8);
    let (_root, store) = fixture(&format!("<opnsense>{fields}<remove/></opnsense>"));
    let start = Barrier::new(11);
    thread::scope(|scope| {
        for index in 1..=8 {
            let writer = if index % 2 == 0 {
                store.clone()
            } else {
                ConfigStore::new(store.path.clone(), store.backup_dir.clone()).unwrap()
            };
            let start = &start;
            scope.spawn(move || {
                let edit = set(&format!("//field[{index}]"), &index.to_string());
                start.wait();
                assert_eq!(writer.edit(edit, || false).unwrap().changed_count, 1);
            });
        }
        scope.spawn(|| {
            start.wait();
            store
                .edit(Edit::Delete("//remove".into()), || false)
                .unwrap();
        });
        scope.spawn(|| {
            start.wait();
            store.backup("concurrent").unwrap();
        });
        scope.spawn(|| {
            start.wait();
            assert_eq!(store.query("//field/text()").unwrap().len(), 8);
        });
    });
    assert_eq!(
        store.query("//field/text()").unwrap(),
        ["1", "2", "3", "4", "5", "6", "7", "8"]
    );
    assert!(store.query("//remove").unwrap().is_empty());
    validate(&fs::read(&store.path).unwrap()).unwrap();
    let mut count = 0;
    for backup in fs::read_dir(&store.backup_dir).unwrap() {
        validate(&fs::read(backup.unwrap().path()).unwrap()).unwrap();
        count += 1;
    }
    assert_eq!(count, 10);
}
