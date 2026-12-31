use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use serde::Deserialize;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio::time::timeout;
use transport_core::Routes;
use transport_core::Service;
use transport_core::ServiceId;
use transport_local::Listener;
use transport_serial::Client;
use transport_serial::run_host;

const RETRY: Duration = Duration::from_millis(100);
const DIAL_TIMEOUT: Duration = Duration::from_secs(1);
type Session = Option<mpsc::Sender<Client<UnixStream>>>;

#[derive(Parser)]
#[command(version, about = "Expose guest services on private Unix sockets")]
struct Options {
    #[arg(long)]
    config: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bridge_socket: PathBuf,
    services: Vec<Service>,
}

async fn listen(
    socket: Listener,
    service: ServiceId,
    active: watch::Receiver<Session>,
) -> io::Result<()> {
    loop {
        let local = socket.accept().await?;
        if let Some(requests) = &*active.borrow() {
            let client = Client {
                service: service.clone(),
                local,
            };
            if let Err(error) = requests.try_send(client) {
                eprintln!("Cannot forward {service} request. {error}");
            }
        } else {
            eprintln!("Cannot forward {service} request. Guest session is offline.");
        }
    }
}

async fn connect(path: &Path, active: &watch::Sender<Session>) -> io::Result<()> {
    let stream = timeout(DIAL_TIMEOUT, UnixStream::connect(path)).await??;
    run_host(stream, |sender| {
        active.send_replace(Some(sender));
        eprintln!("Guest acknowledged a new serial session");
    })
    .await
}

async fn serve(config: Config) -> Result<()> {
    let path = config.bridge_socket;
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "Set an absolute bridge_socket path"
    );
    let routes = Routes::new(config.services)?;
    let (active, changes) = watch::channel(None);
    let mut listeners = JoinSet::new();
    for (id, local) in routes.iter() {
        ensure!(
            local != path,
            "Service {id} cannot listen on the drainer socket"
        );
        let socket = Listener::bind(local)
            .with_context(|| format!("Listen for {id} on {}", local.display()))?;
        listeners.spawn(listen(socket, id.clone(), changes.clone()));
    }
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let reconnect = async {
        let mut delay = RETRY;
        loop {
            let result = connect(&path, &active).await;
            if active.send_replace(None).is_some() {
                delay = RETRY;
            }
            if let Err(err) = result {
                eprintln!(
                    "Lost connection through {}. {err}. Retrying.",
                    path.display()
                );
            }
            sleep(delay).await;
            delay = (delay * 2).min(DIAL_TIMEOUT);
        }
    };
    tokio::select! {
        result = listeners.join_next() => {
            let task = result.context("Missing host listener")?;
            let outcome = task.context("Host listener task failed")?;
            outcome.context("Accept a local client")?;
            bail!("Host listener stopped")
        }
        _ = reconnect => bail!("Host reconnect loop stopped"),
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    listeners.shutdown().await;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = Options::parse().config;
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("Read {}", path.display()))?;
    let config = toml::from_str(&text).with_context(|| format!("Parse {}", path.display()))?;
    serve(config).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_listener_never_replays_clients_from_a_dead_session() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("app");
        let listener = Listener::bind(&path)?;
        let (active, changes) = watch::channel(None);
        let name = ServiceId::try_from("app".to_owned())?;
        let task = tokio::spawn(listen(listener, name, changes));
        let mut disconnected = UnixStream::connect(&path).await?;
        assert_eq!(disconnected.read(&mut [0]).await?, 0);
        for value in [1, 2] {
            let (send, mut receive) = mpsc::channel(1);
            active.send_replace(Some(send));
            let mut app = UnixStream::connect(&path).await?;
            app.write_u8(value).await?;
            let mut client = receive.recv().await.context("Missing local request")?;
            assert_eq!(client.local.read_u8().await?, value);
            active.send_replace(None);
            assert!(receive.recv().await.is_none());
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        Ok(())
    }
}
