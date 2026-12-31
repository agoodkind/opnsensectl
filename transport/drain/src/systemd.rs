//! Exchange the live QEMU connection with the systemd descriptor store.
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use rustix::io::Errno;
use rustix::net::RecvFlags;
use rustix::net::SendAncillaryBuffer;
use rustix::net::SendAncillaryMessage;
use rustix::net::SendFlags;
use rustix::net::SocketAddrUnix;
use rustix::net::recv;
use rustix::net::sendmsg_addr;
use std::ffi::OsStr;
use std::io::IoSlice;
use std::mem::MaybeUninit;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixDatagram;
use std::os::unix::net::UnixStream;
use std::path::Path;

#[cfg(target_os = "linux")]
pub fn inherited() -> Result<Option<UnixStream>> {
    use std::env;

    let count = env::var_os("LISTEN_FDS");
    let names = env::var_os("LISTEN_FDNAMES");
    let pid = env::var_os("LISTEN_PID");
    if count.is_none() && names.is_none() && pid.is_none() {
        return Ok(None);
    }
    ensure!(
        env::var_os("LISTEN_FDS_FIRST_FD").is_none(),
        "Systemd must supply the chardev descriptor at file descriptor 3."
    );
    check_activation(pid.as_deref(), count.as_deref(), names.as_deref())?;
    let stream = listenfd::ListenFd::from_env()
        .take_custom(0, libc::AF_UNIX, libc::SOCK_STREAM, "Unix stream")?
        .context("Systemd did not supply the advertised chardev descriptor.")?;
    Ok(Some(stream))
}

fn check_activation(
    pid: Option<&OsStr>,
    count: Option<&OsStr>,
    names: Option<&OsStr>,
) -> Result<()> {
    ensure!(
        pid == Some(OsStr::new(&std::process::id().to_string())),
        "LISTEN_PID must identify the drainer process."
    );
    ensure!(
        count == Some(OsStr::new("1")) && names == Some(OsStr::new("chardev")),
        "Systemd must supply exactly one descriptor named chardev."
    );
    Ok(())
}

pub fn live_peer(stream: &UnixStream, expected: &Path) -> Result<bool> {
    // A closed peer may lose its address before we inspect the inherited socket.
    match recv(
        stream,
        &mut [0_u8; 1],
        RecvFlags::PEEK | RecvFlags::DONTWAIT,
    ) {
        Ok((_, 0)) | Err(Errno::CONNRESET) => return Ok(false),
        Ok(_) | Err(Errno::AGAIN) => {}
        Err(error) => return Err(error.into()),
    }
    let address = stream
        .peer_addr()
        .context("The chardev socket must have a peer.")?;
    let peer = address
        .as_pathname()
        .context("The chardev peer must have a path.")?;
    ensure!(
        peer == expected || peer.canonicalize()? == expected.canonicalize()?,
        "Systemd supplied a chardev connection to {} instead of {}.",
        peer.display(),
        expected.display(),
    );
    stream.set_nonblocking(true)?;
    Ok(true)
}

pub struct Manager {
    socket: UnixDatagram,
    address: SocketAddrUnix,
}

impl Manager {
    pub fn new(path: &OsStr) -> Result<Self> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        let address = notification_address(path).context("Invalid NOTIFY_SOCKET address.")?;
        Ok(Self { socket, address })
    }

    pub fn ready(&self) -> Result<()> {
        self.send(b"READY=1", &[])
            .context("Cannot notify systemd of readiness.")
    }

    pub fn store(&self, descriptor: BorrowedFd<'_>) -> Result<()> {
        self.send(b"FDSTORE=1\nFDNAME=chardev", &[descriptor])
            .context("Cannot ask systemd to store the chardev descriptor.")
    }

    pub fn remove(&self) -> Result<()> {
        self.send(b"FDSTOREREMOVE=1\nFDNAME=chardev", &[])
            .context("Cannot ask systemd to remove the closed chardev descriptor.")
    }

    fn send(&self, message: &[u8], descriptors: &[BorrowedFd<'_>]) -> Result<()> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !descriptors.is_empty() {
            ensure!(
                control.push(SendAncillaryMessage::ScmRights(descriptors)),
                "The systemd message cannot fit the chardev descriptor."
            );
        }
        let size = sendmsg_addr(
            &self.socket,
            &self.address,
            &[IoSlice::new(message)],
            &mut control,
            SendFlags::empty(),
        )?;
        ensure!(
            size == message.len(),
            "Systemd notification write was incomplete."
        );
        Ok(())
    }
}

fn notification_address(path: &OsStr) -> Result<SocketAddrUnix> {
    #[cfg(target_os = "linux")]
    if let Some(name) = path.as_encoded_bytes().strip_prefix(b"@") {
        return Ok(SocketAddrUnix::new_abstract_name(name)?);
    }
    ensure!(
        Path::new(path).is_absolute(),
        "Use an absolute socket path."
    );
    Ok(SocketAddrUnix::new(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_this_process_and_one_descriptor_named_chardev() {
        let pid = std::process::id().to_string();
        let this_process = Some(OsStr::new(&pid));
        let one = Some(OsStr::new("1"));
        let chardev = Some(OsStr::new("chardev"));
        assert!(check_activation(this_process, one, chardev).is_ok());
        assert!(check_activation(None, one, chardev).is_err());
        assert!(check_activation(Some(OsStr::new("0")), one, chardev).is_err());
        assert!(check_activation(this_process, Some(OsStr::new("2")), chardev).is_err());
        assert!(check_activation(this_process, one, Some(OsStr::new("relay"))).is_err());
        assert!(check_activation(this_process, one, None).is_err());
    }
}
