mod command;
mod configuration;
mod deployment;
mod transfer;

use crate::config::Config;
use anyhow::Context;
use anyhow::Result;
use futures::Stream;
use futures::stream;
use opnsense_core::command::LocalExecutor;
use opnsense_core::configuration::ConfigStore;
use opnsense_core::deployment::Releases;
use opnsense_core::deployment::file_digest;
use opnsense_core::transfer::CHECKPOINT_BYTES;
use opnsense_core::transfer::GC_AGE;
use opnsense_core::transfer::PathPolicy;
use opnsense_core::transfer::TransferManager;
use opnsense_proto::PROTOCOL_MAJOR;
use opnsense_proto::v1::IdentifyResponse;
use opnsense_proto::v1::command_service_server::CommandServiceServer;
use opnsense_proto::v1::configuration_service_server::ConfigurationServiceServer;
use opnsense_proto::v1::deployment_service_server::DeploymentServiceServer;
use opnsense_proto::v1::identity_service_server::IdentityServiceServer;
use opnsense_proto::v1::transfer_service_server::TransferServiceServer;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tonic::Status;
use tonic::transport::Server;
use transport_local::Listener;

type ReplyStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

fn io_status(error: io::Error) -> Status {
    match error.kind() {
        io::ErrorKind::InvalidInput => Status::invalid_argument(error.to_string()),
        io::ErrorKind::InvalidData => Status::data_loss(error.to_string()),
        io::ErrorKind::PermissionDenied => Status::permission_denied(error.to_string()),
        io::ErrorKind::NotFound => Status::not_found(error.to_string()),
        io::ErrorKind::TimedOut => Status::deadline_exceeded(error.to_string()),
        io::ErrorKind::Interrupted => Status::cancelled(error.to_string()),
        io::ErrorKind::WouldBlock => Status::aborted(error.to_string()),
        _ => Status::internal(error.to_string()),
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, Status> {
    spawn_blocking(operation)
        .await
        .map_err(|error| Status::internal(format!("Worker task failed. {error}")))?
        .map_err(|error| {
            let message = format!("{error:#}");
            if let Some(io) = error.downcast_ref::<io::Error>() {
                io_status(io::Error::new(io.kind(), message))
            } else {
                Status::failed_precondition(message)
            }
        })
}

#[derive(Clone)]
pub struct Daemon {
    identity: IdentifyResponse,
    config: Arc<Config>,
    releases: Releases,
    configuration: ConfigStore,
    transfers: TransferManager,
    executor: LocalExecutor,
    shutdown: CancellationToken,
}

impl Daemon {
    #[cfg(target_os = "freebsd")]
    pub fn with_executor(mut self, executor: LocalExecutor) -> Self {
        self.executor = executor;
        self
    }

    pub fn new(config: Config, shutdown: CancellationToken) -> Result<Self> {
        config.validate()?;
        let releases = config.releases()?;
        let identity = IdentifyResponse {
            protocol_major: PROTOCOL_MAJOR,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            executable_sha256: file_digest(&std::env::current_exe()?)?,
            process_id: std::process::id(),
        };
        Ok(Self {
            identity,
            configuration: ConfigStore::new(
                config.configuration.clone(),
                config.backup_dir.clone(),
            )?,
            transfers: TransferManager::new(
                PathPolicy::new(config.read_roots.clone(), config.write_roots.clone()),
                config.transfer_dir.clone(),
                GC_AGE,
                CHECKPOINT_BYTES,
            )?,
            config: Arc::new(config),
            releases,
            executor: LocalExecutor::default(),
            shutdown,
        })
    }

    pub async fn serve(self, listener: Listener) -> Result<()> {
        let incoming = stream::try_unfold(listener, |listener| async move {
            let socket = listener.accept().await?;
            Ok::<_, io::Error>(Some((socket, listener)))
        });
        let shutdown = self.shutdown.clone();
        let executor = self.executor.clone();
        let limit = self.config.shutdown_limit();
        let router = Server::builder()
            .max_concurrent_streams(64)
            .add_service(IdentityServiceServer::new(self.clone()))
            .add_service(CommandServiceServer::new(self.clone()))
            .add_service(TransferServiceServer::new(self.clone()))
            .add_service(ConfigurationServiceServer::new(self.clone()))
            .add_service(DeploymentServiceServer::new(self));
        let serving = router.serve_with_incoming_shutdown(incoming, shutdown.cancelled());
        tokio::pin!(serving);
        tokio::select! {
            result = &mut serving => {
                timeout(limit, executor.shutdown()).await.context("Timed out stopping command processes")?;
                result.context("Serve management requests")
            },
            _ = shutdown.cancelled() => {
                timeout(limit, async {
                    let (result, ()) = tokio::join!(serving,executor.shutdown());
                    result
                }).await.context("Timed out shutting down management requests")??;
                Ok(())
            }
        }
    }
}
