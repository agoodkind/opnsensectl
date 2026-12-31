use std::io;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use super::super::files::Location;
use super::super::files::Pending;
use super::*;

#[test]
fn a_failed_directory_sync_after_rename_cannot_advance_the_checkpoint() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(8);
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    upload.write_chunk(4, b"ef").unwrap();
    let error = upload
        .checkpoint_with_sync(|_| {
            let visible: serde_json::Value =
                serde_json::from_slice(&fs::read(fixture.record(&id))?)?;
            assert_eq!(visible["committed_offset"], 6);
            Err(io::Error::other("The injected directory sync failed."))
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "The injected directory sync failed.");
    assert_eq!(upload.status().committed_offset, 4);
    assert_eq!(manager.status(&id).unwrap().unwrap().committed_offset, 4);
    drop(upload);
    let restarted = fixture.manager();
    let mut resumed = restarted.start(spec.clone(), Some(&id)).unwrap();
    assert_eq!(resumed.status().received_offset, 4);
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcd");
    resumed.write_chunk(4, b"wxyz").unwrap();
    resumed.finish(&digest(b"abcdwxyz")).unwrap();
    assert_eq!(fs::read(spec.path).unwrap(), b"abcdwxyz");
}

#[test]
fn restart_rolls_back_an_interrupted_checkpoint_before_reporting_status() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(8);
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    upload.write_chunk(4, b"ef").unwrap();
    let interrupted = catch_unwind(AssertUnwindSafe(|| {
        upload.checkpoint_with_sync(|_| panic!("The receiver stopped after the rename."))
    }));
    assert!(interrupted.is_err());
    drop(upload);
    let restarted = fixture.manager();
    assert_eq!(restarted.status(&id).unwrap().unwrap().committed_offset, 4);
    let resumed = restarted.start(spec, Some(&id)).unwrap();
    assert_eq!(resumed.status().received_offset, 4);
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcd");
}

#[test]
fn incomplete_creation_cannot_claim_or_delete_an_unrelated_replacement() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(4);
    let upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.status().transfer_id;
    drop(upload);
    let record = fixture.record(&id);
    let mut intent: serde_json::Value =
        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    intent["identity"] = serde_json::Value::Null;
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    let path = fixture.partial(&id);
    fs::rename(&path, fixture.write.join("original")).unwrap();
    fs::write(&path, b"unrelated").unwrap();
    assert!(manager.status(&id).is_err());
    assert!(manager.start(spec, Some(&id)).is_err());
    assert!(manager.cancel(&id).is_err());
    let restarted = fixture.manager();
    assert!(restarted.status(&id).unwrap().is_none());
    assert_eq!(fs::read(path).unwrap(), b"unrelated");
}

fn start_backup(fixture: &Fixture) -> (Upload, Pending, PathBuf) {
    let manager = fixture.manager();
    let mut spec = fixture.spec(8);
    spec.finish = FinishStep::SnapshotThenReplace;
    fs::write(&spec.path, b"original").unwrap();
    let mut upload = manager.start(spec, None).unwrap();
    upload.write_chunk(0, b"abcd").unwrap();
    let backup = fixture.write.join("backup");
    fs::create_dir(&backup).unwrap();
    let destination = Location::at(&backup.join("snapshot.bak")).unwrap();
    let mut pending = manager
        .store
        .begin_backup(&upload.record, &destination)
        .unwrap();
    pending.file.write_all(b"part").unwrap();
    let path = backup.join(&pending.location.name);
    (upload, pending, path)
}

#[test]
fn startup_removes_only_the_tracked_interrupted_backup() {
    let fixture = Fixture::new();
    let (upload, pending, path) = start_backup(&fixture);
    let id = upload.status().transfer_id;
    let unrelated = path.with_file_name(format!(".opnsense.{}.tmp", new_id().unwrap()));
    fs::write(&unrelated, b"unrelated").unwrap();
    let active = fixture.manager();
    assert!(active.status(&id).unwrap().is_some());
    assert_eq!(fs::read(&path).unwrap(), b"part");
    // Preserve the temporary file across Drop to simulate process termination.
    let saved = path.with_file_name("saved");
    fs::rename(&path, &saved).unwrap();
    drop(pending);
    fs::rename(saved, &path).unwrap();
    drop(upload);
    let restarted = fixture.manager();
    assert!(!path.exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    assert_eq!(
        fs::read(fixture.write.join("payload")).unwrap(),
        b"original"
    );
    assert_eq!(restarted.status(&id).unwrap().unwrap().committed_offset, 4);
}

#[test]
fn startup_preserves_an_unrelated_file_at_the_recorded_backup_path() {
    let fixture = Fixture::new();
    let (upload, pending, path) = start_backup(&fixture);
    fs::rename(&path, path.with_file_name("original")).unwrap();
    fs::write(&path, b"unrelated").unwrap();
    drop(pending);
    drop(upload);
    let _restarted = fixture.manager();
    assert_eq!(fs::read(path).unwrap(), b"unrelated");
}
