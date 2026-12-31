use crate::Config;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::deployment::file_digest;
use opnsense_package::execute;
use opnsense_package::program;
use opnsense_package::service;
use opnsense_package::settings;
use std::path::Path;

mod freebsd;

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
    let services = freebsd::inspect_services()?;
    let selected = config.releases()?.install_package(
        &config.executable,
        || {
            freebsd::check_first_start(&config.control)?;
            let installer = std::env::current_exe()?;
            for program in ["transport-guest", "opnsensed"] {
                ensure!(
                    file_digest(&installer.with_file_name(program))?
                        == file_digest(&directory.join(program))?,
                    "The pending installation requires the original {program} binary"
                );
            }
            Ok(())
        },
        || {
            program("transport-guest", directory)?;
            program("opnsensed", directory)
        },
    )?;
    println!(
        "selected={} health={}",
        selected.active,
        selected.health.label()
    );
    for job in services {
        let name = job.name;
        let file = Path::new("/usr/local/etc/rc.d").join(name);
        service(&file, job.definition, 0o755)?;
        execute("/usr/sbin/sysrc", &[&format!("{name}_enable=YES")])?;
        let control = "/usr/sbin/service";
        job.stop_running()?;
        execute(control, &[name, "start"])?;
        execute(control, &[name, "status"])?;
        job.check_started()?;
    }
    Ok(())
}
