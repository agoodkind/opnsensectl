use super::*;
use rustix::process::Signal;
use rustix::process::getpid;
use rustix::process::kill_process;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

const BOUNDARY: &str = "OPNSENSE_TEST_XML_INTERRUPTION";
const OPERATION: &str = "OPNSENSE_TEST_XML_OPERATION";

fn stop() -> ! {
    kill_process(getpid(), Signal::KILL).unwrap();
    // Keep the staging guard alive until the kernel delivers the signal.
    loop {
        thread::park();
    }
}

fn apply(store: &ConfigStore, operation: &str, check: impl Fn() -> bool) -> Result<()> {
    let edit = match operation {
        "set" => set("//name", "changed"),
        "delete" => Edit::Delete("//name".into()),
        "strip" => Edit::StripGatewayV6,
        "inject" => Edit::InjectGatewayV6("lab".into()),
        "replace" => {
            let replacement = fs::read_to_string(&store.path)?.replace("initial", "imported");
            store.replace(replacement.as_bytes(), "import", check)?;
            return Ok(());
        }
        _ => anyhow::bail!("Unknown configuration operation"),
    };
    assert_eq!(store.edit(edit, check)?.changed_count, 1);
    Ok(())
}

#[test]
#[ignore = "The recovery test starts this process for one configuration boundary"]
fn publish_xml() -> Result<()> {
    let root = std::env::current_dir()?;
    let boundary = std::env::var(BOUNDARY)?;
    let operation = std::env::var(OPERATION)?;
    let mut store = ConfigStore::new(root.join("config.xml"), root.join("backup"))?;
    if operation == "backup" {
        store.backup_while_active("interrupted", || {
            if store.backup_dir.is_dir() && partial_chunk(&store.backup_dir) {
                stop();
            }
            false
        })?;
        anyhow::bail!("The backup never stopped")
    }
    match boundary.as_str() {
        "staging" => {
            store.write = |file, bytes| {
                file.write_all(bytes)?;
                assert_eq!(file.metadata()?.len(), CHUNK_SIZE as u64);
                stop()
            };
        }
        "before rename" => store.persist = |_, _| stop(),
        "after rename" => {
            store.persist = |pending, target| {
                pending.rename_synced(target)?;
                stop()
            };
        }
        "after backup" => {}
        _ => anyhow::bail!("Unknown configuration boundary"),
    }
    apply(&store, &operation, || {
        if boundary == "after backup" && store.backup_dir.exists() {
            stop();
        }
        false
    })?;
    anyhow::bail!("The XML writer never stopped")
}

fn interrupt(store: &ConfigStore, operation: &str, boundary: &str) -> Result<()> {
    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "--ignored",
            "configuration::tests::interruptions::publish_xml",
        ])
        .current_dir(store.parent()?)
        .env(OPERATION, operation)
        .env(BOUNDARY, boundary)
        .output()?;
    assert_eq!(
        result.status.signal(),
        Some(Signal::KILL.as_raw()),
        "{operation} {boundary}: {result:?}"
    );
    Ok(())
}

#[test]
fn interrupted_backup_never_publishes_incomplete_xml() -> Result<()> {
    let xml = format!(
        "<opnsense><pad>{}</pad></opnsense>",
        "x".repeat(2 * CHUNK_SIZE)
    );
    let (_dir, store) = fixture(&xml);
    let saved = store.backup("complete")?;
    interrupt(&store, "backup", "staging")?;
    let restarted = ConfigStore::new(store.path, store.backup_dir)?;
    let published = fs::read_dir(&restarted.backup_dir)?
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(published, [saved.path]);
    assert_eq!(fs::read_to_string(&published[0])?, xml);
    assert_eq!(fs::read_to_string(restarted.backup("retry")?.path)?, xml);
    Ok(())
}

#[test]
fn restart_reads_complete_xml_after_each_interrupted_edit() -> Result<()> {
    for operation in ["set", "delete", "strip", "inject", "replace"] {
        let gateway = if operation == "strip" {
            "<gatewayv6>lab</gatewayv6>"
        } else {
            ""
        };
        let padding = "x".repeat(2 * CHUNK_SIZE);
        let original = format!(
            "<opnsense><name>initial</name><interfaces><wan>{gateway}</wan></interfaces><pad>{padding}</pad></opnsense>"
        );
        let (_reference, reference) = fixture(&original);
        apply(&reference, operation, || false)?;
        let updated = fs::read_to_string(&reference.path)?;
        assert_ne!(original, updated);
        for boundary in ["after backup", "staging", "before rename", "after rename"] {
            let (_dir, store) = fixture(&original);
            interrupt(&store, operation, boundary)?;
            let restarted = ConfigStore::new(store.path, store.backup_dir)?;
            assert_eq!(
                fs::read_dir(restarted.parent()?)?.count(),
                2,
                "{operation} {boundary}"
            );
            let expected = if boundary == "after rename" {
                &updated
            } else {
                &original
            };
            let live = fs::read_to_string(&restarted.path)?;
            assert!(
                live == *expected,
                "{operation} {boundary} changed the wrong bytes"
            );
            validate(live.as_bytes())?;
            let mut backups = fs::read_dir(&restarted.backup_dir)?;
            let recovery = backups.next().context("Missing recovery copy")??.path();
            assert!(backups.next().is_none());
            assert_eq!(fs::read_to_string(recovery)?, original);
            if boundary != "after rename" {
                apply(&restarted, operation, || false)?;
                assert_eq!(fs::read_to_string(&restarted.path)?, updated);
            }
        }
    }
    Ok(())
}

fn interrupted_files(store: &ConfigStore) -> Result<(PathBuf, PathBuf)> {
    interrupt(store, "set", "before rename")?;
    let find = |extension: &str| -> Result<PathBuf> {
        fs::read_dir(store.parent()?)?
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == extension))
            .with_context(|| format!("Missing the interrupted XML writer's {extension} file"))
    };
    Ok((find("tmp")?, find("pending")?))
}

#[test]
fn recovery_ignores_untracked_files_and_a_replacement_at_the_recorded_path() -> Result<()> {
    let (_dir, store) = fixture(ORIGINAL);
    let (staged, marker) = interrupted_files(&store)?;
    let legacy = store.parent()?.join(format!(".opnsense.{}.tmp", new_id()?));
    fs::write(&legacy, "private data")?;
    let moved = store.parent()?.join("other-writer");
    fs::rename(&staged, &moved)?;
    fs::write(&staged, "replacement")?;
    ConfigStore::new(store.path, store.backup_dir)?;
    assert!(!marker.exists());
    assert_eq!(fs::read_to_string(staged)?, "replacement");
    assert_eq!(fs::read_to_string(legacy)?, "private data");
    assert_eq!(
        fs::read_to_string(moved)?,
        ORIGINAL.replace("initial", "changed")
    );
    Ok(())
}

#[test]
fn recovery_respects_locks_and_rejects_links_and_redirected_records() -> Result<()> {
    let (_dir, store) = fixture(ORIGINAL);
    let (staged, marker) = interrupted_files(&store)?;
    let restart = || ConfigStore::new(store.path.clone(), store.backup_dir.clone());
    let lock = File::open(&staged)?;
    lock.try_lock()?;
    assert!(restart().is_err());
    assert!(staged.exists() && marker.exists());
    drop(lock);
    let moved = store.parent()?.join("retained");
    fs::rename(&staged, &moved)?;
    symlink(&moved, &staged)?;
    assert!(restart().is_err());
    assert!(staged.is_symlink() && moved.exists());
    fs::remove_file(&staged)?;
    fs::rename(&moved, &staged)?;
    let original = fs::read(&marker)?;
    let mut record: serde_json::Value = serde_json::from_slice(&original)?;
    record["nonce"] = "../config.xml".into();
    fs::write(&marker, serde_json::to_vec(&record)?)?;
    assert!(restart().is_err());
    assert!(staged.exists() && marker.exists());
    assert_eq!(fs::read_to_string(&store.path)?, ORIGINAL);
    fs::write(&marker, original)?;
    restart()?;
    assert!(!staged.exists() && !marker.exists());
    Ok(())
}

#[test]
fn file_transfers_cannot_read_or_replace_the_xml_writer_files() -> Result<()> {
    use crate::transfer::FinishStep;
    use crate::transfer::GC_AGE;
    use crate::transfer::PathPolicy;
    use crate::transfer::TransferManager;
    use crate::transfer::UploadSpec;

    let (_dir, store) = fixture(ORIGINAL);
    let (staged, marker) = interrupted_files(&store)?;
    let root = store.parent()?;
    let policy = PathPolicy::new(vec![], vec![root.to_owned()]);
    let manager = TransferManager::new(policy, root.join("state"), GC_AGE, 4)?;
    let unrelated = root.join(".opnsensed-xml.notes");
    fs::write(&unrelated, "notes")?;
    assert_eq!(manager.open_read(&unrelated)?.metadata()?.len(), 5);
    for path in [staged, marker] {
        assert!(
            manager
                .open_read(&path)
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        );
        let spec = UploadSpec {
            path,
            total_bytes: 1,
            mode: 0o600,
            sha256_hex: None,
            label: String::new(),
            finish: FinishStep::Replace,
        };
        assert!(
            manager
                .start(spec, None)
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        );
    }
    Ok(())
}
