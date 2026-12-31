use super::*;
use rustix::net::RecvAncillaryBuffer;
use rustix::net::RecvAncillaryMessage;
use rustix::net::RecvFlags;
use rustix::net::recvmsg;
use std::fs;
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::Interest;
use tokio::net::UnixDatagram;
use tokio::net::UnixListener;
use tokio::time::advance;
use tokio::time::timeout;

const STORE: &[u8] = b"FDSTORE=1\nFDNAME=chardev";
const REMOVE: &[u8] = b"FDSTOREREMOVE=1\nFDNAME=chardev";

fn notifications(root: &Path) -> io::Result<UnixDatagram> {
    UnixDatagram::bind(root.join("n"))
}

async fn receive(socket: &UnixDatagram, expected: &[u8]) -> Result<Option<Inherited>> {
    let mut bytes = [0; 128];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = socket
        .async_io(Interest::READABLE, || {
            recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut bytes)],
                &mut control,
                RecvFlags::empty(),
            )
            .map_err(io::Error::from)
        })
        .await?;
    assert_eq!(&bytes[..message.bytes], expected);
    let mut descriptors = Vec::new();
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = item {
            descriptors.extend(rights);
        }
    }
    assert_eq!(descriptors.len(), usize::from(expected == STORE));
    Ok(descriptors.pop().map(Inherited::from))
}

async fn run_until<T>(
    root: &Path,
    inherited: Option<Inherited>,
    check: impl Future<Output = Result<T>>,
) -> Result<T> {
    let config = Config {
        qemu_socket: root.join("q"),
        bridge_socket: root.join("b"),
    };
    let manager = Manager::new(root.join("n").as_os_str())?;
    tokio::select! {
        result = serve(config, manager, inherited) => {
            result?;
            anyhow::bail!("transport-drain stopped before the test finished.")
        }
        result = timeout(Duration::from_secs(30), check) => result?,
    }
}

async fn round_trip(guest: &mut UnixStream, bridge: &mut UnixStream) -> io::Result<()> {
    bridge.write_all(b"B").await?;
    assert_eq!(guest.read_u8().await?, b'B');
    guest.write_all(b"G").await?;
    assert_eq!(bridge.read_u8().await?, b'G');
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn start_offline_and_replace_both_streams_after_vm_shutdown() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let socket = notifications(root)?;
    run_until(root, None, async {
        receive(&socket, b"READY=1").await?;
        let mut bridge = UnixStream::connect(root.join("b")).await?;
        let qemu = UnixListener::bind(root.join("q"))?;
        advance(RETRY).await;
        let (mut guest, _) = qemu.accept().await?;
        let stored = receive(&socket, STORE).await?;
        round_trip(&mut guest, &mut bridge).await?;

        drop(guest);
        receive(&socket, REMOVE).await?;
        drop(stored);
        assert_eq!(bridge.read(&mut [0]).await?, 0);
        advance(RETRY).await;
        let (mut guest, _) = qemu.accept().await?;
        receive(&socket, STORE).await?;
        let mut bridge = UnixStream::connect(root.join("b")).await?;
        round_trip(&mut guest, &mut bridge).await?;
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn retry_failed_storage_while_draining_and_adopt_the_live_descriptor() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let initial = notifications(root)?;
    let (socket, stored, mut guest) = run_until(root, None, async {
        receive(&initial, b"READY=1").await?;
        fs::remove_file(root.join("n"))?;
        let qemu = UnixListener::bind(root.join("q"))?;
        advance(RETRY).await;
        let (mut guest, _) = qemu.accept().await?;
        let mut bridge = UnixStream::connect(root.join("b")).await?;
        round_trip(&mut guest, &mut bridge).await?;
        let socket = notifications(root)?;
        advance(RETRY).await;
        let stored = receive(&socket, STORE).await?.unwrap();
        Ok((socket, stored, guest))
    })
    .await?;

    // Closing the QEMU listener forces transport-drain to reuse its stored connection.
    run_until(root, Some(stored), async {
        receive(&socket, b"READY=1").await?;
        let mut bridge = UnixStream::connect(root.join("b")).await?;
        round_trip(&mut guest, &mut bridge).await?;
        drop(guest);
        receive(&socket, REMOVE).await?;
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn reject_the_wrong_peer_and_remove_a_dead_descriptor_before_readiness() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let socket = notifications(root)?;
    let qemu = UnixListener::bind(root.join("q"))?;
    let _other = UnixListener::bind(root.join("other"))?;
    let stored = Inherited::connect(root.join("q"))?;
    let (mut guest, _) = qemu.accept().await?;
    assert!(live_peer(&stored, &root.join("other")).is_err());
    guest.write_all(b"X").await?;
    assert!(live_peer(&stored, &root.join("q"))?);
    let mut byte = [0];
    std::io::Read::read_exact(&mut &stored, &mut byte)?;
    assert_eq!(&byte, b"X");
    drop(guest);
    run_until(root, Some(stored), async {
        receive(&socket, REMOVE).await?;
        receive(&socket, b"READY=1").await?;
        receive(&socket, STORE).await?;
        Ok(())
    })
    .await
}
