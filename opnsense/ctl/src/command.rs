use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::command::MAX_INPUT;
use opnsense_core::command::MAX_OUTPUT;
use opnsense_core::transfer::CHUNK_SIZE;
use opnsense_proto::Client;
use opnsense_proto::v1;
use std::time::Duration;
use tokio::time::timeout;
use v1::execute_request::Body as Input;
use v1::execute_response::Body as Output;

pub struct Execution {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit: v1::Exit,
}

pub async fn execute(
    client: &Client,
    program: String,
    args: Vec<String>,
    stdin: Vec<u8>,
    sudo: bool,
    limit: Duration,
) -> Result<Execution> {
    ensure!(stdin.len() <= MAX_INPUT, "Command input exceeds 10 MiB");
    let header = v1::Command {
        program,
        args,
        sudo,
        timeout_ms: limit.as_millis().try_into()?,
        stdin_size: stdin.len() as u64,
    };
    let frames = std::iter::once(Input::Command(header))
        .chain(
            stdin
                .chunks(CHUNK_SIZE)
                .map(|data| Input::Stdin(data.to_vec())),
        )
        .map(|body| v1::ExecuteRequest { body: Some(body) })
        .collect::<Vec<_>>();
    timeout(limit + Duration::from_secs(2), async {
        let mut responses = client
            .commands()
            .execute(tokio_stream::iter(frames))
            .await?
            .into_inner();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit = None;
        while let Some(response) = responses.message().await? {
            ensure!(exit.is_none(), "Received command output after exit");
            match response.body.context("Empty command reply")? {
                Output::Stdout(bytes) => stdout.extend(bytes),
                Output::Stderr(bytes) => stderr.extend(bytes),
                Output::Exit(status) => exit = Some(status),
            }
            ensure!(
                stdout.len() <= MAX_OUTPUT && stderr.len() <= MAX_OUTPUT,
                "Command output exceeded the protocol limit"
            );
        }
        Ok(Execution {
            stdout,
            stderr,
            exit: exit.context("Command ended without exit status")?,
        })
    })
    .await
    .context("Timed out waiting for command completion")?
}
