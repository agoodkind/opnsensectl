use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::fs::Permissions;
use std::io;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use rustix::fs;
use rustix::fs::AtFlags;
use rustix::fs::FileType;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::io::Errno;

use super::denied;
use super::invalid;
use super::new_id;
use super::valid_id;

#[derive(Clone, Debug)]
pub struct PathPolicy {
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
}

impl PathPolicy {
    /// A write root also permits reads.
    pub fn new(read: Vec<PathBuf>, write: Vec<PathBuf>) -> Self {
        Self { read, write }
    }

    pub fn opnsense() -> Self {
        Self::new(
            ["/etc", "/var/log", "/var/run"].map(PathBuf::from).into(),
            ["/conf", "/usr/local/sbin", "/tmp"]
                .map(PathBuf::from)
                .into(),
        )
    }

    pub(super) fn resolve(
        &self,
        path: &Path,
        write: bool,
        state_dir: &Path,
    ) -> io::Result<Location> {
        validate_absolute(path)?;
        let beneath = |root: &PathBuf| path != root && path.starts_with(root);
        if !(self.write.iter().any(beneath) || !write && self.read.iter().any(beneath)) {
            return Err(denied("The transfer policy forbids this path."));
        }
        let name = basename(path)?;
        if path.starts_with(state_dir) || name.to_str().is_some_and(is_internal) {
            return Err(denied(
                "Transfer paths cannot refer to internal transfer files.",
            ));
        }
        Location::at(path)
    }
}

pub(crate) const XML_PREFIX: &str = ".opnsensed-xml.";

fn xml_writer_file(name: &str) -> bool {
    let Some((prefix, rest)) = name.split_at_checked(XML_PREFIX.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(XML_PREFIX) {
        return false;
    }
    let Some((key, suffix)) = rest.split_once('.') else {
        return false;
    };
    key.len() == 64
        && key.bytes().all(|byte| byte.is_ascii_hexdigit())
        && (suffix.eq_ignore_ascii_case("pending")
            || suffix.split_once('.').is_some_and(|(nonce, ext)| {
                nonce.len() == 32
                    && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && ext.eq_ignore_ascii_case("tmp")
            }))
}

fn is_internal(name: &str) -> bool {
    xml_writer_file(name)
        || is_pending(name)
        || name.starts_with('.')
            && name
                .rsplit_once(".upload.")
                .is_some_and(|(_, id)| valid_id(id))
}

pub(super) fn is_pending(name: &str) -> bool {
    name.strip_prefix(".opnsense.")
        .and_then(|s| s.strip_suffix(".tmp"))
        .is_some_and(valid_id)
}

pub(super) fn validate_absolute(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(
            "Use an absolute transfer path without parent references.",
        ));
    }
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.ends_with(b"/") || raw.ends_with(b"/.") {
        return Err(invalid("The transfer path must identify a file."));
    }
    Ok(())
}

pub(super) fn validate_mode(mode: u32) -> io::Result<()> {
    if mode > 0o777 {
        return Err(invalid(
            "The file mode must contain only Unix permission bits.",
        ));
    }
    Ok(())
}

fn basename(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| invalid("The transfer requires a file name."))
}

fn open_error(error: Errno) -> io::Error {
    match error {
        Errno::LOOP | Errno::NOTDIR => {
            denied("Transfer paths must not contain symbolic links or invalid directories.")
        }
        other => other.into(),
    }
}

/// Each operation uses one component relative to a directory the receiver
/// already opened. A later parent rename cannot redirect an open or rename.
#[derive(Clone)]
pub(crate) struct Directory(Arc<File>);

impl Directory {
    pub fn open(path: &Path, create: bool) -> io::Result<Self> {
        let base = if path.is_absolute() { "/" } else { "." };
        let mut directory = Self(Arc::new(File::open(base)?));
        for component in path.components() {
            if !matches!(component, Component::RootDir | Component::CurDir) {
                directory = directory.child(component.as_os_str(), create)?;
            }
        }
        Ok(directory)
    }

    pub fn child(&self, name: &OsStr, create: bool) -> io::Result<Self> {
        if create {
            match fs::mkdirat(&*self.0, name, Mode::RWXU) {
                Ok(()) => self.sync()?,
                Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDONLY;
        let directory = fs::openat(&*self.0, name, flags, Mode::empty()).map_err(open_error)?;
        Ok(Self(Arc::new(directory.into())))
    }

    pub fn entries(&self) -> io::Result<fs::Dir> {
        Ok(fs::Dir::read_from(&*self.0)?)
    }

    pub fn lock(&self) -> io::Result<Self> {
        // A separate open file description lets threads contend for this lock.
        let guard = self.child(OsStr::new("."), false)?;
        guard.0.lock()?;
        Ok(guard)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    pub fn file(&self, name: impl Into<OsString>) -> Location {
        Location {
            directory: self.clone(),
            name: name.into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Location {
    pub directory: Directory,
    pub name: OsString,
}

impl Location {
    pub fn at(path: &Path) -> io::Result<Self> {
        let name = basename(path)?;
        let parent = path
            .parent()
            .ok_or_else(|| invalid("The file requires a parent directory."))?;
        Ok(Directory::open(parent, false)?.file(name))
    }

    fn stat(&self) -> io::Result<Option<fs::Stat>> {
        match fs::statat(
            &*self.directory.0,
            self.name.as_os_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                Ok(Some(stat))
            }
            Ok(_) => Err(denied("The transfer requires a regular file.")),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn exists(&self) -> io::Result<bool> {
        Ok(self.stat()?.is_some())
    }

    pub fn open(&self, flags: OFlags) -> io::Result<File> {
        if !flags.contains(OFlags::CREATE) && !self.exists()? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The transfer file does not exist.",
            ));
        }
        let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let fd = fs::openat(
            &*self.directory.0,
            self.name.as_os_str(),
            flags,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(open_error)?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(denied("The transfer requires a regular file."));
        }
        Ok(file)
    }

    pub fn create(&self) -> io::Result<File> {
        self.open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)
    }

    pub fn check_identity(&self, file: &File) -> io::Result<()> {
        let open = fs::fstat(file)?;
        if self.stat()?.is_some_and(|entry| {
            entry.st_dev == open.st_dev && entry.st_ino == open.st_ino && entry.st_nlink == 1
        }) {
            return Ok(());
        }
        Err(denied("The staged file changed during the transfer."))
    }

    pub fn remove(&self) -> io::Result<()> {
        fs::unlinkat(&*self.directory.0, self.name.as_os_str(), AtFlags::empty())?;
        self.directory.sync()
    }

    fn rename(&self, file: &File, target: &Location, mode: u32) -> io::Result<()> {
        validate_mode(mode)?;
        self.check_identity(file)?;
        target.stat()?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        self.rename_synced(file, target)
    }

    fn rename_synced(&self, file: &File, target: &Location) -> io::Result<()> {
        self.check_identity(file)?;
        target.stat()?;
        fs::renameat(
            &*self.directory.0,
            self.name.as_os_str(),
            &*target.directory.0,
            target.name.as_os_str(),
        )?;
        Ok(())
    }

    pub fn publish(&self, file: &File, target: &Location, mode: u32) -> io::Result<()> {
        self.rename(file, target, mode)?;
        target.directory.sync()
    }
}

pub(crate) struct Pending {
    pub location: Location,
    pub file: File,
    published: bool,
}

impl Pending {
    pub fn new(target: &Location) -> io::Result<Self> {
        target.stat()?;
        let location = target
            .directory
            .file(format!(".opnsense.{}.tmp", new_id()?));
        Self::create(location)
    }

    pub(crate) fn create(location: Location) -> io::Result<Self> {
        let file = location.create()?;
        Ok(Self {
            location,
            file,
            published: false,
        })
    }

    pub fn rename(mut self, target: &Location, mode: u32) -> io::Result<()> {
        self.location.rename(&self.file, target, mode)?;
        self.published = true;
        Ok(())
    }

    pub(crate) fn rename_synced(mut self, target: &Location) -> io::Result<()> {
        self.location.rename_synced(&self.file, target)?;
        self.published = true;
        Ok(())
    }

    pub fn publish(self, target: &Location, mode: u32) -> io::Result<()> {
        self.rename(target, mode)?;
        target.directory.sync()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.published && self.location.check_identity(&self.file).is_ok() {
            // Drop cannot report a second error during failure cleanup.
            let _ = self.location.remove();
        }
    }
}

pub(super) fn write_at(target: &Location, bytes: &[u8], mode: u32) -> io::Result<()> {
    validate_mode(mode)?;
    let mut pending = Pending::new(target)?;
    pending.file.write_all(bytes)?;
    pending.publish(target, mode)
}

/// Write only to a trusted local destination. Validate remote paths against
/// transfer policy before creating a temporary file.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_at(&Location::at(path)?, bytes, mode)
}
