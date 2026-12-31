use anyhow::Result;
use anyhow::ensure;
use serde_json::json;
use std::io::Write;
use std::process::Command;
use std::process::Stdio;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;

pub fn parent(marker: &str) -> Result<()> {
    let status = Command::new(std::env::current_exe()?)
        .args(["blocked-child", marker, &std::process::id().to_string()])
        .stdin(Stdio::inherit())
        .status()?;
    ensure!(status.success(), "Blocked child returned {status}");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn child(marker: &str, parent: u32) -> Result<()> {
    let mut stop = signal(SignalKind::terminate())?;
    std::io::stdout().write_all(&[b'a'; 8192])?;
    std::io::stdout().flush()?;
    let data = json!({"parent": parent, "child": std::process::id()});
    let temporary = format!("{marker}.pending");
    let mut file = std::fs::File::create_new(&temporary)?;
    serde_json::to_writer(&mut file, &data)?;
    drop(file);
    std::fs::rename(temporary, marker)?;
    while stop.recv().await.is_some() {}
    Ok(())
}

pub fn members(parent: u32, child: u32) -> Result<()> {
    let output = Command::new("/bin/ps")
        .args([
            "-o",
            "pid=",
            "-o",
            "pgid=",
            "-o",
            "state=",
            "-p",
            &format!("{parent},{child}"),
        ])
        .output()?;
    ensure!(
        matches!(output.status.code(), Some(0 | 1)),
        "ps returned {}",
        output.status
    );
    let values = std::str::from_utf8(&output.stdout)?;
    print!("{values}");
    Ok(())
}
