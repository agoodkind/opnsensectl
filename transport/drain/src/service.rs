use crate::config::Config;
use crate::relay;
use crate::systemd::Manager;
use crate::systemd::live_peer;
use anyhow::Context;
use anyhow::Result;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream as Inherited;
use std::path::Path;
use std::pin::pin;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::time::sleep;
use transport_local::Listener;

#[cfg(test)]
mod tests;

const RETRY: Duration = Duration::from_secs(2);

pub async fn serve(config: Config, manager: Manager, inherited: Option<Inherited>) -> Result<()> {
    let listener = Listener::bind(&config.bridge_socket)
        .with_context(|| format!("Cannot bind {}.", config.bridge_socket.display()))?;
    let mut inherited = match inherited {
        Some(stream) if live_peer(&stream, &config.qemu_socket)? => {
            let stream = UnixStream::from_std(stream)?;
            eprintln!("transport-drain adopted reclaimed chardev fd.");
            Some(stream)
        }
        Some(_) => {
            eprintln!("The stored chardev descriptor closed before the drainer could adopt it.");
            manager.remove()?;
            None
        }
        None => {
            eprintln!("Systemd did not supply a stored chardev descriptor.");
            None
        }
    };
    manager.ready()?;

    loop {
        if let Some(mut stream) = inherited.take() {
            relay::run(&mut stream, None, || listener.accept()).await?;
        } else {
            let (stream, bridge) = connect(&listener, &config.qemu_socket).await?;
            fresh_session(&listener, &manager, stream, bridge).await?;
        }
        // Cancellation on service shutdown must leave the live descriptor in systemd.
        if let Err(error) = manager.remove() {
            eprintln!("{error:#}");
        }
        sleep(RETRY).await;
    }
}

async fn fresh_session(
    listener: &Listener,
    manager: &Manager,
    mut stream: UnixStream,
    bridge: Option<UnixStream>,
) -> io::Result<()> {
    if store(manager, stream.as_fd()) {
        return relay::run(&mut stream, bridge, || listener.accept()).await;
    }

    // Keep reading QEMU output while systemd cannot store the descriptor.
    let retry = stream.as_fd().try_clone_to_owned();
    let mut session = pin!(relay::run(&mut stream, bridge, || listener.accept()));
    match retry {
        Ok(fd) => loop {
            tokio::select! {
                result = &mut session => return result,
                _ = sleep(RETRY) => {
                    if store(manager, fd.as_fd()) {
                        break;
                    }
                }
            }
        },
        Err(error) => eprintln!("Cannot keep a descriptor to retry storage. {error}"),
    }
    session.await
}

fn store(manager: &Manager, fd: BorrowedFd<'_>) -> bool {
    if let Err(error) = manager.store(fd) {
        eprintln!(
            "transport-drain cannot preserve its QEMU connection across a restart. {error:#}"
        );
        return false;
    }
    eprintln!("transport-drain asked systemd to store its QEMU socket descriptor.");
    true
}

async fn connect(listener: &Listener, path: &Path) -> io::Result<(UnixStream, Option<UnixStream>)> {
    let mut bridge = None;
    let mut opening = pin!(async {
        loop {
            match UnixStream::connect(path).await {
                Ok(stream) => break stream,
                Err(error) => {
                    eprintln!(
                        "Cannot connect to {}. {error}. Retrying in {RETRY:?}.",
                        path.display()
                    );
                    sleep(RETRY).await;
                }
            }
        }
    });
    loop {
        tokio::select! {
            stream = &mut opening => {
                eprintln!("transport-drain dialed chardev {}.", path.display());
                return Ok((stream, bridge));
            }
            client = listener.accept() => bridge = Some(client?),
        }
    }
}
