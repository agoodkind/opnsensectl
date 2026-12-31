use super::Daemon;
use super::ReplyStream;
use super::io_status;
use async_stream::try_stream;
use opnsense_core::command::Executor;
use opnsense_core::command::MAX_INPUT;
use opnsense_core::command::Request as Command;
use opnsense_core::transfer::CHUNK_SIZE;
use opnsense_proto::v1::ExecuteRequest;
use opnsense_proto::v1::ExecuteResponse;
use opnsense_proto::v1::Exit;
use opnsense_proto::v1::command_service_server::CommandService;
use opnsense_proto::v1::execute_request::Body as Input;
use opnsense_proto::v1::execute_response::Body as Output;
use std::time::Duration;
use tokio::time::timeout;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

async fn input(mut stream: Streaming<ExecuteRequest>, limit: Duration) -> Result<Command, Status> {
    let first = timeout(limit, stream.message())
        .await
        .map_err(|_| Status::deadline_exceeded("Timed out waiting for the program"))??;
    let Some(Input::Command(header)) = first.and_then(|m| m.body) else {
        return Err(Status::invalid_argument(
            "Start opnsensectl exec with a program and arguments",
        ));
    };
    if header.stdin_size > MAX_INPUT as u64 {
        return Err(Status::resource_exhausted("Command input exceeds 10 MiB"));
    }
    let mut request = Command {
        program: header.program,
        args: header.args,
        sudo: header.sudo,
        timeout: Duration::from_millis(header.timeout_ms),
        stdin: Vec::new(),
    };
    request.validate().map_err(io_status)?;
    while let Some(next) = timeout(limit, stream.message())
        .await
        .map_err(|_| Status::deadline_exceeded("Timed out receiving command input"))??
    {
        let Some(Input::Stdin(bytes)) = next.body else {
            return Err(Status::invalid_argument("Expected command input"));
        };
        if bytes.is_empty()
            || bytes.len() > CHUNK_SIZE
            || (request.stdin.len() + bytes.len()) as u64 > header.stdin_size
        {
            return Err(Status::invalid_argument("Invalid command input chunk size"));
        }
        request.stdin.extend(bytes);
    }
    if request.stdin.len() as u64 != header.stdin_size {
        return Err(Status::invalid_argument(
            "Command input ended before the declared size",
        ));
    }
    Ok(request)
}

#[tonic::async_trait]
impl CommandService for Daemon {
    type ExecuteStream = ReplyStream<ExecuteResponse>;

    async fn execute(
        &self,
        request: Request<Streaming<ExecuteRequest>>,
    ) -> Result<Response<Self::ExecuteStream>, Status> {
        let executor = self.executor.clone();
        let limit = self.config.stall_limit();
        let output = try_stream! {
            let command = input(request.into_inner(),limit).await?;
            let result = executor.execute(command).await.map_err(io_status)?;
            for bytes in result.stdout.bytes.chunks(CHUNK_SIZE) {
                yield ExecuteResponse{body:Some(Output::Stdout(bytes.to_vec()))};
            }
            for bytes in result.stderr.bytes.chunks(CHUNK_SIZE) {
                yield ExecuteResponse{body:Some(Output::Stderr(bytes.to_vec()))};
            }
            let exit = Exit {
                code:result.code,
                elapsed_ms:result.elapsed.as_millis() as u64,
                timed_out:result.timed_out,
                stdout_truncated:result.stdout.truncated,
                stderr_truncated:result.stderr.truncated,
                output_incomplete:result.output_incomplete,
            };
            yield ExecuteResponse{body:Some(Output::Exit(exit))};
        };
        Ok(Response::new(Box::pin(output)))
    }
}
