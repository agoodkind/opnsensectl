use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use opnsense_core::transfer::CHUNK_SIZE;
use opnsense_core::transfer::Download;
use opnsense_core::transfer::Receipt;
use opnsense_core::transfer::Verifier;
use opnsense_core::transfer::Watchdog;
use opnsense_proto::Client;
use opnsense_proto::v1;
use sha2::Digest;
use sha2::Sha256;
use std::fs::File;
use std::io;
use std::io::Seek;
use std::io::SeekFrom;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use v1::download_response::Body as Frame;
use v1::upload_request::Body as Input;
use v1::upload_response::Body as Output;

fn source(path: &Path) -> Result<(File, v1::Receipt, u32)> {
    let mut file = File::open(path).with_context(|| format!("Open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Specify a regular file");
    let mut hash = Sha256::new();
    let total_bytes = io::copy(&mut file, &mut hash)?;
    Ok((
        file,
        v1::Receipt {
            total_bytes,
            sha256: format!("{:x}", hash.finalize()),
        },
        meta.permissions().mode() & 0o777,
    ))
}

pub async fn upload(
    client: &Client,
    path: &Path,
    target: v1::upload::Target,
    resume_id: Option<String>,
    limit: Duration,
) -> Result<v1::Completion> {
    let path = path.to_owned();
    let (mut file, expected, mode) = tokio::task::spawn_blocking(move || source(&path)).await??;
    let mut watch = Watchdog::new(limit)?;
    let header = v1::Upload {
        target: Some(target),
        total_bytes: expected.total_bytes,
        sha256: expected.sha256.clone(),
        mode,
        resume_id: resume_id.clone(),
    };
    let (sender, receiver) = mpsc::channel(8);
    sender
        .send(v1::UploadRequest {
            body: Some(Input::Start(header)),
        })
        .await?;
    let mut responses = watch
        .wait(client.transfers().upload(ReceiverStream::new(receiver)))
        .await??
        .into_inner();
    let initial = watch
        .wait(responses.message())
        .await??
        .context("Missing initial upload offset")?;
    let Some(Output::Progress(start)) = initial.body else {
        bail!("Expected an upload offset")
    };
    ensure!(
        !start.transfer_id.is_empty()
            && start.total_bytes == expected.total_bytes
            && start.received_offset == start.committed_offset
            && start.committed_offset <= expected.total_bytes
            && resume_id
                .as_ref()
                .map_or(start.committed_offset == 0, |id| id == &start.transfer_id),
        "Guest returned inconsistent resume information"
    );
    eprintln!(
        "transfer_id={} committed_offset={}",
        start.transfer_id, start.committed_offset
    );
    file.seek(SeekFrom::Start(start.committed_offset))?;
    let mut file = tokio::fs::File::from_std(file);
    let transmit = async {
        let mut buffer = vec![0; CHUNK_SIZE];
        let mut offset = start.committed_offset;
        loop {
            let size = file.read(&mut buffer).await?;
            if size == 0 {
                break;
            }
            let chunk = v1::Chunk {
                offset,
                data: buffer[..size].to_vec(),
            };
            sender
                .send(v1::UploadRequest {
                    body: Some(Input::Chunk(chunk)),
                })
                .await
                .context("Guest closed the upload")?;
            offset += size as u64;
        }
        ensure!(offset == expected.total_bytes, "Upload source changed size");
        sender
            .send(v1::UploadRequest {
                body: Some(Input::Finish(expected.clone())),
            })
            .await
            .context("Guest closed before the receipt")?;
        drop(sender);
        Ok::<_, anyhow::Error>(())
    };
    let receive = async {
        let mut offset = start.committed_offset;
        let mut committed = offset;
        let mut complete = None;
        while let Some(message) = watch.wait(responses.message()).await?? {
            ensure!(
                complete.is_none(),
                "Unexpected data after upload completion"
            );
            match message.body.context("Empty upload response")? {
                Output::Progress(status) => {
                    ensure!(
                        status.transfer_id == start.transfer_id
                            && status.total_bytes == expected.total_bytes
                            && status.received_offset > offset
                            && status.received_offset <= expected.total_bytes
                            && status.committed_offset >= committed
                            && status.committed_offset <= status.received_offset,
                        "Guest reported invalid upload progress"
                    );
                    offset = status.received_offset;
                    committed = status.committed_offset;
                    watch.progress()?;
                }
                Output::Complete(value) => {
                    ensure!(
                        value.receipt.as_ref() == Some(&expected),
                        "Guest reported a different upload size or digest"
                    );
                    complete = Some(value);
                }
            }
        }
        complete.context("Upload ended without confirmation")
    };
    let (_, result) = tokio::try_join!(transmit, receive)?;
    Ok(result)
}

pub async fn download(
    client: &Client,
    source: v1::download_request::Source,
    destination: Option<&Path>,
    limit: Duration,
) -> Result<Receipt> {
    let mut watch = Watchdog::new(limit)?;
    let mut responses = watch
        .wait(client.transfers().download(v1::DownloadRequest {
            source: Some(source),
        }))
        .await??
        .into_inner();
    let first = watch
        .wait(responses.message())
        .await??
        .context("Missing download size")?;
    let Some(Frame::TotalBytes(total)) = first.body else {
        bail!("Expected a download size")
    };
    let mut verifier = Verifier::new(Some(total));
    let mut download = destination
        .map(|path| Download::new(&std::path::absolute(path)?, 0o600, Some(total)))
        .transpose()?;
    while let Some(message) = watch.wait(responses.message()).await?? {
        match message.body.context("Empty download response")? {
            Frame::Chunk(chunk) => {
                ensure!(
                    !chunk.data.is_empty() && chunk.data.len() <= CHUNK_SIZE,
                    "Invalid download chunk"
                );
                if let Some(writer) = &mut download {
                    writer.write_chunk(chunk.offset, &chunk.data)?;
                } else {
                    verifier.write_chunk(chunk.offset, &chunk.data)?;
                }
                watch.progress()?;
            }
            Frame::Finish(message) => {
                let receipt = Receipt {
                    total_bytes: message.total_bytes,
                    sha256_hex: message.sha256,
                };
                if let Some(writer) = &mut download {
                    writer.terminal(0, "", receipt)?;
                } else {
                    verifier.terminal(0, "", receipt)?;
                }
            }
            Frame::TotalBytes(_) => bail!("Duplicate download size"),
        }
    }
    if let Some(download) = download {
        Ok(download.finish()?)
    } else {
        Ok(verifier.finish()?)
    }
}
