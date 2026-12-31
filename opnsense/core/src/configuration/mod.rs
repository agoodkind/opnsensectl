//! Configuration operations use blocking filesystem calls. Async callers should
//! run them with `spawn_blocking`.

mod staging;
mod transform;
mod xml;

#[cfg(test)]
mod tests;

use std::fs;
use std::fs::File;
use std::fs::Permissions;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use chrono::DateTime;
use chrono::Utc;
use rustix::fs::Mode;
use rustix::fs::OFlags;

pub use transform::transform;
pub use xml::validate;

use crate::transfer::CHUNK_SIZE;
use crate::transfer::Location;
use crate::transfer::Pending;
use crate::transfer::new_id;

#[derive(Clone, Debug)]
pub enum Edit {
    Set { xpath: String, value: String },
    Delete(String),
    StripGatewayV6,
    InjectGatewayV6(String),
}

impl Edit {
    fn label(&self) -> &'static str {
        match self {
            Self::Set { .. } => "xpath-set",
            Self::Delete(_) => "xpath-delete",
            Self::StripGatewayV6 => "strip-gatewayv6",
            Self::InjectGatewayV6(_) => "inject-gatewayv6",
        }
    }
}

#[derive(Debug)]
pub struct Change {
    pub changed_count: u64,
    pub backup_path: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Backup {
    pub path: PathBuf,
    pub size: u64,
}

struct Current {
    bytes: Vec<u8>,
    mode: u32,
    owner: u32,
    group: u32,
}

#[derive(Clone)]
pub struct ConfigStore {
    path: PathBuf,
    backup_dir: PathBuf,
    now: fn() -> SystemTime,
    write: fn(&mut File, &[u8]) -> io::Result<()>,
    persist: fn(Pending, &Location) -> io::Result<()>,
}

impl ConfigStore {
    /// Read configuration and backup paths from opnsensed settings. Remote clients choose only backup labels.
    pub fn new(path: PathBuf, backup_dir: PathBuf) -> Result<Self> {
        ensure!(
            path.file_name().is_some(),
            "Supply a configuration file path."
        );
        for location in [&path, &backup_dir] {
            ensure!(
                !location.as_os_str().is_empty()
                    && !location
                        .components()
                        .any(|part| part == Component::ParentDir),
                "Supply a configuration path without parent references."
            );
        }
        let store = Self {
            path: std::path::absolute(path)?,
            backup_dir: std::path::absolute(backup_dir)?,
            now: SystemTime::now,
            write: File::write_all,
            persist: Pending::rename_synced,
        };
        store.recover_on_startup()?;
        Ok(store)
    }

    pub fn query(&self, xpath: &str) -> Result<Vec<String>> {
        let current = self.read()?;
        xml::query(str::from_utf8(&current.bytes)?, xpath)
    }

    pub fn edit(&self, edit: Edit, cancelled: impl Fn() -> bool) -> Result<Change> {
        let directory = self.lock()?;
        check_cancelled(&cancelled)?;
        let current = self.read()?;
        let mut updated = str::from_utf8(&current.bytes)?.to_owned();
        let count = xml::edit(&mut updated, &edit)?;
        if count == 0 || updated.as_bytes() == current.bytes {
            return Ok(Change {
                changed_count: 0,
                backup_path: None,
            });
        }
        let backup = self.publish(
            &directory,
            &current,
            updated.as_bytes(),
            edit.label(),
            cancelled,
        )?;
        Ok(Change {
            changed_count: count,
            backup_path: Some(backup.path),
        })
    }

    pub fn backup(&self, label: &str) -> Result<Backup> {
        self.backup_while_active(label, || false)
    }

    pub fn backup_while_active(&self, label: &str, cancelled: impl Fn() -> bool) -> Result<Backup> {
        let _directory = self.lock()?;
        check_cancelled(&cancelled)?;
        self.snapshot(
            &self.read()?.bytes,
            label,
            cancelled,
            #[cfg(feature = "vm-validation")]
            true,
        )
    }

    pub fn replace(
        &self,
        bytes: &[u8],
        label: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Backup> {
        let directory = self.lock()?;
        check_cancelled(&cancelled)?;
        self.publish(&directory, &self.read()?, bytes, label, cancelled)
    }

    fn parent(&self) -> Result<&Path> {
        self.path
            .parent()
            .context("The configuration requires a parent directory.")
    }

    // Replacing the file changes its inode. A lock on the directory still
    // serializes the next writer, including one using another store instance.
    fn lock(&self) -> Result<File> {
        let directory = File::open(self.parent()?)?;
        directory
            .lock()
            .context("Cannot lock the configuration directory.")?;
        self.recover_write()?;
        Ok(directory)
    }

    fn read(&self) -> Result<Current> {
        let parent = self.parent()?;
        ensure!(
            parent.canonicalize()? == parent,
            "The configuration directory cannot contain symbolic links."
        );
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let mut file = File::from(
            rustix::fs::open(&self.path, flags, Mode::empty())
                .with_context(|| format!("Cannot open {}.", self.path.display()))?,
        );
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file(),
            "The configuration must be a regular file."
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Current {
            bytes,
            mode: metadata.permissions().mode() & 0o777,
            owner: metadata.uid(),
            group: metadata.gid(),
        })
    }

    fn snapshot(
        &self,
        bytes: &[u8],
        label: &str,
        cancelled: impl Fn() -> bool,
        #[cfg(feature = "vm-validation")] standalone: bool,
    ) -> Result<Backup> {
        fs::create_dir_all(&self.backup_dir).context("Cannot create the backup directory.")?;
        let timestamp = DateTime::<Utc>::from((self.now)());
        let mut stem = timestamp.format("%Y%m%d-%H%M%S").to_string();
        if !label.is_empty() {
            stem.push('-');
            stem.extend(label.bytes().take(32).map(|byte| match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => char::from(byte),
                _ => '_',
            }));
        }
        let path = self.backup_dir.join(format!("{stem}-{}.xml", new_id()?));
        ensure!(!path.try_exists()?, "The backup path already exists.");
        self.write_xml(&path, |mut pending, target| {
            for chunk in bytes.chunks(CHUNK_SIZE) {
                pending.file.write_all(chunk)?;
                #[cfg(feature = "vm-validation")]
                if standalone {
                    self.observe_cancellation("backup", &pending, &cancelled)?;
                }
                check_cancelled(&cancelled)?;
            }
            pending.publish(target, 0o600)?;
            Ok(())
        })
        .context("Cannot save the configuration backup.")?;
        Ok(Backup {
            path,
            size: bytes.len() as u64,
        })
    }

    fn publish(
        &self,
        directory: &File,
        current: &Current,
        bytes: &[u8],
        label: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Backup> {
        validate(bytes)?;
        check_cancelled(&cancelled)?;
        // An edit must finish its recovery copy even if the client disconnects.
        let backup = self.snapshot(
            &current.bytes,
            label,
            || false,
            #[cfg(feature = "vm-validation")]
            false,
        )?;
        check_cancelled(&cancelled)?;

        self.write_xml(&self.path, |mut pending, target| {
            for chunk in bytes.chunks(CHUNK_SIZE) {
                (self.write)(&mut pending.file, chunk)
                    .context("Cannot write the configuration.")?;
                #[cfg(feature = "vm-validation")]
                self.observe_cancellation("edit", &pending, &cancelled)?;
                check_cancelled(&cancelled)?;
            }
            let metadata = pending.file.metadata()?;
            if metadata.uid() != current.owner || metadata.gid() != current.group {
                rustix::fs::fchown(
                    &pending.file,
                    Some(rustix::process::Uid::from_raw(current.owner)),
                    Some(rustix::process::Gid::from_raw(current.group)),
                )
                .context("Preserve the configuration owner and group")?;
            }
            pending
                .file
                .set_permissions(Permissions::from_mode(current.mode))?;
            pending.file.sync_all()?;
            check_cancelled(&cancelled)?;
            (self.persist)(pending, target).context("Cannot replace the configuration.")?;
            directory
                .sync_all()
                .context("The configuration changed but directory sync failed.")
        })?;
        Ok(backup)
    }
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Configuration update cancelled.",
        ));
    }
    Ok(())
}
