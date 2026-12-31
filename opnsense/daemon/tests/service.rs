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
    let chunks = data
        .chunks(opnsense_core::transfer::CHUNK_SIZE)
        .enumerate()
        .map(|(index, data)| {
            upload_request::Body::Chunk(Chunk {
                offset: (index * opnsense_core::transfer::CHUNK_SIZE) as u64,
                data: data.to_vec(),
            })
        });
    let start = upload_request::Body::Start(Upload {
        target: Some(target),
        total_bytes,
        sha256: sha256.clone(),
        mode: 0o600,
        resume_id: None,
    });
    let end = upload_request::Body::Finish(Receipt {
        total_bytes,
        sha256,
    });
    std::iter::once(start)
        .chain(chunks)
        .chain(std::iter::once(end))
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
    let endpoint =
        tonic::transport::Endpoint::from_shared(format!("unix://{}", config.socket.display()))?;
    let mismatch = identity_service_client::IdentityServiceClient::new(endpoint.connect().await?)
        .identify(IdentifyRequest {
            protocol_major: opnsense_proto::PROTOCOL_MAJOR + 1,
        })
        .await
        .unwrap_err();
    assert_eq!(mismatch.code(), tonic::Code::FailedPrecondition);
    assert!(mismatch.message().contains("protocol"));
    let client = Client::connect(&config.socket, Duration::from_secs(5)).await?;
    verify_failures(&client, &config).await?;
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

async fn verify_failures(client: &Client, config: &Config) -> Result<()> {
    let original = fs::read(&config.configuration)?;
    let mut data = String::from("<opnsense><data>");
    let suffix = "</data></opnsense>";
    data.push_str(&"x".repeat(155 * 1024 - data.len() - suffix.len()));
    data.push_str(suffix);
    let target = upload::Target::ConfigurationLabel("failure".into());
    for disk in [false, true] {
        let mut messages = upload(data.as_bytes(), target.clone());
        if disk {
            fs::write(&config.backup_dir, b"busy")?;
        } else {
            let Some(upload_request::Body::Chunk(chunk)) = messages[1].body.as_mut() else {
                panic!("Missing payload")
            };
            chunk.data[0] ^= 1;
        }
        let mut stream = client
            .transfers()
            .upload(iter(messages))
            .await?
            .into_inner();
        let error = loop {
            match stream.message().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("Invalid configuration upload completed"),
                Err(error) => break error,
            }
        };
        if disk {
            assert!(error.message().contains("backup"), "{error}");
            fs::remove_file(&config.backup_dir)?;
        } else {
            assert!(error.message().contains("digest"), "{error}");
        }
        assert!(!error.message().contains("reload"));
        assert_eq!(fs::read(&config.configuration)?, original);
    }
    Ok(())
}
