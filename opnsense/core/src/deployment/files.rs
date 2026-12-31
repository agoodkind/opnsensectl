use super::Record;
use super::Repository;
use crate::transfer::atomic_write;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use rustix::fs::OFlags;
use sha2::Digest;
use sha2::Sha256;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub(super) fn regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Expected a regular file at {}", path.display()),
        ));
    }
    Ok(file)
}

pub fn file_digest(path: &Path) -> Result<String> {
    let mut file = regular(path).with_context(|| format!("Open executable {}", path.display()))?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn validate_digest(hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "Expected a lowercase SHA-256 digest for a worker executable"
    );
    Ok(())
}

/// Immutable executables use their SHA-256 digest as a filename. A single
/// atomic record selects one executable and its verified recovery copy.
#[derive(Clone)]
pub struct Releases {
    state: PathBuf,
    binaries: PathBuf,
}

impl Releases {
    pub fn new(state: PathBuf, binaries: PathBuf) -> Result<Self> {
        for path in [&state, &binaries] {
            ensure!(
                path.is_absolute() && path.file_name().is_some(),
                "Set absolute deployment directories"
            );
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
            let metadata = path.symlink_metadata()?;
            ensure!(
                metadata.is_dir() && metadata.permissions().mode() & 0o022 == 0,
                "Use a protected deployment directory at {}",
                path.display()
            );
        }
        Ok(Self { state, binaries })
    }

    fn lock(&self) -> Result<File> {
        let guard = File::open(&self.state)?;
        guard.lock()?;
        Ok(guard)
    }

    pub fn activate(&self, source: &Path, expected: &str) -> Result<Record> {
        let _guard = self.lock()?;
        super::activate(self, source, expected, now()?)
    }

    /// Keep worker selection stable while a package installer updates both programs.
    pub fn install_package(
        &self,
        executable: &Path,
        check_first_start: impl FnOnce() -> Result<()>,
        install: impl FnOnce() -> Result<()>,
    ) -> Result<Record> {
        let _guard = self.lock()?;
        if let Some(old) = self.read()? {
            if old.health == super::Health::Pending && old.previous.is_none() {
                // A first installation can stop after selection but before service startup.
                self.verify(&old.active)?;
                ensure!(
                    file_digest(executable)? == old.active,
                    "Installed executable differs from pending release"
                );
                check_first_start()?;
                return Ok(old);
            }
            super::check_activation(&old)?;
        }
        install()?;
        super::activate(self, executable, &file_digest(executable)?, now()?)
    }

    pub fn select(&self) -> Result<(Record, PathBuf)> {
        let _guard = self.lock()?;
        super::select(self, now()?)
    }

    pub fn confirm(&self, running: &str, expected: &str) -> Result<Record> {
        let _guard = self.lock()?;
        super::confirm(self, running, expected)
    }

    pub fn revert(&self) -> Result<Record> {
        let _guard = self.lock()?;
        super::revert(self, super::current(self)?, now()?)
    }

    pub fn status(&self) -> Result<Record> {
        let _guard = self.lock()?;
        let record = super::current(self)?;
        self.verify(&record.active)?;
        Ok(record)
    }
}

impl Repository for Releases {
    fn read(&self) -> Result<Option<Record>> {
        let file = match regular(&self.state.join("selection.json")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let record: Record = serde_json::from_reader(file).context("Read worker selection")?;
        validate_digest(&record.active)?;
        if let Some(previous) = &record.previous {
            validate_digest(previous)?;
            ensure!(
                *previous != record.active,
                "Recovery requires a different release"
            );
        }
        Ok(Some(record))
    }

    fn write(&self, record: &Record) -> Result<()> {
        #[cfg(feature = "vm-validation")]
        super::barrier::pause(&self.state, &self.binaries, "before", record.health.label())?;
        let bytes = serde_json::to_vec(record)?;
        atomic_write(&self.state.join("selection.json"), &bytes, 0o600)?;
        #[cfg(feature = "vm-validation")]
        super::barrier::pause(&self.state, &self.binaries, "after", record.health.label())?;
        Ok(())
    }

    fn verify(&self, digest: &str) -> Result<PathBuf> {
        validate_digest(digest)?;
        let path = self.binaries.join(digest);
        ensure!(
            file_digest(&path)? == digest,
            "Installed worker does not match its release digest"
        );
        ensure!(
            path.metadata()?.permissions().mode() & 0o777 == 0o500,
            "Worker requires owner-only read and execute permissions"
        );
        Ok(path)
    }

    fn install(&self, path: &Path, expected: &str) -> Result<()> {
        #[cfg(feature = "vm-validation")]
        super::barrier::pause(&self.state, &self.binaries, "before", "install")?;
        validate_digest(expected)?;
        let mut bytes = Vec::new();
        regular(path)?.read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && format!("{:x}", Sha256::digest(&bytes)) == expected,
            "Staged worker does not match the requested digest"
        );
        atomic_write(&self.binaries.join(expected), &bytes, 0o500)?;
        #[cfg(feature = "vm-validation")]
        super::barrier::pause(&self.state, &self.binaries, "after", "install")?;
        Ok(())
    }
}
