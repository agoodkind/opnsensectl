use super::Daemon;
use super::blocking;
use opnsense_proto::PROTOCOL_MAJOR;
use opnsense_proto::v1::ActivateRequest;
use opnsense_proto::v1::ActivateResponse;
use opnsense_proto::v1::ConfirmRequest;
use opnsense_proto::v1::ConfirmResponse;
use opnsense_proto::v1::IdentifyRequest;
use opnsense_proto::v1::IdentifyResponse;
use opnsense_proto::v1::InspectRequest;
use opnsense_proto::v1::InspectResponse;
use opnsense_proto::v1::RestartRequest;
use opnsense_proto::v1::RestartResponse;
use opnsense_proto::v1::RevertRequest;
use opnsense_proto::v1::RevertResponse;
use opnsense_proto::v1::deployment_service_server::DeploymentService;
use opnsense_proto::v1::identity_service_server::IdentityService;
use tonic::Request;
use tonic::Response;
use tonic::Status;

#[tonic::async_trait]
impl IdentityService for Daemon {
    async fn identify(
        &self,
        request: Request<IdentifyRequest>,
    ) -> Result<Response<IdentifyResponse>, Status> {
        let required = request.into_inner().protocol_major;
        if required != PROTOCOL_MAJOR {
            return Err(Status::failed_precondition(format!(
                "Client requires protocol {required}. Guest supports {PROTOCOL_MAJOR}"
            )));
        }
        Ok(Response::new(self.identity.clone()))
    }
}

#[tonic::async_trait]
impl DeploymentService for Daemon {
    async fn inspect(
        &self,
        _: Request<InspectRequest>,
    ) -> Result<Response<InspectResponse>, Status> {
        let releases = self.releases.clone();
        let record = blocking(move || releases.status()).await?;
        Ok(Response::new(InspectResponse {
            active_sha256: record.active,
            previous_sha256: record.previous,
            health: record.health.label().to_owned(),
            deployed_at: record.deployed_at,
        }))
    }

    async fn activate(
        &self,
        request: Request<ActivateRequest>,
    ) -> Result<Response<ActivateResponse>, Status> {
        let staged = self.config.executable.with_added_extension("staged");
        let releases = self.releases.clone();
        let expected = request.into_inner().staged_sha256;
        let record = blocking(move || releases.activate(&staged, &expected)).await?;
        Ok(Response::new(ActivateResponse {
            active_sha256: record.active,
        }))
    }

    async fn confirm(
        &self,
        request: Request<ConfirmRequest>,
    ) -> Result<Response<ConfirmResponse>, Status> {
        let releases = self.releases.clone();
        let running = self.identity.executable_sha256.clone();
        let expected = request.into_inner().running_sha256;
        blocking(move || releases.confirm(&running, &expected)).await?;
        Ok(Response::new(ConfirmResponse {}))
    }

    async fn revert(&self, _: Request<RevertRequest>) -> Result<Response<RevertResponse>, Status> {
        let releases = self.releases.clone();
        let record = blocking(move || releases.revert()).await?;
        self.shutdown.cancel();
        Ok(Response::new(RevertResponse {
            restored_sha256: record.active,
        }))
    }

    async fn restart(
        &self,
        _: Request<RestartRequest>,
    ) -> Result<Response<RestartResponse>, Status> {
        self.shutdown.cancel();
        Ok(Response::new(RestartResponse {}))
    }
}
