//! Build release archives for an amd64 Proxmox host and an amd64 OPNsense guest.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

const LINUX: &str = "x86_64-unknown-linux-musl";
const FREEBSD: &str = "x86_64-unknown-freebsd";
const HOST: &[&str] = &["opnsensectl", "transport-host", "transport-drain"];
const GUEST: &[&str] = &["opnsensed", "transport-guest"];

fn run(command: &mut Command) -> Result<()> {
    let result = command
        .status()
        .with_context(|| format!("Start {command:?}"))?;
    ensure!(result.success(), "{command:?} returned {result}");
    Ok(())
}

fn directory(key: &str) -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os(key).with_context(|| format!("Set {key}"))?);
    ensure!(path.is_absolute(), "Set {key} to an absolute directory");
    Ok(path)
}

fn archive(root: &Path, platform: &str, target: &str, binaries: &[&str]) -> Result<()> {
    let directory = root.join(target).join("release");
    let name = root.join(format!("opnsensectl-{platform}-amd64.tar.gz"));
    run(Command::new("tar")
        .arg("--format=ustar")
        .arg("-czf")
        .arg(&name)
        .arg("-C")
        .arg(directory)
        .args(binaries))?;
    run(Command::new("tar").arg("-tzf").arg(name))?;
    Ok(())
}

fn main() -> Result<()> {
    let root = directory("CARGO_TARGET_DIR")?;
    let sysroot = directory("FREEBSD_SYSROOT")?;
    let usr = sysroot.join("usr/lib");
    ensure!(
        usr.join("Scrt1.o").is_file(),
        "Extract FreeBSD amd64 base files into FREEBSD_SYSROOT"
    );
    let cargo = env::var_os("CARGO").context("Run cargo run --locked -p opnsense-package")?;
    let mut linux = Command::new(&cargo);
    linux
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .args(["build", "--release", "--locked", "--target", LINUX]);
    for program in HOST {
        linux.args(["--bin", program]);
    }
    run(&mut linux)?;
    for program in GUEST {
        run(Command::new(&cargo)
            .args([
                "rustc",
                "--locked",
                "--release",
                "--target",
                FREEBSD,
                "-p",
                program,
                "--bin",
                program,
                "--",
            ])
            .args(["-C", "linker=rust-lld", "-C", "linker-flavor=ld.lld"])
            .arg("-C")
            .arg(format!("link-arg=--sysroot={}", sysroot.display()))
            .arg("-L")
            .arg(format!("native={}", usr.display()))
            .arg("-L")
            .arg(format!("native={}", sysroot.join("lib").display()))
            .arg("-C")
            .arg(format!("link-arg={}", usr.join("Scrt1.o").display()))
            .args(["-C", "link-arg=--dynamic-linker=/libexec/ld-elf.so.1"]))?;
    }
    archive(&root, "linux", LINUX, HOST)?;
    archive(&root, "freebsd", FREEBSD, GUEST)
}
