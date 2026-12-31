use super::Captured;
use super::MAX_OUTPUT;
use super::Output;
use super::Request;
use rustix::io::Errno;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process_group;
use std::io;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use tokio::process::ChildStderr;
use tokio::process::ChildStdout;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const DRAIN_LIMIT: Duration = Duration::from_secs(2);

pub(super) async fn feed(mut input: impl AsyncWrite + Unpin, bytes: &[u8]) -> io::Result<()> {
    match input.write_all(bytes).await {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

async fn capture(
    mut source: impl AsyncRead + Unpin,
    result: &mut Captured,
    limit: usize,
) -> io::Result<()> {
    let mut data = [0; 8192];
    loop {
        let count = source.read(&mut data).await?;
        if count == 0 {
            return Ok(());
        }
        let keep = count.min(limit - result.bytes.len());
        result.bytes.extend_from_slice(&data[..keep]);
        result.truncated |= keep < count;
    }
}

async fn collect(
    exited: oneshot::Receiver<()>,
    io: impl Future<Output = io::Result<()>>,
) -> io::Result<bool> {
    tokio::pin!(io);
    tokio::select! {
        result = &mut io => result.map(|()| true),
        _ = exited => match timeout(DRAIN_LIMIT,io).await {
            Ok(result) => result.map(|()| true),
            Err(_) => Ok(false),
        }
    }
}

pub(super) fn kill_group(child: &Child) -> io::Result<()> {
    let pid = child
        .id()
        .and_then(|id| Pid::from_raw(id as i32))
        .ok_or_else(|| io::Error::other("Cannot identify the command process group"))?;
    match kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn wait(
    child: &mut Child,
    deadline: Instant,
    cancelled: CancellationToken,
) -> io::Result<(ExitStatus, bool)> {
    let expired = tokio::select! {
        biased;
        result = child.wait() => return Ok((result?,false)),
        _ = cancelled.cancelled() => false,
        _ = sleep_until(deadline) => true,
    };
    kill_group(child)?;
    let status = child.wait().await?;
    if !expired {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Command cancelled",
        ));
    }
    Ok((status, true))
}

pub(super) fn command(program: &str, args: &[String], sudo: bool) -> Command {
    let mut command = if sudo {
        let mut command = Command::new("sudo");
        command.args(["-n", "--"]).arg(program);
        command
    } else {
        Command::new(program)
    };
    command.args(args).process_group(0);
    command
}

pub(super) async fn run(request: Request, cancelled: CancellationToken) -> io::Result<Output> {
    if cancelled.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Command cancelled before start",
        ));
    }
    let started = Instant::now();
    let mut child = command(&request.program, &request.args, request.sudo)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            io::Error::new(error.kind(), format!("Start {}. {error}", request.program))
        })?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Missing child stdin"))?;
    let out = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Missing child stdout"))?;
    let err = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("Missing child stderr"))?;
    finish(
        wait(&mut child, started + request.timeout, cancelled),
        feed(input, &request.stdin),
        out,
        err,
        started,
    )
    .await
}

pub(super) async fn finish(
    lifecycle: impl Future<Output = io::Result<(ExitStatus, bool)>>,
    input: impl Future<Output = io::Result<()>>,
    out: ChildStdout,
    err: ChildStderr,
    started: Instant,
) -> io::Result<Output> {
    let mut stdout = Captured::default();
    let mut stderr = Captured::default();
    let (done, exited) = oneshot::channel();
    let lifecycle = async {
        let result = lifecycle.await;
        drop(done);
        result
    };
    let pipes = collect(exited, async {
        tokio::try_join!(
            input,
            capture(out, &mut stdout, MAX_OUTPUT),
            capture(err, &mut stderr, MAX_OUTPUT)
        )?;
        Ok(())
    });
    let (result, collected) = tokio::join!(lifecycle, pipes);
    let (status, timed_out) = result?;
    Ok(Output {
        code: status.code().unwrap_or(-1),
        elapsed: started.elapsed(),
        timed_out,
        output_incomplete: !collected?,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::test_kill_process_group;
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::duplex;

    #[tokio::test]
    async fn discard_excess_output_until_eof() -> io::Result<()> {
        let mut input: &[u8] = &[42; 32_768];
        let mut output = Captured::default();
        capture(&mut input, &mut output, 17).await?;
        assert_eq!(output.bytes, [42; 17]);
        assert!(output.truncated);
        assert!(input.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn inherited_output_descriptor_cannot_hide_success() -> io::Result<()> {
        let (mut writer, reader) = duplex(8);
        writer.write_all(b"hello").await?;
        let mut output = Captured::default();
        let (done, exited) = oneshot::channel();
        drop(done);
        let start = Instant::now();
        let complete = collect(exited, capture(reader, &mut output, 5)).await?;
        assert!(!complete);
        assert_eq!(start.elapsed(), DRAIN_LIMIT);
        assert_eq!(output.bytes, b"hello");
        assert!(!output.truncated);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_and_timeout_reap_the_command_group() -> io::Result<()> {
        for cancel in [false, true] {
            let mut child = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()?;
            let _input = child.stdin.take();
            let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
            let mut member = Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .process_group(pid.as_raw_nonzero().get())
                .kill_on_drop(true)
                .spawn()?;
            let member_input = member.stdin.take();
            let token = CancellationToken::new();
            if cancel {
                token.cancel();
            }
            let result = wait(&mut child, Instant::now() + Duration::from_secs(5), token).await;
            if cancel {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            } else {
                assert!(result?.1);
            }
            assert!(child.id().is_none());
            drop(member_input);
            let status = member.wait().await?;
            assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
            assert_eq!(test_kill_process_group(pid), Err(Errno::SRCH));
        }
        Ok(())
    }
}
