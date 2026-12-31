//! Prepare private test files after checking the disposable host and router.
use crate::monitor::Symbols;
use crate::process::AGENT;
use crate::process::CLI;
use crate::process::CONFIG;
use crate::process::CONFIG_PATH;
use crate::process::HELPER;
use crate::process::HOSTNAME;
use crate::process::decode_reply;
use crate::process::guest;
use crate::process::host;
use crate::process::hostname_success;
use crate::process::output;
use crate::process::private_file;
use crate::process::run;
use crate::services::Storage;
use crate::trial::MIB;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::fs;
use std::fs::DirBuilder;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const SOURCE: &str = "/var/lib/oss162/validation";
const REMOTE: &str = "/tmp/oss162-validation";
fn host_config() -> String {
    if cfg!(feature = "rust-services") {
        include_str!("../../../packaging/linux/config.toml.in").replace("@VMID@", "162")
    } else {
        include_str!("../host.toml").to_owned()
    }
}

fn verify_transport() -> Result<()> {
    for (path, template) in [
        (
            "/etc/transport/162/host.toml",
            include_str!("../../../packaging/linux/host.toml.in"),
        ),
        (
            "/etc/transport/162/drain.toml",
            include_str!("../../../packaging/linux/drain.toml.in"),
        ),
    ] {
        let expected = template
            .replace("@VMID@", "162")
            .replace("@QEMU_SOCKET@", "/var/run/qemu-server/162.mwanrpc");
        ensure!(
            fs::read_to_string(path)?.parse::<toml::Table>()? == expected.parse::<toml::Table>()?,
            "Check the VM 162 transport settings in {path}"
        );
    }
    Ok(())
}
const SIZES: [u64; 2] = [64, 256];

pub fn local(size: u64) -> String {
    format!("{SOURCE}/{size}.bin")
}
pub fn remote(size: u64) -> String {
    format!("{REMOTE}/{size}.bin")
}

pub fn new_dir(dir: &Path) -> Result<()> {
    ensure!(dir.is_absolute(), "Supply an absolute directory");
    DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("Create new directory {}", dir.display()))
}

fn verify_config(config: &str, guest_vm: &str) -> Result<()> {
    ensure!(
        guest_vm.lines().any(|line| line == "name: oss162-router")
            && guest_vm.lines().any(|line| line.starts_with("args: ")
                && line.contains(",path=/var/run/qemu-server/162.mwanrpc,")
                && line.contains(",name=io.goodkind.mwan-opnsense.0")),
        "Check VM 162 identity and serial port"
    );
    ensure!(
        config.parse::<toml::Table>()? == host_config().parse::<toml::Table>()?,
        "Install the dedicated VM 162 host configuration"
    );
    Ok(())
}

pub(crate) struct Lab {
    pub storage: Storage,
    _lock: File,
    pub hostname: String,
}

impl Lab {
    pub(crate) fn lock_vm(expected: Storage) -> Result<File> {
        ensure!(
            host(&["hostname", "-s"])?.trim() == "oss162-pve"
                && host(&["systemd-detect-virt"])?.trim() == "kvm"
                && fs::metadata("/dev/kvm")?.file_type().is_char_device(),
            "Run on the disposable oss162-pve virtual machine"
        );
        ensure!(
            host(&["id", "-u"])?.trim() == "0",
            "Run as root on oss162-pve"
        );
        let lock = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open("/run/oss162-trials.lock")?;
        lock.try_lock()
            .context("Acquire exclusive control of the experiment")?;
        let config = fs::read_to_string(CONFIG_PATH)?;
        verify_config(&config, &host(&["qm", "config", "162"])?)?;
        ensure!(
            host(&["qm", "status", "162"])?.trim() == "status: running",
            "Start VM 162"
        );
        if cfg!(feature = "rust-services") {
            verify_transport()?;
        }
        let storage = Storage::read()?;
        ensure!(
            storage == expected,
            "Experiment requires {expected:?} drainer storage. Current setting: {storage:?}"
        );
        Ok(lock)
    }

    pub fn open(storage: Storage) -> Result<Self> {
        let lock = Self::lock_vm(storage)?;
        let hostname = guest(&["/bin/hostname"])?.trim().to_owned();
        ensure!(
            decode_reply(host(AGENT)?.as_bytes())?
                .trim()
                .parse::<u32>()?
                > 0,
            "Check the guest daemon PID through QEMU Guest Agent"
        );
        let lab = Self {
            storage,
            _lock: lock,
            hostname,
        };
        lab.check_connection()?;
        Ok(lab)
    }

    pub fn check_connection(&self) -> Result<()> {
        ensure!(
            hostname_success(&output(10, HOSTNAME)?, &self.hostname),
            "Serial command did not return the hostname reported by QEMU Guest Agent"
        );
        Ok(())
    }

    pub fn config(&self) -> Result<(String, u64)> {
        let response = host(CONFIG)?;
        let raw = response.trim();
        let (bytes, digest) = raw
            .strip_prefix("config_bytes=")
            .and_then(|s| s.split_once(" sha256="))
            .context("Expected configuration size and SHA-256 digest")?;
        ensure!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid configuration digest"
        );
        Ok((raw.to_owned(), bytes.parse()?))
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Fingerprint {
    bytes: u64,
    sha256: String,
}

fn fingerprint(path: &str) -> Result<Fingerprint> {
    let mut reader = File::open(path).with_context(|| format!("Read {path}"))?;
    let mut hash = Sha256::new();
    let bytes = io::copy(&mut reader, &mut hash)?;
    Ok(Fingerprint {
        bytes,
        sha256: format!("{:x}", hash.finalize()),
    })
}

fn verify_remote(path: &str, expected: &Fingerprint) -> Result<()> {
    let bytes = guest(&["/usr/bin/stat", "-f", "%z", path])?
        .trim()
        .parse::<u64>()?;
    let sha256 = guest(&["/sbin/sha256", "-q", path])?.trim().to_owned();
    ensure!(
        expected == &Fingerprint { bytes, sha256 },
        "Guest file differs from host input: {path}"
    );
    Ok(())
}

fn upload(source: &str, target: &str) -> Result<Fingerprint> {
    let expected = fingerprint(source)?;
    run(900, &[CLI, "file", "push", source, target])?;
    verify_remote(target, &expected)?;
    Ok(expected)
}

fn stored_inputs(dir: &Path) -> Result<[Fingerprint; 3]> {
    let manifest = dir.join("verified.json");
    let raw = fs::read(&manifest)
        .with_context(|| format!("Read input digests from {}", manifest.display()))?;
    let verified: [Fingerprint; 3] = serde_json::from_slice(&raw)?;
    for (size, expected) in SIZES.into_iter().zip(&verified[1..]) {
        let path = dir.join(format!("{size}.bin"));
        ensure!(
            fs::symlink_metadata(&path)?.is_file()
                && expected.bytes == size * MIB
                && fingerprint(path.to_str().context("Invalid input path")?)? == *expected,
            "Host input changed for {size} MiB"
        );
    }
    Ok(verified)
}

pub fn prepare(helper: &str, inputs: Option<&Path>) -> Result<()> {
    ensure!(
        fs::metadata(helper)?.is_file(),
        "Supply the FreeBSD serial-guest binary"
    );
    let _lab = Lab::open(Storage::Protected)?;
    let dir = Path::new(SOURCE);
    let reuse = dir.try_exists()?;
    if reuse {
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "Expected a private input directory"
        );
        let [binary, _, _] = stored_inputs(dir)?;
        ensure!(
            fingerprint(helper)? == binary,
            "Use the original FreeBSD helper for a comparison"
        );
        println!("Reusing verified inputs from {SOURCE}");
    } else {
        new_dir(dir)?;
    }
    guest(&["/bin/mkdir", "-m", "700", REMOTE])?;
    let binary = upload(helper, HELPER)?;
    guest(&["/bin/chmod", "700", HELPER])?;
    Symbols::parse(&guest(&[HELPER, "symbols"])?)?;
    let mut fingerprints = vec![binary];
    for size in SIZES {
        let source = local(size);
        let target = remote(size);
        if !reuse {
            let mut out = private_file(Path::new(&source))?;
            let mut input = match inputs {
                Some(path) => File::open(path.join(format!("{size}.bin")))?,
                None => File::open("/dev/urandom")?,
            }
            .take(size * MIB);
            ensure!(
                io::copy(&mut input, &mut out)? == size * MIB,
                "Incomplete test input"
            );
            out.sync_all()?;
        }
        if let Some(path) = inputs {
            let original = path.join(format!("{size}.bin"));
            ensure!(
                fingerprint(&source)?
                    == fingerprint(original.to_str().context("Invalid original path")?)?,
                "The {size} MiB file differs from the baseline"
            );
        }
        let expected = upload(&source, &target)?;
        let copy = format!("{source}.returned");
        run(900, &[CLI, "file", "pull", &target, &copy])?;
        ensure!(
            fingerprint(&copy)? == expected,
            "Download differs from {source}"
        );
        fs::remove_file(copy)?;
        println!("Verified {size} MiB from Proxmox to OPNsense and back");
        fingerprints.push(expected);
    }
    if !reuse {
        let file = private_file(&dir.join("verified.json"))?;
        serde_json::to_writer(file, &fingerprints)?;
    }
    Ok(())
}

pub fn verify_inputs(dir: &Path) -> Result<()> {
    let verified =
        stored_inputs(Path::new(SOURCE)).context("Check serial-trials prepare results")?;
    verify_remote(HELPER, &verified[0])?;
    for (size, expected) in SIZES.into_iter().zip(&verified[1..]) {
        verify_remote(&remote(size), expected)?;
    }
    fs::write(dir.join("verified.json"), serde_json::to_vec(&verified)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuse_a_different_guest_or_host_socket() -> Result<()> {
        let config = "name: oss162-router\nargs: socket,path=/var/run/qemu-server/162.mwanrpc,server=on virtserialport,name=io.goodkind.mwan-opnsense.0";
        let expected = host_config();
        verify_config(&expected, config)?;
        assert!(verify_config(&expected, &config.replace("router", "other")).is_err());
        assert!(verify_config(&expected.replace(".sock", ".other.sock"), config).is_err());
        Ok(())
    }
}
