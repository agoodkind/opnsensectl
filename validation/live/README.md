# Run serial interruption experiments

A Proxmox host sends files and commands to an OPNsense router over one virtual serial port. If a service restarts during an upload, OPNsense may keep waiting for file data. Commands sent afterward can time out even when OPNsense still responds on its console.

Measure how soon OPNsense can execute commands after a Proxmox service stops. A host bridge connects local clients to a virtual serial port. A second service called a drainer reads guest output even when a client stops reading. Each trial restarts or kills one of those services or restarts the pair. An interruption can freeze OPNsense. Use only a disposable Proxmox virtual machine (VM) with a separate OPNsense VM inside it.

## Prepare the Go baseline

1. For a first installation, [create an isolated router test guest](../provision.md). For an existing test guest, save previous results outside Proxmox. Restoring a snapshot discards subsequent disk changes. Restore the OPNsense disk snapshot called `comparison` before installing a different build.
2. On Proxmox, install the Linux executable as `/usr/local/bin/opnsensectl`. Run `sudo opnsensectl install`. Create `/etc/opnsensectl` and install [host.toml](host.toml) as `/etc/opnsensectl/config.toml` with root ownership and mode `0600`. Run `sudo systemctl daemon-reload` and `sudo systemctl start mwan-opnsense-drain mwan-opnsense-host`.
3. On OPNsense, install the matching FreeBSD executable as `/usr/local/sbin/mwan-opnsense`. Run `/usr/local/sbin/mwan-opnsense install`. In `/usr/local/etc/opnsensectl.conf`, set `serial_path` to `"/dev/vtcon/io.goodkind.mwan-opnsense.0"`. Run `service mwan_opnsense start`.
4. On Proxmox, run `sudo opnsensectl daemon version`. Confirm that OPNsense reports the intended build.

## Install Rust services for comparison

1. Save complete Go results outside Proxmox. Stop both Go services on Proxmox. Restoring a snapshot discards subsequent changes to OPNsense. Restore the comparison snapshot and start VM 162.
2. Set `FREEBSD_SYSROOT` to an extracted FreeBSD amd64 base system. Set `CARGO_TARGET_DIR` to an absolute build directory. Install the protobuf compiler and run `cargo run --locked -p opnsense-package` from the repository root.
3. On Proxmox, extract the Linux archive and run `sudo ./opnsensectl install 162 /var/run/qemu-server/162.mwanrpc`. This command creates a separate client configuration for VM 162 and preserves existing settings.
4. Inside OPNsense, extract the FreeBSD archive and run `./opnsensed install` as root. A service called `transport-guest` reads the virtual serial port. A separate daemon called `opnsensed` accepts management requests on a private Unix socket.
5. On Proxmox, run `sudo opnsensectl --config /etc/opnsensectl/162.toml daemon version`. Compare the reported digest with the SHA-256 digest of `opnsensed` from the FreeBSD archive.

## Build and run interruption experiments

1. From the repository root, run `cargo format --check`, `cargo lint` and `cargo test --locked --workspace`. Rustup installs the pinned compiler and tools.
2. Build a Linux program called `serial-trials` to interrupt services and measure recovery. On amd64 Linux, run `cargo build --locked --release --bin serial-trials`. Build a FreeBSD helper called `serial-guest` to inspect uploads and serial port ownership. On amd64 FreeBSD, run `cargo build --locked --release --bin serial-guest`. For a Rust comparison, add `--features rust-services` to both commands. Copy both executables into one directory on Proxmox.
3. In that directory, run `sudo ./serial-trials prepare ./serial-guest`. To reuse files from a previous experiment, append an absolute directory containing `64.bin` and `256.bin`. Before testing, `serial-trials` checks VM identity, uploads both files to OPNsense and downloads them to Proxmox. Each copy must match its original size and SHA-256 digest.
4. Run `sudo ./serial-trials run /var/lib/oss162/series 1 562` in a persistent terminal on Proxmox. Supply a new results directory. Keep OPNsense running between trials.
5. Run `sudo ./serial-trials summary /var/lib/oss162/series`. An exit status of 1 flags missing trials, rejected starts, failed trials, slow recovery or failures after a successful reply.
6. Save results outside Proxmox before restoring a snapshot. Keep register dumps and service logs private.

## Verify individual failures on VM 162

Use the isolated Proxmox host and keep the separate console available. These trials interrupt live connections and restart services. Run one trial at a time and give each attempt a new directory under `/var/lib/oss162`.

1. Build the host harness with `cargo build --locked --release -p serial-trials --features management-cases --bin serial-trials`. Prepare the FreeBSD helper as in the paired experiment.
2. Run `sudo ./serial-trials serial-evidence DIR CASE` for each of `B03`, `B04`, `11`, `12` and `79`. The receipt and handshake cases temporarily replace the host bridge. Check that the ordinary bridge answers a hostname request after each case.
3. Run `sudo ./serial-trials verify DIR protocol` to compare incompatible and compatible requests against the running daemon.
4. Prepare a verified active release, a previous release and a staged executable. Run `sudo ./serial-trials verify DIR expire`. The harness measures a live upload, replays the agent response with different JSON formatting, ages the incomplete transfer, and restarts the worker. It reverts the worker twice to check both release slots and restore the original selection.
5. Run `sudo ./serial-trials outage DIR` to stop the host bridge for at least 180 seconds. The harness checks the guest agent independently throughout the outage and verifies a hostname command after restarting the bridge.

## Interrupt a FreeBSD writer

Build a separate guest worker with `cargo build --locked --release -p opnsensed --features opnsense-core/vm-validation` on amd64 FreeBSD. This build recognizes pause markers only in the two private test directories. Ordinary releases omit the marker code.

1. Create separate directories for XML and deployment under `/tmp/oss162-validation` with owner-only access. Copy the validation executable into each as `opnsensed`. Use a private copy of the [FreeBSD profile](../../packaging/freebsd/opnsensed.toml) in each directory. Set the executable, control file, release directory, state directory, transfer directory, configuration and backups to paths inside that directory. Use `control.lock`, `releases`, `state`, `config.xml` and `backup` for their respective names. Allow reads and writes only under the test directory. Keep the management socket at its usual location.
2. Stop the standard `opnsensed` service. Keep the guest transport and QEMU Guest Agent running.
3. In the `xml` directory, create the backup directory and an OPNsense configuration with a top-level `name` of `before`, a WAN `gatewayv6` of `lab` and at least 64 KiB of padding in a separate XML element. Start the worker with the absolute test profile and record its PID in `worker.pid`. On Proxmox, run `sudo ./serial-trials xml-cancel DIR`. Verify the five cancellation reports and stop the test worker.
4. In the `deployment` directory, save the test profile as `config.toml` and allow 180 seconds for health verification. Start with empty state and release directories. On Proxmox, run `sudo ./serial-trials deploy-evidence DIR POINT` once for each combination of `before` or `after` with `install`, `pending`, `trying` or `verified`. Separate the two parts with a hyphen, as in `after-install`. The harness starts its own supervisor and checks the selected and recovery executables after each interruption.
5. Confirm that both test workers have exited. Restart the standard service and verify the original executable digest and a fresh hostname reply.

## Investigate an interruption

1. Find the trial number and attempt number in the results directory. For example, `93-1` identifies the first attempt at trial 93. Compare `progress` with the interruption threshold. For uploads, Rust measures bytes in a temporary file on OPNsense. For downloads, Rust measures the growing file on Proxmox. `opnsensectl` writes a temporary file on Proxmox until it verifies the entire download.
2. For command output or configuration reads, compare bytes transferred before interruption. For Go, `serial-trials` reads the Linux process write counter for the Proxmox bridge. For Rust, `serial-trials` counts reply bytes delivered to workload clients through a private Unix socket. Both measurements include protocol traffic. Check all 16 clients during a configuration read. At least one client must fail after interruption.
3. Run `sudo ./serial-trials journal TRIAL_DIR` on Proxmox to read service events for one completed attempt. Use its `trigger` timestamp and measured duration to compare command results with those events. Rust records this Unix timestamp immediately before asking systemd to interrupt a service. Rust measures recovery with a separate clock that ignores changes to wall time.
4. Compare `first_reply` with `recovery`. After 50 consecutive hostname commands succeed, Rust checks the size and digest of a fresh configuration read against its initial measurement. If the values match, Rust counts recovery from the first success in that sequence. A failure during this sequence starts a new count. Check `failed_followups` for a workload that failed on its first attempt after 51 successful replies in that run. Rust keeps the earlier timing measurement and reports the failed attempt separately.
5. Run `sudo ./serial-trials agent-status` on Proxmox. If the worker lookup fails, the harness pings QEMU Guest Agent independently. A responsive agent with a missing worker requires a service check. Compare the final CPU samples with the service journal before diagnosing a kernel stall.
6. After a drainer restart, confirm that systemd retained the open serial connection and that the new drainer reused it.
7. For an interrupted upload, compare the temporary file size with the number of bytes OPNsense recorded for resumption. Rust saves those measurements before asking OPNsense to remove matching temporary data. If the destination already exists or the upload changed, investigate before removing anything.

## Resume after a failure

1. Inspect the failure and preserve every attempt. Rust retries only when a workload ends or misses its threshold before interruption and a new hostname command succeeds.
2. Restore command access and verify the running build. Read `first_missing` from the report. A recorded outage counts as a completed trial even when `serial-trials` stops.
3. Start a new directory at the first missing trial. For example, if trial 93 recorded an outage, run `sudo ./serial-trials run /var/lib/oss162/continuation 94 562`.
4. Combine ranges from one build with `sudo ./serial-trials summary /var/lib/oss162/series /var/lib/oss162/continuation`. Rust rejects duplicate trial numbers.

## Check whether an idle worker releases its port

Stopping the OPNsense management service interrupts serial commands. Run this check separately from the 562 transfer and command interruptions. Keep the independent console available for recovery.

1. On the prepared Proxmox host, run `sudo ./serial-trials cycle /var/lib/oss162/restarts 3`. Use a new results directory. A count of 3 requests three complete stops and starts.
2. Check the ownership records before shutdown, after shutdown and after startup. `serial-guest` verifies which process started the serial reader and which process uses each port. If another reader still has the management port open after shutdown, Rust refuses to start a second reader.
3. Confirm that a new worker answered a hostname request and reported the original build. QEMU Guest Agent must keep its independent port through every cycle.
4. If a cycle fails, inspect its ownership records before restarting anything. Restore command access from the OPNsense console if the management service stopped.

## Check whether the experiment detects a kernel stall

Only run a control on a disposable router after saving the protected results. A control interrupts a download without preserving the serial connection. OPNsense can stop responding and require a VM reset.

1. Verify a recent disk snapshot and independent console access. Use the prepared Proxmox host and its dedicated router.
2. Compare against a protected download in trials 191 through 220. Proxmox terminates its drainer service after receiving at least 64 MiB of a 256 MiB file.
3. For a separate control, use a disposable drainer with systemd descriptor storage disabled. Run `sudo ./serial-trials control /var/lib/oss162/control`. Rust checks that systemd has zero storage capacity and does not retain a connection. Rust does not change systemd settings.
4. Inspect systemd logs for a new connection to QEMU. Compare serial failures with unavailable guest agent probes and CPU samples showing kernel polling and lock waits on separate virtual CPUs. Check the console independently.
   - A `kernel-stall` verdict requires a full 180-second recovery window without 50 consecutive hostname replies and a verified configuration read. A final interval of overlapping observations must span at least one serial probe timeout. It must contain three matching CPU samples, two unavailable guest agent checks and two failed serial probes.
   - Count only uninterrupted observations through the deadline. A response at or after the deadline can rule out a stall without counting as timely recovery. Check timestamps in the trial result for the observed duration. A positive verdict does not establish a freeze lasting all 180 seconds.
   - Treat a historical `kernel-stall` record without those timestamps as an unclassified outage.
5. Preserve control results separately. Restore the protected drainer settings and verify a working serial connection before resuming normal trials. Rust rejects control directories in a protected report.
