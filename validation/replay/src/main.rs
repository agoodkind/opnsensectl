mod wire;

use futures::io::AsyncRead;
use futures::io::AsyncWrite;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use wire::Decoder;
use wire::Event;
use yamux::Config;
use yamux::Connection;
use yamux::Mode;
use yamux::Stream;

type Check<T> = Result<T, &'static str>;

const CHUNK: usize = 16 * 1024;
const REQUESTS: usize = 89;

// In trial 93, Proxmox killed the drainer during a 64 MiB upload.
// STAGED matches how many bytes OPNsense saved before recovery.
const STAGED: usize = 20_480_000;

// Each pending read records how many bytes Yamux still expects.
// A timeout alone cannot show whether Yamux mistook a new request for file data.
#[derive(Default)]
struct Buffers {
    input: VecDeque<u8>,
    output: Vec<u8>,
    pending: usize,
}

#[derive(Default, Clone)]
struct Port(Rc<RefCell<Buffers>>);

impl AsyncRead for Port {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        dst: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut buf = self.0.borrow_mut();
        if buf.input.is_empty() {
            buf.pending = dst.len();
            return Poll::Pending;
        }
        let n = dst.len().min(buf.input.len());
        for (out, byte) in dst.iter_mut().zip(buf.input.drain(..n)) {
            *out = byte;
        }
        Poll::Ready(Ok(n))
    }
}

impl AsyncWrite for Port {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        src: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.borrow_mut().output.extend_from_slice(src);
        Poll::Ready(Ok(src.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct Endpoint {
    port: Port,
    mux: Connection<Port>,
}

impl Endpoint {
    fn new(mode: Mode) -> Self {
        let port = Port::default();
        let mux = Connection::new(port.clone(), Config::default(), mode);
        Self { port, mux }
    }

    fn open(&mut self) -> Stream {
        match self.mux.poll_new_outbound(&mut context()) {
            Poll::Ready(Ok(stream)) => stream,
            other => panic!("Cannot open request: {other:?}"),
        }
    }

    fn poll(&mut self) -> Option<Stream> {
        match self.mux.poll_next_inbound(&mut context()) {
            Poll::Pending => None,
            Poll::Ready(Some(Ok(stream))) => Some(stream),
            other => panic!("Unexpected session termination: {other:?}"),
        }
    }

    fn take_output(&mut self) -> Vec<u8> {
        assert!(self.poll().is_none(), "Unexpected extra stream");
        std::mem::take(&mut self.port.0.borrow_mut().output)
    }

    fn send(&mut self, stream: &mut Stream, data: &[u8]) -> Vec<u8> {
        let result = Pin::new(stream).poll_write(&mut context(), data);
        assert!(
            matches!(result, Poll::Ready(Ok(n)) if n == data.len()),
            "Short write: {result:?}"
        );
        self.take_output()
    }

    fn deliver(&mut self, data: &[u8]) -> Option<Stream> {
        self.port.0.borrow_mut().input.extend(data);
        let incoming = self.poll();
        if incoming.is_some() {
            assert!(self.poll().is_none(), "Unexpected second stream");
        }
        assert!(self.port.0.borrow().input.is_empty(), "Unread serial input");
        incoming
    }
}

fn context() -> Context<'static> {
    Context::from_waker(Waker::noop())
}

fn read(stream: &mut Stream, expected: &[u8]) {
    let mut bytes = vec![0; expected.len()];
    let result = Pin::new(stream).poll_read(&mut context(), &mut bytes);
    assert!(
        matches!(result, Poll::Ready(Ok(n)) if n == expected.len()),
        "Incomplete reply: {result:?}"
    );
    assert_eq!(bytes, expected);
}

struct Guest {
    endpoint: Endpoint,
    decoder: Decoder,
    recover: bool,
}

impl Guest {
    fn new(recover: bool) -> Self {
        Self {
            endpoint: Endpoint::new(Mode::Server),
            decoder: Decoder::default(),
            recover,
        }
    }

    fn receive(&mut self, bytes: &[u8]) -> Option<Stream> {
        let mut data = Vec::new();
        for &byte in bytes {
            match self.decoder.feed(byte) {
                Some(Event::Start) if self.recover => {
                    // Start a fresh Yamux session without reopening a serial device.
                    data.clear();
                    self.endpoint.mux = Connection::new(
                        self.endpoint.port.clone(),
                        Config::default(),
                        Mode::Server,
                    );
                }
                Some(Event::Byte(value)) => data.push(value),
                _ => {}
            }
        }
        self.endpoint.deliver(&data)
    }

    fn remaining(&self) -> usize {
        self.endpoint.port.0.borrow().pending
    }
}

fn checked_upload(
    host: &mut Endpoint,
    guest: &mut Guest,
    chunks: usize,
) -> Check<(Stream, Stream)> {
    assert!(chunks > 0);
    let mut source = host.open();
    let mut sink = None;
    let mut payload: Vec<_> = (0..=255).cycle().take(CHUNK).collect();
    for index in 0..chunks {
        let offset = (index * CHUNK) as u64;
        payload[..8].copy_from_slice(&offset.to_be_bytes());
        let frame = host.send(&mut source, &payload);
        let new_stream = guest.receive(&wire::encode(&frame));
        if index == 0 {
            sink = Some(new_stream.ok_or("Missing upload stream")?);
        } else {
            assert!(new_stream.is_none(), "Stream changed during upload");
        }
        let receiver = sink.as_mut().ok_or("Missing receiver")?;
        read(receiver, &payload);
        let ack = (offset + CHUNK as u64).to_be_bytes();
        let response = guest.endpoint.send(receiver, &ack);
        assert!(host.deliver(&response).is_none());
        read(&mut source, &ack);
    }
    Ok((source, sink.ok_or("Missing upload")?))
}

fn interrupt(guest: &mut Guest, keep: usize, chunks: usize) -> Check<(Stream, usize)> {
    let mut host = Endpoint::new(Mode::Client);
    let (mut upload, mut sink) = checked_upload(&mut host, guest, chunks)?;
    let payload: Vec<_> = (0..=255).cycle().take(CHUNK).collect();
    let frame = host.send(&mut upload, &payload);
    let header = frame
        .strip_suffix(&payload[..])
        .ok_or("Missing upload chunk")?;
    assert!(header.len() >= 12);
    assert_eq!(header[header.len() - 11], 0, "Expected a Yamux data frame");
    assert_eq!(&header[header.len() - 4..], &(CHUNK as u32).to_be_bytes());
    let prefix = wire::encode(&frame[..header.len() + keep]);
    assert!(guest.receive(&prefix).is_none());
    let remaining = CHUNK - keep;
    assert_eq!(
        guest.remaining(),
        remaining,
        "Yamux expected a different number of file bytes after interruption"
    );
    assert!(
        Pin::new(&mut sink)
            .poll_read(&mut context(), &mut [0; 1])
            .is_pending()
    );
    Ok((sink, remaining))
}

fn replay(recover: bool, keep: usize, chunks: usize) -> Check<usize> {
    let mut guest = Guest::new(recover);
    let device = guest.endpoint.port.clone();
    let (partial, mut outstanding) = interrupt(&mut guest, keep, chunks)?;
    let mut replies = 0;
    let mut host = Endpoint::new(Mode::Client);
    for i in 0..REQUESTS {
        if i % 20 == 0 {
            host = Endpoint::new(Mode::Client);
            assert!(guest.receive(&[wire::START]).is_none());
        }
        let mut request = host.open();
        let message = (i as u64).to_be_bytes();
        let data = host.send(&mut request, &message);
        let accepted = guest.receive(&wire::encode(&data));
        if let Some(mut stream) = accepted {
            read(&mut stream, &message);
            let answer = guest.endpoint.send(&mut stream, &message);
            assert!(host.deliver(&answer).is_none());
            read(&mut request, &message);
            replies += 1;
        } else {
            outstanding = outstanding
                .checked_sub(data.len())
                .ok_or("Request bytes exceeded missing upload bytes")?;
            assert_eq!(
                guest.remaining(),
                outstanding,
                "Yamux did not count request bytes toward an unfinished upload"
            );
            assert!(
                guest.endpoint.take_output().is_empty(),
                "Yamux sent a reply while waiting for file data"
            );
        }
    }
    assert!(Rc::ptr_eq(&device.0, &guest.endpoint.port.0));
    if replies == REQUESTS {
        checked_upload(&mut host, &mut guest, 32)?;
    }
    drop(partial);
    Ok(replies)
}

// Replay a single command or the VM runner's full recovery check.
// Each command uses a new Yamux stream, as a separate CLI process would.
#[derive(Clone, Copy)]
enum Sequence {
    Hostname,
    Recovery,
}

impl Sequence {
    fn run(self, host: &mut Endpoint, guest: &mut Guest) -> Check<()> {
        let count = match self {
            Self::Hostname => 1,
            Self::Recovery => 50,
        };
        for _ in 0..count {
            completed_request(host, guest, b"hostname", b"OPNsense.internal")?;
        }
        if matches!(self, Self::Recovery) {
            // Match the router's configuration size with synthetic binary data.
            let configuration: Vec<u8> = (0..=255).cycle().take(38_941).collect();
            completed_request(host, guest, b"config read", &configuration)?;
        }
        Ok(())
    }
}

fn completed_request(
    host: &mut Endpoint,
    guest: &mut Guest,
    command: &[u8],
    expected: &[u8],
) -> Check<()> {
    let mut request = host.open();
    let frame = host.send(&mut request, command);
    let mut stream = guest
        .receive(&wire::encode(&frame))
        .ok_or("Missing probe request")?;
    read(&mut stream, command);
    for chunk in expected.chunks(CHUNK) {
        let response = guest.endpoint.send(&mut stream, chunk);
        assert!(host.deliver(&response).is_none());
        read(&mut request, chunk);
    }
    drop(request);
    let close = host.take_output();
    assert!(!close.is_empty());
    assert!(guest.receive(&wire::encode(&close)).is_none());
    drop(stream);
    assert!(host.deliver(&guest.endpoint.take_output()).is_none());
    Ok(())
}

// Keep a transfer open inside the guest after the Proxmox bridge exits.
fn reuse_stream_numbers(recover: bool, sequence: Sequence) -> Check<bool> {
    let mut guest = Guest::new(recover);
    let port = guest.endpoint.port.clone();
    let mut old_host = Endpoint::new(Mode::Client);
    sequence.run(&mut old_host, &mut guest)?;
    let (pending, old_request) = checked_upload(&mut old_host, &mut guest, 1)?;
    let expected = match sequence {
        Sequence::Hostname => 3,
        Sequence::Recovery => 103,
    };
    assert_eq!(pending.id().val(), expected);
    drop(pending);
    drop(old_host);

    let mut host = Endpoint::new(Mode::Client);
    assert!(guest.receive(&[wire::START]).is_none());
    sequence.run(&mut host, &mut guest)?;
    let mut next = host.open();
    assert_eq!(next.id(), old_request.id());
    let request = b"next transfer";
    let frame = host.send(&mut next, request);
    let accepted = guest.receive(&wire::encode(&frame));
    assert!(Rc::ptr_eq(&port.0, &guest.endpoint.port.0));
    let success = if let Some(mut stream) = accepted {
        read(&mut stream, request);
        let response = guest.endpoint.send(&mut stream, request);
        assert!(host.deliver(&response).is_none());
        read(&mut next, request);
        true
    } else {
        // Yamux returns a GoAway frame with error code 1 for a protocol error.
        let response = guest.endpoint.take_output();
        assert_eq!(
            response,
            [0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            "Expected a protocol error for the duplicate stream"
        );
        false
    };
    drop(old_request);
    Ok(success)
}

fn check_reconnect() -> Check<()> {
    assert!(
        !reuse_stream_numbers(false, Sequence::Hostname)?,
        "Expected a duplicate stream after one successful request"
    );
    assert!(
        reuse_stream_numbers(true, Sequence::Hostname)?,
        "Recovery rejected the second request"
    );
    println!(
        "After a bridge restart, the first request succeeded in each run. Only a fresh session answered the second request."
    );
    Ok(())
}

fn check_after_confirmation() -> Check<()> {
    assert!(
        !reuse_stream_numbers(false, Sequence::Recovery)?,
        "Expected stream 103 to conflict after 51 replies"
    );
    assert!(
        reuse_stream_numbers(true, Sequence::Recovery)?,
        "Recovery rejected a transfer after 51 replies"
    );
    println!(
        "After 50 hostname replies and a configuration read, stream 103 conflicted without recovery. A fresh session accepted the next transfer."
    );
    Ok(())
}

fn check_partial_frames() -> Check<()> {
    for (keep, chunks) in [(256, 1), (4096, 1), (8192, STAGED / CHUNK)] {
        let stalled = replay(false, keep, chunks)?;
        assert_eq!(stalled, 0, "Yamux answered requests with recovery disabled");
        let recovered = replay(true, keep, chunks)?;
        assert_eq!(recovered, REQUESTS, "Recovery failed after {keep} bytes");
        println!(
            "Cut after {keep} bytes. Without recovery {stalled}/{REQUESTS} requests succeeded. With recovery {recovered}/{REQUESTS} succeeded."
        );
    }
    Ok(())
}

fn main() -> Check<()> {
    check_partial_frames()?;
    check_reconnect()?;
    check_after_confirmation()
}

#[test]
fn interrupted_upload() -> Check<()> {
    check_partial_frames()
}

#[test]
fn first_reply_before_duplicate_stream() -> Check<()> {
    check_reconnect()
}

#[test]
fn transfer_after_fifty_commands_and_config_read() -> Check<()> {
    check_after_confirmation()
}
