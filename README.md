# opnsensectl

Run commands, transfer files and manage router configuration from a Proxmox host
over a dedicated virtual serial port. An OPNsense virtual machine (VM) can answer
management requests even when its network interfaces are down.

## Install on Proxmox and OPNsense

Use an amd64 Proxmox host and an amd64 OPNsense guest. Run each command as root
on the indicated machine. These examples use VM ID `162`. Replace it throughout
with the ID of the router VM.

### Connect a dedicated serial port

If the VM already has a management port, check its socket path and port name
against the example below. Keep QEMU Guest Agent on a separate port.

For a new port, schedule a router outage. Shut down the VM and add these QEMU
options to its Proxmox `args` setting. Preserve any existing options. Each line
shows one option in a single argument list.

```text
-device virtio-serial-pci,id=mwanrpc
-chardev socket,id=mwanchr,path=/var/run/qemu-server/162.mwanrpc,server=on,wait=off
-device virtserialport,bus=mwanrpc.0,chardev=mwanchr,name=io.goodkind.mwan-opnsense.0
```

Start the VM from Proxmox. A reboot inside OPNsense does not apply changes to
QEMU devices. Check both endpoints before installing either package.

On Proxmox, look for an `s` at the start of the socket listing.

```sh
ls -l /var/run/qemu-server/162.mwanrpc
```

On OPNsense, look for a `c` at the start of the character device listing.
If the device is missing, check that FreeBSD loaded `virtio_console` and
that QEMU uses the port name above.

```sh
ls -lL /dev/vtcon/io.goodkind.mwan-opnsense.0
```

### Download both packages

On Proxmox, download both amd64 archives and `checksums.txt` from
[one stable release](https://github.com/agoodkind/opnsensectl/releases/latest)
into an empty directory. Run this command there and continue only if both
archives report `OK`.

```sh
sha256sum -c checksums.txt
```

Copy the FreeBSD archive to a private directory on OPNsense. Keep each set of
extracted programs together. Each installer copies its companion programs from
its own directory, preserves existing settings and restarts services.

### Install on Proxmox

Extract the Linux archive and install the host services.

```sh
tar -xzf opnsensectl_linux_amd64.tar.gz
./opnsensectl install 162 /var/run/qemu-server/162.mwanrpc
```

The installer enables two systemd services for VM 162. One keeps reading guest
output when clients disconnect. The other connects local clients to guest
services. Each VM gets a separate client profile. Reinstallation preserves an
existing default profile.

### Install on OPNsense

Extract the FreeBSD archive and record a digest for the management daemon,
`opnsensed`. For an upgrade, have a Proxmox shell ready before running
`install`. A replacement worker needs confirmation within 60 seconds by default.

```sh
tar -xzf opnsensectl_freebsd_amd64.tar.gz
sha256 -q ./opnsensed
./opnsensed install
```

The installer starts a serial service and the daemon. On first installation, a local supervisor
confirms that the daemon answers with the expected digest.

### Verify from Proxmox

Select the router explicitly, especially on hosts with multiple VMs.

```sh
opnsensectl --config /etc/opnsensectl/162.toml daemon version
opnsensectl --config /etc/opnsensectl/162.toml selftest
```

Compare the reported `sha256` with the digest from OPNsense. A successful
self-test reports `size=1024 exit=0` after OPNsense counts 1,024 bytes sent
over the serial port.

For an upgrade, confirm the new daemon from Proxmox only after both checks
pass. If confirmation expires, the supervisor stops the candidate and
restores the previous release.

```sh
opnsensectl --config /etc/opnsensectl/162.toml daemon mark-healthy
opnsensectl --config /etc/opnsensectl/162.toml daemon state
```

Check for `health=verified` and an active digest matching the new daemon.
