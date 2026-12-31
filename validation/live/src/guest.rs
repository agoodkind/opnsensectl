//! FreeBSD operations for the isolated router.
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Upload {
    pub bytes: u64,
    pub transfer_id: Option<String>,
    pub committed_offset: Option<u64>,
}

#[derive(Deserialize)]
struct Destination {
    path: PathBuf,
}

#[derive(Deserialize)]
struct Identity {
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DestinationRecord {
    Go {
        path: PathBuf,
        temp_path: PathBuf,
    },
    Rust {
        spec: Destination,
        identity: Identity,
    },
}

#[derive(Deserialize)]
struct Resume {
    transfer_id: String,
    #[serde(flatten)]
    destination: DestinationRecord,
    committed_offset: u64,
}

fn staged(dir: &Path, key: u64) -> Result<Option<(String, PathBuf, u64)>> {
    let prefix = format!(".oss162-trial-{key}.upload.");
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
            continue;
        };
        ensure!(found.is_none(), "Multiple uploads match trial {key}");
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid upload identifier"
        );
        ensure!(
            entry.file_type()?.is_file(),
            "Expected a regular staged file"
        );
        found = Some((id.to_owned(), entry.path(), entry.metadata()?.len()));
    }
    Ok(found)
}

pub enum Operation {
    Progress,
    Inspect,
    Retire(Upload),
}

fn inspect(dir: &Path, states: &Path, key: u64, action: Operation) -> Result<Upload> {
    let target = dir.join(format!("oss162-trial-{key}"));
    match fs::symlink_metadata(&target) {
        Ok(_) => bail!("Destination already exists for trial {key}"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let Some((id, path, bytes)) = staged(dir, key)? else {
        ensure!(
            !matches!(action, Operation::Retire(_)),
            "Staged upload disappeared before cleanup"
        );
        return Ok(Upload {
            transfer_id: None,
            bytes: 0,
            committed_offset: None,
        });
    };
    let mut result = Upload {
        transfer_id: Some(id.clone()),
        bytes,
        committed_offset: None,
    };
    if !matches!(action, Operation::Progress) {
        let state = states.join(format!("{id}.json"));
        ensure!(
            fs::symlink_metadata(&state)?.is_file(),
            "Expected a regular resume record"
        );
        let saved: Resume = serde_json::from_slice(&fs::read(&state)?)?;
        let matches = match saved.destination {
            DestinationRecord::Go {
                path: destination,
                temp_path,
            } => destination == target && temp_path == path,
            DestinationRecord::Rust { spec, identity } => {
                use std::os::unix::fs::MetadataExt;
                let metadata = fs::symlink_metadata(&path)?;
                spec.path == target
                    && metadata.dev() == identity.device
                    && metadata.ino() == identity.inode
                    && metadata.nlink() == 1
            }
        };
        ensure!(
            matches && saved.transfer_id == id,
            "Resume record does not match trial {key}"
        );
        ensure!(
            saved.committed_offset <= bytes,
            "Resume offset exceeds staged bytes"
        );
        result.committed_offset = Some(saved.committed_offset);
        if let Operation::Retire(expected) = action {
            ensure!(result == expected, "Upload changed after measurement");
            fs::remove_file(path)?;
            fs::remove_file(state)?;
        }
    }
    Ok(result)
}

pub fn upload(key: u64, action: Operation) -> Result<Upload> {
    inspect(
        Path::new("/tmp"),
        Path::new(if cfg!(feature = "rust-services") {
            "/var/db/opnsensed/transfers"
        } else {
            "/var/lib/mwan/transfers"
        }),
        key,
        action,
    )
}

pub fn kernel_symbols() -> Result<String> {
    let file = Command::new("/sbin/sysctl")
        .args(["-n", "kern.bootfile"])
        .output()?;
    ensure!(
        file.status.success(),
        "Cannot identify running FreeBSD kernel: {}",
        String::from_utf8_lossy(&file.stderr)
    );
    let path = std::str::from_utf8(&file.stdout)?.trim();
    ensure!(path.starts_with("/boot/"), "Unexpected kernel path");
    let output = Command::new("/usr/bin/nm")
        .arg("-nS")
        .arg(path)
        .output()
        .context("Read FreeBSD kernel symbols")?;
    ensure!(
        output.status.success(),
        "nm failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let matches = std::str::from_utf8(&output.stdout)?
        .lines()
        .filter(|line| {
            matches!(
                line.split_whitespace().last(),
                Some("virtqueue_poll" | "lock_delay")
            )
        })
        .collect::<Vec<_>>();
    ensure!(matches.len() == 2, "Expected two kernel symbol ranges");
    Ok(matches.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retirement_checks_rust_upload_identity() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir()?;
        let dir = directory.path();
        let id = "b".repeat(32);
        let path = dir.join(format!(".oss162-trial-1.upload.{id}"));
        let record = dir.join(format!("{id}.json"));
        fs::write(&path, b"bytes")?;
        let meta = fs::metadata(&path)?;
        let state = json!({"transfer_id":id,"spec":{"path":dir.join("oss162-trial-1")},
            "identity":{"device":meta.dev(),"inode":meta.ino()},"committed_offset":4});
        fs::write(&record, state.to_string())?;
        let expected = inspect(dir, dir, 1, Operation::Inspect)?;
        fs::rename(&path, dir.join("original"))?;
        fs::write(&path, b"other")?;
        assert!(inspect(dir, dir, 1, Operation::Retire(expected)).is_err());
        assert_eq!(fs::read(path)?, b"other");
        Ok(())
    }

    #[test]
    fn cleanup_requires_matching_metadata_and_preserves_other_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let dir = directory.path();
        let id = "a".repeat(32);
        let staged = dir.join(format!(".oss162-trial-7.upload.{id}"));
        let record = dir.join(format!("{id}.json"));
        let unrelated = dir.join("oss162-trial-70");
        fs::write(&unrelated, b"keep")?;
        fs::write(&staged, b"abc")?;
        assert_eq!(inspect(dir, dir, 7, Operation::Progress)?.bytes, 3);
        let mut resume =
            json!({"path":unrelated,"transfer_id":id,"temp_path":staged,"committed_offset":2});
        fs::write(&record, resume.to_string())?;
        assert!(inspect(dir, dir, 7, Operation::Inspect).is_err());
        assert!(staged.exists() && record.exists());
        resume["path"] = json!(dir.join("oss162-trial-7"));
        fs::write(&record, resume.to_string())?;
        let preview = inspect(dir, dir, 7, Operation::Inspect)?;
        assert_eq!(preview.committed_offset, Some(2));
        fs::write(&staged, b"abcd")?;
        assert!(inspect(dir, dir, 7, Operation::Retire(preview)).is_err());
        assert!(staged.exists() && record.exists());
        let current = inspect(dir, dir, 7, Operation::Inspect)?;
        inspect(dir, dir, 7, Operation::Retire(current))?;
        assert!(!staged.exists() && !record.exists());
        assert_eq!(fs::read(unrelated)?, b"keep");
        Ok(())
    }
}
