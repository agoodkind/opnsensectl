use super::*;
use std::os::unix::fs::symlink;
use tempfile::tempdir;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn descriptor_exhaustion_delays_retries_until_accept_recovers() -> io::Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("s");
    let listener = Listener::bind(&path)?;
    let mut client = UnixStream::connect(&path).await?;
    client.write_all(b"X").await?;
    let mut attempts = Vec::new();
    let mut stream = accept_with_retry(&path, || {
        attempts.push(Instant::now());
        let exhausted = attempts.len() <= 10;
        let listener = &listener;
        async move {
            if exhausted {
                return Err(Errno::MFILE.into());
            }
            listener.accept().await
        }
    })
    .await?;
    assert_eq!(stream.read_u8().await?, b'X');
    for pair in attempts.windows(2) {
        let delay = pair[1] - pair[0];
        assert!(delay > Duration::ZERO && delay <= Duration::from_millis(1001));
    }
    assert!(attempts[2] - attempts[1] > attempts[1] - attempts[0]);
    Ok(())
}

#[tokio::test]
async fn replace_a_stale_socket_and_remove_only_the_new_listener_on_drop() -> io::Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("s");
    drop(UnixListener::bind(&path)?);
    let listener = Listener::bind(&path)?;
    assert_eq!(fs::symlink_metadata(&path)?.mode() & 0o777, 0o600);
    let serve = tokio::spawn(async move { listener.accept().await?.write_all(b"X").await });
    let mut client = UnixStream::connect(&path).await?;
    assert_eq!(client.read_u8().await?, b'X');
    serve.await??;
    assert!(!path.try_exists()?);
    Ok(())
}

#[tokio::test]
async fn probing_an_active_socket_does_not_open_a_client_connection() -> io::Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("s");
    let active = UnixListener::bind(&path)?;
    assert_eq!(
        Listener::bind(&path).unwrap_err().kind(),
        ErrorKind::AddrInUse
    );
    let mut client = UnixStream::connect(&path).await?;
    client.write_all(b"X").await?;
    assert_eq!(active.accept().await?.0.read_u8().await?, b'X');
    Ok(())
}

#[tokio::test]
async fn cleanup_preserves_a_replacement_listener() -> io::Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("s");
    let listener = Listener::bind(&path)?;
    fs::remove_file(&path)?;
    let replacement = UnixListener::bind(&path)?;
    drop(listener);
    let mut client = UnixStream::connect(&path).await?;
    client.write_all(b"X").await?;
    assert_eq!(replacement.accept().await?.0.read_u8().await?, b'X');
    Ok(())
}

#[tokio::test]
async fn stale_cleanup_requires_a_refused_probe_and_an_unchanged_socket() -> io::Result<()> {
    let directory = tempdir()?;
    let path = directory.path().join("s");
    drop(UnixListener::bind(&path)?);
    let stale = Identity::read(&path)?;
    let error = remove_stale(&path, |_| Err(ErrorKind::PermissionDenied.into())).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert_eq!(Identity::read(&path)?, stale);

    let replacement = directory.path().join("r");
    let active = UnixListener::bind(&replacement)?;
    let error = remove_stale(&path, |old_path| {
        fs::rename(&replacement, old_path)?;
        Err(ErrorKind::ConnectionRefused.into())
    })
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AddrInUse);
    let mut client = UnixStream::connect(&path).await?;
    client.write_all(b"X").await?;
    assert_eq!(active.accept().await?.0.read_u8().await?, b'X');
    Ok(())
}

#[tokio::test]
async fn refuse_files_and_symlinks_even_when_the_target_is_stale() -> io::Result<()> {
    let directory = tempdir()?;
    let file = directory.path().join("f");
    fs::write(&file, b"keep")?;
    assert!(Listener::bind(&file).is_err());
    assert_eq!(fs::read(file)?, b"keep");
    let stale = directory.path().join("s");
    drop(UnixListener::bind(&stale)?);
    let link = directory.path().join("l");
    symlink(&stale, &link)?;
    assert!(Listener::bind(&link).is_err());
    assert_eq!(link.read_link()?, stale);
    assert!(fs::symlink_metadata(stale)?.file_type().is_socket());
    Ok(())
}
