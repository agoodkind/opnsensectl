use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

const VERSION: [u8; 4] = *b"VSP\x01";
const ACCEPTED: u8 = 0;
const UNKNOWN: u8 = 1;
const UNAVAILABLE: u8 = 2;
const INVALID: u8 = 3;
const MAX_NAME: usize = 63;

/// An application identifier that a host can request over the shared connection.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize)]
#[serde(try_from = "String")]
pub struct ServiceId(String);

impl TryFrom<String> for ServiceId {
    type Error = io::Error;
    fn try_from(name: String) -> io::Result<Self> {
        if name.is_empty()
            || name.len() > MAX_NAME
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use a service ID of 1 to 63 letters, digits, periods, underscores or hyphens",
            ));
        }
        Ok(Self(name))
    }
}

impl fmt::Display for ServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub id: ServiceId,
    pub socket: PathBuf,
}

/// Each endpoint chooses its own local path for a shared service ID.
#[derive(Clone, Debug)]
pub struct Routes(BTreeMap<ServiceId, PathBuf>);

impl Routes {
    pub fn new(entries: Vec<Service>) -> io::Result<Self> {
        if entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Configure at least one service",
            ));
        }
        let mut entries_by_id = BTreeMap::new();
        let mut paths = BTreeSet::new();
        for Service { id, socket } in entries {
            if !socket.is_absolute()
                || socket.file_name().is_none()
                || socket.components().any(|c| c == Component::ParentDir)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Set an absolute socket path for {id}"),
                ));
            }
            if entries_by_id.contains_key(&id) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Duplicate service ID {id}"),
                ));
            }
            if !paths.insert(socket.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Duplicate socket {}", socket.display()),
                ));
            }
            entries_by_id.insert(id, socket);
        }
        Ok(Self(entries_by_id))
    }

    pub fn path(&self, service: &ServiceId) -> io::Result<&Path> {
        self.0.get(service).map(PathBuf::as_path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Unknown service {service}"),
            )
        })
    }
    pub fn iter(&self) -> impl Iterator<Item = (&ServiceId, &Path)> {
        self.0.iter().map(|(id, path)| (id, path.as_path()))
    }
}

/// Only a local adapter converts an authorized service ID into a connection.
pub trait Connector: Send + Sync {
    type Stream: AsyncRead + AsyncWrite + Send + Unpin;
    fn open(&self, path: &Path) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

pub async fn connect<T: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut T,
    service: &ServiceId,
) -> io::Result<()> {
    let mut request = Vec::with_capacity(5 + service.0.len());
    request.extend_from_slice(&VERSION);
    request.push(service.0.len() as u8);
    request.extend_from_slice(service.0.as_bytes());
    stream.write_all(&request).await?;
    stream.flush().await?;
    let code = stream.read_u8().await?;
    match code {
        ACCEPTED => Ok(()),
        UNKNOWN => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Guest rejected unknown service {service}"),
        )),
        UNAVAILABLE => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("Guest service {service} unavailable"),
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid transport version or response {code}"),
        )),
    }
}

async fn requested<T: AsyncRead + Unpin>(stream: &mut T) -> io::Result<ServiceId> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).await?;
    let size = header[4] as usize;
    if header[..4] != VERSION || !(1..=MAX_NAME).contains(&size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported transport version or service ID length",
        ));
    }
    let mut id = vec![0; size];
    stream.read_exact(&mut id).await?;
    ServiceId::try_from(
        String::from_utf8(id).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
    )
}

/// Acknowledge a request only after connecting to its configured service.
pub async fn serve<T: AsyncRead + AsyncWrite + Unpin, C: Connector>(
    stream: &mut T,
    routes: &Routes,
    connector: &C,
) -> io::Result<C::Stream> {
    let (status, result) = match requested(stream).await {
        Err(e) => (INVALID, Err(e)),
        Ok(id) => match routes.path(&id) {
            Err(e) => (UNKNOWN, Err(e)),
            Ok(path) => match connector.open(path).await {
                Ok(local) => (ACCEPTED, Ok(local)),
                Err(e) => (UNAVAILABLE, Err(e)),
            },
        },
    };
    stream.write_u8(status).await?;
    stream.flush().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::io::duplex;

    struct Local;
    impl Connector for Local {
        type Stream = DuplexStream;
        async fn open(&self, path: &Path) -> io::Result<DuplexStream> {
            assert_eq!(path, Path::new("/run/echo.sock"));
            Ok(duplex(1).0)
        }
    }

    fn entry() -> io::Result<Service> {
        Ok(Service {
            id: ServiceId::try_from(String::from("echo"))?,
            socket: "/run/echo.sock".into(),
        })
    }

    #[tokio::test]
    async fn service_lookup_preserves_the_first_payload_byte() -> io::Result<()> {
        let routes = Routes::new(vec![entry()?])?;
        let (mut a, mut b) = duplex(1);
        let id = entry()?.id;
        let (client, server) = tokio::join!(connect(&mut a, &id), serve(&mut b, &routes, &Local));
        client?;
        server?;
        a.write_u8(42).await?;
        assert_eq!(b.read_u8().await?, 42);
        Ok(())
    }

    #[tokio::test]
    async fn reject_unknown_services_before_opening_any_socket() -> io::Result<()> {
        let routes = Routes::new(vec![entry()?])?;
        let (mut a, mut b) = duplex(5);
        let unknown = ServiceId::try_from("other".to_owned())?;
        let (client, server) =
            tokio::join!(connect(&mut a, &unknown), serve(&mut b, &routes, &Local));
        assert_eq!(client.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(server.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(ServiceId::try_from("/run/echo.sock".to_owned()).is_err());
        Ok(())
    }

    #[test]
    fn forbid_ambiguous_routes() -> io::Result<()> {
        let a = entry()?;
        let mut b = entry()?;
        b.socket = "/run/second.sock".into();
        assert!(Routes::new(vec![a.clone(), b]).is_err());
        let mut c = entry()?;
        c.id = ServiceId::try_from("another".to_owned())?;
        assert!(Routes::new(vec![a, c]).is_err());
        Ok(())
    }
}
