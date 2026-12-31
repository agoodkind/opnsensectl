//! Serve a private Unix stream socket and remove its directory entry on shutdown.
use rustix::io::Errno;
use rustix::process::geteuid;
use socket2::Domain;
use socket2::SockAddr;
use socket2::Socket;
use socket2::Type;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::net::UnixStream;

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct Listener {
    entry: BoundSocket,
    socket: UnixListener,
}

impl Listener {
    /// Bind inside a Tokio runtime. The containing directory must already exist.
    pub fn bind(path: &Path) -> io::Result<Self> {
        let address = SockAddr::unix(path)?;
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        match socket.bind(&address) {
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                remove_stale(path, probe_socket)?;
                socket.bind(&address)?;
            }
            result => result?,
        }

        let entry = BoundSocket {
            path: path.to_owned(),
            identity: Identity::read(path)?,
        };
        // Restrict access before the kernel can accept a connection.
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        socket.listen(128)?;
        let socket = UnixListener::from_std(socket.into())?;
        Ok(Self { entry, socket })
    }

    /// Retry temporary failures while the service drains its existing streams.
    pub async fn accept(&self) -> io::Result<UnixStream> {
        accept_with_retry(&self.entry.path, || async {
            self.socket.accept().await.map(|(stream, _)| stream)
        })
        .await
    }
}

async fn accept_with_retry<F>(path: &Path, mut accept: impl FnMut() -> F) -> io::Result<UnixStream>
where
    F: Future<Output = io::Result<UnixStream>> + Send,
{
    let mut delay = Duration::from_millis(10);
    loop {
        match accept().await {
            Err(error) if temporary(&error) => {
                eprintln!(
                    "Cannot accept a connection on {}. {error}. Retrying in {delay:?}.",
                    path.display(),
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
            result => return result,
        }
    }
}

fn temporary(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::ConnectionAborted
    ) || matches!(
        Errno::from_io_error(error),
        Some(Errno::MFILE | Errno::NFILE | Errno::NOMEM | Errno::NOBUFS | Errno::PROTO)
    )
}

#[derive(Debug, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    fn read(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_socket()
            || metadata.uid() != geteuid().as_raw()
            || metadata.nlink() != 1
        {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                format!("Refusing to replace {}.", path.display()),
            ));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        if &Self::read(path)? != self {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                "Socket identity changed.",
            ));
        }
        fs::remove_file(path)
    }
}

fn probe_socket(path: &Path) -> io::Result<()> {
    // A datagram probe cannot displace a live stream client.
    let probe = UnixDatagram::unbound()?;
    probe.set_nonblocking(true)?;
    probe.connect(path)
}

fn remove_stale(path: &Path, probe: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let previous = Identity::read(path)?;
    match probe(path) {
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => previous.remove(path),
        Err(error) if Errno::from_io_error(&error) != Some(Errno::PROTOTYPE) => Err(error),
        _ => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!("Another process uses {}.", path.display()),
        )),
    }
}

#[derive(Debug)]
struct BoundSocket {
    path: PathBuf,
    identity: Identity,
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Err(error) = self.identity.remove(&self.path)
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("Cannot remove {}. {error}", self.path.display());
        }
    }
}
