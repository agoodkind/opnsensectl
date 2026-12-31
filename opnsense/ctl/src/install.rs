use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_package::execute;
use opnsense_package::program;
use opnsense_package::service;
use opnsense_package::settings;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::symlink;
use std::path::Path;

pub fn install(vmid: u32, qemu: &Path) -> Result<()> {
    ensure!(cfg!(target_os = "linux"), "Install host services on Linux");
    ensure!(
        (100..=999_999_999).contains(&vmid),
        "Specify a valid Proxmox VM ID"
    );
    ensure!(
        qemu.is_absolute() && qemu.metadata()?.file_type().is_socket(),
        "Supply an absolute path to a running VM's QEMU socket"
    );
    let qemu = qemu.to_str().context("Use a UTF-8 QEMU socket path")?;
    let id = vmid.to_string();
    let transport = Path::new("/etc/transport").join(&id);
    let config = Path::new("/etc/opnsensectl");
    for dir in [&transport, config] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let render = |template: &str| template.replace("@VMID@", &id);
    let drain = render(include_str!("../../../packaging/linux/drain.toml.in")).replace(
        "\"@QEMU_SOCKET@\"",
        &toml::Value::String(qemu.to_owned()).to_string(),
    );
    settings(&transport.join("drain.toml"), &drain)?;
    settings(
        &transport.join("host.toml"),
        &render(include_str!("../../../packaging/linux/host.toml.in")),
    )?;
    let profile = format!("{vmid}.toml");
    settings(
        &config.join(&profile),
        &render(include_str!("../../../packaging/linux/config.toml.in")),
    )?;
    let default = config.join("config.toml");
    if !default.try_exists()? {
        symlink(profile, default)?;
    }
    for binary in ["transport-drain", "transport-host", "opnsensectl"] {
        program(binary, Path::new("/usr/local/bin"))?;
    }
    let units = Path::new("/etc/systemd/system");
    service(
        &units.join("transport-host@.service"),
        include_str!("../../../packaging/linux/transport-host@.service"),
        0o644,
    )?;
    service(
        &units.join("transport-drain@.service"),
        include_str!("../../../packaging/linux/transport-drain@.service"),
        0o644,
    )?;
    let systemctl = "/usr/bin/systemctl";
    let drain = format!("transport-drain@{vmid}.service");
    let host = format!("transport-host@{vmid}.service");
    execute(systemctl, &["daemon-reload"])?;
    execute(systemctl, &["enable", &drain, &host])?;
    execute(systemctl, &["restart", &drain, &host])?;
    for unit in [&drain, &host] {
        execute(systemctl, &["is-active", unit])?;
    }
    Ok(())
}
