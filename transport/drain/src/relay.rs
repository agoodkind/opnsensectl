//! Drain QEMU even while the bridge or the guest stops reading.
use std::io;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

const READ_SIZE: usize = 64 * 1024;
const QUEUE_DEPTH: usize = 256;
const READ_BATCH: usize = 16;
// FreeBSD limits the guest serial input queue to 23,040 bytes at 115,200 baud.
const QEMU_WRITE_LIMIT: usize = 8192;

enum Disconnected {
    Qemu(io::Error),
    Bridge(io::Error),
}

pub async fn run<Q, B>(
    qemu: &mut Q,
    mut bridge: Option<B>,
    mut accept: impl AsyncFnMut() -> io::Result<B>,
) -> io::Result<()>
where
    Q: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            // Read pending guest data for the current client before replacing it.
            biased;
            end = drain(qemu, bridge.as_mut()) => match end {
                Disconnected::Bridge(error) => {
                    eprintln!("Closing the bridge connection. {error}");
                    bridge = None;
                }
                Disconnected::Qemu(error) => {
                    eprintln!("The QEMU connection ended. {error}");
                    return Ok(());
                }
            },
            // Replacing the client cancels both writers and drops its queue,
            // including the chunk the writer has already removed.
            next = accept() => bridge = Some(next?),
        }
    }
}

async fn drain<Q, B>(qemu: &mut Q, bridge: Option<&mut B>) -> Disconnected
where
    Q: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let Some(bridge) = bridge else {
        return read_qemu(qemu, None).await;
    };
    // Borrow the stream. Shutting down its write half would also disable
    // the descriptor that systemd retains for the next process.
    let (guest_output, guest_input) = tokio::io::split(qemu);
    let (requests, replies) = tokio::io::split(bridge);
    let (sender, receiver) = mpsc::channel(QUEUE_DEPTH);
    tokio::select! {
        end = read_qemu(guest_output, Some(sender)) => end,
        end = write_bridge(replies, receiver) => end,
        end = write_qemu(requests, guest_input) => end,
    }
}

async fn read_chunk(input: &mut (impl AsyncRead + Unpin), bytes: &mut [u8]) -> io::Result<usize> {
    match input.read(bytes).await? {
        0 => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        count => Ok(count),
    }
}

async fn read_qemu(
    mut qemu: impl AsyncRead + Unpin,
    sender: Option<mpsc::Sender<Box<[u8]>>>,
) -> Disconnected {
    let mut bytes = vec![0; READ_SIZE];
    loop {
        for _ in 0..READ_BATCH {
            let count = match read_chunk(&mut qemu, &mut bytes).await {
                Ok(count) => count,
                Err(error) => return Disconnected::Qemu(error),
            };
            if let Some(sender) = &sender
                && sender.try_send(bytes[..count].into()).is_err()
            {
                return Disconnected::Bridge(io::Error::other(
                    "transport-host cannot accept more queued bytes.",
                ));
            }
        }
        // Let the listener and both writers run even under continuous output.
        tokio::task::yield_now().await;
    }
}

async fn write_bridge(
    mut bridge: impl AsyncWrite + Unpin,
    mut queue: mpsc::Receiver<Box<[u8]>>,
) -> Disconnected {
    while let Some(bytes) = queue.recv().await {
        if let Err(error) = bridge.write_all(&bytes).await {
            return Disconnected::Bridge(error);
        }
    }
    Disconnected::Bridge(io::Error::other(
        "transport-host stopped accepting queued bytes.",
    ))
}

async fn write_qemu(
    mut bridge: impl AsyncRead + Unpin,
    mut qemu: impl AsyncWrite + Unpin,
) -> Disconnected {
    let mut bytes = [0; QEMU_WRITE_LIMIT];
    loop {
        let count = match read_chunk(&mut bridge, &mut bytes).await {
            Ok(count) => count,
            Err(error) => return Disconnected::Bridge(error),
        };
        if let Err(error) = qemu.write_all(&bytes[..count]).await {
            return Disconnected::Qemu(error);
        }
    }
}
