use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use rustix::fs::OFlags;
use serde::Deserialize;
use serde::Serialize;

use super::FinishStep;
use super::PathPolicy;
use super::Receipt;
use super::TransferStatus;
use super::Upload;
use super::UploadSpec;
use super::corrupt;
use super::denied;
use super::files::Directory;
use super::files::Location;
use super::files::Pending;
use super::files::is_pending;
use super::files::validate_absolute;
use super::files::write_at;
use super::invalid;
use super::new_id;
use super::receive::Payload;
use super::upload::valid_digest;
use super::valid_id;

#[derive(Clone)]
pub struct TransferManager {
    pub(super) store: Arc<Store>,
}

pub(super) struct Store {
    policy: PathPolicy,
    state_dir: PathBuf,
    pub records: Directory,
    max_age: Duration,
    pub checkpoint_bytes: u64,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub transfer_id: String,
    pub spec: UploadSpec,
    pub committed_offset: u64,
    pub prefix_sha256: String,
    identity: Option<Identity>,
    pending_backup: Option<Backup>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    name: String,
    identity: Identity,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if metadata.nlink() != 1 {
            return Err(denied("The transfer requires a private staging file."));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl Record {
    pub fn partial(&self, target: &Location) -> Location {
        let mut name = OsString::from(".");
        name.push(&target.name);
        name.push(format!(".upload.{}", self.transfer_id));
        target.directory.file(name)
    }

    pub fn status(&self, received_offset: u64) -> TransferStatus {
        TransferStatus {
            transfer_id: self.transfer_id.clone(),
            path: self.spec.path.clone(),
            total_bytes: self.spec.total_bytes,
            received_offset,
            committed_offset: self.committed_offset,
        }
    }

    fn check_file(&self, file: &File) -> io::Result<()> {
        let current = Identity::read(file)?;
        if self.identity.as_ref() != Some(&current) {
            return Err(denied(
                "The partial file does not match the saved transfer.",
            ));
        }
        Ok(())
    }
}

impl TransferManager {
    pub fn new(
        policy: PathPolicy,
        state_dir: PathBuf,
        max_age: Duration,
        checkpoint_bytes: u64,
    ) -> io::Result<Self> {
        validate_absolute(&state_dir)?;
        if checkpoint_bytes == 0 {
            return Err(invalid("The checkpoint interval must exceed zero bytes."));
        }
        let records = Directory::open(&state_dir, true)?;
        let store = Arc::new(Store {
            policy,
            state_dir,
            records,
            max_age,
            checkpoint_bytes,
        });
        store.sweep(true, SystemTime::now())?;
        Ok(Self { store })
    }

    pub fn open_read(&self, path: &Path) -> io::Result<File> {
        self.store
            .policy
            .resolve(path, false, &self.store.state_dir)?
            .open(OFlags::RDONLY)
    }

    pub fn start(&self, mut spec: UploadSpec, resume_id: Option<&str>) -> io::Result<Upload> {
        spec.validate()?;
        let target = self.store.target(&spec.path)?;
        target.exists()?;
        let guard = self.store.records.lock()?;
        let (record, mut file) = if let Some(id) = resume_id {
            let mut record = self.store.load(id)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "The requested transfer does not exist.",
                )
            })?;
            if record.spec != spec {
                return Err(invalid(
                    "The upload parameters differ from the saved transfer.",
                ));
            }
            let file = record.partial(&target).open(OFlags::RDWR)?;
            file.try_lock()?;
            record.check_file(&file)?;
            self.store.clear_backup(&mut record)?;
            (record, file)
        } else {
            self.store.create(spec, &target)?
        };
        drop(guard);

        // Rebuild the rolling hash before discarding any uncommitted suffix.
        let prefix = Receipt {
            total_bytes: record.committed_offset,
            sha256_hex: record.prefix_sha256.clone(),
        };
        let payload = Payload::restore(&mut file, &prefix)?;
        file.set_len(record.committed_offset)?;
        let partial = record.partial(&target);
        partial.check_identity(&file)?;
        Ok(Upload {
            manager: self.clone(),
            record,
            file,
            partial,
            payload,
            failed: false,
        })
    }

    /// An inactive transfer can recover only the bytes in the last checkpoint.
    pub fn status(&self, id: &str) -> io::Result<Option<TransferStatus>> {
        let _guard = self.store.records.lock()?;
        let Some(record) = self.store.load(id)? else {
            return Ok(None);
        };
        let target = self.store.target(&record.spec.path)?;
        let file = record.partial(&target).open(OFlags::RDONLY)?;
        record.check_file(&file)?;
        let received = match file.try_lock() {
            Ok(()) => record.committed_offset,
            Err(TryLockError::WouldBlock) => file.metadata()?.len(),
            Err(TryLockError::Error(error)) => return Err(error),
        };
        Ok(Some(record.status(received)))
    }

    pub fn cancel(&self, id: &str) -> io::Result<bool> {
        let _guard = self.store.records.lock()?;
        let Some(record) = self.store.load(id)? else {
            return Ok(false);
        };
        if record.identity.is_none() {
            return Err(denied("The transfer lacks a verified file identity."));
        }
        self.store.remove_backup(&record)?;
        if let Some(partial) = self.store.existing_partial(&record)? {
            let file = partial.open(OFlags::RDONLY)?;
            record.check_file(&file)?;
            partial.remove()?;
        }
        self.store.location(id)?.remove()?;
        Ok(true)
    }

    pub fn gc(&self) -> io::Result<usize> {
        self.store.sweep(false, SystemTime::now())
    }
}

impl Store {
    fn existing_partial(&self, record: &Record) -> io::Result<Option<Location>> {
        let target = match self.target(&record.spec.path) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let partial = record.partial(&target);
        Ok(partial.exists()?.then_some(partial))
    }

    pub fn target(&self, path: &Path) -> io::Result<Location> {
        self.policy.resolve(path, true, &self.state_dir)
    }

    pub fn location(&self, id: &str) -> io::Result<Location> {
        if !valid_id(id) {
            return Err(invalid(
                "A transfer ID requires 32 lowercase hexadecimal digits.",
            ));
        }
        Ok(self.records.file(format!("{id}.json")))
    }

    fn load(&self, id: &str) -> io::Result<Option<Record>> {
        let location = self.location(id)?;
        let previous = self.records.file(format!("{id}.rollback"));
        if previous.exists()? {
            // An interrupted checkpoint left a rollback copy. Restore this
            // copy under the directory lock before reporting an offset.
            let file = previous.open(OFlags::RDWR)?;
            let record = Self::decode(id, &file)?;
            previous.publish(&file, &location, 0o600)?;
            return Ok(Some(record));
        }
        if !location.exists()? {
            return Ok(None);
        }
        let file = location.open(OFlags::RDONLY)?;
        Self::decode(id, &file).map(Some)
    }

    fn decode(id: &str, file: &File) -> io::Result<Record> {
        let mut record: Record = serde_json::from_reader(BufReader::new(file))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        record.spec.validate()?;
        if record.transfer_id != id
            || !valid_digest(&record.prefix_sha256)
            || record.committed_offset > record.spec.total_bytes
            || record.identity.is_none()
                && (record.committed_offset != 0 || record.pending_backup.is_some())
            || record.pending_backup.as_ref().is_some_and(|pending| {
                !is_pending(&pending.name) || record.spec.finish != FinishStep::SnapshotThenReplace
            })
        {
            return Err(corrupt(
                "The transfer record contains inconsistent metadata.",
            ));
        }
        Ok(record)
    }

    pub fn save(&self, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record)?;
        write_at(&self.location(&record.transfer_id)?, &bytes, 0o600)
    }

    pub fn checkpoint(
        &self,
        previous: &Record,
        next: &Record,
        sync: impl FnOnce(&Directory) -> io::Result<()>,
    ) -> io::Result<()> {
        let id = &previous.transfer_id;
        if self.load(id)?.as_ref() != Some(previous) {
            return Err(corrupt(
                "The transfer record changed before the checkpoint.",
            ));
        }
        let location = self.location(id)?;
        let mut pending = Pending::new(&location)?;
        pending.file.write_all(&serde_json::to_vec(next)?)?;
        let rollback = self.records.file(format!("{id}.rollback"));
        write_at(&rollback, &serde_json::to_vec(previous)?, 0o600)?;
        let publication = pending
            .rename(&location, 0o600)
            .and_then(|()| sync(&self.records))
            .and_then(|()| rollback.remove());
        if let Err(error) = publication {
            if rollback.exists()? {
                self.load(id)?;
            } else {
                // Restore the saved offset if directory sync fails after unlink.
                self.save(previous)?;
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn begin_backup(&self, record: &Record, destination: &Location) -> io::Result<Pending> {
        let pending = Pending::new(destination)?;
        pending.file.try_lock()?;
        let mut next = record.clone();
        next.pending_backup = Some(Backup {
            name: pending
                .location
                .name
                .to_str()
                .ok_or_else(|| invalid("The backup requires a UTF-8 name."))?
                .to_owned(),
            identity: Identity::read(&pending.file)?,
        });
        self.save(&next)?;
        Ok(pending)
    }

    fn remove_backup(&self, record: &Record) -> io::Result<()> {
        let Some(saved) = &record.pending_backup else {
            return Ok(());
        };
        let backup = self
            .target(&record.spec.path)
            .and_then(|target| target.directory.child(OsStr::new("backup"), false));
        let directory = match backup {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let location = directory.file(&saved.name);
        if location.exists()? {
            let file = location.open(OFlags::RDONLY)?;
            if Identity::read(&file)? == saved.identity {
                file.try_lock()?;
                location.check_identity(&file)?;
                location.remove()?;
            }
        }
        Ok(())
    }

    fn clear_backup(&self, record: &mut Record) -> io::Result<()> {
        if record.pending_backup.is_some() {
            self.remove_backup(record)?;
            record.pending_backup = None;
            self.save(record)?;
        }
        Ok(())
    }

    fn create(&self, spec: UploadSpec, target: &Location) -> io::Result<(Record, File)> {
        let mut record = Record {
            transfer_id: new_id()?,
            spec,
            committed_offset: 0,
            prefix_sha256: Receipt::from_bytes(&[]).sha256_hex,
            identity: None,
            pending_backup: None,
        };
        let location = self.location(&record.transfer_id)?;
        let partial = record.partial(target);
        if location.exists()? || partial.exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The transfer ID already exists.",
            ));
        }
        // Save the intended path first so startup can find an interrupted creation.
        self.save(&record)?;
        let file = match partial.create() {
            Ok(file) => file,
            Err(error) => {
                location.remove()?;
                return Err(error);
            }
        };
        file.try_lock()?;
        record.identity = Some(Identity::read(&file)?);
        partial.directory.sync()?;
        self.save(&record)?;
        Ok((record, file))
    }

    pub fn sweep(&self, startup: bool, now: SystemTime) -> io::Result<usize> {
        let _guard = self.records.lock()?;
        let mut removed = 0;
        for entry in self.records.entries()? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
                continue;
            };
            let Some(mut record) = self.load(id)? else {
                continue;
            };
            let location = self.location(id)?;
            if record.identity.is_none() {
                // An interrupted creation never established ownership of a file.
                location.remove()?;
                removed += 1;
                continue;
            }
            let modified = location.open(OFlags::RDONLY)?.metadata()?.modified()?;
            let expired = now
                .duration_since(modified)
                .is_ok_and(|age| age >= self.max_age);
            match self.clear_backup(&mut record) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                other => other?,
            }
            if let Some(partial) = self.existing_partial(&record)? {
                if !expired && !(startup && record.committed_offset == 0) {
                    continue;
                }
                let file = partial.open(OFlags::RDONLY)?;
                match file.try_lock() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Error(error)) => return Err(error),
                }
                record.check_file(&file)?;
                partial.remove()?;
            }
            location.remove()?;
            removed += 1;
        }
        Ok(removed)
    }
}
