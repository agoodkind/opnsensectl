use super::*;
use rustix::process::Signal;
use rustix::process::getpid;
use rustix::process::kill_process;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

const ORIGINAL: &[u8] = b"original verified worker";
const CANDIDATE: &[u8] = b"replacement worker";
const INTERRUPT: &str = "OPNSENSE_TEST_RELEASE_INTERRUPTION";

struct Writer {
    releases: Releases,
    boundary: String,
}

impl Writer {
    fn stop_at(&self, boundary: &str) {
        if self.boundary == boundary {
            kill_process(getpid(), Signal::KILL).unwrap();
            loop {
                std::thread::park();
            }
        }
    }
}

impl Repository for Writer {
    fn read(&self) -> Result<Option<Record>> {
        self.releases.read()
    }

    fn verify(&self, digest: &str) -> Result<PathBuf> {
        self.releases.verify(digest)
    }

    fn install(&self, source: &Path, digest: &str) -> Result<()> {
        self.stop_at("before install");
        self.releases.install(source, digest)?;
        self.stop_at("after install");
        Ok(())
    }

    fn write(&self, record: &Record) -> Result<()> {
        let state = record.health.label();
        self.stop_at(&format!("before {state}"));
        self.releases.write(record)?;
        self.stop_at(&format!("after {state}"));
        Ok(())
    }
}

#[test]
#[ignore = "The recovery test starts this process for one deployment boundary"]
fn publish_worker() -> Result<()> {
    let root = std::env::current_dir()?;
    let boundary = std::env::var(INTERRUPT)?;
    let writer = Writer {
        releases: Releases::new(root.join("state"), root.join("bin"))?,
        boundary,
    };
    let staged = root.join("example.staged");
    let digest = file_digest(&staged)?;
    activate(&writer, &staged, &digest, 1)?;
    select(&writer, 2)?;
    confirm(&writer, &digest, &digest)?;
    bail!("The requested release interruption did not occur")
}

#[test]
fn restart_selects_a_complete_worker_after_every_publication_step() -> Result<()> {
    for (boundary, expected, health) in [
        ("before install", ORIGINAL, Health::Verified),
        ("after install", ORIGINAL, Health::Verified),
        ("before pending", ORIGINAL, Health::Verified),
        ("after pending", CANDIDATE, Health::Trying),
        ("before trying", CANDIDATE, Health::Trying),
        ("after trying", ORIGINAL, Health::Verified),
        ("before verified", ORIGINAL, Health::Verified),
        ("after verified", CANDIDATE, Health::Verified),
    ] {
        let fixture = Setup::new()?;
        let original = fixture.verified(ORIGINAL)?;
        let root = fixture.staged.parent().unwrap();
        fs::write(&fixture.staged, CANDIDATE)?;
        let result = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "--ignored",
                "deployment::tests::interruptions::publish_worker",
            ])
            .current_dir(root)
            .env(INTERRUPT, boundary)
            .output()?;
        assert_eq!(
            result.status.signal(),
            Some(Signal::KILL.as_raw()),
            "{boundary}: {result:?}"
        );
        let restarted = Releases::new(root.join("state"), root.join("bin"))?;
        let (record, executable) = restarted.select()?;
        assert_eq!(record.health, health, "{boundary}");
        assert_eq!(fs::read(executable)?, expected, "{boundary}");
        assert_eq!(
            record.active,
            Receipt::from_bytes(expected).sha256_hex,
            "{boundary}"
        );
        assert_eq!(
            fs::read(restarted.verify(&original)?)?,
            ORIGINAL,
            "{boundary}"
        );
        if expected == CANDIDATE {
            assert_eq!(
                record.previous.as_deref(),
                Some(original.as_str()),
                "{boundary}"
            );
        }
    }
    Ok(())
}
