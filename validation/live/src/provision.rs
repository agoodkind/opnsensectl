//! Create an isolated OPNsense VM on a dedicated nested Proxmox host.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::process::Command;

const DEVICES: &str = concat!(
    "-netdev hubport,id=lan,hubid=1 -device virtio-net-pci,netdev=lan ",
    "-netdev user,id=wan,net=10.66.71.0/24 -device virtio-net-pci,netdev=wan ",
    "-device virtio-serial-pci,id=mwanrpc ",
    "-chardev socket,id=mwanchr,path=/var/run/qemu-server/162.mwanrpc,server=on,wait=off ",
    "-device virtserialport,bus=mwanrpc.0,chardev=mwanchr,name=io.goodkind.mwan-opnsense.0"
);

fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("Start {program}"))?;
    ensure!(
        output.status.success(),
        "{program} returned {}. {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn provision(
    media: &str,
    key: &str,
    signature: &str,
    mut command: impl FnMut(&str, &[&str]) -> Result<String>,
) -> Result<String> {
    ensure!(
        Path::new(media).is_absolute() && !media.contains([',', '\n']),
        "Specify an absolute serial image path without commas or newlines"
    );
    ensure!(
        command("hostname", &["-s"])?.trim() == "oss162-pve"
            && command("systemd-detect-virt", &[])?.trim() == "kvm",
        "Run provisioning inside the disposable oss162-pve virtual machine"
    );
    command(
        "openssl",
        &[
            "dgst",
            "-sha256",
            "-verify",
            key,
            "-signature",
            signature,
            media,
        ],
    )?;
    command("pvesh", &["get", "/cluster/nextid", "--vmid", "162"])?;
    command(
        "pvesm",
        &[
            "add",
            "dir",
            "oss162",
            "--path",
            "/var/lib/oss162/images",
            "--content",
            "images",
        ],
    )?;
    let disk = format!("oss162:0,import-from={media},format=qcow2");
    command(
        "qm",
        &[
            "create",
            "162",
            "--name",
            "oss162-router",
            "--memory",
            "4096",
            "--cores",
            "2",
            "--cpu",
            "host",
            "--onboot",
            "0",
            "--ostype",
            "other",
            "--scsihw",
            "virtio-scsi-pci",
            "--serial0",
            "socket",
            "--vga",
            "serial0",
            "--agent",
            "enabled=1",
            "--args",
            DEVICES,
            "--scsi0",
            &disk,
            "--scsi1",
            "oss162:24,format=qcow2,discard=on",
            "--boot",
            "order=scsi0",
        ],
    )?;
    command("qm", &["config", "162"])
}

pub fn create(media: &str, key: &str, signature: &str) -> Result<()> {
    ensure!(
        fs::metadata("/dev/kvm")
            .context("Enable nested virtualization on oss162-pve")?
            .file_type()
            .is_char_device(),
        "Check /dev/kvm on oss162-pve"
    );
    let configuration = provision(media, key, signature, run)?;
    print!("{configuration}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_wrong_host_invalid_image_and_occupied_vm_before_storage_changes() {
        for failure in ["hostname", "systemd-detect-virt", "openssl", "pvesh"] {
            let mut last = String::new();
            let result = provision("/image with spaces", "key", "signature", |program, _| {
                last = program.to_owned();
                if program == failure {
                    if program == "hostname" || program == "systemd-detect-virt" {
                        return Ok("other".into());
                    }
                    anyhow::bail!("Rejected");
                }
                match program {
                    "hostname" => Ok("oss162-pve".into()),
                    "systemd-detect-virt" => Ok("kvm".into()),
                    "openssl" => Ok("Verified OK".into()),
                    _ => panic!("Unexpected operation {program}"),
                }
            });
            assert!(result.is_err());
            assert_eq!(last, failure);
        }
    }
}
