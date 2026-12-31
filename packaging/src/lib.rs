//! Install bundled files without replacing operator settings.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::env;
use std::fs::File;
use std::fs::Permissions;
use std::io::Write;
use std::io::{self};
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::NamedTempFile;

pub fn execute(program: &str, arguments: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(arguments)
        .status()
        .with_context(|| format!("Start {program}"))?;
    ensure!(
        status.success(),
        "{program} {arguments:?} returned {status}"
    );
    Ok(())
}

fn install(mut input: impl io::Read, path: &Path, mode: u32, managed: bool) -> Result<()> {
    let parent = path.parent().context("Specify an installation directory")?;
    ensure!(
        parent.canonicalize()? == parent,
        "Check installation directory {}",
        parent.display()
    );
    if path.try_exists()? {
        ensure!(
            path.symlink_metadata()?.is_file(),
            "Expected a regular file at {}",
            path.display()
        );
        if !managed {
            return Ok(());
        }
    }
    let mut temporary = NamedTempFile::new_in(parent)?;
    io::copy(&mut input, &mut temporary)?;
    temporary.flush()?;
    temporary
        .as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    if managed {
        // FreeBSD loses the executable path of a live process after file replacement.
        if path.try_exists()? {
            let installed = path.symlink_metadata()?;
            let candidate = temporary.as_file().metadata()?;
            if installed.is_file()
                && installed.mode() == candidate.mode()
                && installed.uid() == candidate.uid()
                && installed.gid() == candidate.gid()
                && installed.len() == candidate.len()
                && std::fs::read(path)? == std::fs::read(temporary.path())?
            {
                return Ok(());
            }
        }
        temporary.persist(path)?;
    } else {
        temporary.persist_noclobber(path)?;
    }
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn program(name: &str, directory: &Path) -> Result<()> {
    let source = env::current_exe()?.with_file_name(name);
    let input = File::open(&source)
        .with_context(|| format!("Extract {} beside the installer", source.display()))?;
    ensure!(
        input.metadata()?.is_file() && input.metadata()?.len() > 0,
        "Missing release binary {name}"
    );
    install(input, &directory.join(name), 0o755, true)
}

pub fn service(path: &Path, contents: &str, mode: u32) -> Result<()> {
    install(contents.as_bytes(), path, mode, true)
}

pub fn settings(path: &Path, contents: &str) -> Result<()> {
    install(contents.as_bytes(), path, 0o600, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn reinstall_keeps_an_unchanged_executable_linked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let program = dir.join("daemon");
        install(&b"first"[..], &program, 0o755, true)?;
        let running = File::open(&program)?;
        install(&b"first"[..], &program, 0o755, true)?;
        assert_eq!(program.metadata()?.ino(), running.metadata()?.ino());
        install(&b"other"[..], &program, 0o755, true)?;
        assert_ne!(program.metadata()?.ino(), running.metadata()?.ino());
        assert_eq!(fs::read(program)?, b"other");
        Ok(())
    }
    #[test]
    fn reinstall_replaces_service_but_preserves_settings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let setup = dir.join("operator.toml");
        let unit = dir.join("worker.service");
        settings(&setup, "custom")?;
        settings(&setup, "default")?;
        service(&unit, "old", 0o644)?;
        service(&unit, "new", 0o644)?;
        assert_eq!(fs::read_to_string(&setup)?, "custom");
        assert_eq!(fs::read_to_string(unit)?, "new");
        assert_eq!(setup.metadata()?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
