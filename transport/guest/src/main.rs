use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use serde::Deserialize;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use tokio::net::UnixStream;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use transport_core::Connector;
use transport_core::Routes;
use transport_core::Service;
use transport_serial::Device;
use transport_serial::run_guest;

#[derive(Parser)]
#[command(
    version,
    about = "Connect virtual serial streams to local applications"
)]
struct Options {
    #[arg(long)]
    config: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    device: PathBuf,
    lock_file: PathBuf,
    services: Vec<Service>,
}

struct Local;

impl Connector for Local {
    type Stream = UnixStream;
    async fn open(&self, path: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(path).await
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = Options::parse().config;
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("Read {}", path.display()))?;
    let config: Config =
        toml::from_str(&text).with_context(|| format!("Parse {}", path.display()))?;
    let routes = Routes::new(config.services)?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let port = Device::open(&config.device, &config.lock_file).with_context(|| {
        format!(
            "Open {} with lock {}",
            config.device.display(),
            config.lock_file.display()
        )
    })?;
    eprintln!("Serving {} at 115200 baud", config.device.display());
    tokio::select! {
        result = run_guest(port,routes,Local) => result.context("Serve virtual serial port"),
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
    }
}
