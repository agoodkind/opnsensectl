use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use clap::Subcommand;
use opnsensed::config::Config;
use opnsensed::rpc::Daemon;
use std::path::PathBuf;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio_util::sync::CancellationToken;
use transport_local::Listener;

mod install;
mod supervisor;

#[derive(Parser)]
#[command(
    version,
    about = "Serve OPNsense management requests on a private Unix socket"
)]
struct Options {
    #[arg(long, default_value = "/usr/local/etc/opnsensed.toml")]
    config: PathBuf,
    #[command(subcommand)]
    operation: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Install OPNsense management and serial transport services.
    Install,
    /// Monitor a single worker and restore the verified release on failure.
    Supervise,
    /// Serve management calls using the selected release.
    Worker,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let options = Options::parse();
    ensure!(
        options.config.is_absolute(),
        "Specify an absolute configuration path"
    );
    if matches!(options.operation, Mode::Install) {
        return install::install(&options.config);
    }
    let config = Config::load(&options.config)?;
    let stop = CancellationToken::new();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let signal_stop = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => (),
            _ = interrupt.recv() => (),
        }
        signal_stop.cancel();
    });
    if matches!(options.operation, Mode::Supervise) {
        return supervisor::run(&config, &options.config, stop).await;
    }
    let listener = Listener::bind(&config.socket).context("Bind the management socket")?;
    Daemon::new(config, stop)?.serve(listener).await
}
