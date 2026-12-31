//! Verify an application that shares the virtual serial port with OPNsense.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::time::sleep;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(12);

#[tokio::main(flavor = "current_thread")]
pub async fn server(path: &Path) -> Result<()> {
    let listener = transport_local::Listener::bind(path)?;
    loop {
        let peer = listener.accept().await?;
        tokio::spawn(async move {
            let (mut request, mut reply) = peer.into_split();
            if let Err(error) = tokio::io::copy(&mut request, &mut reply).await {
                eprintln!("Echo connection ended. {error}");
            }
        });
    }
}

async fn transfer(stream: &mut UnixStream, start: u8) -> Result<()> {
    let data = (0..=255_u8)
        .cycle()
        .skip(start as usize)
        .take(64 * 1024)
        .collect::<Vec<_>>();
    let mut returned = vec![0; data.len()];
    timeout(LIMIT, async {
        stream.write_all(&data).await?;
        stream.read_exact(&mut returned).await
    })
    .await??;
    ensure!(
        returned == data,
        "Echo returned different application bytes"
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn client(path: &Path, control: Option<&Path>) -> Result<()> {
    let mut stream = timeout(LIMIT, UnixStream::connect(path)).await??;
    transfer(&mut stream, 0).await?;
    if let Some(control) = control {
        let mut started = std::fs::File::create_new(control.join("echo-ready"))?;
        use std::io::Write;
        writeln!(
            started,
            "Echo verified 65536 bytes before the application restart"
        )?;
        timeout(Duration::from_secs(60), async {
            loop {
                match std::fs::metadata(control.join("echo-continue")) {
                    Ok(_) => return Ok::<_, std::io::Error>(()),
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        sleep(Duration::from_millis(50)).await
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .context("Wait for the OPNsense daemon restart")??;
        transfer(&mut stream, 37).await?;
    }
    println!("The echo application returned every byte.");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn reject(path: &Path) -> Result<()> {
    let mut stream = timeout(LIMIT, UnixStream::connect(path)).await??;
    match timeout(LIMIT, stream.read(&mut [0])).await? {
        Ok(0) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
            ) =>
        {
            Ok(())
        }
        other => anyhow::bail!("Unknown service returned {other:?}"),
    }
}
