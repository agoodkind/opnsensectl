//! Verify the live protocol, guest observations and expired transfer cleanup on VM 162.
use super::*;
use crate::process::CLI;
use crate::process::HELPER;
use crate::process::decode_reply;
use crate::process::host;
use crate::process::private_file;
use opnsense_proto::PROTOCOL_MAJOR;
use serde_json::Value;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tonic::transport::Endpoint;
use v1::identity_service_client::IdentityServiceClient;

async fn protocol() -> Result<Value> {
    let bad = PROTOCOL_MAJOR + 1;
    let channel = Endpoint::from_shared(format!("unix://{SOCKET}"))?
        .connect()
        .await?;
    let reply = IdentityServiceClient::new(channel)
        .identify(v1::IdentifyRequest {
            protocol_major: bad,
        })
        .await;
    let Err(error) = reply else {
        anyhow::bail!("The guest accepted protocol {bad}");
    };
    let expected = format!("Client requires protocol {bad}. Guest supports {PROTOCOL_MAJOR}");
    ensure!(
        error.code() == tonic::Code::FailedPrecondition && error.message() == expected,
        "Unexpected response to incompatible identity request: {error}"
    );
    let next = connect().await?;
    ensure!(
        next.identity().protocol_major == PROTOCOL_MAJOR && next.identity().process_id == worker()?,
        "The compatible client did not identify the live guest"
    );
    Ok(
        json!({"client_requested":bad,"guest_status":error.code().to_string(),
        "client_diagnostic":error.message(),"compatible":next.identity().protocol_major,
        "worker":next.identity().process_id}),
    )
}

fn replay(key: u64, id: &str, dir: &Path) -> Result<Value> {
    let raw = host(&[
        "qm",
        "guest",
        "exec",
        "162",
        "--timeout",
        "6",
        "--",
        HELPER,
        "progress",
        &key.to_string(),
    ])?;
    let mut agent: Value = serde_json::from_str(&raw)?;
    let progress: Value = serde_json::from_str(&decode_reply(raw.as_bytes())?)?;
    let measured = crate::runner::upload_progress(raw.as_bytes())?;
    ensure!(
        measured.bytes == CHECKPOINT as u64 && measured.transfer_id.as_deref() == Some(id),
        "The independent agent did not identify the active checkpoint"
    );
    serde_json::to_writer(private_file(&dir.join("agent.json"))?, &agent)?;
    let mut counts = Vec::new();
    for payload in [
        serde_json::to_string(&progress)?,
        serde_json::to_string_pretty(&progress)?,
    ] {
        agent["out-data"] = payload.into();
        for bytes in [
            serde_json::to_vec(&agent)?,
            serde_json::to_vec_pretty(&agent)?,
        ] {
            let replayed = crate::runner::upload_progress(&bytes)?;
            ensure!(
                replayed == measured,
                "Guest progress changed with JSON formatting"
            );
            counts.push(replayed.bytes);
        }
    }
    Ok(json!({"recorded_bytes":measured.bytes, "replayed_bytes":counts}))
}

async fn selection(client: &Client) -> Result<v1::InspectResponse> {
    let state = client
        .deployment()
        .inspect(v1::InspectRequest {})
        .await?
        .into_inner();
    ensure!(
        state.health == "verified" && state.active_sha256 == client.identity().executable_sha256,
        "The active selection does not match the verified running worker"
    );
    Ok(state)
}

fn digest(path: &str) -> Result<String> {
    let digest = guest(&["/sbin/sha256", "-q", path])?;
    let digest = digest.trim();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "Missing file digest"
    );
    Ok(digest.to_owned())
}

fn verify_copies(state: &v1::InspectResponse, staged: &str) -> Result<()> {
    let previous = state
        .previous_sha256
        .as_ref()
        .context("Prepare a verified previous release")?;
    for hash in [&state.active_sha256, previous] {
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid release identifier"
        );
        ensure!(
            &digest(&format!("/var/db/opnsensed/releases/{hash}"))? == hash,
            "Release bytes changed"
        );
    }
    ensure!(
        digest("/usr/local/sbin/opnsensed.staged")? == staged,
        "The staged executable changed"
    );
    Ok(())
}

async fn expire(dir: &Path) -> Result<Value> {
    let client = connect().await?;
    let initial = selection(&client).await?;
    let staged = digest("/usr/local/sbin/opnsensed.staged")?;
    verify_copies(&initial, &staged)?;
    let key = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?;
    let target = format!("/tmp/oss162-trial-{key}");
    guest(&["/bin/test", "!", "-e", &target])?;
    let mut transfer = start(
        &client,
        v1::Upload {
            target: Some(v1::upload::Target::File(target.clone())),
            total_bytes: SIZE as u64,
            mode: 0o600,
            ..Default::default()
        },
    )
    .await?;
    let id = transfer.progress.transfer_id.clone();
    let partial = stage_path(&target, &id)?;
    transfer.send(&vec![37; CHECKPOINT], CHECKPOINT).await?;
    ensure!(
        transfer.progress.committed_offset == CHECKPOINT as u64,
        "Missing durable upload prefix"
    );
    let replayed = replay(key, &id, dir)?;
    drop(transfer.outgoing);
    ensure!(
        transfer.incoming.message().await.is_err(),
        "The guest accepted an incomplete upload"
    );
    let record = format!("/var/db/opnsensed/transfers/{id}.json");
    guest(&["/bin/test", "-s", &partial])?;
    guest(&["/bin/test", "-s", &record])?;
    guest(&["/usr/bin/touch", "-t", "200001010000", &record])?;
    host(&[CLI, "daemon", "restart"])?;
    let next = connect().await?;
    ensure!(
        next.identity().process_id != client.identity().process_id,
        "The worker did not restart"
    );
    ensure!(
        selection(&next).await? == initial,
        "Cleanup changed the deployment"
    );
    for path in [&record, &partial, &target] {
        guest(&["/bin/test", "!", "-e", path])?;
    }
    verify_copies(&initial, &staged)?;
    host(&[CLI, "daemon", "revert"])?;
    let reverted = connect().await?;
    let previous = selection(&reverted).await?;
    ensure!(
        Some(&previous.active_sha256) == initial.previous_sha256.as_ref()
            && previous.previous_sha256.as_ref() == Some(&initial.active_sha256),
        "Reversion selected the wrong release"
    );
    host(&[CLI, "daemon", "revert"])?;
    let restored = selection(&connect().await?).await?;
    ensure!(
        restored.active_sha256 == initial.active_sha256
            && restored.previous_sha256 == initial.previous_sha256,
        "Cannot restore the starting worker"
    );
    verify_copies(&restored, &staged)?;
    Ok(
        json!({"agent_replay":replayed,"prior_worker":client.identity().process_id,
        "new_worker":next.identity().process_id,"expired_record_removed":true,
        "partial_removed":true,"active":restored.active_sha256,
        "previous":restored.previous_sha256,"staged":staged,"reversion_verified":true}),
    )
}

pub fn verify(dir: &Path, case: &str) -> Result<()> {
    let lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        match case {
            "protocol" => timeout(WAIT, protocol()).await?,
            "expire" => expire(dir).await,
            _ => anyhow::bail!("Choose protocol or expire"),
        }
    })?;
    lab.check_connection()?;
    serde_json::to_writer_pretty(private_file(&dir.join("result.json"))?, &result)?;
    println!("{result}");
    Ok(())
}
