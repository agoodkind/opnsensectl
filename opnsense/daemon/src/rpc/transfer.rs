use super::Daemon;
use super::ReplyStream;
use super::blocking;
use super::io_status;
use crate::config::Config;
use async_stream::try_stream;
use opnsense_core::transfer::CHUNK_SIZE;
use opnsense_core::transfer::FinishStep;
use opnsense_core::transfer::TransferStatus;
use opnsense_core::transfer::UploadSpec;
use opnsense_core::transfer::Watchdog;
use opnsense_proto::v1::CancelRequest;
use opnsense_proto::v1::CancelResponse;
use opnsense_proto::v1::Chunk;
use opnsense_proto::v1::Completion;
use opnsense_proto::v1::DownloadRequest;
use opnsense_proto::v1::DownloadResponse;
use opnsense_proto::v1::Progress;
use opnsense_proto::v1::Receipt;
use opnsense_proto::v1::StatusRequest;
use opnsense_proto::v1::StatusResponse;
use opnsense_proto::v1::Upload;
use opnsense_proto::v1::UploadRequest;
use opnsense_proto::v1::UploadResponse;
use opnsense_proto::v1::download_request::Source;
use opnsense_proto::v1::download_response::Body as DownloadBody;
use opnsense_proto::v1::transfer_service_server::TransferService;
use opnsense_proto::v1::upload::Target;
use opnsense_proto::v1::upload_request::Body as Input;
use opnsense_proto::v1::upload_response::Body as Output;
use sha2::Digest;
use sha2::Sha256;
use std::path::PathBuf;
use tokio::io::AsyncReadExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

fn progress(status: TransferStatus) -> Progress {
    Progress {
        transfer_id: status.transfer_id,
        received_offset: status.received_offset,
        committed_offset: status.committed_offset,
        total_bytes: status.total_bytes,
    }
}

fn specification(config: &Config, header: Upload) -> Result<UploadSpec, Status> {
    let (path, finish, label, mode) = match header.target {
        Some(Target::File(path)) => {
            let path = PathBuf::from(path);
            if path == config.configuration
                || path == config.executable
                || path == config.executable.with_added_extension("staged")
                || path.starts_with(&config.releases_dir)
                || path.starts_with(&config.state_dir)
                || path.starts_with(&config.backup_dir)
            {
                return Err(Status::permission_denied(
                    "Use the configuration or deployment operation for managed files",
                ));
            }
            (path, FinishStep::Replace, String::new(), header.mode)
        }
        Some(Target::ConfigurationLabel(label)) => (
            config.configuration.clone(),
            FinishStep::SnapshotThenReplace,
            label,
            0o600,
        ),
        Some(Target::ExecutableVersion(version)) if !version.is_empty() => {
            (config.executable.clone(), FinishStep::Stage, version, 0o500)
        }
        _ => return Err(Status::invalid_argument("Specify an upload destination")),
    };
    Ok(UploadSpec {
        path,
        finish,
        label,
        mode,
        total_bytes: header.total_bytes,
        sha256_hex: (!header.sha256.is_empty()).then_some(header.sha256),
    })
}

async fn next(
    input: &mut Streaming<UploadRequest>,
    watchdog: &Watchdog,
) -> Result<Option<UploadRequest>, Status> {
    watchdog.wait(input.message()).await.map_err(io_status)?
}

#[tonic::async_trait]
impl TransferService for Daemon {
    type UploadStream = ReplyStream<UploadResponse>;
    type DownloadStream = ReplyStream<DownloadResponse>;

    async fn upload(
        &self,
        request: Request<Streaming<UploadRequest>>,
    ) -> Result<Response<Self::UploadStream>, Status> {
        let mut input = request.into_inner();
        let mut watchdog = Watchdog::new(self.config.stall_limit()).map_err(io_status)?;
        let Some(Input::Start(mut header)) = next(&mut input, &watchdog)
            .await?
            .and_then(|message| message.body)
        else {
            return Err(Status::invalid_argument(
                "Start the upload with its destination and size",
            ));
        };
        let resume = header.resume_id.take();
        let spec = specification(&self.config, header)?;
        let configuration =
            (spec.finish == FinishStep::SnapshotThenReplace).then(|| self.configuration.clone());
        let manager = self.transfers.clone();
        let cancel = self.shutdown.child_token();
        let mut upload = blocking(move || Ok(manager.start(spec, resume.as_deref())?)).await?;
        let output = try_stream! {
            let _guard = cancel.clone().drop_guard();
            yield UploadResponse { body:Some(Output::Progress(progress(upload.status()))) };
            let (upload, receipt) = loop {
                let message = match next(&mut input,&watchdog).await {
                    Ok(Some(message)) => message,
                    end => {
                        blocking(move || Ok(upload.checkpoint()?)).await?;
                        break Err(end.err().unwrap_or_else(|| Status::data_loss("Upload ended before its receipt")));
                    }
                };
                match message.body {
                    Some(Input::Chunk(chunk)) if !chunk.data.is_empty() && chunk.data.len() <= CHUNK_SIZE => {
                        let (current,status) = blocking(move || {
                            let status = upload.write_chunk(chunk.offset, &chunk.data)?;
                            Ok((upload,status))
                        }).await?;
                        upload = current;
                        watchdog.progress().map_err(io_status)?;
                        yield UploadResponse { body:Some(Output::Progress(progress(status))) };
                    }
                    Some(Input::Finish(receipt)) => break Ok((upload, receipt)),
                    _ => Err(Status::invalid_argument("Expected a nonempty upload chunk or a receipt"))?,
                }
            }?;
            if receipt.total_bytes != upload.status().total_bytes || next(&mut input,&watchdog).await?.is_some() {
                Err(Status::data_loss("End the upload with one receipt for the declared size"))?;
            }
            let result = blocking(move || {
                if let Some(store) = configuration {
                    upload.finish_configuration(&receipt.sha256,&store,||cancel.is_cancelled())
                } else {
                    Ok(upload.finish(&receipt.sha256)?)
                }
            }).await?;
            let receipt = Receipt{total_bytes:result.receipt.total_bytes,sha256:result.receipt.sha256_hex};
            let complete = Completion {
                receipt:Some(receipt),
                backup_path:result.backup_path.map(|p|p.display().to_string()),
                staged_path:result.staged_path.map(|p|p.display().to_string()),
            };
            yield UploadResponse { body:Some(Output::Complete(complete)) };
        };
        Ok(Response::new(Box::pin(output)))
    }

    async fn download(
        &self,
        request: Request<DownloadRequest>,
    ) -> Result<Response<Self::DownloadStream>, Status> {
        let path = match request.into_inner().source {
            Some(Source::File(path)) => PathBuf::from(path),
            Some(Source::Configuration(true)) => self.config.configuration.clone(),
            _ => return Err(Status::invalid_argument("Specify a download source")),
        };
        let manager = self.transfers.clone();
        let (file, size) = blocking(move || {
            let file = manager.open_read(&path)?;
            let size = file.metadata()?.len();
            Ok((file, size))
        })
        .await?;
        let mut file = tokio::fs::File::from_std(file);
        let output = try_stream! {
            yield DownloadResponse {body:Some(DownloadBody::TotalBytes(size))};
            let mut bytes = vec![0;CHUNK_SIZE];
            let mut hash = Sha256::new();
            let mut offset = 0;
            loop {
                let count = file.read(&mut bytes).await.map_err(io_status)?;
                if count == 0 { break; }
                hash.update(&bytes[..count]);
                let chunk = Chunk { offset, data: bytes[..count].to_vec() };
                offset += count as u64;
                yield DownloadResponse {body:Some(DownloadBody::Chunk(chunk))};
            }
            if offset != size {
                Err(Status::data_loss("OPNsense reported a different file size during download"))?;
            }
            let receipt = Receipt {total_bytes:offset,sha256:format!("{:x}",hash.finalize())};
            yield DownloadResponse {body:Some(DownloadBody::Finish(receipt))};
        };
        Ok(Response::new(Box::pin(output)))
    }

    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let manager = self.transfers.clone();
        let status = blocking(move || Ok(manager.status(&request.into_inner().transfer_id)?))
            .await?
            .ok_or_else(|| Status::not_found("Unknown upload"))?;
        Ok(Response::new(StatusResponse {
            path: status.path.display().to_string(),
            progress: Some(progress(status)),
        }))
    }

    async fn cancel(
        &self,
        request: Request<CancelRequest>,
    ) -> Result<Response<CancelResponse>, Status> {
        let manager = self.transfers.clone();
        let removed =
            blocking(move || Ok(manager.cancel(&request.into_inner().transfer_id)?)).await?;
        Ok(Response::new(CancelResponse { removed }))
    }
}
