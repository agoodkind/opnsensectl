# OPNsense management and recovery checks

A Proxmox host uses `opnsensectl` to send files and commands to an OPNsense router over a virtual serial port. Serial access can still work when a bad firewall rule blocks network access. A failed upload must not prevent a later command from repairing that rule.

## How to read a check

Each entry in [140 regression checks](checks.tsv) pairs a failure trigger with an observable requirement. In check C01, a test interrupts a download from OPNsense to Proxmox by restarting `mwan-opnsense-host`, a service that connects local clients to a virtual serial port. OPNsense must remain responsive without a forced reboot.

[87 lifecycle exercises](lifecycle.tsv) identify when to repeat a check. For example, exercises 47 and 48 interrupt a deployment and request version and deployment status immediately afterward. Exercise 48 starts from a fresh disk restore to exclude state from earlier attempts.

An evidence label explains why a check exists. A passing result requires a separate record of what happened when someone ran it.

| Evidence | Meaning |
| --- | --- |
| `reported` | A test or incident exposed a symptom. Some reports concern older protocols or related services. |
| `inspection` | A code review identified a condition worth testing. A current build may already prevent it. |
| `preventive` | A design requirement or existing test defines an outcome without claiming a past incident. |

Source entries use MWAN identifiers for issue reports and Clyde dates for investigation notes from 2026. References to `configs` identify changes before `opnsensectl` became a separate project. Go function references identify code in [Go release 202612290356-e-539a8c6](https://github.com/agoodkind/opnsensectl/releases/tag/202612290356-e-539a8c6).

## What counts as recovery

- OPNsense can accept a console login while serial commands time out. Exercises 73 through 77 check console access and command execution through `opnsensectl` separately.
- A host service called a drainer reads output from OPNsense even when a client stops reading. Blocking on a slow client can stall guest writes. Discarding bytes from an active transfer can corrupt a file.
- In FreeBSD, a worker can keep waiting for serial input after another thread closes a device. Exercise 18 checks that shutdown finishes within its deadline and releases exclusive access to a serial port.
- Exercise 21 gives a new executable one attempt to start. A crash before health verification must restore a previously working executable.
- A reload command can return success while a routing service still uses old settings. Verification requires comparing live settings with requested changes.
- Restoring saved memory can revive obsolete connections and clock values. Disk-only snapshots allow a fresh boot.
- Check G27 requires `upgrade reset` to refuse to undo an upgrade after validation succeeds, even with confirmation enabled.

## How interruption trials differ from lifecycle exercises

A complete hardware comparison schedules 562 trials per build to measure guest responsiveness and serial recovery. Separate tests must still verify each lifecycle exercise.

| Workload | Trials per build |
| --- | ---: |
| Interrupt file uploads, downloads, command output and configuration reads. | 100 |
| Interrupt 256 MiB transfers after at least 64 MiB in either direction. | 300 |
| Repeat upload and download interruptions without resetting OPNsense. | 162 |
