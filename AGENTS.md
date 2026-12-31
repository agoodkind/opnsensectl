# Working on opnsensectl

## Keep transport independent

Keep serial framing, stream routing and socket ownership independent of router
management. A second application must be able to use a transport service
without importing OPNsense code. Keep router commands, XML changes and
firmware upgrades in the OPNsense application.

Use the existing host and guest installers for service changes. Preserve
operator settings on reinstallation. Check [installation instructions](README.md)
against both platform archives when changing executable names or arguments.

## Check Rust changes

Install a Protocol Buffers compiler (`protoc`) and use the
[pinned Rust toolchain](rust-toolchain.toml). Run these checks from the
repository root.

```sh
cargo format --check
cargo lint
cargo test --locked --workspace
```

For changes to guest validation or live management checks, also run the
feature-specific suites.

```sh
cargo test --locked -p opnsense-core --features vm-validation
cargo test --locked -p serial-trials --features management-cases
```

Keep validation features out of release binaries. Use the
[package build](.github/workflows/package.yml) to verify both platform archives.

## Protect live routers

Use a disposable router inside an isolated Proxmox host for
[interruption tests](validation/live/README.md). Confirm VM identity and
independent console access before interrupting services. Save results outside
the guest before restoring a snapshot.

Report local simulations separately from VM observations. A successful
service start does not prove that a command completed over serial. Verify a
guest reply and compare file digests for transfer tests.
