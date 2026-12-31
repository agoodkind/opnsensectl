use crate::Config;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::deployment::file_digest;
use opnsense_package::execute;
use opnsense_package::program;
use opnsense_package::service;
use opnsense_package::settings;
use std::path::Path;
use std::process::Command;

pub fn install(path: &Path) -> Result<()> {
    ensure!(
        cfg!(target_os = "freebsd"),
        "Install guest services on FreeBSD"
    );
    ensure!(
        path == Path::new("/usr/local/etc/opnsensed.toml"),
        "FreeBSD rc.d requires /usr/local/etc/opnsensed.toml"
    );
    settings(
        path,
        include_str!("../../../packaging/freebsd/opnsensed.toml"),
    )?;
    settings(
        Path::new("/usr/local/etc/transport-guest.toml"),
        include_str!("../../../packaging/freebsd/transport-guest.toml"),
    )?;
    let config = Config::load(path)?;
    let directory = Path::new("/usr/local/sbin");
    ensure!(
        config.executable == directory.join("opnsensed"),
        "Set executable to /usr/local/sbin/opnsensed"
    );
    program("transport-guest", directory)?;
    program("opnsensed", directory)?;
    let expected = file_digest(&config.executable)?;
    let selected = config.releases()?.activate(&config.executable, &expected)?;
    println!(
        "selected={} health={}",
        selected.active,
        selected.health.label()
    );
    for (name, definition) in [
        (
            "opnsensed",
            include_str!("../../../packaging/freebsd/rc.d/opnsensed"),
        ),
        (
            "transport_guest",
            include_str!("../../../packaging/freebsd/rc.d/transport_guest"),
        ),
    ] {
        let file = Path::new("/usr/local/etc/rc.d").join(name);
        service(&file, definition, 0o755)?;
        execute("/usr/sbin/sysrc", &[&format!("{name}_enable=YES")])?;
        let control = "/usr/sbin/service";
        let status = Command::new(control).args([name, "onestatus"]).status()?;
        match status.code() {
            Some(0) => execute(control, &[name, "stop"])?,
            Some(1) => println!("Starting inactive service {name}."),
            _ => anyhow::bail!("Cannot determine {name} status. service returned {status}"),
        }
        execute(control, &[name, "start"])?;
        execute(control, &[name, "status"])?;
    }
    Ok(())
}
