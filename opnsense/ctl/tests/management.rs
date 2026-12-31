use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::transfer::Receipt;
use opnsense_proto::Client;
use opnsense_proto::v1;
use opnsensed::config::Config;
use opnsensed::rpc::Daemon;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use transport_local::Listener;

async fn run(config: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new(env!("CARGO_BIN_EXE_opnsensectl"))
        .env("OPNSENSECTL_CONFIG", config)
        .args(args)
        .output()
        .await?;
    ensure!(
        result.status.success(),
        "Command failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?)
}

#[tokio::test]
async fn operate_an_isolated_guest_over_the_management_socket() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let config = Config {
        socket: base.join("ctl"),
        control: base.join("control"),
        executable: base.join("opnsensed"),
        releases_dir: base.join("releases"),
        state_dir: base.join("state"),
        transfer_dir: base.join("transfer"),
        configuration: base.join("config.xml"),
        backup_dir: base.join("backups"),
        read_roots: vec![],
        write_roots: vec![base.clone()],
        transfer_timeout_ms: 5000,
        verification_timeout_ms: 5000,
        shutdown_timeout_ms: 5000,
    };
    let path = base.join("client.toml");
    fs::write(
        &path,
        format!(
            "vmid=162\nsocket='{}'\ntimeout_ms=5000\ntransfer_timeout_ms=5000\n",
            config.socket.display()
        ),
    )?;
    fs::write(
        &config.configuration,
        b"<opnsense><system><hostname>before</hostname></system></opnsense>",
    )?;
    let stop = CancellationToken::new();
    let listener = Listener::bind(&config.socket)?;
    let service = Daemon::new(config.clone(), stop.clone())?;
    let server = tokio::spawn(service.serve(listener));
    let text = run(&path, &["exec", "/bin/echo", "-n", "with spaces"]).await?;
    assert!(text.contains("---stdout---\nwith spaces"));
    assert!(
        run(&path, &["selftest"])
            .await?
            .contains("size=1024 exit=0")
    );
    let payload = (0_u8..=255)
        .cycle()
        .take(219 * 1024 + 3)
        .collect::<Vec<_>>();
    let source = base.join("original");
    let remote = base.join("remote");
    let local = base.join("local");
    fs::write(&source, &payload)?;
    fs::write(&local, b"original")?;
    let remote = remote.to_str().context("Guest file path")?;
    let dest = local.to_str().context("Download path")?;
    run(
        &path,
        &[
            "file",
            "push",
            source.to_str().context("Upload path")?,
            remote,
        ],
    )
    .await?;
    run(&path, &["file", "pull", remote, dest]).await?;
    assert_eq!(fs::read(&local)?, payload);
    verify_resume(&config.socket, &path, &source, remote, &payload).await?;
    let original = run(&path, &["config", "read"]).await?;
    assert!(original.starts_with("config_bytes="));
    run(
        &path,
        &[
            "config",
            "xpath",
            "set",
            "/opnsense/system/hostname",
            "after",
        ],
    )
    .await?;
    assert_ne!(run(&path, &["config", "read"]).await?, original);
    let invalid = base.join("invalid.toml");
    for config in [
        "socket='/missing.sock'\ntimeout_ms=1000\ntransfer_timeout_ms=1000\n",
        "vmdi=162\nsocket='/missing.sock'\ntimeout_ms=1000\ntransfer_timeout_ms=1000\n",
    ] {
        fs::write(&invalid, config)?;
        let failed = Command::new(env!("CARGO_BIN_EXE_opnsensectl"))
            .env("OPNSENSECTL_CONFIG", &invalid)
            .args(["upgrade", "prepare"])
            .output()
            .await?;
        assert_eq!(failed.status.code(), Some(1));
        let error = String::from_utf8(failed.stderr)?;
        assert!(error.contains("vmid") || error.contains("vmdi"), "{error}");
    }
    let value = run(
        &path,
        &["config", "xpath", "get", "/opnsense/system/hostname/text()"],
    )
    .await?;
    assert_eq!(value.trim(), "after");
    stop.cancel();
    server.await??;
    Ok(())
}

async fn verify_resume(
    socket: &Path,
    settings: &Path,
    source: &Path,
    target: &str,
    data: &[u8],
) -> Result<()> {
    let client = Client::connect(socket, Duration::from_secs(5)).await?;
    let receipt = Receipt::from_bytes(data);
    let start = v1::Upload {
        target: Some(v1::upload::Target::File(target.to_owned())),
        total_bytes: receipt.total_bytes,
        sha256: receipt.sha256_hex,
        mode: source.metadata()?.permissions().mode() & 0o777,
        resume_id: None,
    };
    fs::write(target, b"prior destination")?;
    let incomplete = [
        v1::upload_request::Body::Start(start),
        v1::upload_request::Body::Chunk(v1::Chunk {
            offset: 0,
            data: data[..4096].to_vec(),
        }),
    ]
    .map(|body| v1::UploadRequest { body: Some(body) });
    let mut stream = client
        .transfers()
        .upload(tokio_stream::iter(incomplete))
        .await?
        .into_inner();
    let Some(v1::upload_response::Body::Progress(progress)) =
        stream.message().await?.and_then(|m| m.body)
    else {
        anyhow::bail!("Missing transfer ID");
    };
    let id = progress.transfer_id;
    assert!(stream.message().await?.is_some());
    assert!(stream.message().await.is_err());
    assert_eq!(fs::read(target)?, b"prior destination");
    let state = run(settings, &["file", "status", &id]).await?;
    assert!(state.contains("committed=4096"), "{state}");
    run(
        settings,
        &[
            "file",
            "push",
            source.to_str().context("Upload path")?,
            target,
            "--resume",
            &id,
        ],
    )
    .await?;
    assert_eq!(fs::read(target)?, data);
    Ok(())
}
