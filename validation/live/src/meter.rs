//! Count replies at a private socket between workload clients and transport-host.
//! Linux does not include Tokio socket sends in the process write counter.
use crate::process::CONFIG_PATH;
use crate::process::private_file;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::runtime::Builder;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use transport_local::Listener;

pub struct Meter {
    pub config: PathBuf,
    delivered: Arc<AtomicU64>,
    listener: JoinHandle<io::Result<()>>,
    _runtime: Runtime,
}

impl Meter {
    pub fn start(directory: &Path) -> Result<Self> {
        let socket = directory.join("progress.sock");
        let mut profile = fs::read_to_string(CONFIG_PATH)?.parse::<toml::Table>()?;
        let upstream = PathBuf::from(
            profile
                .get("socket")
                .and_then(toml::Value::as_str)
                .context("Set the VM 162 management socket")?,
        );
        profile.insert(
            "socket".into(),
            toml::Value::String(
                socket
                    .to_str()
                    .context("Expected a UTF-8 socket path")?
                    .into(),
            ),
        );
        let config = directory.join("client.toml");
        private_file(&config)?.write_all(toml::to_string(&profile)?.as_bytes())?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_io()
            .enable_time()
            .build()?;
        let listener = {
            let _guard = runtime.enter();
            Listener::bind(&socket)?
        };
        let delivered = Arc::new(AtomicU64::new(0));
        let listener = runtime.spawn(accept(listener, upstream, delivered.clone()));
        Ok(Self {
            config,
            delivered,
            listener,
            _runtime: runtime,
        })
    }

    pub fn progress(&self) -> Result<u64> {
        ensure!(
            !self.listener.is_finished(),
            "Lost the workload measurement socket"
        );
        Ok(self.delivered.load(Ordering::Relaxed))
    }
}

async fn accept(listener: Listener, upstream: PathBuf, count: Arc<AtomicU64>) -> io::Result<()> {
    loop {
        let client = listener.accept().await?;
        let destination = upstream.clone();
        let counter = count.clone();
        tokio::spawn(async move {
            let outcome = async {
                let host = UnixStream::connect(destination).await?;
                forward(client, host, &counter).await
            }
            .await;
            if let Err(error) = outcome {
                eprintln!("Workload socket closed. {error}");
            }
        });
    }
}

async fn forward(
    client: impl AsyncRead + AsyncWrite + Unpin,
    host: impl AsyncRead + AsyncWrite + Unpin,
    count: &AtomicU64,
) -> io::Result<()> {
    let (mut requests, mut responses) = tokio::io::split(client);
    let (mut incoming, mut outgoing) = tokio::io::split(host);
    let request = async {
        tokio::io::copy(&mut requests, &mut outgoing).await?;
        outgoing.shutdown().await
    };
    let reply = async {
        let mut bytes = vec![0; 8192];
        loop {
            let length = incoming.read(&mut bytes).await?;
            if length == 0 {
                return responses.shutdown().await;
            }
            responses.write_all(&bytes[..length]).await?;
            count.fetch_add(length as u64, Ordering::Relaxed);
        }
    };
    tokio::try_join!(request, reply)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn count_only_replies_while_a_command_is_still_running() -> Result<()> {
        let (mut client, local) = tokio::io::duplex(16);
        let (mut host, bridge) = tokio::io::duplex(16);
        let bytes = AtomicU64::new(0);
        let workload = async {
            client.write_all(b"command").await?;
            let mut command = [0; 7];
            host.read_exact(&mut command).await?;
            assert_eq!(&command, b"command");
            assert_eq!(bytes.load(Ordering::Relaxed), 0);
            host.write_all(b"output").await?;
            let mut reply = [0; 6];
            client.read_exact(&mut reply).await?;
            assert_eq!(&reply, b"output");
            assert_eq!(bytes.load(Ordering::Relaxed), 6);
            host.shutdown().await?;
            client.shutdown().await
        };
        tokio::try_join!(forward(local, bridge, &bytes), workload)?;
        Ok(())
    }
}
