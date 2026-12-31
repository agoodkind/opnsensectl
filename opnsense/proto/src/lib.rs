//! Provide typed management calls over a local Unix socket.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::error::Error;
use std::io;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout_at;
use tonic::Code;
use tonic::Status;
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use v1::IdentifyRequest;
use v1::IdentifyResponse;
use v1::command_service_client::CommandServiceClient;
use v1::configuration_service_client::ConfigurationServiceClient;
use v1::deployment_service_client::DeploymentServiceClient;
use v1::identity_service_client::IdentityServiceClient;
use v1::transfer_service_client::TransferServiceClient;

pub mod v1 {
    tonic::include_proto!("opnsense.v1");
}

pub const PROTOCOL_MAJOR: u32 = 1;

#[derive(Clone)]
pub struct Client {
    channel: Channel,
    identity: IdentifyResponse,
}

fn disconnected(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(status) = cause.downcast_ref::<Status>() {
            return status.code() == Code::Unavailable
                || (status.code() == Code::Cancelled
                    && status
                        .source()
                        .is_some_and(<dyn Error>::is::<tonic::transport::Error>));
        }
        // h2 stores body read errors internally without exposing them through Error::source.
        let transport = cause.downcast_ref::<io::Error>().or_else(|| {
            cause
                .downcast_ref::<h2::Error>()
                .and_then(h2::Error::get_io)
        });
        transport.is_some_and(|io| {
            matches!(
                io.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::UnexpectedEof
            )
        })
    })
}

async fn identify_before<T, F: Future<Output = Result<T>>>(
    deadline: Duration,
    mut on_retry: impl FnMut(Duration),
    mut identify: impl FnMut() -> F,
) -> Result<T> {
    let end = Instant::now()
        .checked_add(deadline)
        .context("Invalid connection deadline")?;
    let mut delay = Duration::from_millis(25);
    loop {
        match timeout_at(end, identify())
            .await
            .context("Timed out identifying opnsensed")?
        {
            Err(error) if disconnected(&error) => {
                if Instant::now() + delay >= end {
                    return Err(
                        error.context("Cannot identify opnsensed before the connection deadline")
                    );
                }
                let wait = sleep(delay);
                on_retry(delay);
                wait.await;
                delay = (delay * 2).min(Duration::from_millis(250));
            }
            outcome => return outcome,
        }
    }
}

impl Client {
    /// Check protocol compatibility on a new connection. Release versions may differ.
    pub async fn connect(socket: &Path, deadline: Duration) -> Result<Self> {
        Self::connect_with_retry_observer(socket, deadline, |_| {}).await
    }

    /// Report the delay when a transient identity failure schedules a retry.
    pub async fn connect_with_retry_observer(
        socket: &Path,
        deadline: Duration,
        on_retry: impl FnMut(Duration),
    ) -> Result<Self> {
        ensure!(
            socket.is_absolute() && socket.file_name().is_some(),
            "Set an absolute management socket path"
        );
        ensure!(!deadline.is_zero(), "Set a positive connection timeout");
        let path = socket
            .to_str()
            .context("Use a UTF-8 management socket path")?;
        let endpoint = Endpoint::from_shared(format!("unix://{path}"))?.connect_timeout(deadline);
        // Only retry the read-only identity call. A router operation may already have taken effect.
        identify_before(deadline, on_retry, || async {
            let channel = endpoint
                .connect()
                .await
                .with_context(|| format!("Connect to {path}"))?;
            let identity = IdentityServiceClient::new(channel.clone())
                .identify(IdentifyRequest {
                    protocol_major: PROTOCOL_MAJOR,
                })
                .await
                .context("Identify the OPNsense daemon")?
                .into_inner();
            ensure!(
                identity.protocol_major == PROTOCOL_MAJOR,
                "Incompatible management protocol. Guest uses {} and client needs {PROTOCOL_MAJOR}",
                identity.protocol_major
            );
            ensure!(
                identity.process_id > 1
                    && !identity.version.is_empty()
                    && identity.executable_sha256.len() == 64
                    && identity
                        .executable_sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit()),
                "OPNsense daemon returned an incomplete build identity"
            );
            Ok(Self { channel, identity })
        })
        .await
    }

    pub fn identity(&self) -> &IdentifyResponse {
        &self.identity
    }

    pub fn commands(&self) -> CommandServiceClient<Channel> {
        CommandServiceClient::new(self.channel.clone())
    }
    pub fn configuration(&self) -> ConfigurationServiceClient<Channel> {
        ConfigurationServiceClient::new(self.channel.clone())
    }
    pub fn transfers(&self) -> TransferServiceClient<Channel> {
        TransferServiceClient::new(self.channel.clone())
    }
    pub fn deployment(&self) -> DeploymentServiceClient<Channel> {
        DeploymentServiceClient::new(self.channel.clone())
    }
}

#[cfg(test)]
mod tests;
