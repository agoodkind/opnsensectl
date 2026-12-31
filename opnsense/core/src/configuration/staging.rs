//! Recover an interrupted XML write while the configuration directory is locked.
use super::ConfigStore;
use crate::transfer::Location;
use crate::transfer::Pending;
use crate::transfer::XML_PREFIX;
use crate::transfer::new_id;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use rustix::fs::OFlags;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::fs::File;
use std::fs::Metadata;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteRecord {
    nonce: String,
    backup: bool,
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl WriteRecord {
    fn matches(&self, metadata: &Metadata) -> bool {
        metadata.nlink() == 1
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && metadata.created().ok() == self.created
    }
}

impl ConfigStore {
    #[cfg(feature = "vm-validation")]
    pub(super) fn observe_cancellation(
        &self,
        operation: &str,
        pending: &Pending,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        use std::io::Read;
        use std::time::Duration;
        use std::time::Instant;

        let root = Path::new("/tmp/oss162-validation/xml");
        if self.path != root.join("config.xml") || self.backup_dir != root.join("backup") {
            return Ok(());
        }
        let arm = Location::at(&root.join("arm"))?;
        if !arm.exists()? {
            return Ok(());
        }
        let mut marker = arm.open(OFlags::RDONLY)?;
        ensure!(
            marker.metadata()?.len() <= 32,
            "Invalid XML experiment marker"
        );
        let mut requested = String::new();
        marker.read_to_string(&mut requested)?;
        ensure!(
            requested.trim() == operation,
            "The XML experiment expected a different operation"
        );
        pending.file.sync_all()?;
        pending.location.check_identity(&pending.file)?;
        let bytes = pending.file.metadata()?.len();
        ensure!(
            bytes == super::CHUNK_SIZE as u64,
            "Expected a complete first XML chunk"
        );
        let directory = if operation == "backup" {
            &self.backup_dir
        } else {
            root
        };
        let evidence = serde_json::to_vec(&serde_json::json!({
            "operation": operation,
            "path": directory.join(&pending.location.name),
            "bytes": bytes,
        }))?;
        let ready = root.join("ready.json");
        let observed = root.join("cancelled.json");
        ensure!(
            !ready.try_exists()? && !observed.try_exists()?,
            "Remove previous XML experiment results"
        );
        crate::transfer::atomic_write(&ready, &evidence, 0o600)?;
        // Configuration RPCs run this writer on a blocking thread. Only the caller can cancel.
        let started = Instant::now();
        loop {
            if let Err(error) = super::check_cancelled(cancelled) {
                crate::transfer::atomic_write(&observed, &evidence, 0o600)?;
                return Err(error.into());
            }
            ensure!(
                started.elapsed() < Duration::from_secs(30),
                "Timed out waiting for XML RPC cancellation"
            );
            std::thread::park_timeout(Duration::from_millis(10));
        }
    }

    fn writer_prefix(&self) -> String {
        let key = Sha256::digest(self.path.as_os_str().as_encoded_bytes());
        format!("{XML_PREFIX}{key:x}")
    }

    fn record_path(&self) -> PathBuf {
        self.path
            .with_file_name(format!("{}.pending", self.writer_prefix()))
    }

    // The record never supplies a path. Only the configured destinations can own a file.
    fn staging_path(&self, nonce: &str, backup: bool) -> Result<PathBuf> {
        ensure!(
            nonce.len() == 32 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid XML write identifier"
        );
        let directory = if backup {
            &self.backup_dir
        } else {
            self.parent()?
        };
        Ok(directory.join(format!("{}.{nonce}.tmp", self.writer_prefix())))
    }

    pub(super) fn recover_on_startup(&self) -> Result<()> {
        if self.record_path().try_exists()? {
            let directory = File::open(self.parent()?)?;
            match directory.try_lock() {
                Ok(()) => self.recover_write()?,
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(super) fn recover_write(&self) -> Result<()> {
        let location = Location::at(&self.record_path())?;
        if !location.exists()? {
            return Ok(());
        }
        let marker = location.open(OFlags::RDONLY)?;
        location.check_identity(&marker)?;
        let metadata = marker.metadata()?;
        ensure!(
            metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & 0o077 == 0
                && metadata.len() <= 1024,
            "Invalid XML write record"
        );
        let record: WriteRecord =
            serde_json::from_reader(&marker).context("Read the interrupted XML write record")?;
        let path = self.staging_path(&record.nonce, record.backup)?;
        let staged = Location::at(&path)?;
        if staged.exists()? {
            let file = staged.open(OFlags::RDONLY)?;
            if record.matches(&file.metadata()?) {
                file.try_lock()
                    .context("The XML staging file still has a writer")?;
                staged.check_identity(&file)?;
                staged.remove()?;
            }
        }
        location.check_identity(&marker)?;
        location.remove()?;
        Ok(())
    }

    pub(super) fn write_xml(
        &self,
        path: &Path,
        write: impl FnOnce(Pending, &Location) -> Result<()>,
    ) -> Result<()> {
        let target = Location::at(path)?;
        let location = Location::at(&self.record_path())?;
        ensure!(!location.exists()?, "Recover the previous XML write first");
        let nonce = new_id()?;
        let backup = path != self.path;
        let staged = Location::at(&self.staging_path(&nonce, backup)?)?;
        let pending = Pending::create(staged)?;
        pending.file.try_lock()?;
        let metadata = pending.file.metadata()?;
        let record = WriteRecord {
            nonce,
            backup,
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        };
        // Publish ownership before writing any configuration bytes.
        let mut marker = Pending::new(&location)?;
        marker.file.write_all(&serde_json::to_vec(&record)?)?;
        let identity = marker.file.try_clone()?;
        marker.publish(&location, 0o600)?;
        let result = write(pending, &target);
        location.check_identity(&identity)?;
        location.remove()?;
        result
    }
}
