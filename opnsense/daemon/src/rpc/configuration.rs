use super::Daemon;
use super::ReplyStream;
use super::blocking;
use futures::stream;
use opnsense_core::configuration::Edit;
use opnsense_proto::v1::BackupRequest;
use opnsense_proto::v1::BackupResponse;
use opnsense_proto::v1::EditRequest;
use opnsense_proto::v1::EditResponse;
use opnsense_proto::v1::QueryRequest;
use opnsense_proto::v1::QueryResponse;
use opnsense_proto::v1::configuration_service_server::ConfigurationService;
use opnsense_proto::v1::edit_request::Operation;
use tonic::Request;
use tonic::Response;
use tonic::Status;

#[tonic::async_trait]
impl ConfigurationService for Daemon {
    type QueryStream = ReplyStream<QueryResponse>;
    async fn query(
        &self,
        request: Request<QueryRequest>,
    ) -> Result<Response<Self::QueryStream>, Status> {
        let store = self.configuration.clone();
        let values = blocking(move || store.query(&request.into_inner().xpath)).await?;
        let replies = values.into_iter().map(|value| Ok(QueryResponse { value }));
        Ok(Response::new(Box::pin(stream::iter(replies))))
    }

    async fn edit(&self, request: Request<EditRequest>) -> Result<Response<EditResponse>, Status> {
        let edit = match request.into_inner().operation {
            Some(Operation::Set(pair)) => Edit::Set {
                xpath: pair.xpath,
                value: pair.value,
            },
            Some(Operation::Delete(xpath)) => Edit::Delete(xpath),
            Some(Operation::StripGatewayV6(true)) => Edit::StripGatewayV6,
            Some(Operation::InjectGatewayV6(name)) => Edit::InjectGatewayV6(name),
            _ => return Err(Status::invalid_argument("Specify a configuration change")),
        };
        let store = self.configuration.clone();
        let cancel = self.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let change = blocking(move || store.edit(edit, || cancel.is_cancelled())).await?;
        Ok(Response::new(EditResponse {
            changed_count: change.changed_count,
            backup_path: change.backup_path.map(|path| path.display().to_string()),
        }))
    }

    async fn backup(
        &self,
        request: Request<BackupRequest>,
    ) -> Result<Response<BackupResponse>, Status> {
        let store = self.configuration.clone();
        let cancel = self.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let backup = blocking(move || {
            store.backup_while_active(&request.into_inner().label, || cancel.is_cancelled())
        })
        .await?;
        Ok(Response::new(BackupResponse {
            path: backup.path.display().to_string(),
            size: backup.size,
        }))
    }
}
