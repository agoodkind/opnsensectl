use crate::link;
use std::future::poll_fn;
use std::io;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::DuplexStream;
use tokio::io::copy_bidirectional;
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::compat::TokioAsyncReadCompatExt;
use transport_core::Connector;
use transport_core::Routes;
use transport_core::ServiceId;
use transport_core::connect;
use transport_core::serve;
use yamux::Config;
use yamux::Connection;
use yamux::ConnectionError;
use yamux::Mode;
use yamux::Stream;

const STREAM_LIMIT: usize = 64;
const OPEN_TIMEOUT: Duration = Duration::from_secs(1);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

fn config() -> Config {
    let mut config = Config::default();
    config.set_max_num_streams(STREAM_LIMIT);
    config.set_max_connection_receive_window(Some(STREAM_LIMIT * yamux::DEFAULT_CREDIT as usize));
    config
}

/// One accepted connection to a service on the host.
pub struct Client<S> {
    pub service: ServiceId,
    pub local: S,
}

fn inbound(next: Option<Result<Stream, ConnectionError>>) -> io::Result<Stream> {
    next.ok_or(ConnectionError::Closed)
        .and_then(std::convert::identity)
        .map_err(io::Error::other)
}

fn finished(task: Option<Result<io::Result<()>, JoinError>>) -> io::Result<()> {
    if let Some(Err(err)) = task.transpose()? {
        eprintln!("Service stream ended: {err}");
    }
    Ok(())
}

/// A new session cancels all pending socket opens and copies for the old peer.
pub async fn run_guest<T, C>(device: T, routes: Routes, connector: C) -> io::Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
    C: Connector + 'static,
{
    let routes = Arc::new(routes);
    let connector = Arc::new(connector);
    link::guest(device, |port| {
        guest_session(port, routes.clone(), connector.clone())
    })
    .await
}

async fn guest_session<C: Connector + 'static>(
    port: DuplexStream,
    routes: Arc<Routes>,
    connector: Arc<C>,
) -> io::Result<()> {
    let mut session = Connection::new(port.compat(), config(), Mode::Server);
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            done = tasks.join_next(), if !tasks.is_empty() => finished(done)?,
            next = poll_fn(|cx| session.poll_next_inbound(cx)) => {
                let mut stream = inbound(next)?.compat();
                let routes = routes.clone();
                let connector = connector.clone();
                tasks.spawn(async move {
                    let open = serve(&mut stream, &routes, &*connector);
                    let mut app = timeout(OPEN_TIMEOUT, open).await??;
                    copy_bidirectional(&mut stream, &mut app).await?;
                    Ok(())
                });
            }
        }
    }
}

/// Publish a fresh client queue only after the guest confirms the new session.
/// A reconnect cannot replay requests left in the previous queue.
pub async fn run_host<T, S>(
    device: T,
    ready: impl FnOnce(mpsc::Sender<Client<S>>),
) -> io::Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    link::host(device, |port| {
        let (clients, incoming) = mpsc::channel(STREAM_LIMIT);
        ready(clients);
        host_session(port, incoming)
    })
    .await
}

async fn host_session<S>(
    port: DuplexStream,
    mut incoming: mpsc::Receiver<Client<S>>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let mut session = Connection::new(port.compat(), config(), Mode::Client);
    let mut tasks = JoinSet::new();
    let mut pending = None;
    let (stalled, mut expired) = mpsc::channel(1);
    loop {
        // Yamux makes progress only while the driver polls for inbound streams.
        let drive = poll_fn(|cx| {
            if let Poll::Ready(event) = session.poll_next_inbound(cx) {
                return Poll::Ready(inbound(event).and_then(|_| {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Guest attempted to initiate a stream",
                    ))
                }));
            }
            if pending.is_some() {
                return session.poll_new_outbound(cx).map_err(io::Error::other);
            }
            Poll::Pending
        });
        tokio::select! {
            done = tasks.join_next(), if !tasks.is_empty() => finished(done)?,
            Some(service) = expired.recv() => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("Guest did not acknowledge service {service}")));
            }
            client = incoming.recv(), if pending.is_none() => {
                let client = client.ok_or(io::ErrorKind::BrokenPipe)?;
                if tasks.len() >= STREAM_LIMIT {
                    eprintln!("Rejecting {} connection at the stream limit", client.service);
                } else {
                    pending = Some(client);
                }
            }
            next = drive => {
                let mut stream = next?.compat();
                let Client { service, mut local } = pending.take()
                    .ok_or_else(|| io::Error::other("Missing host connection"))?;
                let stalled = stalled.clone();
                tasks.spawn(async move {
                    match timeout(RESPONSE_TIMEOUT, connect(&mut stream, &service)).await {
                        Ok(result) => result?,
                        Err(_) => return stalled.send(service).await.map_err(io::Error::other),
                    }
                    copy_bidirectional(&mut stream, &mut local).await?;
                    Ok(())
                });
            }
        }
    }
}
