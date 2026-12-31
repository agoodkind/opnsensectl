use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_core::transfer::Receipt;
use opnsense_proto::Client;
use opnsense_proto::v1;
use opnsensed::config::Config;
use opnsensed::rpc::Daemon;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::DuplexStream;
use tokio::io::ReadBuf;
use tokio::io::duplex;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use transport_core::Connector;
use transport_core::Routes;
use transport_core::Service;
use transport_core::ServiceId;
use transport_local::Listener;
use transport_serial::run_guest;
use transport_serial::run_host;
use v1::download_response::Body as Download;
use v1::upload_request::Body as Upload;
use v1::upload_response::Body as Acknowledgment;

const LIMIT: Duration = Duration::from_secs(5);
const SERIAL_READ: usize = 3;

struct FragmentedPort(DuplexStream);

impl AsyncRead for FragmentedPort {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut bytes = [0; SERIAL_READ];
        let size = output.remaining().min(bytes.len());
        let mut fragment = ReadBuf::new(&mut bytes[..size]);
        std::task::ready!(Pin::new(&mut self.0).poll_read(context, &mut fragment))?;
        output.put_slice(fragment.filled());
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FragmentedPort {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, input)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

struct Hold {
    marker: Vec<u8>,
    send_prefix: bool,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

type ResponseGate = Arc<Mutex<Option<Hold>>>;

struct Router(ResponseGate);

impl Connector for Router {
    type Stream = UnixStream;

    async fn open(&self, path: &Path) -> io::Result<Self::Stream> {
        let daemon = UnixStream::connect(path).await?;
        let (routed, relay) = UnixStream::pair()?;
        let gate = self.0.clone();
        tokio::spawn(async move {
            let (mut request, output) = relay.into_split();
            let (response, mut input) = daemon.into_split();
            let upstream = async {
                tokio::io::copy(&mut request, &mut input).await?;
                input.shutdown().await
            };
            if let Err(error) = tokio::try_join!(upstream, relay_responses(response, output, gate))
            {
                eprintln!("Test serial relay ended. {error}");
            }
        });
        Ok(routed)
    }
}

// Withhold a complete HTTP/2 DATA frame or its last byte before the serial write.
async fn relay_responses(
    mut read: impl AsyncRead + Unpin,
    mut write: impl AsyncWrite + Unpin,
    gate: ResponseGate,
) -> io::Result<()> {
    let mut header = [0_u8; 9];
    while read.read(&mut header[..1]).await? != 0 {
        read.read_exact(&mut header[1..]).await?;
        let size = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        let mut data = vec![0; size];
        read.read_exact(&mut data).await?;
        let hold = {
            let mut selected = gate
                .lock()
                .map_err(|_| io::Error::other("Response gate poisoned"))?;
            if header[3] == 0
                && selected.as_ref().is_some_and(|hold| {
                    data.windows(hold.marker.len())
                        .any(|window| window == hold.marker)
                })
            {
                selected.take()
            } else {
                None
            }
        };
        if let Some(hold) = hold {
            if hold.send_prefix {
                write.write_all(&header).await?;
                write.write_all(&data[..data.len() - 1]).await?;
            }
            hold.reached
                .send(())
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            hold.release.await.map_err(io::Error::other)?;
            if hold.send_prefix {
                write.write_all(&data[data.len() - 1..]).await?;
                continue;
            }
        }
        write.write_all(&header).await?;
        write.write_all(&data).await?;
    }
    write.shutdown().await
}

struct SerialManagement {
    tasks: JoinSet<Result<()>>,
    directory: tempfile::TempDir,
    host_socket: PathBuf,
    gate: ResponseGate,
}

impl SerialManagement {
    async fn start() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let config = Config {
            socket: base.join("daemon.sock"),
            control: base.join("control"),
            executable: base.join("opnsensed"),
            releases_dir: base.join("releases"),
            state_dir: base.join("state"),
            transfer_dir: base.join("transfer"),
            configuration: base.join("config.xml"),
            backup_dir: base.join("backups"),
            read_roots: vec![base.clone()],
            write_roots: vec![base.clone()],
            transfer_timeout_ms: 15_000,
            verification_timeout_ms: 5000,
            shutdown_timeout_ms: 5000,
        };
        fs::write(
            &config.configuration,
            b"<opnsense><system><hostname>router</hostname></system></opnsense>",
        )?;
        let daemon_listener = Listener::bind(&config.socket)?;
        let service = Service {
            id: ServiceId::try_from("opnsense".to_owned())?,
            socket: config.socket.clone(),
        };
        let daemon = Daemon::new(config, CancellationToken::new())?;
        let host_socket = base.join("host.sock");
        let host_listener = Listener::bind(&host_socket)?;
        let mut tasks = JoinSet::new();
        tasks.spawn(daemon.serve(daemon_listener));
        let (host_port, guest_port) = duplex(4096);
        let gate = ResponseGate::default();
        let guest_router = Router(gate.clone());
        let routes = Routes::new(vec![service.clone()])?;
        tasks.spawn(async move { Ok(run_guest(guest_port, routes, guest_router).await?) });
        let (ready, wait) = oneshot::channel();
        tasks.spawn(async move {
            run_host(FragmentedPort(host_port), |requests| {
                let _ = ready.send(requests);
            })
            .await?;
            Ok(())
        });
        let requests = timeout(LIMIT, wait).await??;
        tasks.spawn(async move {
            loop {
                let local = host_listener.accept().await?;
                requests
                    .send(transport_serial::Client {
                        service: service.id.clone(),
                        local,
                    })
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("The serial host stopped accepting connections")
                    })?;
            }
        });
        Ok(Self {
            tasks,
            directory,
            host_socket,
            gate,
        })
    }

    fn hold(
        &self,
        marker: &[u8],
        send_prefix: bool,
    ) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>)> {
        let (reached, wait) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let mut selected = self
            .gate
            .lock()
            .map_err(|_| io::Error::other("Response gate poisoned"))?;
        assert!(selected.is_none() && !marker.is_empty());
        *selected = Some(Hold {
            marker: marker.to_vec(),
            send_prefix,
            reached,
            release,
        });
        Ok((wait, resume))
    }

    async fn connect(&self) -> Result<Client> {
        Client::connect(&self.host_socket, LIMIT).await
    }

    async fn close(mut self) {
        self.tasks.shutdown().await;
    }
}

#[tokio::test]
async fn fragmented_transfer_reports_one_receipt_after_the_last_serial_bytes() -> Result<()> {
    timeout(LIMIT, fragmented_download()).await?
}

async fn fragmented_download() -> Result<()> {
    let lab = SerialManagement::start().await?;
    let source = lab.directory.path().join("download");
    let bytes = (0_u8..=255).cycle().take(4096).collect::<Vec<_>>();
    fs::write(&source, &bytes)?;
    let expected = Receipt::from_bytes(&bytes);
    let (withheld, release) = lab.hold(expected.sha256_hex.as_bytes(), true)?;
    let client = lab.connect().await?;
    let mut incoming = client
        .transfers()
        .download(v1::DownloadRequest {
            source: Some(v1::download_request::Source::File(
                source.to_string_lossy().into_owned(),
            )),
        })
        .await?
        .into_inner();
    assert!(
        matches!(incoming.message().await?.and_then(|frame| frame.body),
            Some(Download::TotalBytes(size)) if size == expected.total_bytes)
    );
    assert!(
        matches!(incoming.message().await?.and_then(|frame| frame.body),
            Some(Download::Chunk(chunk)) if chunk.offset == 0 && chunk.data == bytes)
    );
    withheld.await?;
    tokio::select! {
        biased;
        reply = incoming.message() => anyhow::bail!("Receipt arrived before its last byte: {reply:?}"),
        _ = std::future::ready(()) => {}
    }
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("The relay dropped the withheld transfer receipt"))?;
    let receipt = incoming.message().await?.and_then(|frame| frame.body);
    assert_eq!(
        receipt,
        Some(Download::Finish(v1::Receipt {
            total_bytes: expected.total_bytes,
            sha256: expected.sha256_hex,
        }))
    );
    assert!(incoming.message().await?.is_none());
    lab.close().await;
    Ok(())
}

#[tokio::test]
async fn cancellation_and_a_new_serial_request_complete_while_an_upload_ack_is_held() -> Result<()>
{
    timeout(LIMIT, delayed_upload()).await?
}

async fn delayed_upload() -> Result<()> {
    let lab = SerialManagement::start().await?;
    let target = lab.directory.path().join("upload");
    fs::write(&target, b"prior destination")?;
    let bytes = vec![0; 4096];
    let expected = Receipt::from_bytes(&bytes);
    let client = lab.connect().await?;
    let (send, frames) = mpsc::channel(4);
    send.send(v1::UploadRequest {
        body: Some(Upload::Start(v1::Upload {
            target: Some(v1::upload::Target::File(
                target.to_string_lossy().into_owned(),
            )),
            total_bytes: expected.total_bytes,
            sha256: expected.sha256_hex.clone(),
            mode: 0o600,
            resume_id: None,
        })),
    })
    .await?;
    let mut incoming = client
        .transfers()
        .upload(ReceiverStream::new(frames))
        .await?
        .into_inner();
    let Some(Acknowledgment::Progress(start)) =
        incoming.message().await?.and_then(|frame| frame.body)
    else {
        anyhow::bail!("Missing initial upload offset");
    };
    assert_eq!(start.received_offset, 0);
    let id = start.transfer_id;
    let (withheld, release) = lab.hold(id.as_bytes(), false)?;
    send.send(v1::UploadRequest {
        body: Some(Upload::Chunk(v1::Chunk {
            offset: 0,
            data: bytes,
        })),
    })
    .await?;
    withheld.await?;

    let cancel = async {
        let peer = lab.connect().await?;
        let result = peer
            .transfers()
            .cancel(v1::CancelRequest {
                transfer_id: id.clone(),
            })
            .await?;
        ensure!(
            result.into_inner().removed,
            "Cancellation did not remove the upload"
        );
        Ok(())
    };
    let query = async {
        let peer = lab.connect().await?;
        let mut values = peer
            .configuration()
            .query(v1::QueryRequest {
                xpath: "/opnsense/system/hostname/text()".to_owned(),
            })
            .await?
            .into_inner();
        assert_eq!(
            values.message().await?.context("Missing hostname")?.value,
            "router"
        );
        assert!(values.message().await?.is_none());
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(cancel, query)?;
    tokio::select! {
        biased;
        reply = incoming.message() => anyhow::bail!("Delayed acknowledgment arrived early: {reply:?}"),
        _ = std::future::ready(()) => {}
    }
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("The relay dropped the withheld upload acknowledgment"))?;
    let receipt = incoming.message().await?.and_then(|frame| frame.body);
    assert!(matches!(receipt, Some(Acknowledgment::Progress(progress))
            if progress.transfer_id == id && progress.received_offset == expected.total_bytes));
    send.send(v1::UploadRequest {
        body: Some(Upload::Finish(v1::Receipt {
            total_bytes: expected.total_bytes,
            sha256: expected.sha256_hex,
        })),
    })
    .await?;
    drop(send);
    assert!(incoming.message().await.is_err());
    assert_eq!(fs::read(target)?, b"prior destination");
    lab.close().await;
    Ok(())
}
