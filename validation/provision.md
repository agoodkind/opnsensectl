# Create an isolated router test guest

An interrupted file upload can prevent `opnsensectl` from running commands on an OPNsense router. During recovery tests, Proxmox stops its serial services while OPNsense reads or writes data. A frozen router may need a forced reboot. Never run interruption tests on a router that provides network access to other machines.

Use two virtual machines (VMs) to isolate service restarts and router resets from working systems. One VM runs Proxmox and its serial services. Proxmox runs a second VM for OPNsense. Keep a separate way to log in to Proxmox when OPNsense cannot answer.

```text
Physical host
+-- Disposable Proxmox VM (oss162-pve)
    +-- Serial services for opnsensectl
    +-- OPNsense VM (oss162-router, ID 162)
        +-- Virtual serial port for opnsensectl
        +-- Separate port for QEMU Guest Agent
        +-- Console for installation and recovery
```

## Prepare a disposable Proxmox host

1. Enable nested virtualization on a physical host. Create a disposable Debian 13 VM with four virtual CPUs, 8 GiB of memory and a 64 GiB disk. Expose hardware virtualization to Debian by selecting CPU type `host`.
2. Set Debian's short hostname to `oss162-pve` and install Proxmox VE 9. Boot Debian with a Proxmox kernel.
3. Log in to `oss162-pve`. Confirm that `hostname -s` prints `oss162-pve`, `systemd-detect-virt` prints `kvm`, and `pveversion` reports a running Proxmox kernel. Confirm that `/dev/kvm` exists.

## Create a router VM inside oss162-pve

Run these commands as root on `oss162-pve`. VM ID 162 identifies only a router inside this disposable Proxmox host. Never use that ID on a physical host.

1. Download an OPNsense amd64 serial image, its checksum and its signature. Follow [OPNsense image verification instructions](https://docs.opnsense.org/manual/install.html). Check each compressed image against its published checksum. Obtain a public key from an independent release announcement. Unpack OPNsense and decode its signature.
2. From the repository root on an amd64 Linux build machine, run `cargo build --locked --release --bin serial-trials`. Copy `serial-trials` to `oss162-pve`. Run `sudo ./serial-trials create MEDIA PUBLIC_KEY SIGNATURE` there. Supply an absolute path to an unpacked serial image, a public key from an independent release announcement and a decoded signature file. Before creating storage or VM 162, `serial-trials` verifies image authenticity and checks that Proxmox has not assigned VM 162.
3. Inspect `qm config 162`. Expect a router named `oss162-router`, installation media on `scsi0` and a separate 24 GiB disk on `scsi1`. Stop on any mismatch.
4. Start OPNsense with `qm start 162`. In `qm monitor 162`, run `info kvm` and confirm that QEMU reports hardware acceleration. Use `qm terminal 162` from an interactive terminal to open a serial console.

## Install OPNsense from its serial console

1. Log in as `installer`. If installation fails because a terminal has only one row, open a live root shell. Run `sh`, then `stty rows 30 cols 100`. Confirm dimensions with `stty size`. Run `env TERM=xterm bsdinstall opnsense` to skip automatic resizing.
2. Select a ZFS stripe. OPNsense erases every disk selected for installation. Match a single 24 GiB target to its device name in OPNsense boot messages. Cancel if identification is uncertain. Select only that disk with Space and press Enter.
3. If preparation stalls, check [how to diagnose a missing configuration socket](#diagnose-a-missing-configuration-socket) before continuing.
4. Complete installation and halt OPNsense. If `bsdinstall` returns to a live shell, run `shutdown -p now`.
5. On `oss162-pve`, confirm that `qm status 162` reports `stopped`. Detach installation media and select disk boot with `qm set 162 --boot order=scsi1 --delete scsi0`.
6. Run `qm start 162` and reconnect with `qm terminal 162`. Verify that OPNsense boots from ZFS. Check for an isolated LAN on `vtnet0` and a WAN address on `vtnet1`. Run `ls -l /dev/vtcon` inside OPNsense and confirm that `io.goodkind.mwan-opnsense.0` and `org.qemu.guest_agent.0` point to different devices.

## Save clean recovery points

1. Shut down OPNsense cleanly. On `oss162-pve`, save a disk-only snapshot with `qm snapshot 162 clean-router --vmstate 0`. Verify it with `qm listsnapshot 162`.
2. Shut down `oss162-pve`. Use physical host management to locate `oss162-pve` by name. Verify that its disk contains all router storage. Detach installation media. Save an offline snapshot of `oss162-pve` without memory and verify its configuration and storage volume. Keep this snapshot for full recovery.
3. Start `oss162-pve`, then start OPNsense. Update firmware from OPNsense's serial console. Check which firmware version OPNsense runs after reboot. Repeat steps 1 and 2 with new snapshot names before installing any plugins or test programs.
4. Start `oss162-pve` and OPNsense again. Install and start QEMU Guest Agent inside OPNsense. On `oss162-pve`, verify an independent reply with `qm guest exec 162 -- /bin/hostname`.
5. Shut down OPNsense. Save a separate disk-only snapshot with `qm snapshot 162 comparison --vmstate 0`. Restore this comparison snapshot before testing each build.

## Diagnose a missing configuration socket

During installation, OPNsense prepares its new filesystem under `/mnt`. Use this procedure only if `pluginctl` repeatedly waits for a missing `configd.socket` while preparing that filesystem.

1. Inspect `/var/log/installer.log` in a live root shell. Verify that `/mnt` contains a new OPNsense installation and that `/mnt/var/run/configd.socket` is absent.
2. Check whether `/mnt/var/run/configd.pid` is a stale copy from installation media. Move only a confirmed stale copy aside. Keep `/var/run/configd.pid` intact.
3. Start a temporary configuration service inside `/mnt` with `chroot /mnt /usr/local/etc/rc.d/configd onestart`.
4. After configuration completes, read a process ID from `/mnt/var/run/configd.pid`. Use `procstat -f` with that ID to confirm a process root of `/mnt`. Terminate only that temporary service before resuming installation.

## Recover after a failed trial

1. Stop testing. Save measurements and service journals on a separate computer. Check command execution, guest-agent access and console access independently.
2. Confirm that `qm config 162` on `oss162-pve` identifies `oss162-router`. Reset only this disposable router if its kernel stops responding.
3. A snapshot restore discards subsequent disk changes. Confirm guest identity and snapshot name before restoring. Verify a fresh boot, console access and a guest-agent reply before reconnecting `opnsensectl`.
4. Preserve every failed result. Record any repeated sequence separately.
