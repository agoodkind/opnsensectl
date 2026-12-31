use super::*;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use tokio::io::DuplexStream;
use tokio::io::duplex;
use tokio::sync::oneshot;
use tokio::time::advance;
use tokio::time::timeout;

async fn exercise<B: AsyncRead + AsyncWrite + Unpin>(
    capacity: usize,
    initial: Option<B>,
    check: impl AsyncFnOnce(DuplexStream, mpsc::Sender<B>) -> io::Result<()>,
) -> io::Result<()> {
    let (mut qemu, guest) = duplex(capacity);
    let (clients, mut listener) = mpsc::channel(1);
    let relay = run(&mut qemu, initial, async || {
        listener
            .recv()
            .await
            .ok_or(io::ErrorKind::BrokenPipe.into())
    });
    tokio::select! {
        result = relay => panic!("The relay stopped while the VM was running. {result:?}"),
        result = timeout(Duration::from_secs(30), check(guest, clients)) => result?,
    }
}

#[tokio::test(start_paused = true)]
async fn guest_output_continues_without_a_bridge() -> io::Result<()> {
    exercise::<DuplexStream>(1024, None, async |mut guest, _clients| {
        guest.write_all(&vec![1; 4 * 1024 * 1024]).await
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn a_stalled_reader_can_resume_after_six_seconds_without_losing_data() -> io::Result<()> {
    let (bridge, mut reader) = duplex(17);
    exercise(1024, Some(bridge), async move |mut guest, _clients| {
        let payload = b"frame".repeat(16_384);
        guest.write_all(&payload).await?;
        advance(Duration::from_secs(6)).await;
        let mut bytes = vec![0; payload.len()];
        reader.read_exact(&mut bytes).await?;
        assert_eq!(bytes, payload);
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn overflow_disconnects_the_bridge_and_keeps_draining() -> io::Result<()> {
    let (bridge, mut reader) = duplex(1);
    exercise(1, Some(bridge), async move |mut guest, clients| {
        guest.write_all(&vec![1; QUEUE_DEPTH * 4]).await?;
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await?;
        assert!(received.len() <= 1);

        let (replacement, mut reader) = duplex(1);
        clients.send(replacement).await.unwrap();
        reader.write_all(b"S").await?;
        assert_eq!(guest.read_u8().await?, b'S');
        guest.write_all(b"Y").await?;
        assert_eq!(reader.read_u8().await?, b'Y');
        Ok(())
    })
    .await
}

struct ObservedWriter<W> {
    inner: W,
    stalled: Option<oneshot::Sender<()>>,
    limit: usize,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ObservedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        assert!(bytes.len() <= self.limit);
        let result = Pin::new(&mut self.inner).poll_write(context, bytes);
        if result.is_pending()
            && let Some(signal) = self.stalled.take()
        {
            signal.send(()).unwrap();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

fn observe(
    stream: DuplexStream,
    stalled: Option<oneshot::Sender<()>>,
) -> impl AsyncRead + AsyncWrite {
    let (reader, writer) = tokio::io::split(stream);
    tokio::io::join(
        reader,
        ObservedWriter {
            inner: writer,
            stalled,
            limit: READ_SIZE,
        },
    )
}

#[tokio::test(start_paused = true)]
async fn replacement_discards_both_queued_and_dequeued_chunks() -> io::Result<()> {
    let (mut first, mut old) = duplex(1);
    first.write_all(b"_").await?;
    let (signal, stalled) = oneshot::channel();
    let first = observe(first, Some(signal));
    exercise(1, Some(first), async move |mut guest, clients| {
        guest.write_all(b"A").await?;
        stalled.await.unwrap();
        guest.write_all(b"BCD").await?;

        let (second, mut new) = duplex(8);
        clients.send(observe(second, None)).await.unwrap();
        new.write_all(b"S").await?;
        assert_eq!(guest.read_u8().await?, b'S');
        let mut remaining = Vec::new();
        old.read_to_end(&mut remaining).await?;
        assert_eq!(remaining, b"_");
        guest.write_all(b"new").await?;
        let mut bytes = [0; 3];
        new.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"new");
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn replacement_cancels_the_old_upload_while_qemu_keeps_writing() -> io::Result<()> {
    let (first, mut old) = duplex(8);
    exercise(1, Some(first), async move |mut guest, clients| {
        old.write_all(b"abc").await?;
        assert_eq!(guest.read_u8().await?, b'a');
        guest.write_all(b"X").await?;
        assert_eq!(old.read_u8().await?, b'X');
        let (second, mut new) = duplex(8);
        clients.send(second).await.unwrap();
        assert_eq!(old.read(&mut [0]).await?, 0);
        new.write_all(b"Z").await?;
        assert_eq!(guest.read_u8().await?, b'b');
        assert_eq!(guest.read_u8().await?, b'Z');
        Ok(())
    })
    .await
}

#[tokio::test]
async fn qemu_writes_preserve_bytes_across_short_writes_and_never_exceed_8192() -> io::Result<()> {
    let payload = b"coalesced bridge requests".repeat(2048);
    let (inner, mut guest) = duplex(73);
    let writer = ObservedWriter {
        inner,
        stalled: None,
        limit: 8192,
    };
    let mut received = Vec::new();
    let (end, read) = tokio::join!(
        write_qemu(payload.as_slice(), writer),
        guest.read_to_end(&mut received),
    );
    read?;
    assert!(matches!(end, Disconnected::Bridge(_)));
    assert_eq!(received, payload);
    Ok(())
}
