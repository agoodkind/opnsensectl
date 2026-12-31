use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use clap::Subcommand;
#[cfg(target_os = "freebsd")]
use opnsense_core::command::LocalExecutor;
#[cfg(target_os = "freebsd")]
use opnsense_core::command::run_guardian;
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
    #[cfg(target_os = "freebsd")]
    #[command(hide = true)]
    CommandGuardian {
        #[arg(long)]
        worker: u32,
        #[arg(long)]
        control: PathBuf,
        #[arg(long)]
        shutdown_timeout_ms: u64,
        #[arg(long)]
        input_bytes: usize,
        #[arg(long)]
        sudo: bool,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let options = Options::parse();
    #[cfg(target_os = "freebsd")]
    if let Mode::CommandGuardian {
        worker,
        control,
        shutdown_timeout_ms,
        input_bytes,
        sudo,
        argv,
    } = options.operation
    {
        let (program, args) = argv.split_first().context("Specify a guardian command")?;
        run_guardian(
            worker,
            &control,
            std::time::Duration::from_millis(shutdown_timeout_ms),
            input_bytes,
            program,
            args,
            sudo,
        )
        .await?;
        return Ok(());
    }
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
    #[cfg(target_os = "freebsd")]
    let executor = LocalExecutor::guarded(
        std::env::current_exe()?,
        config.control.clone(),
        config.shutdown_limit(),
    );
    let daemon = Daemon::new(config, stop)?;
    #[cfg(target_os = "freebsd")]
    let daemon = daemon.with_executor(executor);
    daemon.serve(listener).await
}
