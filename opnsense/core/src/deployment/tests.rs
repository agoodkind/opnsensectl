use super::*;
use crate::transfer::Receipt;
use std::cell::RefCell;
use std::fs;
use tempfile::TempDir;

mod interruptions;

struct Setup {
    _root: TempDir,
    releases: Releases,
    staged: PathBuf,
}

impl Setup {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let releases = Releases::new(path.join("state"), path.join("bin"))?;
        Ok(Self {
            _root: root,
            releases,
            staged: path.join("example.staged"),
        })
    }

    fn stage(&self, data: &[u8]) -> Result<String> {
        fs::write(&self.staged, data)?;
        let hash = Receipt::from_bytes(data).sha256_hex;
        self.releases.activate(&self.staged, &hash)?;
        Ok(hash)
    }

    fn verified(&self, data: &[u8]) -> Result<String> {
        let hash = self.stage(data)?;
        let (record, worker) = self.releases.select()?;
        assert_eq!(record.health, Health::Trying);
        assert_eq!(fs::read(worker)?, data);
        self.releases.confirm(&hash, &hash)?;
        Ok(hash)
    }
}

#[test]
fn package_retry_cannot_replace_programs_before_health_confirmation() -> Result<()> {
    let s = Setup::new()?;
    let transport = s.staged.with_file_name("transport");
    let install = |bytes: &[u8]| {
        s.releases.install_package(
            &s.staged,
            || anyhow::bail!("Active installation"),
            || {
                fs::write(&transport, bytes)?;
                fs::write(&s.staged, bytes)?;
                Ok(())
            },
        )
    };
    let selection = install(b"original")?;
    for phase in [Health::Pending, Health::Trying] {
        if phase == Health::Trying {
            s.releases.select()?;
        }
        assert!(install(b"unrequested").is_err());
        assert_eq!(fs::read(&transport)?, b"original");
        assert_eq!(fs::read(&s.staged)?, b"original");
        assert_eq!(s.releases.status()?.health, phase);
    }
    s.releases.confirm(&selection.active, &selection.active)?;
    assert_eq!(install(b"original")?.health, Health::Verified);
    assert_eq!(install(b"updated")?.previous, Some(selection.active));
    Ok(())
}

#[test]
fn resume_only_a_matching_first_install_before_startup() -> Result<()> {
    let s = Setup::new()?;
    let pending = s.stage(b"first")?;
    let retry = || {
        s.releases.install_package(
            &s.staged,
            || Ok(()),
            || panic!("A retry must preserve the pending installation"),
        )
    };
    let original = s.releases.status()?;
    assert_eq!(retry()?, original);
    fs::write(&s.staged, b"other")?;
    assert!(retry().is_err());
    fs::write(&s.staged, b"first")?;
    let selected = s.releases.select()?.0;
    assert_eq!(selected.active, pending);
    assert!(retry().is_err());
    s.releases.confirm(&pending, &pending)?;
    s.stage(b"update")?;
    assert!(retry().is_err());
    Ok(())
}

#[test]
fn reject_corrupt_staging_and_confirmation_by_the_old_worker() -> Result<()> {
    let s = Setup::new()?;
    let old = s.verified(b"verified")?;
    fs::write(&s.staged, b"partial")?;
    let hash = Receipt::from_bytes(b"complete").sha256_hex;
    assert!(s.releases.activate(&s.staged, &hash).is_err());
    assert_eq!(s.releases.status()?.active, old);
    let candidate = s.stage(b"candidate")?;
    assert!(s.releases.confirm(&candidate, &candidate).is_err());
    let (state, _) = s.releases.select()?;
    assert_eq!(state.active, candidate);
    assert!(s.releases.confirm(&old, &candidate).is_err());
    assert!(s.releases.confirm(&candidate, &old).is_err());
    let (restored, worker) = s.releases.select()?;
    assert_eq!(fs::read(worker)?, b"verified");
    assert_eq!(restored.active, old);
    assert_eq!(restored.health, Health::Verified);
    assert!(restored.previous.is_none());
    Ok(())
}

#[test]
fn verified_worker_survives_restart_until_explicit_revert() -> Result<()> {
    let s = Setup::new()?;
    let prior = s.verified(b"first")?;
    let current = s.verified(b"second")?;
    assert_eq!(s.releases.select()?.0.active, current);
    assert_eq!(s.releases.revert()?.active, prior);
    assert_eq!(s.releases.select()?.0.active, prior);
    Ok(())
}

#[test]
fn missing_recovery_copy_prevents_repeated_failed_starts() -> Result<()> {
    let s = Setup::new()?;
    let candidate = s.stage(b"incomplete install")?;
    assert_eq!(s.releases.select()?.0.active, candidate);
    assert!(s.releases.select().is_err());
    assert_eq!(s.releases.status()?.health, Health::Blocked);
    assert!(s.releases.select().is_err());
    assert_eq!(s.releases.status()?.health, Health::Blocked);
    s.verified(b"replacement")?;
    Ok(())
}

#[test]
fn active_file_damage_cannot_report_a_verified_worker() -> Result<()> {
    let s = Setup::new()?;
    let prior = s.verified(b"previous")?;
    s.verified(b"current")?;
    fs::remove_file(s.releases.select()?.1)?;
    assert!(s.releases.status().is_err());
    assert_eq!(s.releases.select()?.0.active, prior);
    Ok(())
}

#[test]
fn an_installed_candidate_cannot_replace_the_selection_before_publication() -> Result<()> {
    let fixture = Setup::new()?;
    let original = fixture.verified(b"original")?;
    let candidate = Receipt::from_bytes(b"candidate").sha256_hex;
    fs::write(&fixture.staged, b"candidate")?;
    fixture.releases.install(&fixture.staged, &candidate)?;
    let published = fixture.releases.verify(&candidate)?;
    assert_eq!(fs::read(&published)?, b"candidate");

    let root = fixture.staged.parent().unwrap();
    let restarted = Releases::new(root.join("state"), root.join("bin"))?;
    let (selected, executable) = restarted.select()?;
    assert_eq!(selected.active, original);
    assert_eq!(fs::read(executable)?, b"original");
    assert_eq!(
        restarted.activate(&fixture.staged, &candidate)?.active,
        candidate
    );
    assert_eq!(restarted.select()?.1, published);
    Ok(())
}

struct FailedDisk {
    saved: RefCell<Record>,
}

impl Repository for FailedDisk {
    fn read(&self) -> Result<Option<Record>> {
        Ok(Some(self.saved.borrow().clone()))
    }
    fn write(&self, _: &Record) -> Result<()> {
        bail!("Cannot synchronize the deployment record")
    }
    fn verify(&self, hash: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(hash))
    }
    fn install(&self, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
}

#[test]
fn failed_state_writes_stop_activation_revert_launch_and_confirmation() -> Result<()> {
    let saved = Record {
        active: "first".into(),
        previous: Some("old".into()),
        health: Health::Verified,
        deployed_at: 0,
    };
    let disk = FailedDisk {
        saved: RefCell::new(saved.clone()),
    };
    assert!(activate(&disk, Path::new("worker"), "new", 1).is_err());
    assert!(revert(&disk, saved.clone(), 1).is_err());
    assert_eq!(current(&disk)?, saved);
    disk.saved.borrow_mut().health = Health::Pending;
    assert!(select(&disk, 1).is_err());
    disk.saved.borrow_mut().health = Health::Trying;
    assert!(confirm(&disk, "first", "first").is_err());
    assert_eq!(current(&disk)?.health, Health::Trying);
    Ok(())
}
