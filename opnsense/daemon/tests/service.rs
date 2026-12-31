use anyhow::Context;
use anyhow::Result;
use opnsense_core::transfer::Receipt as Digest;
use opnsense_proto::Client;
use opnsense_proto::v1::*;
use opnsensed::config::Config;
use opnsensed::rpc::Daemon;
use std::fs;
use std::time::Duration;
use tokio_stream::iter;
use tokio_util::sync::CancellationToken;
use transport_local::Listener;

fn upload(data: &[u8], target: upload::Target) -> Vec<UploadRequest> {
    let digest = Digest::from_bytes(data);
    let total_bytes = digest.total_bytes;
    let sha256 = digest.sha256_hex;
    vec![
        upload_request::Body::Start(Upload {
            target: Some(target),
            total_bytes,
            sha256: sha256.clone(),
            mode: 0o600,
            resume_id: None,
        }),
        upload_request::Body::Chunk(Chunk {
            offset: 0,
            data: data.to_vec(),
        }),
        upload_request::Body::Finish(Receipt {
            total_bytes,
            sha256,
        }),
    ]
    .into_iter()
    .map(|body| UploadRequest { body: Some(body) })
    .collect()
}

#[tokio::test]
async fn configuration_changes_and_failed_transfers_share_a_live_service() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let config = Config {
        socket: root.join("rpc"),
        executable: root.join("opnsensed"),
        releases_dir: root.join("releases"),
        state_dir: root.join("state"),
        transfer_dir: root.join("uploads"),
        configuration: root.join("config.xml"),
        backup_dir: root.join("backup"),
        control: root.join("lock"),
        read_roots: vec![],
        write_roots: vec![root.clone()],
        transfer_timeout_ms: 5000,
        verification_timeout_ms: 5000,
        shutdown_timeout_ms: 5000,
    };
    let original = b"<opnsense><system><hostname>original</hostname></system></opnsense>";
    fs::write(&config.configuration, original)?;
    let stop = CancellationToken::new();
    let daemon = Daemon::new(config.clone(), stop.clone())?;
    let listener = Listener::bind(&config.socket)?;
    let server = tokio::spawn(daemon.serve(listener));
    let client = Client::connect(&config.socket, Duration::from_secs(5)).await?;
    let mut transfers = client.transfers();
    let target = upload::Target::ConfigurationLabel("test".into());
    let blocked = upload::Target::File(config.configuration.display().to_string());
    assert!(
        transfers
            .upload(iter(upload(b"bad", blocked)))
            .await
            .is_err()
    );
    let mut stream = transfers
        .upload(iter(upload(b"bad", target.clone())))
        .await?
        .into_inner();
    assert!(stream.message().await?.is_some());
    assert!(stream.message().await?.is_some());
    assert!(stream.message().await.is_err());
    assert_eq!(fs::read(&config.configuration)?, original);
    let updated = b"<opnsense><system><hostname>new</hostname></system></opnsense>";
    let mut stream = transfers
        .upload(iter(upload(updated, target)))
        .await?
        .into_inner();
    let mut backup = None;
    while let Some(response) = stream.message().await? {
        if let Some(upload_response::Body::Complete(result)) = response.body {
            backup = result.backup_path;
        }
    }
    assert_eq!(fs::read(backup.context("Missing backup")?)?, original);
    let mut values = client
        .configuration()
        .query(QueryRequest {
            xpath: "/opnsense/system/hostname/text()".into(),
        })
        .await?
        .into_inner();
    assert_eq!(
        values.message().await?.context("Missing value")?.value,
        "new"
    );
    assert!(values.message().await?.is_none());
    let mut messages = upload(
        b"one",
        upload::Target::File(root.join("file").display().to_string()),
    );
    messages.push(messages[2].clone());
    let mut stream = transfers.upload(iter(messages)).await?.into_inner();
    assert!(stream.message().await?.is_some());
    assert!(stream.message().await?.is_some());
    assert!(stream.message().await.is_err());
    assert!(!root.join("file").exists());
    client.deployment().restart(RestartRequest {}).await?;
    drop(client);
    drop(transfers);
    server.await??;
    assert!(stop.is_cancelled());
    assert!(!config.socket.exists());
    Ok(())
}
