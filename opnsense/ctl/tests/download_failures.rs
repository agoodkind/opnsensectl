use anyhow::Result;
use opnsense_proto::PROTOCOL_MAJOR;
use opnsense_proto::v1::*;
use std::fs;
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::Server;

struct Guest;

#[tonic::async_trait]
impl identity_service_server::IdentityService for Guest {
    async fn identify(
        &self,
        _: Request<IdentifyRequest>,
    ) -> Result<Response<IdentifyResponse>, Status> {
        Ok(Response::new(IdentifyResponse {
            protocol_major: PROTOCOL_MAJOR,
            version: "test".to_owned(),
            executable_sha256: "ab".repeat(32),
            process_id: 42,
        }))
    }
}

#[tonic::async_trait]
impl transfer_service_server::TransferService for Guest {
    type DownloadStream = tokio_stream::Iter<std::vec::IntoIter<Result<DownloadResponse, Status>>>;
    type UploadStream = tokio_stream::Empty<Result<UploadResponse, Status>>;

    async fn download(
        &self,
        request: Request<DownloadRequest>,
    ) -> Result<Response<Self::DownloadStream>, Status> {
        use download_response::Body;
        let Some(download_request::Source::File(path)) = request.into_inner().source else {
            return Err(Status::invalid_argument("Expected a file download"));
        };
        let frame = |body| Ok(DownloadResponse { body: Some(body) });
        let mut replies = vec![
            frame(Body::TotalBytes(8)),
            frame(Body::Chunk(Chunk {
                offset: 0,
                data: b"abcd".to_vec(),
            })),
        ];
        if path == "/interrupted" {
            replies.push(Err(Status::data_loss("Guest interrupted the download")));
        } else if matches!(path.as_str(), "/bad-digest" | "/missing-receipt") {
            replies.push(frame(Body::Chunk(Chunk {
                offset: 4,
                data: b"efgh".to_vec(),
            })));
            if path == "/bad-digest" {
                replies.push(frame(Body::Finish(Receipt {
                    total_bytes: 8,
                    sha256: "00".repeat(32),
                })));
            }
        } else {
            return Err(Status::not_found("Unknown test source"));
        }
        Ok(Response::new(tokio_stream::iter(replies)))
    }

    async fn upload(
        &self,
        _: Request<Streaming<UploadRequest>>,
    ) -> Result<Response<Self::UploadStream>, Status> {
        unreachable!()
    }

    async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        unreachable!()
    }

    async fn cancel(&self, _: Request<CancelRequest>) -> Result<Response<CancelResponse>, Status> {
        unreachable!()
    }
}

#[tokio::test]
async fn d15_d16_d17_failed_file_pulls_exit_nonzero_and_preserve_the_original() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let socket = root.join("rpc");
    let listener = UnixListener::bind(&socket)?;
    let server = tokio::spawn(
        Server::builder()
            .add_service(identity_service_server::IdentityServiceServer::new(Guest))
            .add_service(transfer_service_server::TransferServiceServer::new(Guest))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let config = root.join("client.toml");
    fs::write(
        &config,
        format!(
            "vmid=162\nsocket='{}'\ntimeout_ms=5000\ntransfer_timeout_ms=5000\n",
            socket.display()
        ),
    )?;
    let destination = root.join("destination");
    fs::write(&destination, b"original")?;
    for (path, diagnostic) in [
        ("/missing-receipt", "without a valid final response"),
        ("/bad-digest", "SHA-256 digest does not match"),
        ("/interrupted", "Guest interrupted the download"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_opnsensectl"))
            .env("OPNSENSECTL_CONFIG", &config)
            .args(["file", "pull", path])
            .arg(&destination)
            .output()
            .await?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(output.status.code(), Some(1), "{path}: {stderr}");
        assert!(stderr.contains(diagnostic), "{path}: {stderr}");
        assert_eq!(fs::read(&destination)?, b"original", "{path}");
    }
    server.abort();
    Ok(())
}
