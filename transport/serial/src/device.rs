use async_io::Async;
use rustix::fs::OFlags;
use rustix::termios;
use rustix::termios::ControlModes;
use rustix::termios::InputModes;
use rustix::termios::OptionalActions;
use rustix::termios::QueueSelector;
use rustix::termios::SpecialCodeIndex;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio_util::compat::Compat;
use tokio_util::compat::FuturesAsyncReadCompatExt;

// Split writes below the FreeBSD terminal queue limit at 115200 baud.
pub(crate) const WRITE_LIMIT: usize = 8192;

pub struct Device {
    fd: Compat<Async<File>>,
    _ownership: File,
}

impl Device {
    pub fn open(name: &Path, lock: &Path) -> io::Result<Self> {
        if name.parent() != Some(Path::new("/dev/vtcon"))
            || name
                .file_name()
                .is_none_or(|n| n.as_encoded_bytes().starts_with(b"org.qemu.guest_agent."))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a named management port under /dev/vtcon",
            ));
        }
        if !lock.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Configure an absolute device lock path",
            ));
        }
        let ownership = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(lock)?;
        ownership
            .try_lock()
            .map_err(|err| io::Error::other(format!("Acquire device lock: {err}")))?;
        if !name.metadata()?.file_type().is_char_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a serial character device",
            ));
        }
        #[cfg(target_os = "freebsd")]
        check_readers(name)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags((OFlags::NOCTTY | OFlags::NONBLOCK).bits() as i32)
            .open(name)?;
        configure(&file)?;
        let fd = Async::new(file)?.compat();
        Ok(Self {
            fd,
            _ownership: ownership,
        })
    }
}

#[cfg(target_os = "freebsd")]
fn check_readers(name: &Path) -> io::Result<()> {
    // Privileged readers can open a terminal despite exclusive mode.
    let output = std::process::Command::new("/usr/bin/fstat")
        .arg(name)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Check serial owners: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut rows = text.lines();
    if !rows
        .next()
        .is_some_and(|row| row.split_whitespace().any(|field| field == "PID"))
    {
        return Err(io::Error::other("Cannot verify serial port ownership"));
    }
    if rows.any(|l| !l.trim().is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("Another process has {} open", name.display()),
        ));
    }
    Ok(())
}

fn configure(file: &File) -> io::Result<()> {
    termios::ioctl_tiocexcl(file)?;
    let mut terminal = termios::tcgetattr(file)?;
    terminal.make_raw();
    terminal.input_modes = InputModes::IGNBRK;
    terminal
        .control_modes
        .remove(ControlModes::CSIZE | ControlModes::PARENB | ControlModes::HUPCL);
    terminal
        .control_modes
        .insert(ControlModes::CS8 | ControlModes::CREAD | ControlModes::CLOCAL);
    terminal.special_codes[SpecialCodeIndex::VMIN] = 1;
    terminal.special_codes[SpecialCodeIndex::VTIME] = 0;
    terminal.set_speed(115200)?;
    termios::tcsetattr(file, OptionalActions::Now, &terminal)?;
    termios::tcflush(file, QueueSelector::IFlush)?;
    let actual = termios::tcgetattr(file)?;
    if actual.input_speed() != 115200
        || actual.output_speed() != 115200
        || actual
            .input_modes
            .intersects(InputModes::IXON | InputModes::IXOFF | InputModes::ICRNL)
        || actual
            .local_modes
            .intersects(termios::LocalModes::ICANON | termios::LocalModes::ECHO)
        || actual.output_modes.contains(termios::OutputModes::OPOST)
    {
        return Err(io::Error::other(
            "Serial device did not apply binary mode at 115200 baud",
        ));
    }
    Ok(())
}

impl AsyncRead for Device {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().fd).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Device {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().fd).poll_write(cx, &bytes[..bytes.len().min(WRITE_LIMIT)])
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuse_numbered_and_agent_ports_before_opening_a_device() {
        for path in ["/dev/ttyV0.1", "/dev/vtcon/org.qemu.guest_agent.0"] {
            assert!(
                matches!(Device::open(Path::new(path),Path::new("/not-opened")),Err(e) if e.kind()==io::ErrorKind::InvalidInput)
            );
        }
    }
}
