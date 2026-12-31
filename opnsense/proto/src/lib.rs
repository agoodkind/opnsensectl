//! Provide typed management calls over a local Unix socket.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;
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

impl Client {
    /// Check protocol compatibility on a new connection. Release versions may differ.
    pub async fn connect(socket: &Path, deadline: Duration) -> Result<Self> {
        ensure!(
            socket.is_absolute() && socket.file_name().is_some(),
            "Set an absolute management socket path"
        );
        ensure!(!deadline.is_zero(), "Set a positive connection timeout");
        let path = socket
            .to_str()
            .context("Use a UTF-8 management socket path")?;
        let endpoint = Endpoint::from_shared(format!("unix://{path}"))?.connect_timeout(deadline);
        timeout(deadline, async {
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
        .with_context(|| format!("Timed out opening {path}"))?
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
