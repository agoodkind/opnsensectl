#[cfg(any(target_os = "linux", test))]
mod config;
#[cfg(any(target_os = "linux", test))]
mod relay;
#[cfg(any(target_os = "linux", test))]
mod service;
#[cfg(any(target_os = "linux", test))]
mod systemd;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use anyhow::Context;
    use std::env;
    use tokio::signal::unix::SignalKind;
    use tokio::signal::unix::signal;

    let config = config::Config::load(env::args_os().skip(1))?;
    // ListenFd clears activation variables before Tokio starts any threads.
    let inherited = systemd::inherited()?;
    let address = env::var_os("NOTIFY_SOCKET")
        .context("Run transport-drain under a systemd service with Type=notify.")?;
    let manager = systemd::Manager::new(&address)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut terminate = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            tokio::select! {
                result = service::serve(config, manager, inherited) => result,
                _ = terminate.recv() => Ok(()),
                _ = interrupt.recv() => Ok(()),
            }
        })
}

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("Run transport-drain on Linux under systemd.")
}
