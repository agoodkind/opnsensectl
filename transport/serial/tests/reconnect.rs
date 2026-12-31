use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::DuplexStream;
use tokio::io::duplex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use transport_core::Connector;
use transport_core::Routes;
use transport_core::Service;
use transport_core::ServiceId;
use transport_core::SessionId;
use transport_core::encode;
use transport_core::marker;
use transport_serial::Client;
use transport_serial::run_guest;
use transport_serial::run_host;

const CHUNK: usize = 16 * 1024;
const PROBES: usize = 89;
const DEADLINE: Duration = Duration::from_secs(4);
type Opened = (PathBuf, DuplexStream);
type Requests = mpsc::Sender<Client<DuplexStream>>;

struct Apps(mpsc::Sender<Opened>);

impl Connector for Apps {
    type Stream = DuplexStream;
    async fn open(&self, path: &Path) -> io::Result<DuplexStream> {
        let (channel, app) = duplex(CHUNK);
        self.0
            .send((path.to_owned(), app))
            .await
            .map_err(io::Error::other)?;
        Ok(channel)
    }
}

fn service(name: &str) -> io::Result<Service> {
    Ok(Service {
        id: ServiceId::try_from(name.to_owned())?,
        socket: Path::new("/run").join(name),
    })
}

fn fixture() -> io::Result<(DuplexStream, mpsc::Receiver<Opened>)> {
    let (host, guest) = duplex(4096);
    let (connections, opened) = mpsc::channel(64);
    let routes = Routes::new(vec![service("files")?, service("echo")?])?;
    tokio::spawn(run_guest(guest, routes, Apps(connections)));
    Ok((host, opened))
}

async fn open(
    requests: &Requests,
    apps: &mut mpsc::Receiver<Opened>,
    name: &str,
) -> io::Result<(DuplexStream, DuplexStream)> {
    let (client, local) = duplex(CHUNK);
    let dest = service(name)?;
    requests
        .send(Client {
            service: dest.id,
            local,
        })
        .await
        .map_err(io::Error::other)?;
    let (path, app) = apps.recv().await.ok_or(io::ErrorKind::BrokenPipe)?;
    assert_eq!(path, dest.socket);
    Ok((client, app))
}

async fn exchange(
    requests: &Requests,
    apps: &mut mpsc::Receiver<Opened>,
    data: &[u8],
) -> io::Result<()> {
    let (mut client, mut app) = open(requests, apps, "echo").await?;
    let send = async {
        client.write_all(data).await?;
        client.shutdown().await?;
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await?;
        assert_eq!(reply, data);
        Ok::<_, io::Error>(())
    };
    let reply = async {
        let mut request = Vec::new();
        app.read_to_end(&mut request).await?;
        assert_eq!(request, data);
        app.write_all(&request).await?;
        app.shutdown().await
    };
    tokio::try_join!(send, reply)?;
    Ok(())
}

async fn connected<F, Fut>(port: &mut DuplexStream, check: F) -> io::Result<()>
where
    F: FnOnce(Requests) -> Fut,
    Fut: Future<Output = io::Result<()>>,
{
    let (ready, started) = oneshot::channel();
    let host = run_host(port, |tx| assert!(ready.send(tx).is_ok()));
    tokio::select! {
        result = host => result,
        result = timeout(DEADLINE, async { check(started.await.map_err(io::Error::other)?).await }) => result?,
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_upload_does_not_block_another_service() -> io::Result<()> {
    let (mut port, mut apps) = fixture()?;
    connected(&mut port, |requests| async move {
        let (mut uploader, mut sink) = open(&requests, &mut apps, "files").await?;
        let data = (0..=255).cycle().take(1024 * 1024).collect::<Vec<u8>>();
        let write = async {
            uploader.write_all(&data).await?;
            uploader.shutdown().await
        };
        let read = async {
            let mut received = vec![0; 1];
            sink.read_exact(&mut received).await?;
            exchange(&requests, &mut apps, &data[..99_750]).await?;
            sink.read_to_end(&mut received).await?;
            assert_eq!(received, data);
            Ok::<(), io::Error>(())
        };
        tokio::try_join!(write, read)?;
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn replace_live_stream_after_one_or_fifty_one_replies() -> io::Result<()> {
    let (mut port, mut apps) = fixture()?;
    for replies in [1, 51] {
        for round in 0..2 {
            let opened = &mut apps;
            connected(&mut port, |requests| async move {
                for i in 0..replies {
                    if i == 50 {
                        exchange(&requests, opened, &vec![42; 38_941]).await?;
                    } else {
                        exchange(&requests, opened, b"hostname").await?;
                    }
                }
                let (mut client, mut app) = open(&requests, opened, "files").await?;
                client.write_u8(round).await?;
                assert_eq!(app.read_u8().await?, round);
                app.write_u8(round).await?;
                assert_eq!(client.read_u8().await?, round);
                Ok(())
            })
            .await?;
        }
    }
    Ok(())
}

// A Yamux data header declares a complete body before the link loses any bytes.
fn frame(stream: u32, open: bool, bytes: &[u8]) -> Vec<u8> {
    let mut packet = vec![0, 0, 0, u8::from(open)];
    packet.extend_from_slice(&stream.to_be_bytes());
    packet.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    packet.extend_from_slice(bytes);
    packet
}

async fn write_raw(port: &mut DuplexStream, bytes: &[u8]) -> io::Result<()> {
    let mut encoded = Vec::new();
    encode(bytes, &mut encoded);
    port.write_all(&encoded).await
}

async fn interrupted_upload(
    port: &mut DuplexStream,
    apps: &mut mpsc::Receiver<Opened>,
    keep: usize,
) -> io::Result<DuplexStream> {
    let start = marker(SessionId::from_bytes([1; 16]));
    let mut response = [0; 37];
    port.read_exact(&mut response).await?;
    assert_eq!(response, marker(SessionId::from_bytes([0; 16])));
    port.write_all(&start).await?;
    port.read_exact(&mut response).await?;
    assert_eq!(response, start);
    write_raw(port, &frame(1, true, b"VSP\x01\x05files!")).await?;
    let (path, mut app) = apps.recv().await.ok_or(io::ErrorKind::BrokenPipe)?;
    assert_eq!(path, Path::new("/run/files"));
    assert_eq!(app.read_u8().await?, b'!');
    let partial = frame(1, false, &vec![17; CHUNK]);
    write_raw(port, &partial[..12 + keep]).await?;
    Ok(app)
}

#[tokio::test(start_paused = true)]
async fn missing_session_marker_turns_new_requests_into_old_upload_bytes() -> io::Result<()> {
    for keep in [256, 4096, 8192] {
        let (mut port, mut apps) = fixture()?;
        let mut sink = interrupted_upload(&mut port, &mut apps, keep).await?;
        let mut probes = Vec::new();
        for i in 0..PROBES {
            let mut request = b"VSP\x01\x04echo".to_vec();
            request.extend_from_slice(&(i as u64).to_be_bytes());
            probes.extend(frame(1 + 2 * (i as u32 % 20), true, &request));
        }
        write_raw(&mut port, &probes).await?;
        let outstanding = CHUNK - keep - probes.len();
        write_raw(&mut port, &vec![99; outstanding]).await?;
        let mut upload = vec![0; CHUNK];
        timeout(DEADLINE, sink.read_exact(&mut upload)).await??;
        assert_eq!(&upload[..keep], vec![17; keep]);
        assert_eq!(&upload[keep..keep + probes.len()], probes);
        assert_eq!(&upload[keep + probes.len()..], vec![99; outstanding]);
        assert!(apps.is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn fresh_markers_restore_all_eighty_nine_requests_after_each_cut() -> io::Result<()> {
    for keep in [256, 4096, 8192] {
        let (mut port, mut apps) = fixture()?;
        let mut sink = interrupted_upload(&mut port, &mut apps, keep).await?;
        for start in (0..PROBES).step_by(20) {
            let opened = &mut apps;
            connected(&mut port, |requests| async move {
                for i in start..(start + 20).min(PROBES) {
                    exchange(&requests, opened, &(i as u64).to_be_bytes()).await?;
                }
                Ok(())
            })
            .await?;
        }
        let mut extra = Vec::new();
        timeout(DEADLINE, sink.read_to_end(&mut extra)).await??;
        assert!(extra.is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_peer_forces_a_fresh_session_before_five_seconds() -> io::Result<()> {
    let (mut peer, device) = duplex(CHUNK);
    let (ready, started) = oneshot::channel::<Requests>();
    let host = tokio::spawn(run_host(device, |clients| {
        assert!(ready.send(clients).is_ok())
    }));
    let mut request = [0; 37];
    peer.read_exact(&mut request).await?;
    peer.write_all(&request).await?;
    let clients = started.await.map_err(io::Error::other)?;
    let (_app, local) = duplex(CHUNK);
    clients
        .send(Client {
            service: service("files")?.id,
            local,
        })
        .await
        .map_err(io::Error::other)?;
    let error = timeout(DEADLINE, host).await??.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("files"));
    assert!(clients.is_closed());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn replacement_request_cannot_complete_the_old_file() -> io::Result<()> {
    let keep = CHUNK / 2;
    let (mut port, mut apps) = fixture()?;
    let old = interrupted_upload(&mut port, &mut apps, keep).await?;
    let header = b"VSP\x01\x04echo";
    let mut request = header.to_vec();
    request.resize(CHUNK - keep - 12, 73);
    let next = frame(1, true, &request);
    assert_eq!(next.len(), CHUNK - keep);
    port.write_all(&marker(SessionId::from_bytes([2; 16])))
        .await?;
    write_raw(&mut port, &next).await?;
    let mut stale = Vec::new();
    timeout(DEADLINE, old.take(CHUNK as u64).read_to_end(&mut stale)).await??;
    if !stale.is_empty() {
        assert_eq!(stale.len(), CHUNK);
        assert_eq!(&stale[..keep], vec![17; keep]);
        assert_eq!(&stale[keep..], next);
        panic!("Yamux appended an entire replacement request to an interrupted upload");
    }
    let (path, mut new) = timeout(DEADLINE, apps.recv())
        .await?
        .ok_or(io::ErrorKind::BrokenPipe)?;
    assert_eq!(path, Path::new("/run/echo"));
    let mut data = vec![0; request.len() - header.len()];
    timeout(DEADLINE, new.read_exact(&mut data)).await??;
    assert_eq!(data, &request[header.len()..]);
    Ok(())
}
