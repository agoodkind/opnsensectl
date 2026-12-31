use super::*;
use crate::process::CLI;
use crate::process::run;
use std::fs;
use tonic::Streaming;
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use v1::configuration_service_client::ConfigurationServiceClient;
use v1::download_response::Body as Download;
use v1::identity_service_client::IdentityServiceClient;
use v1::transfer_service_client::TransferServiceClient;

const WINDOW: u32 = 8192;
const CONFIG_SIZE: u64 = 99_750;

fn read_size() -> Result<(u64, String)> {
    let description = run(20, &[CLI, "config", "read"])?;
    let (bytes, digest) = description
        .trim()
        .strip_prefix("config_bytes=")
        .and_then(|line| line.split_once(" sha256="))
        .context("Missing configuration receipt")?;
    Ok((bytes.parse()?, digest.to_owned()))
}

fn stop_and_restart() -> Result<()> {
    guest(&["/usr/sbin/service", "opnsensed", "stop"])?;
    guest(&["/usr/sbin/service", "opnsensed", "start"])?;
    Ok(())
}

async fn bounded_channel(client: &Client) -> Result<Channel> {
    let channel = Endpoint::from_shared(format!("unix://{SOCKET}"))?
        .http2_adaptive_window(false)
        .initial_stream_window_size(WINDOW)
        .connect()
        .await?;
    let identity = IdentityServiceClient::new(channel.clone())
        .identify(v1::IdentifyRequest {
            protocol_major: opnsense_proto::PROTOCOL_MAJOR,
        })
        .await?
        .into_inner();
    ensure!(
        identity == *client.identity(),
        "A different worker answered the bounded connection"
    );
    Ok(channel)
}

async fn query(channel: &Channel) -> Result<Streaming<v1::QueryResponse>> {
    Ok(ConfigurationServiceClient::new(channel.clone())
        .query(v1::QueryRequest {
            xpath: "//*".into(),
        })
        .await?
        .into_inner())
}

async fn query_bytes(channel: &Channel) -> Result<usize> {
    let mut response = query(channel).await?;
    let mut bytes = 0;
    while let Some(item) = response.message().await? {
        bytes += item.value.len();
    }
    Ok(bytes)
}

async fn interrupted<T>(mut response: Streaming<T>) -> Result<String> {
    loop {
        match response.message().await {
            Ok(Some(_)) => continue,
            Ok(None) => anyhow::bail!("The response finished before the interruption"),
            Err(error) => return Ok(format!("{:?}", error.code())),
        }
    }
}

async fn configuration_read() -> Result<serde_json::Value> {
    let before = connect().await?;
    let original = read_size()?;
    ensure!(
        original.0 == CONFIG_SIZE,
        "Install the 99,750-byte lab configuration before this case"
    );
    let channel = bounded_channel(&before).await?;
    let mut frames = TransferServiceClient::new(channel)
        .download(v1::DownloadRequest {
            source: Some(v1::download_request::Source::Configuration(true)),
        })
        .await?
        .into_inner();
    ensure!(
        matches!(
            frames.message().await?.and_then(|reply| reply.body),
            Some(Download::TotalBytes(CONFIG_SIZE))
        ),
        "Configuration size changed before the download"
    );
    let Some(Download::Chunk(chunk)) = frames.message().await?.and_then(|reply| reply.body) else {
        anyhow::bail!("Missing first configuration chunk");
    };
    let bytes = chunk.data.len();
    ensure!(
        chunk.offset == 0 && bytes > 0 && bytes as u64 + 2 * u64::from(WINDOW) < CONFIG_SIZE,
        "The remaining configuration must exceed the receive window"
    );
    tokio::task::spawn_blocking(stop_and_restart).await??;
    let status = interrupted(frames).await?;
    let after = connect().await?;
    ensure!(
        after.identity().process_id != before.identity().process_id
            && after.identity().executable_sha256 == before.identity().executable_sha256,
        "The service did not restart the expected executable"
    );
    ensure!(
        read_size()? == original,
        "The configuration changed during the interrupted read"
    );
    Ok(
        json!({"configuration_bytes": CONFIG_SIZE, "first_chunk_bytes": bytes,
        "window_bytes": WINDOW, "interruption_status": status,
        "prior_worker": before.identity().process_id, "next_worker": after.identity().process_id,
        "unchanged_configuration": true}),
    )
}

async fn concurrent_reads(cancel: bool) -> Result<serde_json::Value> {
    let identity = connect().await?;
    let original = read_size()?;
    let channel = bounded_channel(&identity).await?;
    let expected = query_bytes(&channel).await?;
    let command = v1::ExecuteRequest {
        body: Some(v1::execute_request::Body::Command(v1::Command {
            program: "/bin/sleep".into(),
            args: vec!["43".into()],
            timeout_ms: 60_000,
            ..Default::default()
        })),
    };
    let mut command_stream = identity
        .commands()
        .execute(tokio_stream::iter([command]))
        .await?
        .into_inner();
    let mut pending = query(&channel).await?;
    let first = pending
        .message()
        .await?
        .context("Missing the first XPath response")?
        .value
        .len();
    // Bound both the decoder's partial frame and the sender's remaining credit.
    ensure!(
        first > 0 && first + 2 * (WINDOW as usize) < expected,
        "The remaining XPath response must exceed the receive window"
    );
    let source = v1::download_request::Source::File("/tmp/oss162-validation/256.bin".to_owned());
    let mut stalled = identity
        .transfers()
        .download(v1::DownloadRequest {
            source: Some(source),
        })
        .await?
        .into_inner();
    ensure!(
        matches!(
            stalled.message().await?.and_then(|item| item.body),
            Some(Download::TotalBytes(268435456))
        ),
        "Unexpected size for the 256 MiB download"
    );
    let Some(Download::Chunk(chunk)) = stalled.message().await?.and_then(|item| item.body) else {
        anyhow::bail!("Expected bytes from the large download");
    };
    ensure!(
        chunk.offset == 0 && !chunk.data.is_empty(),
        "Invalid first download chunk"
    );

    let destination = format!("/tmp/oss162-streams-{}", std::process::id());
    let mut transfer = start(
        &identity,
        v1::Upload {
            target: Some(v1::upload::Target::File(destination.clone())),
            total_bytes: SIZE as u64,
            mode: 0o600,
            ..Default::default()
        },
    )
    .await?;
    let data = vec![42; SIZE];
    transfer.send(&data, SIZE / 2).await?;
    let worker = identity.identity().process_id;
    let pid = guest(&["/usr/bin/pgrep", "-x", "sleep"])?;
    let pid: u32 = pid.trim().parse().context("Expected one long command")?;
    let command_line = guest(&["/bin/ps", "-o", "command=", "-p", &pid.to_string()])?;
    ensure!(
        command_line.contains("sleep 43"),
        "The long command ended early"
    );
    let (next, read) = tokio::join!(connect(), tokio::task::spawn_blocking(read_size));
    ensure!(
        next?.identity() == identity.identity(),
        "Concurrent identity failed"
    );
    ensure!(read?? == original, "Concurrent configuration read changed");
    let id = transfer.progress.transfer_id.clone();
    let query_outcome = if cancel {
        let response = identity
            .transfers()
            .cancel(v1::CancelRequest {
                transfer_id: id.clone(),
            })
            .await?;
        ensure!(
            response.into_inner().removed,
            "The transfer stayed active after cancellation"
        );
        drop(command_stream);
        drop(pending);
        ensure!(
            query_bytes(&channel).await? == expected,
            "The connection did not serve the full query after cancellation"
        );
        "client_cancelled".to_owned()
    } else {
        tokio::task::spawn_blocking(stop_and_restart).await??;
        let status = command_stream.message().await;
        ensure!(
            !matches!(status, Ok(Some(_))),
            "The command completed before interruption"
        );
        interrupted(pending).await?
    };
    drop(stalled);
    drop(transfer);
    let next = connect().await?;
    let after = next.identity().process_id;
    ensure!(
        (worker == after) == cancel,
        "Unexpected daemon PID after the trial"
    );
    ensure!(
        next.identity().executable_sha256 == identity.identity().executable_sha256,
        "Selected executable changed"
    );
    let processes = guest(&["/bin/ps", "-ax", "-o", "pid="])?;
    ensure!(
        !processes
            .split_whitespace()
            .any(|id| id.parse::<u32>() == Ok(pid)),
        "The long command survived interruption"
    );
    let stage = stage_path(&destination, &id)?;
    guest(&["/bin/test", "!", "-e", &stage])?;
    ensure!(
        read_size()? == original,
        "Configuration changed after the interruption"
    );
    Ok(
        json!({"cancel":cancel,"prior_worker":worker,"next_worker":after,
        "unread_download_bytes":268435456 - chunk.data.len(), "upload_bytes":SIZE/2,
        "query_total_bytes":expected, "query_first_bytes":first, "window_bytes":WINDOW,
        "query_outcome":query_outcome,"configuration_bytes":original.0,"unchanged_configuration":true}),
    )
}

async fn versions() -> Result<serde_json::Value> {
    use tokio::task::JoinSet;

    let before = connect().await?;
    let worker = before.identity().process_id;
    ensure!(
        super::worker()? == worker,
        "The worker PID does not match the live identity"
    );
    guest(&["/bin/kill", "-STOP", &worker.to_string()])?;
    let mut requests = JoinSet::new();
    let (ready, mut started) = mpsc::channel(50);
    for _ in 0..50 {
        let ready = ready.clone();
        requests.spawn(async move {
            let mut request = std::pin::pin!(connect());
            let mut notified = false;
            std::future::poll_fn(|context| {
                let result = request.as_mut().poll(context);
                if !notified {
                    notified = true;
                    let _ = ready.try_send(result.is_pending());
                }
                result
            })
            .await
        });
    }
    drop(ready);
    let mut pending = 0;
    for _ in 0..50 {
        if started.recv().await == Some(true) {
            pending += 1;
        }
    }
    let service = tokio::task::spawn_blocking(stop_and_restart);
    let mut success = 0;
    let mut failed = 0;
    let mut old = 0;
    while let Some(outcome) = requests.join_next().await {
        match outcome? {
            Ok(client) if client.identity().process_id == worker => old += 1,
            Ok(client) => {
                ensure!(
                    client.identity().executable_sha256 == before.identity().executable_sha256,
                    "Wrong identity after restart"
                );
                success += 1;
            }
            Err(_) => failed += 1,
        }
    }
    service.await??;
    let new = connect().await?;
    ensure!(
        new.identity().process_id != worker && old == 0,
        "Old worker answered despite SIGSTOP"
    );
    ensure!(
        pending == 50 && success + failed == 50,
        "Expected 50 concurrent requests"
    );
    Ok(
        json!({"pending":pending,"new_identity":success,"interrupted":failed,"prior_worker":worker,"next_worker":new.identity().process_id}),
    )
}

pub fn streams(dir: &Path, case: &str) -> Result<()> {
    let _lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        match case {
            "cancel" => timeout(Duration::from_secs(90), concurrent_reads(true)).await?,
            "stop" => timeout(Duration::from_secs(90), concurrent_reads(false)).await?,
            "config" => timeout(Duration::from_secs(90), configuration_read()).await?,
            "versions" => versions().await,
            _ => anyhow::bail!("Choose cancel, stop, config or versions"),
        }
    })?;
    fs::write(dir.join("result.json"), serde_json::to_vec_pretty(&result)?)?;
    println!("{result}");
    Ok(())
}
