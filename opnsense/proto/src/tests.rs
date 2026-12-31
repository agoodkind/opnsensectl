use super::*;
use tempfile::tempdir;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::transport::Server;
use v1::identity_service_server::IdentityService;
use v1::identity_service_server::IdentityServiceServer;

struct Peer(u32);
#[tonic::async_trait]
impl IdentityService for Peer {
    async fn identify(
        &self,
        request: Request<IdentifyRequest>,
    ) -> Result<Response<IdentifyResponse>, Status> {
        assert_eq!(request.into_inner().protocol_major, PROTOCOL_MAJOR);
        Ok(Response::new(IdentifyResponse {
            protocol_major: self.0,
            version: "different.release".to_owned(),
            process_id: 42,
            executable_sha256: "aa".repeat(32),
        }))
    }
}

#[tokio::test]
async fn unix_connection_accepts_other_releases_only_on_a_matching_protocol() -> Result<()> {
    let dir = tempdir()?;
    for major in [PROTOCOL_MAJOR, PROTOCOL_MAJOR + 1] {
        let path = dir.path().join(major.to_string());
        let incoming = UnixListenerStream::new(UnixListener::bind(&path)?);
        let task = tokio::spawn(
            Server::builder()
                .add_service(IdentityServiceServer::new(Peer(major)))
                .serve_with_incoming(incoming),
        );
        let result = Client::connect(&path, Duration::from_secs(2)).await;
        task.abort();
        if major == PROTOCOL_MAJOR {
            assert_eq!(result?.identity().version, "different.release");
        } else {
            let error = result
                .err()
                .context("Client accepted an incompatible protocol")?;
            assert!(
                error
                    .to_string()
                    .contains("Incompatible management protocol")
            );
        }
    }
    Ok(())
}
