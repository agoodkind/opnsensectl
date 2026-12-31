mod command;
mod configuration;
mod dns;
mod install;
mod notify;
mod transfer;
mod upgrade;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use clap::Subcommand;
use configuration::Service;
use opnsense_core::configuration::transform;
use opnsense_core::transfer::atomic_write;
use opnsense_proto::Client;
use opnsense_proto::v1;
use serde::Deserialize;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::timeout;
use v1::download_request::Source;
use v1::edit_request::Operation;
use v1::upload::Target;

#[derive(Parser)]
#[command(
    version,
    about = "Manage an OPNsense guest over a private transport socket"
)]
struct Arguments {
    #[arg(
        long,
        env = "OPNSENSECTL_CONFIG",
        default_value = "/etc/opnsensectl/config.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Print the local opnsensectl version.
    Version,
    /// Install Proxmox services for a running VM.
    Install { vmid: u32, qemu_socket: PathBuf },
    /// Run a program on OPNsense with each argument unchanged.
    Exec {
        #[arg(long)]
        /// Send up to 10 MiB of standard input to OPNsense.
        stdin: bool,
        #[arg(long)]
        sudo: bool,
        program: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Verify that OPNsense can count 1024 random bytes over serial.
    Selftest,
    /// Transfer files between Proxmox and OPNsense.
    #[command(subcommand)]
    File(FileCommand),
    /// Inspect, deploy or restart opnsensed.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Read, back up or edit OPNsense configuration XML.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage firmware upgrades and Proxmox recovery snapshots.
    #[command(subcommand)]
    Upgrade(upgrade::Phase),
}

#[derive(Subcommand)]
enum FileCommand {
    /// Upload a local file to an absolute OPNsense path.
    Push {
        source: PathBuf,
        path: String,
        #[arg(long)]
        /// Continue an upload from its last saved offset.
        resume: Option<String>,
    },
    /// Verify a download before replacing a local file.
    Pull { path: String, destination: PathBuf },
    /// Show how many bytes OPNsense received and saved for resumption.
    Status { id: String },
    /// Remove partial data for a specific upload.
    Cancel { id: String },
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Print the version and SHA-256 digest of the running opnsensed worker.
    Version,
    /// Show current and previous releases and deployment health.
    State,
    /// Upload a candidate opnsensed executable without activating it.
    Push {
        binary: PathBuf,
        #[arg(long)]
        resume: Option<String>,
    },
    /// Verify a candidate digest and select that release for restart.
    Stage { sha256: String },
    /// Restart opnsensed without restarting serial transport.
    Restart,
    /// Restore a previously verified worker and restart opnsensed.
    Revert,
    /// Confirm that a newly started worker answers over serial.
    MarkHealthy,
    /// Check daemon access and report when opnsensed removes expired uploads.
    Gc,
    /// Check whether FreeBSD starts opnsensed at boot.
    IsEnabled,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print configuration size and SHA-256 digest after a verified download.
    Read,
    /// Back up existing settings and replace them with validated XML.
    Write { file: PathBuf },
    /// Replace configuration XML and request service reloads.
    Apply {
        file: PathBuf,
        /// Also reload the selected service. Repeat this option for each service.
        #[arg(long, value_enum)]
        reload: Vec<Service>,
    },
    /// Apply changes to the firewall and selected services after an edit.
    Reload {
        #[arg(value_enum)]
        services: Vec<Service>,
    },
    /// Check that FRR removed a BGP network from disk and the running daemon.
    VerifyRouteRemoval { prefix: String },
    /// Verify a plain IPv4 DNS forwarder and an uncached A record.
    VerifyDns(dns::ValidationSpec),
    /// Check a loaded IPsec connection and its remote address.
    VerifyIpsec {
        connection: String,
        remote: std::net::IpAddr,
    },
    /// Save a private configuration backup on OPNsense.
    Backup {
        #[arg(long, default_value = "")]
        label: String,
    },
    /// Apply local substitutions and write a candidate XML file on Proxmox.
    Import { source: PathBuf },
    /// Select or edit configuration values with XPath expressions.
    #[command(subcommand)]
    Xpath(Xpath),
    /// Remove IPv6 gateway entries from WAN settings.
    StripGatewayV6,
    /// Add a WAN IPv6 gateway if OPNsense does not already have one.
    InjectGatewayV6 { name: String },
}

#[derive(Subcommand)]
enum Xpath {
    /// Print each matching element, text value or attribute.
    Get { xpath: String },
    /// Replace matching values and save a backup.
    Set { xpath: String, value: String },
    /// Remove matching entries and save a backup.
    Delete { xpath: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    substitutions: PathBuf,
    output: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    vmid: u32,
    socket: PathBuf,
    timeout_ms: u64,
    transfer_timeout_ms: u64,
    import: Option<Import>,
    upgrade: Option<upgrade::Settings>,
    email: Option<notify::Email>,
}

impl Settings {
    fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
        let settings: Self = toml::from_str(&text)
            .map_err(|error| anyhow::anyhow!("Parse {}. {}", path.display(), error.message()))?;
        ensure!(
            (100..=999_999_999).contains(&settings.vmid),
            "Specify a valid Proxmox VM ID"
        );
        ensure!(
            settings.socket.is_absolute(),
            "Specify an absolute socket path"
        );
        for delay in [settings.timeout_ms, settings.transfer_timeout_ms] {
            ensure!(
                (1..=3_600_000).contains(&delay),
                "Set timeouts between 1 and 3600000 milliseconds"
            );
        }
        Ok(settings)
    }

    fn limit(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    async fn connect(&self) -> Result<Client> {
        Client::connect(&self.socket, self.limit()).await
    }
}

fn import(settings: &Settings, source: &Path) -> Result<()> {
    let paths = settings
        .import
        .as_ref()
        .context("Configure the import substitutions and output")?;
    let xml = transform(&fs::read(source)?, &fs::read(&paths.substitutions)?)?;
    atomic_write(&std::path::absolute(&paths.output)?, &xml, 0o600)?;
    println!("bytes={} output={}", xml.len(), paths.output.display());
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let arguments = Arguments::parse();
    if matches!(arguments.action, Action::Version) {
        println!("opnsensectl {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Action::Install { vmid, qemu_socket } = arguments.action {
        return install::install(vmid, &qemu_socket);
    }
    let settings = Settings::load(&arguments.config)?;
    match arguments.action {
        Action::Config(ConfigCommand::Import { source }) => import(&settings, &source),
        Action::Upgrade(phase) => upgrade::run(settings, phase).await,
        action => {
            let client = settings.connect().await?;
            let stall = Duration::from_millis(settings.transfer_timeout_ms);
            match action {
                Action::File(FileCommand::Push {
                    source,
                    path,
                    resume,
                }) => push(&client, &source, Target::File(path), resume, stall).await,
                Action::Daemon(DaemonCommand::Push { binary, resume }) => {
                    push(
                        &client,
                        &binary,
                        Target::ExecutableVersion(env!("CARGO_PKG_VERSION").into()),
                        resume,
                        stall,
                    )
                    .await
                }
                Action::Config(ConfigCommand::Apply { file, reload }) => {
                    push(
                        &client,
                        &file,
                        Target::ConfigurationLabel("import".into()),
                        None,
                        stall,
                    )
                    .await?;
                    configuration::reload(&client, &reload, settings.limit())
                        .await
                        .context("OPNsense saved config.xml. Applying the configuration failed")
                }
                Action::Config(ConfigCommand::Reload { services }) => {
                    configuration::reload(&client, &services, settings.limit()).await
                }
                Action::Config(ConfigCommand::VerifyRouteRemoval { prefix }) => {
                    configuration::verify_route_removal(&client, &prefix, settings.limit()).await
                }
                Action::Config(ConfigCommand::VerifyIpsec { connection, remote }) => {
                    configuration::verify_ipsec(&client, &connection, remote, settings.limit())
                        .await
                }
                Action::Config(ConfigCommand::VerifyDns(spec)) => {
                    dns::validate(&client, &spec, settings.limit()).await?;
                    println!(
                        "Both DNS queries returned {} for {}",
                        spec.expected, spec.record
                    );
                    Ok(())
                }
                Action::Config(ConfigCommand::Write { file }) => {
                    push(
                        &client,
                        &file,
                        Target::ConfigurationLabel("import".into()),
                        None,
                        stall,
                    )
                    .await
                }
                Action::File(FileCommand::Pull { path, destination }) => {
                    let receipt =
                        transfer::download(&client, Source::File(path), Some(&destination), stall)
                            .await?;
                    println!(
                        "bytes={} sha256={}",
                        receipt.total_bytes, receipt.sha256_hex
                    );
                    Ok(())
                }
                Action::Config(ConfigCommand::Read) => {
                    let receipt =
                        transfer::download(&client, Source::Configuration(true), None, stall)
                            .await?;
                    println!(
                        "config_bytes={} sha256={}",
                        receipt.total_bytes, receipt.sha256_hex
                    );
                    Ok(())
                }
                Action::Exec {
                    stdin,
                    sudo,
                    program,
                    args,
                } => {
                    let mut bytes = Vec::new();
                    if stdin {
                        io::stdin()
                            .take(opnsense_core::command::MAX_INPUT as u64 + 1)
                            .read_to_end(&mut bytes)?;
                    }
                    let result =
                        command::execute(&client, program, args, bytes, sudo, settings.limit())
                            .await?;
                    let status = result.exit;
                    println!(
                        "exit_code={} duration_ms={} timed_out={}",
                        status.code, status.elapsed_ms, status.timed_out
                    );
                    for (label, data) in [("stdout", result.stdout), ("stderr", result.stderr)] {
                        if !data.is_empty() {
                            println!("---{label}---");
                            io::stdout().write_all(&data)?;
                            println!();
                        }
                    }
                    ensure!(
                        !status.output_incomplete
                            && !status.stdout_truncated
                            && !status.stderr_truncated,
                        "opnsensed could not capture all command output"
                    );
                    Ok(())
                }
                other => timeout(settings.limit(), request(&client, other, settings.limit()))
                    .await
                    .context("Management request timed out")?,
            }
        }
    }
}

async fn push(
    client: &Client,
    path: &Path,
    target: Target,
    resume: Option<String>,
    limit: Duration,
) -> Result<()> {
    let reply = transfer::upload(client, path, target, resume, limit).await?;
    let receipt = reply.receipt.context("Missing upload receipt")?;
    if let Some(backup) = reply.backup_path {
        println!("backup_path={backup}");
    }
    if let Some(staged) = reply.staged_path {
        println!("staged_path={staged}");
    }
    println!(
        "bytes_written={} sha256={}",
        receipt.total_bytes, receipt.sha256
    );
    Ok(())
}

async fn request(client: &Client, action: Action, limit: Duration) -> Result<()> {
    match action {
        Action::Selftest => {
            let mut payload = vec![0; 1024];
            getrandom::fill(&mut payload)?;
            let output = command::execute(
                client,
                "/usr/bin/wc".into(),
                vec!["-c".into()],
                payload,
                false,
                limit,
            )
            .await?;
            ensure!(
                output.exit.code == 0 && str::from_utf8(&output.stdout)?.trim() == "1024",
                "OPNsense did not count 1024 input bytes"
            );
            println!(
                "selftest size=1024 exit=0 duration_ms={}",
                output.exit.elapsed_ms
            );
        }
        Action::Daemon(command) => daemon(client, command, limit).await?,
        Action::Config(command) => configuration(client, command).await?,
        Action::File(FileCommand::Cancel { id }) => {
            let removed = client
                .transfers()
                .cancel(v1::CancelRequest { transfer_id: id })
                .await?
                .into_inner()
                .removed;
            println!("removed={removed}");
        }
        Action::File(FileCommand::Status { id }) => {
            let response = client
                .transfers()
                .status(v1::StatusRequest { transfer_id: id })
                .await?
                .into_inner();
            let progress = response.progress.context("Missing upload progress")?;
            println!(
                "path={} received={} committed={} total={}",
                response.path,
                progress.received_offset,
                progress.committed_offset,
                progress.total_bytes
            );
        }
        _ => bail!("Invalid management request"),
    }
    Ok(())
}

async fn daemon(client: &Client, command: DaemonCommand, limit: Duration) -> Result<()> {
    let identity = client.identity();
    let mut api = client.deployment();
    match command {
        DaemonCommand::Version => println!(
            "version={} sha256={}",
            identity.version, identity.executable_sha256
        ),
        DaemonCommand::State => {
            let s = api.inspect(v1::InspectRequest {}).await?.into_inner();
            println!(
                "active={} previous={} health={} deployed_at={}",
                s.active_sha256,
                s.previous_sha256.as_deref().unwrap_or(""),
                s.health,
                s.deployed_at
            );
        }
        DaemonCommand::Stage { sha256 } => {
            let active = api
                .activate(v1::ActivateRequest {
                    staged_sha256: sha256,
                })
                .await?
                .into_inner();
            println!("active={}", active.active_sha256);
        }
        DaemonCommand::Restart => {
            api.restart(v1::RestartRequest {}).await?;
        }
        DaemonCommand::Revert => {
            let restored = api.revert(v1::RevertRequest {}).await?.into_inner();
            println!("restored={}", restored.restored_sha256);
        }
        DaemonCommand::MarkHealthy => {
            api.confirm(v1::ConfirmRequest {
                running_sha256: identity.executable_sha256.clone(),
            })
            .await?;
        }
        DaemonCommand::Gc => println!("opnsensed removes expired transfers at startup."),
        DaemonCommand::IsEnabled => {
            let out = command::execute(
                client,
                "/usr/sbin/service".into(),
                vec!["opnsensed".into(), "enabled".into()],
                vec![],
                false,
                limit,
            )
            .await?;
            ensure!(out.exit.code == 0, "FreeBSD has not enabled opnsensed");
        }
        DaemonCommand::Push { .. } => bail!("Use the upload operation to push a worker"),
    }
    Ok(())
}

async fn configuration(client: &Client, command: ConfigCommand) -> Result<()> {
    let mut api = client.configuration();
    let operation = match command {
        ConfigCommand::Backup { label } => {
            let backup = api.backup(v1::BackupRequest { label }).await?.into_inner();
            println!("backup_path={} size_bytes={}", backup.path, backup.size);
            return Ok(());
        }
        ConfigCommand::Xpath(Xpath::Get { xpath }) => {
            let mut values = api.query(v1::QueryRequest { xpath }).await?.into_inner();
            while let Some(value) = values.message().await? {
                println!("{}", value.value);
            }
            return Ok(());
        }
        ConfigCommand::Xpath(Xpath::Delete { xpath }) => Operation::Delete(xpath),
        ConfigCommand::Xpath(Xpath::Set { xpath, value }) => {
            Operation::Set(v1::Assignment { xpath, value })
        }
        ConfigCommand::StripGatewayV6 => Operation::StripGatewayV6(true),
        ConfigCommand::InjectGatewayV6 { name } => Operation::InjectGatewayV6(name),
        _ => bail!("Invalid configuration edit"),
    };
    let result = api
        .edit(v1::EditRequest {
            operation: Some(operation),
        })
        .await?
        .into_inner();
    println!("changed_count={}", result.changed_count);
    if let Some(path) = result.backup_path {
        println!("backup_path={path}");
    }
    Ok(())
}
