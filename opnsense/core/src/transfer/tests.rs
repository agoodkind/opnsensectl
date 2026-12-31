use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use tempfile::TempDir;

use super::*;

mod receive;
mod recovery;
mod uploads;
mod watchdog;

struct Fixture {
    _root: TempDir,
    read: PathBuf,
    write: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let read = base.join("read");
        let write = base.join("write");
        fs::create_dir(&read).unwrap();
        fs::create_dir(&write).unwrap();
        Self {
            _root: root,
            read,
            write,
            state: base.join("state"),
        }
    }

    fn manager(&self) -> TransferManager {
        let policy = PathPolicy::new(vec![self.read.clone()], vec![self.write.clone()]);
        TransferManager::new(policy, self.state.clone(), GC_AGE, 4).unwrap()
    }

    fn spec(&self, size: u64) -> UploadSpec {
        UploadSpec {
            path: self.write.join("payload"),
            total_bytes: size,
            sha256_hex: None,
            mode: 0o640,
            finish: FinishStep::Replace,
            label: String::new(),
        }
    }

    fn partial(&self, id: &str) -> PathBuf {
        self.write.join(format!(".payload.upload.{id}"))
    }

    fn record(&self, id: &str) -> PathBuf {
        self.state.join(format!("{id}.json"))
    }
}

fn digest(bytes: &[u8]) -> String {
    Receipt::from_bytes(bytes).sha256_hex
}

#[test]
fn atomic_replacement_sets_permissions_and_preserves_a_directory_on_failure() {
    let fixture = Fixture::new();
    let path = fixture.write.join("file");
    fs::write(&path, b"old").unwrap();
    atomic_write(&path, b"new", 0o640).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(atomic_write(&fixture.write, b"wrong", 0o600).is_err());
    assert_eq!(fs::read_dir(&fixture.write).unwrap().count(), 1);
}

#[test]
fn policy_rejects_invalid_paths_and_enforces_direction_before_creating_files() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut spec = fixture.spec(0);
    let source = fixture.read.join("source");
    fs::write(&source, b"original").unwrap();
    let mut content = Vec::new();
    manager
        .open_read(&source)
        .unwrap()
        .read_to_end(&mut content)
        .unwrap();
    assert_eq!(content, b"original");
    spec.path = source.clone();
    assert!(manager.start(spec.clone(), None).is_err());
    for path in [
        PathBuf::new(),
        PathBuf::from("relative"),
        fixture.write.clone(),
        fixture.write.join("../write/payload"),
        fixture.write.with_file_name("write-other").join("payload"),
        fixture.write.join("missing/payload"),
        fixture.write.join("payload/."),
    ] {
        spec.path = path;
        assert!(manager.open_read(&spec.path).is_err());
        assert!(manager.start(spec.clone(), None).is_err());
    }
    assert_eq!(fs::read(&source).unwrap(), b"original");
    assert_eq!(fs::read_dir(&fixture.write).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&fixture.state).unwrap().count(), 0);
}

#[test]
fn symbolic_links_cannot_redirect_reads_writes_or_snapshot_copies() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut spec = fixture.spec(1);
    let actual = fixture.write.join("real");
    fs::write(&actual, b"original").unwrap();
    symlink(&actual, &spec.path).unwrap();
    symlink(&fixture.read, fixture.write.join("nested")).unwrap();
    fs::write(fixture.read.join("source"), b"original").unwrap();
    for path in [spec.path.clone(), fixture.write.join("nested/source")] {
        spec.path = path;
        assert!(manager.open_read(&spec.path).is_err());
        assert!(manager.start(spec.clone(), None).is_err());
    }
    spec.path = actual.clone();
    spec.finish = FinishStep::SnapshotThenReplace;
    symlink(&fixture.read, fixture.write.join("backup")).unwrap();
    let mut upload = manager.start(spec, None).unwrap();
    upload.write_chunk(0, b"x").unwrap();
    assert!(upload.finish(&digest(b"x")).is_err());
    assert_eq!(fs::read(&actual).unwrap(), b"original");
    assert_eq!(fs::read_dir(&fixture.read).unwrap().count(), 1);
}

#[test]
fn state_and_partial_files_cannot_serve_as_remote_destinations() {
    let fixture = Fixture::new();
    let policy = PathPolicy::new(vec![], vec![fixture.write.clone(), fixture.state.clone()]);
    let manager = TransferManager::new(policy, fixture.state.clone(), GC_AGE, 4).unwrap();
    let mut spec = fixture.spec(0);
    let upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.status().transfer_id;
    for path in [fixture.record(&id), fixture.partial(&id)] {
        spec.path = path;
        assert!(manager.open_read(&spec.path).is_err());
        assert!(manager.start(spec.clone(), None).is_err());
    }
    for invalid in ["", ".", "../state", "invalid"] {
        assert!(manager.status(invalid).is_err());
        assert!(manager.cancel(invalid).is_err());
    }
    assert!(manager.cancel(&id).unwrap());
}
