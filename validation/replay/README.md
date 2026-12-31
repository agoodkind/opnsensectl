# Reproduce a serial command failure after an interrupted upload

On a Proxmox host, `opnsensectl` uses one virtual serial port to send files and commands to an OPNsense router. If a file upload stops partway through a message, OPNsense can mistake a command for more file data.

## Run a local test

A Rust program simulates a Proxmox host and an OPNsense router in memory. Install Rust and Cargo locally. Neither command below starts a virtual machine.

1. From this repository's root, run `cargo run --locked -p serial-replay` to compare reply counts with recovery disabled and enabled.
2. Run `cargo test --locked -p serial-replay` to check interruption recovery, binary file contents and a restart midway through a two-byte encoding.

## Follow a single command after an upload stops

A protocol called Yamux lets several requests share one serial port. Yamux sends data in blocks called frames. A frame starts with a header specifying how many bytes follow.

Suppose a simulated host announces 16,384 bytes of file data but sends only 256 bytes before disconnecting. A simulated router keeps its serial port open and waits for 16,128 more bytes.

When a simulated host reconnects, it sends a single zero byte to signal a new session. Rust encodes zeros inside file data as pairs of nonzero bytes to prevent false restarts.

After reconnecting, a simulated host sends a number and expects a reply with an identical number. For example, if a host sends 42, a router must return 42.

- Without recovery, a simulated router ignores each restart signal. Yamux counts bytes from each request toward its missing 16,128 bytes. Rust checks that Yamux expects one fewer file byte for each incoming request byte. A timeout alone cannot pass this check.
- With recovery, a simulated router discards its incomplete frame and starts a fresh Yamux session without closing its serial port. Rust compares each reply with its original request number.

## Check how many commands succeed

For each interruption point, Rust sends 89 numbered requests across five new sessions with recovery disabled, then repeats with recovery enabled. Rust verifies every complete 16 KiB chunk before interruption and checks each acknowledgment against a running byte count.

| Complete chunks before interruption | File bytes delivered in an incomplete frame | File bytes still expected | Replies without recovery | Replies with recovery |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 256 | 16,128 | 0 of 89 | 89 of 89 |
| 1 | 4,096 | 12,288 | 0 of 89 | 89 of 89 |
| 1,250 | 8,192 | 8,192 | 0 of 89 | 89 of 89 |

After 89 correct replies, Rust uploads another 512 KiB and compares every byte.

## Check why one successful request can precede a failure

Yamux assigns a stream number to each conversation between a host and a guest. When a bridge service restarts on Proxmox, it starts counting again at 1. Run `cargo test --locked -p serial-replay first_reply_before_duplicate_stream` to check what happens if OPNsense still remembers a stream from a previous session.

1. A simulated host asks for a hostname on stream 1. After closing stream 1, it starts a transfer on stream 3. Proxmox disconnects before OPNsense closes stream 3.
2. A replacement bridge uses stream 1 for its first request. OPNsense can answer because stream 1 is free.
3. A second request uses stream 3. Without recovery, Yamux sends a protocol error because OPNsense still has stream 3 open. With recovery, OPNsense creates a new session on the open port and answers the second request.

## Check a transfer after 51 successful replies

Run `cargo test --locked -p serial-replay transfer_after_fifty_commands_and_config_read`. Rust repeats the sequence that a Proxmox host uses to confirm recovery.

1. A simulated bridge requests 50 hostnames, then reads 38,941 bytes of synthetic configuration data. Yamux assigns odd stream numbers from 1 through 101.
2. A file transfer starts on stream 103. Proxmox restarts its bridge before OPNsense closes that stream.
3. A replacement bridge repeats all 51 requests successfully. Without recovery, Yamux rejects the next transfer because stream 103 still exists. A new session allows the transfer to start.

## Verify that disabling recovery causes a failure

1. In a disposable checkout, open [Guest::receive](src/main.rs) and delete only `self.endpoint.mux = Connection::new(...)`.
2. From this repository's root, run `cargo test --locked -p serial-replay`.
3. Confirm that compilation succeeds. Expect `interrupted_upload` to fail with 0 replies instead of 89. Expect the stream reuse tests to fail on requests 2 and 52.

## Compare with measurements from OPNsense

In a [virtual router experiment](../live/README.md), a Proxmox service called `mwan-opnsense-drain` kept a virtual serial port open and continuously read output from OPNsense.

During trial 93, Proxmox killed `mwan-opnsense-drain` while uploading a 64 MiB file to OPNsense. All 89 attempts to read the router hostname over the serial port failed within 181 seconds. QEMU Guest Agent used a separate port to check the OPNsense management process. All 69 checks found a running process.

OPNsense saved 20,480,000 bytes in a temporary file before recovery. Rust matches 20,480,000 bytes by sending 1,250 complete 16 KiB chunks. Trial 93 did not record an exact interruption point.

A partial frame could explain why OPNsense stopped answering commands. Only this Rust simulation implements a restart signal.

A separate symptom affected 78 of the first 250 interruptions. OPNsense returned 50 consecutive hostname replies and a matching configuration read, but the next workload failed before another interruption. Recorded command results do not identify the stream numbers. Rust demonstrates one way that sequence can fail.
