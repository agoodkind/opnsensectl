use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::path::PathBuf;
use std::time::SystemTime;

use chrono::DateTime;
use chrono::Utc;
use rustix::fs::OFlags;
use serde::Deserialize;
use serde::Serialize;

use super::Receipt;
use super::TransferManager;
use super::corrupt;
use super::files::Directory;
use super::files::Location;
use super::files::validate_mode;
use super::invalid;
use super::receive::Payload;
use super::store::Record;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FinishStep {
    Replace,
    SnapshotThenReplace,
    Stage,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UploadSpec {
    pub path: PathBuf,
    pub total_bytes: u64,
    /// A sender that supplies the digest only at completion can omit this value.
    pub sha256_hex: Option<String>,
    pub mode: u32,
    pub finish: FinishStep,
    pub label: String,
}

impl UploadSpec {
    pub(super) fn validate(&mut self) -> io::Result<()> {
        validate_mode(self.mode)?;
        if self.path.to_str().is_none() {
            return Err(invalid("The upload requires a UTF-8 path."));
        }
        if self.label.contains(['/', '\\']) || self.label.chars().any(char::is_control) {
            return Err(invalid(
                "A snapshot label cannot contain path separators or control characters.",
            ));
        }
        if let Some(hash) = &mut self.sha256_hex {
            if !valid_digest(hash) {
                return Err(invalid("A SHA-256 digest requires 64 hexadecimal digits."));
            }
            hash.make_ascii_lowercase();
        }
        Ok(())
    }
}

pub(super) fn valid_digest(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransferStatus {
    pub transfer_id: String,
    pub path: PathBuf,
    pub total_bytes: u64,
    pub received_offset: u64,
    pub committed_offset: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Completion {
    pub receipt: Receipt,
    pub backup_path: Option<PathBuf>,
    pub staged_path: Option<PathBuf>,
}

/// Dropping an upload releases its file lock. A resumed upload can recover
/// the last checkpoint. Call checkpoint before closing a disconnected stream
/// to retain the bytes after the last automatic checkpoint.
pub struct Upload {
    pub(super) manager: TransferManager,
    pub(super) record: Record,
    pub(super) file: File,
    pub(super) partial: Location,
    pub(super) payload: Payload,
    pub(super) failed: bool,
}

impl Upload {
    pub fn status(&self) -> TransferStatus {
        self.record.status(self.payload.received)
    }

    fn check_active(&self) -> io::Result<()> {
        if self.failed {
            return Err(corrupt(
                "Resume the upload from its last successful checkpoint.",
            ));
        }
        self.partial.check_identity(&self.file)
    }

    pub fn write_chunk(&mut self, offset: u64, data: &[u8]) -> io::Result<TransferStatus> {
        self.check_active()?;
        self.failed = true;
        self.payload.append(
            offset,
            data,
            Some(self.record.spec.total_bytes),
            &mut self.file,
        )?;
        self.failed = false;
        if self.payload.received - self.record.committed_offset
            >= self.manager.store.checkpoint_bytes
        {
            return self.checkpoint();
        }
        Ok(self.status())
    }

    pub fn checkpoint(&mut self) -> io::Result<TransferStatus> {
        self.checkpoint_with_sync(Directory::sync)
    }

    pub(super) fn checkpoint_with_sync(
        &mut self,
        sync: impl FnOnce(&Directory) -> io::Result<()>,
    ) -> io::Result<TransferStatus> {
        self.file.flush()?;
        self.file.sync_all()?;
        let store = &self.manager.store;
        let _guard = store.records.lock()?;
        self.check_active()?;
        let mut next = self.record.clone();
        next.committed_offset = self.payload.received;
        next.prefix_sha256 = self.payload.receipt().sha256_hex;
        store.checkpoint(&self.record, &next, sync)?;
        self.record = next;
        Ok(self.status())
    }

    pub fn finish(mut self, sha256_hex: &str) -> io::Result<Completion> {
        let result = self.commit(sha256_hex);
        if result.is_err() {
            self.manager.cancel(&self.record.transfer_id)?;
        }
        result
    }

    /// Validate the exact bytes the configuration editor publishes. The editor
    /// serializes replacement and backup with concurrent configuration edits.
    pub fn finish_configuration(
        mut self,
        expected: &str,
        configuration: &crate::configuration::ConfigStore,
        cancelled: impl Fn() -> bool,
    ) -> anyhow::Result<Completion> {
        let result = (|| -> anyhow::Result<Completion> {
            let receipt = self.verify(expected)?;
            let store = &self.manager.store;
            let _guard = store.records.lock()?;
            self.check_active()?;
            self.file.rewind()?;
            let mut bytes = Vec::new();
            self.file.read_to_end(&mut bytes)?;
            if Receipt::from_bytes(&bytes) != receipt {
                return Err(corrupt("The configuration changed after verification.").into());
            }
            let backup = configuration.replace(&bytes, &self.record.spec.label, cancelled)?;
            Ok(Completion {
                receipt,
                backup_path: Some(backup.path),
                staged_path: None,
            })
        })();
        self.manager.cancel(&self.record.transfer_id)?;
        result
    }

    fn verify(&mut self, sha256_hex: &str) -> io::Result<Receipt> {
        self.check_active()?;
        let receipt = self.payload.receipt();
        let spec = &self.record.spec;
        receipt.check_size(spec.total_bytes)?;
        receipt.check_digest(sha256_hex)?;
        if let Some(expected) = &spec.sha256_hex {
            receipt.check_digest(expected)?;
        }
        self.file.flush()?;
        receipt.verify_file(&mut self.file)?;
        Ok(receipt)
    }

    fn commit(&mut self, sha256_hex: &str) -> io::Result<Completion> {
        let receipt = self.verify(sha256_hex)?;
        let spec = &self.record.spec;
        let store = &self.manager.store;
        let _guard = store.records.lock()?;
        let target = store.target(&spec.path)?;
        let partial = self.record.partial(&target);
        partial.check_identity(&self.file)?;
        let mut result = Completion {
            receipt,
            backup_path: None,
            staged_path: None,
        };
        let destination = match spec.finish {
            FinishStep::Replace => target,
            FinishStep::SnapshotThenReplace => {
                result.backup_path = self.snapshot(&target)?;
                target
            }
            FinishStep::Stage => {
                let path = spec.path.with_added_extension("staged");
                let staged = store.target(&path)?;
                result.staged_path = Some(path);
                staged
            }
        };
        partial.publish(&self.file, &destination, spec.mode)?;
        store.location(&self.record.transfer_id)?.remove()?;
        Ok(result)
    }

    fn snapshot(&self, target: &Location) -> io::Result<Option<PathBuf>> {
        if !target.exists()? {
            return Ok(None);
        }
        let mut source = target.open(OFlags::RDONLY)?;
        let backup = target.directory.child(OsStr::new("backup"), true)?;
        let now = DateTime::<Utc>::from(SystemTime::now());
        let mut name = target.name.clone();
        name.push(format!(".{}", now.format("%Y%m%dT%H%M%SZ")));
        let spec = &self.record.spec;
        if !spec.label.is_empty() {
            name.push("-");
            name.push(&spec.label);
        }
        let mut candidate = name.clone();
        candidate.push(".bak");
        if backup.file(&candidate).exists()? {
            name.push(format!(".{}.bak", self.record.transfer_id));
            candidate = name;
        }
        let destination = backup.file(&candidate);
        let mut pending = self
            .manager
            .store
            .begin_backup(&self.record, &destination)?;
        io::copy(&mut source, &mut pending.file)?;
        pending.publish(&destination, 0o600)?;
        Ok(Some(spec.path.with_file_name("backup").join(candidate)))
    }
}
