use crate::device::WRITE_LIMIT;
use std::future::Future;
use std::io;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::DuplexStream;
use tokio::io::ReadHalf;
use tokio::io::WriteHalf;
use tokio::io::duplex;
use tokio::io::split;
use tokio::sync::mpsc;
use tokio::time::timeout;
use transport_core::ACK;
use transport_core::Decoder;
use transport_core::Event;
use transport_core::SessionId;
use transport_core::encode;
use transport_core::marker;

const CAPACITY: usize = 256 * 1024;
const HANDSHAKE: Duration = Duration::from_millis(1500);
const READY: [u8; 16] = [0; 16];

// FreeBSD accepts 23,040 bytes at 115,200 baud. Limit all streams together,
// including escape sequences and protocol headers, before QEMU buffers writes.
const WINDOW: usize = 16 * 1024;
const BLOCK: usize = 4096;

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Host,
    Guest,
}

fn invalid_ack() -> End {
    End::Broken(io::Error::new(
        io::ErrorKind::InvalidData,
        "Unexpected serial acknowledgment",
    ))
}

struct Receiver<R> {
    input: R,
    decoder: Decoder,
    raw: Box<[u8; WRITE_LIMIT]>,
    cursor: usize,
    end: usize,
}

impl<R: AsyncRead + Unpin> Receiver<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            decoder: Decoder::default(),
            raw: Box::new([0; WRITE_LIMIT]),
            cursor: 0,
            end: 0,
        }
    }

    async fn fill(&mut self) -> io::Result<()> {
        if self.cursor == self.end {
            self.end = self.input.read(&mut self.raw[..]).await?;
            self.cursor = 0;
            if self.end == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }

    fn next(&mut self) -> io::Result<Option<Event>> {
        let byte = self.raw[self.cursor];
        self.cursor += 1;
        self.decoder.feed(byte)
    }

    async fn wait_for(&mut self, expected: Option<SessionId>) -> io::Result<SessionId> {
        loop {
            self.fill().await?;
            match self.next() {
                Ok(Some(Event::Start(id)))
                    if id != SessionId::from_bytes(READY) && expected.is_none_or(|e| id == e) =>
                {
                    return Ok(id);
                }
                Ok(_) => {}
                Err(error) => eprintln!("Waiting for a new serial session: {error}"),
            }
        }
    }

    async fn read_session(
        &mut self,
        mut destination: WriteHalf<DuplexStream>,
        side: Side,
        signals: mpsc::Sender<()>,
    ) -> io::Result<End> {
        let mut consumed = 0;
        let mut data = Vec::with_capacity(WRITE_LIMIT);
        loop {
            self.fill().await?;
            data.clear();
            let count = self.end - self.cursor;
            while self.cursor < self.end {
                match self.next() {
                    Ok(Some(Event::Start(id))) => return Ok(End::Restart(id)),
                    Ok(Some(Event::Data(b))) => data.push(b),
                    Ok(Some(Event::Acknowledged)) => {
                        if side != Side::Host || signals.try_send(()).is_err() {
                            return Ok(invalid_ack());
                        }
                    }
                    Ok(None) => {}
                    Err(err) => return Ok(End::Broken(err)),
                }
            }
            if side == Side::Guest {
                consumed += count;
                while consumed >= BLOCK {
                    if signals.try_send(()).is_err() {
                        return Ok(invalid_ack());
                    }
                    consumed -= BLOCK;
                }
            }
            if !data.is_empty() {
                match timeout(HANDSHAKE, destination.write_all(&data)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Ok(End::Broken(err)),
                    Err(_) => {
                        return Ok(End::Broken(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Session stopped reading serial input",
                        )));
                    }
                }
            }
        }
    }
}

enum End {
    Restart(SessionId),
    Broken(io::Error),
}

async fn send_marker(w: &mut (impl AsyncWrite + Unpin), id: SessionId) -> io::Result<()> {
    w.write_all(&marker(id)).await?;
    w.flush().await
}

async fn write_session(
    mut input: ReadHalf<DuplexStream>,
    out: &mut (impl AsyncWrite + Unpin),
    side: Side,
    mut signals: mpsc::Receiver<()>,
) -> io::Result<End> {
    let mut plain = vec![0; WRITE_LIMIT];
    let mut packet = Vec::with_capacity(2 * WRITE_LIMIT);
    let mut available = WINDOW;
    loop {
        let n = match side {
            Side::Host => input.read(&mut plain).await?,
            Side::Guest => tokio::select! {
                biased;
                Some(()) = signals.recv() => {
                    out.write_all(&ACK).await?;
                    out.flush().await?;
                    continue;
                }
                result = input.read(&mut plain) => result?,
            },
        };
        if n == 0 {
            return Ok(End::Broken(io::ErrorKind::BrokenPipe.into()));
        }
        packet.clear();
        encode(&plain[..n], &mut packet);
        let mut remaining = &packet[..];
        while !remaining.is_empty() {
            let mut size = remaining.len().min(WRITE_LIMIT);
            if side == Side::Host {
                if available == 0 {
                    match timeout(HANDSHAKE, signals.recv()).await {
                        Ok(Some(())) => available += BLOCK,
                        Ok(None) => return Ok(invalid_ack()),
                        Err(_) => {
                            return Ok(End::Broken(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Guest transport did not acknowledge serial input",
                            )));
                        }
                    }
                }
                size = size.min(available);
                available -= size;
            }
            out.write_all(&remaining[..size]).await?;
            remaining = &remaining[size..];
        }
        out.flush().await?;
    }
}

async fn run_session<
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: Future<Output = io::Result<()>>,
>(
    reader: &mut Receiver<R>,
    writer: &mut W,
    run: impl FnOnce(DuplexStream) -> F,
    side: Side,
) -> io::Result<End> {
    let (local, service) = duplex(CAPACITY);
    let (rx, tx) = split(local);
    let (signals, events) = mpsc::channel(WINDOW / BLOCK);
    tokio::select! {
        end=reader.read_session(tx,side,signals)=>end,
        end=write_session(rx,writer,side,events)=>end,
        result=run(service)=>Ok(End::Broken(match result{
            Err(err)=>err,
            Ok(())=>io::Error::new(io::ErrorKind::ConnectionAborted,"Multiplexer stopped"),
        })),
    }
}

/// Keep a single device open while replacing interrupted sessions.
pub async fn guest<T, F>(device: T, mut run: impl FnMut(DuplexStream) -> F) -> io::Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = io::Result<()>>,
{
    let (input, mut writer) = split(device);
    let mut reader = Receiver::new(input);
    let ready = SessionId::from_bytes(READY);
    let mut next = None;
    loop {
        let id = match next.take() {
            Some(id) => id,
            None => {
                send_marker(&mut writer, ready).await?;
                reader.wait_for(None).await?
            }
        };
        send_marker(&mut writer, id).await?;
        match run_session(&mut reader, &mut writer, &mut run, Side::Guest).await? {
            End::Restart(fresh) if fresh != ready => next = Some(fresh),
            End::Restart(_) => {}
            End::Broken(err) => eprintln!("Guest serial session ended: {err}"),
        }
    }
}

/// Ignore delayed guest output until the guest acknowledges this connection.
pub async fn host<T, F>(device: T, run: impl FnOnce(DuplexStream) -> F) -> io::Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = io::Result<()>>,
{
    let (input, mut writer) = split(device);
    let mut reader = Receiver::new(input);
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    if bytes == READY {
        return Err(io::Error::other("Cannot reserve a serial session ID"));
    }
    let token = SessionId::from_bytes(bytes);
    timeout(HANDSHAKE, async {
        tokio::try_join!(
            send_marker(&mut writer, token),
            reader.wait_for(Some(token))
        )?;
        Ok::<(), io::Error>(())
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Guest did not acknowledge the serial session",
        )
    })??;
    match run_session(&mut reader, &mut writer, run, Side::Host).await? {
        End::Broken(err) => Err(err),
        End::Restart(_) => Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "Guest requested a new session",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    #[tokio::test(start_paused = true)]
    async fn host_waits_for_guest_reads_before_overrunning_freebsd_input() -> io::Result<()> {
        let (mut peer, device) = duplex(64 * 1024);
        let writer = tokio::spawn(host(device, |mut app| async move {
            // Zeros require two serial bytes per input byte.
            app.write_all(&vec![0; 32 * 1024]).await?;
            std::future::pending().await
        }));
        let mut opening = [0; 37];
        peer.read_exact(&mut opening).await?;
        peer.write_all(&opening).await?;
        let mut window = [0; 16 * 1024];
        peer.read_exact(&mut window).await?;
        assert!(
            timeout(Duration::from_millis(1), peer.read_u8())
                .await
                .is_err()
        );
        peer.write_all(&[255, 3]).await?;
        let mut next = [0; 4096];
        peer.read_exact(&mut next).await?;
        assert_eq!(next, window[..4096]);
        assert!(
            timeout(Duration::from_millis(1), peer.read_u8())
                .await
                .is_err()
        );
        let error = writer.await?.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_during_handshake_and_while_waiting_for_serial_input() -> io::Result<()> {
        for is_host in [true, false] {
            let (mut peer, device) = duplex(128);
            let start = tokio::time::Instant::now();
            let task = tokio::spawn(async move {
                if is_host {
                    host(device, |_| async {
                        panic!("Host accepted an incomplete handshake")
                    })
                    .await
                } else {
                    guest(device, |mut stream| async move {
                        let _byte = stream.read_u8().await?;
                        panic!("Unexpected data while idle");
                    })
                    .await
                }
            });
            let mut packet = marker(SessionId::from_bytes(READY));
            peer.read_exact(&mut packet).await?;
            if !is_host {
                let session = marker(SessionId::from_bytes([1; 16]));
                peer.write_all(&session).await?;
                peer.read_exact(&mut packet).await?;
                assert_eq!(packet, session);
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(peer.read(&mut packet).await?, 0);
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn replace_partial_sessions_on_one_device() -> io::Result<()> {
        let (mut peer, device) = duplex(256);
        let count = Arc::new(AtomicUsize::new(0));
        let sessions = count.clone();
        let guest = tokio::spawn(guest(device, move |io| {
            sessions.fetch_add(1, Ordering::SeqCst);
            async move {
                let (mut read, mut write) = split(io);
                tokio::io::copy(&mut read, &mut write).await?;
                Ok(())
            }
        }));
        let mut reply = marker(SessionId::from_bytes(READY));
        peer.read_exact(&mut reply).await?;
        for i in 1..=5 {
            let request = marker(SessionId::from_bytes([i; 16]));
            peer.write_all(&request).await?;
            peer.read_exact(&mut reply).await?;
            assert_eq!(request, reply);
            peer.write_all(&[42, 255]).await?;
            assert_eq!(peer.read_u8().await?, 42);
        }
        assert_eq!(count.load(Ordering::SeqCst), 5);
        drop(peer);
        assert_eq!(
            guest.await?.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stale_acknowledgment_cannot_start_a_client_session() -> io::Result<()> {
        let (mut peer, host_port) = duplex(256);
        peer.write_all(&marker(SessionId::from_bytes([5; 16])))
            .await?;
        let result = host(host_port, |_| async {
            panic!("Client accepted an old acknowledgment")
        })
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        Ok(())
    }
}
