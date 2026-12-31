#![cfg(target_os = "freebsd")]

use anyhow::Result;
use std::fs;
use std::process::Command;

#[test]
#[ignore = "requires both services running on the isolated OPNsense guest"]
fn reject_the_other_services_supervisor_before_installation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let script = directory.path().join("service");
    for (name, other, definition) in [
        (
            "opnsensed",
            "transport_guest",
            include_str!("../freebsd/rc.d/opnsensed"),
        ),
        (
            "transport_guest",
            "opnsensed",
            include_str!("../freebsd/rc.d/transport_guest"),
        ),
    ] {
        let pid = directory.path().join(format!("{name}.pid"));
        fs::write(
            &script,
            definition.replace("/var/run/", &format!("{}/", directory.path().display())),
        )?;
        let status = || {
            Command::new("/bin/sh")
                .arg(&script)
                .arg("onestatus")
                .output()
        };
        assert_eq!(status()?.status.code(), Some(1));
        for (service, expected) in [(name, 0), (other, 2)] {
            fs::copy(format!("/var/run/{service}.pid"), &pid)?;
            let result = status()?;
            assert_eq!(
                result.status.code(),
                Some(expected),
                "{name} with {service} supervisor: {result:?}"
            );
        }
    }
    Ok(())
}
