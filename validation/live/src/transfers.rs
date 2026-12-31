//! Pause uploads at observed offsets on the isolated Rust router.
use crate::process::guest;
use crate::services::Storage;
use crate::setup;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_proto::Client;
use opnsense_proto::v1;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use v1::upload_request::Body as Request;
use v1::upload_response::Body as Reply;

mod lifecycle;
mod streams;
mod verification;

pub use lifecycle::lifecycle;
pub use streams::streams;
pub use verification::verify;

const SOCKET: &str = "/run/transport-host-162/opnsense.sock";
const WAIT: Duration = Duration::from_secs(25);
const CHECKPOINT: usize = 16 * 1024 * 1024;
const CHUNK: usize = 16 * 1024;
const SIZE: usize = 17 * 1024 * 1024;

fn worker() -> Result<u32> {
    let pid = guest(&["/usr/bin/pgrep", "-F", "/var/run/opnsensed.child.pid"])?;
    Ok(pid.trim().parse()?)
}

async fn connect() -> Result<Client> {
    Client::connect(Path::new(SOCKET), WAIT).await
}

struct Upload {
    outgoing: mpsc::Sender<v1::UploadRequest>,
    incoming: tonic::Streaming<v1::UploadResponse>,
    progress: v1::Progress,
}

async fn start(client: &Client, header: v1::Upload) -> Result<Upload> {
    let (outgoing, requests) = mpsc::channel(8);
    outgoing
        .send(v1::UploadRequest {
            body: Some(Request::Start(header)),
        })
        .await?;
    let mut incoming = timeout(
        WAIT,
        client.transfers().upload(ReceiverStream::new(requests)),
    )
    .await??
    .into_inner();
    let Some(Reply::Progress(progress)) = timeout(WAIT, incoming.message())
        .await??
        .and_then(|item| item.body)
    else {
        anyhow::bail!("Missing initial transfer progress");
    };
    Ok(Upload {
        outgoing,
        incoming,
        progress,
    })
}

impl Upload {
    async fn send(&mut self, bytes: &[u8], end: usize) -> Result<()> {
        let offset: usize = self.progress.received_offset.try_into()?;
        ensure!(
            offset < end && end <= bytes.len(),
            "Invalid test upload range"
        );
        let transfer_id = &self.progress.transfer_id;
        let fill = async {
            let mut offset = offset;
            for data in bytes[offset..end].chunks(CHUNK) {
                self.outgoing
                    .send(v1::UploadRequest {
                        body: Some(Request::Chunk(v1::Chunk {
                            offset: offset as u64,
                            data: data.to_vec(),
                        })),
                    })
                    .await?;
                offset += data.len();
            }
            Ok::<_, anyhow::Error>(())
        };
        let acknowledge = async {
            let mut offset = offset as u64;
            while offset < end as u64 {
                let response = self
                    .incoming
                    .message()
                    .await?
                    .context("Upload ended before acknowledgment")?;
                let Some(Reply::Progress(progress)) = response.body else {
                    anyhow::bail!("Expected transfer progress");
                };
                ensure!(
                    progress.transfer_id == *transfer_id
                        && progress.received_offset > offset
                        && progress.received_offset <= end as u64,
                    "Unexpected transfer progress"
                );
                offset = progress.received_offset;
                if offset == end as u64 {
                    return Ok(progress);
                }
            }
            anyhow::bail!("Missing final acknowledgment")
        };
        let (_, progress) = timeout(WAIT, async { tokio::try_join!(fill, acknowledge) }).await??;
        self.progress = progress;
        Ok(())
    }

    async fn finish(self, receipt: v1::Receipt, expect_success: bool) -> Result<()> {
        let Self {
            outgoing,
            mut incoming,
            ..
        } = self;
        outgoing
            .send(v1::UploadRequest {
                body: Some(Request::Finish(receipt.clone())),
            })
            .await?;
        drop(outgoing);
        let response = timeout(WAIT, incoming.message()).await?;
        if expect_success {
            let Some(Reply::Complete(result)) = response?.and_then(|reply| reply.body) else {
                anyhow::bail!("Missing transfer completion");
            };
            ensure!(
                result.receipt == Some(receipt),
                "The guest reported a different receipt"
            );
            ensure!(
                timeout(WAIT, incoming.message()).await??.is_none(),
                "The guest sent a duplicate completion"
            );
        } else {
            let Err(error) = response else {
                anyhow::bail!("The guest accepted a corrupted transfer");
            };
            ensure!(
                error.code() == tonic::Code::DataLoss,
                "Unexpected error: {error}"
            );
        }
        Ok(())
    }
}

fn stage_path(path: &str, id: &str) -> Result<String> {
    ensure!(
        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid transfer ID"
    );
    let path = Path::new(path);
    let parent = path
        .parent()
        .context("Missing transfer directory")?
        .display();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Missing transfer filename")?;
    Ok(format!("{parent}/.{name}.upload.{id}"))
}

async fn interrupted_upload(bytes: &[u8], corrupt: bool) -> Result<serde_json::Value> {
    let client = connect().await?;
    let prior = worker()?;
    let hash = format!("{:x}", Sha256::digest(bytes));
    let destination = format!("/tmp/oss162-resume-{}-{corrupt}", std::process::id());
    let mut header = v1::Upload {
        target: Some(v1::upload::Target::File(destination.clone())),
        total_bytes: bytes.len() as u64,
        sha256: hash.clone(),
        mode: 0o600,
        resume_id: None,
    };
    let mut upload = start(&client, header.clone()).await?;
    let id = upload.progress.transfer_id.clone();
    let stage = stage_path(&destination, &id)?;
    upload.send(bytes, CHECKPOINT + CHUNK).await?;
    ensure!(
        upload.progress.committed_offset == CHECKPOINT as u64,
        "The staged upload did not have an uncommitted suffix"
    );
    let total = guest(&["/usr/bin/stat", "-f", "%z", &stage])?;
    ensure!(
        total.trim().parse::<usize>()? == CHECKPOINT + CHUNK,
        "The uncommitted suffix never reached disk"
    );

    guest(&["/bin/kill", "-KILL", &prior.to_string()])?;
    let disconnected = timeout(WAIT, upload.incoming.message()).await?;
    ensure!(
        !matches!(disconnected, Ok(Some(_))),
        "The old worker still served the upload"
    );
    drop(upload);

    let next = connect().await?;
    let restarted = worker()?;
    ensure!(
        restarted != prior && restarted == next.identity().process_id,
        "The supervisor did not replace the worker"
    );
    header.resume_id = Some(id.clone());
    let mut upload = start(&next, header).await?;
    ensure!(
        upload.progress.committed_offset == CHECKPOINT as u64
            && upload.progress.received_offset == CHECKPOINT as u64,
        "Resume used bytes beyond the saved checkpoint"
    );
    let truncated = guest(&["/usr/bin/stat", "-f", "%z", &stage])?;
    ensure!(
        truncated.trim().parse::<usize>()? == CHECKPOINT,
        "Resume did not truncate the uncommitted suffix"
    );
    upload.send(bytes, bytes.len()).await?;
    if corrupt {
        guest(&[
            "/usr/bin/truncate",
            "-s",
            &(bytes.len() - 1).to_string(),
            &stage,
        ])?;
    }
    upload
        .finish(
            v1::Receipt {
                total_bytes: bytes.len() as u64,
                sha256: hash.clone(),
            },
            !corrupt,
        )
        .await?;
    if corrupt {
        guest(&["/bin/test", "!", "-e", &destination])?;
        guest(&["/bin/test", "!", "-e", &stage])?;
    } else {
        let actual = guest(&["/sbin/sha256", "-q", &destination])?;
        ensure!(actual.trim() == hash, "Published upload digest differs");
        guest(&["/bin/rm", &destination])?;
    }
    let status = next
        .transfers()
        .status(v1::StatusRequest { transfer_id: id })
        .await;
    ensure!(
        matches!(status, Err(error) if error.code() == tonic::Code::NotFound),
        "The guest kept the completed transfer record"
    );
    Ok(
        json!({"committed_bytes": CHECKPOINT, "uncommitted_bytes": CHUNK,
        "candidate_bytes": bytes.len(), "prior_worker": prior, "new_worker": restarted,
        "corruption_injected": corrupt}),
    )
}

pub fn run(dir: &Path) -> Result<()> {
    let _lab = setup::Lab::open(Storage::Protected)?;
    setup::new_dir(dir)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let bytes = (0_u8..=255).cycle().take(SIZE).collect::<Vec<_>>();
        for corrupt in [false, true] {
            let result = interrupted_upload(&bytes, corrupt).await?;
            println!("{result}");
        }
        Ok(())
    })
}
