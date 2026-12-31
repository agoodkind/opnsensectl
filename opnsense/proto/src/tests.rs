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

struct Restarting(std::sync::atomic::AtomicBool);
#[tonic::async_trait]
impl IdentityService for Restarting {
    async fn identify(
        &self,
        request: Request<IdentifyRequest>,
    ) -> Result<Response<IdentifyResponse>, Status> {
        if self.0.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return Err(Status::unavailable("Guest is restarting"));
        }
        Peer(PROTOCOL_MAJOR).identify(request).await
    }
}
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

#[tokio::test(start_paused = true)]
async fn reconnect_during_identification_without_replaying_a_command() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("daemon");
    let listener = UnixListener::bind(&path)?;
    let server = tokio::spawn(async move {
        let (mut old, _) = listener.accept().await?;
        // Disconnect after receiving the HTTP/2 connection preface.
        tokio::io::AsyncReadExt::read_exact(&mut old, &mut [0; 24]).await?;
        drop(old);
        Server::builder()
            .add_service(IdentityServiceServer::new(Restarting(true.into())))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await?;
        Ok::<_, anyhow::Error>(())
    });
    let client = Client::connect(&path, Duration::from_secs(10)).await?;
    assert_eq!(client.identity().process_id, 42);
    server.abort();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn retry_when_the_peer_closes_during_the_identity_response_body() -> Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("daemon");
    let listener = UnixListener::bind(&path)?;
    let task = tokio::spawn(async move {
        {
            let (socket, _) = listener.accept().await?;
            let mut peer = h2::server::handshake(socket).await?;
            let (request, mut reply) =
                peer.accept().await.context("Missing identity request")??;
            assert!(request.uri().path().ends_with("/Identify"));
            let headers = tonic::codegen::http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())?;
            let _body = reply.send_response(headers, false)?;
            // Drive HTTP/2 until the client consumes the headers, then disconnect before the body.
            let mut probe = peer.ping_pong().context("Missing ping handle")?;
            tokio::select! {
                result = probe.ping(h2::Ping::opaque()) => { result?; }
                result = std::future::poll_fn(|cx| peer.poll_closed(cx)) => {
                    anyhow::bail!("The connection closed before the probe. {result:?}")
                }
            }
        }
        Server::builder()
            .add_service(IdentityServiceServer::new(Peer(PROTOCOL_MAJOR)))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await?;
        Ok::<_, anyhow::Error>(())
    });
    let result = Client::connect(&path, Duration::from_secs(5)).await;
    task.abort();
    assert_eq!(result?.identity().process_id, 42);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancelling_backoff_does_not_start_another_identification() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    let calls = Arc::new(AtomicUsize::new(0));
    let other = calls.clone();
    let (ready, mut started) = tokio::sync::mpsc::channel(1);
    let attempt = tokio::spawn(async move {
        identify_before::<(), _>(
            Duration::from_secs(5),
            |_| {},
            || async {
                other.fetch_add(1, Ordering::Relaxed);
                ready.send(()).await?;
                Err(Status::unavailable("restarting").into())
            },
        )
        .await
    });
    started.recv().await.unwrap();
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn permanent_failure_is_immediate_and_temporary_failure_cannot_extend_the_deadline() {
    for code in [
        Code::FailedPrecondition,
        Code::Unknown,
        Code::PermissionDenied,
        Code::Cancelled,
        Code::Unavailable,
    ] {
        let start = Instant::now();
        let mut attempts = 0;
        let result = identify_before::<(), _>(
            Duration::from_secs(1),
            |_| {},
            || {
                attempts += 1;
                std::future::ready(Err(Status::new(code, "failed").into()))
            },
        )
        .await;
        assert!(result.is_err());
        assert!(start.elapsed() <= Duration::from_secs(1));
        assert_eq!(attempts > 1, code == Code::Unavailable);
    }
}

#[tokio::test]
async fn only_transport_cancellation_is_retryable() -> Result<()> {
    let directory = tempdir()?;
    let missing = directory.path().join("offline");
    let endpoint = Endpoint::from_shared(format!("unix://{}", missing.display()))?;
    let transport = endpoint
        .connect()
        .await
        .err()
        .context("The absent socket unexpectedly accepted a connection")?;
    let mut cancelled = Status::cancelled("Connection closed");
    cancelled.set_source(std::sync::Arc::new(transport));
    assert!(disconnected(&cancelled.into()));
    assert!(!disconnected(
        &Status::cancelled("Application cancelled").into()
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_offline_bridge_can_close_identity_connections_until_the_serial_link_returns()
-> Result<()> {
    let directory = tempdir()?;
    let socket = directory.path().join("bridge");
    let listener = UnixListener::bind(&socket)?;
    let task = tokio::spawn(async move {
        for _ in 0..3 {
            let (peer, _) = listener.accept().await?;
            drop(peer);
        }
        Server::builder()
            .add_service(IdentityServiceServer::new(Peer(PROTOCOL_MAJOR)))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await?;
        Ok::<_, anyhow::Error>(())
    });
    let result = Client::connect(&socket, Duration::from_secs(2)).await;
    task.abort();
    assert_eq!(result?.identity().version, "different.release");
    Ok(())
}

#[tokio::test]
async fn an_incomplete_handshake_cannot_block_a_later_client() -> Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("waiting");
    let listener = UnixListener::bind(&path)?;
    let waiting_path = path.clone();
    let waiting =
        tokio::spawn(async move { Client::connect(&waiting_path, Duration::from_secs(10)).await });
    let (held, _) = listener.accept().await?;
    let task = tokio::spawn(
        Server::builder()
            .add_service(IdentityServiceServer::new(Peer(PROTOCOL_MAJOR)))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let second = Client::connect(&path, Duration::from_secs(5)).await?;
    assert_eq!(second.identity().process_id, 42);
    assert!(!waiting.is_finished());
    waiting.abort();
    assert!(waiting.await.is_err_and(|error| error.is_cancelled()));
    drop(held);
    task.abort();
    Ok(())
}
