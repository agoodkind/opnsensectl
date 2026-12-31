use crate::command;
use crate::command::Execution;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::ValueEnum;
use opnsense_proto::Client;
use std::time::Duration;

#[derive(Clone, Copy, ValueEnum)]
pub enum Service {
    Unbound,
    Ipsec,
    Frr,
}

impl Service {
    fn action(self) -> &'static [&'static str] {
        match self {
            Self::Unbound => &["unbound", "restart"],
            Self::Ipsec => &["ipsec", "reload"],
            Self::Frr => &["quagga", "reload"],
        }
    }
}

const ACTIONS: &[&[&str]] = &[
    &["system", "event", "config_changed"],
    &["filter", "reload"],
];

fn require_ok(reply: &Execution) -> Result<()> {
    ensure!(!reply.exit.timed_out, "The reload timed out on OPNsense");
    ensure!(
        !reply.exit.stdout_truncated
            && !reply.exit.stderr_truncated
            && !reply.exit.output_incomplete,
        "OPNsense returned incomplete reload output"
    );
    let stdout = std::str::from_utf8(&reply.stdout)?.trim();
    let stderr = std::str::from_utf8(&reply.stderr)?.trim();
    ensure!(
        reply.exit.code == 0 && stdout == "OK",
        "configctl returned {}. {} {}",
        reply.exit.code,
        stdout,
        stderr,
    );
    Ok(())
}

pub async fn reload(client: &Client, services: &[Service], limit: Duration) -> Result<()> {
    for action in ACTIONS
        .iter()
        .copied()
        .chain(services.iter().map(|service| service.action()))
    {
        let invoke = async {
            let result = command::execute(
                client,
                "/usr/local/sbin/configctl".to_owned(),
                action.iter().map(|word| (*word).to_owned()).collect(),
                Vec::new(),
                false,
                limit,
            )
            .await?;
            require_ok(&result)
        };
        invoke
            .await
            .with_context(|| format!("configctl {}", action.join(" ")))?;
        println!("configctl {} returned OK", action.join(" "));
    }
    Ok(())
}

pub async fn verify_route_removal(client: &Client, prefix: &str, limit: Duration) -> Result<()> {
    let (network, length) = prefix
        .split_once('/')
        .context("Specify a network prefix with a length")?;
    let network = network.parse::<std::net::IpAddr>()?;
    let length = length.parse::<u8>()?;
    ensure!(
        length <= if network.is_ipv4() { 32 } else { 128 },
        "Invalid network prefix length"
    );
    let canonical = match network {
        std::net::IpAddr::V4(address) => {
            u32::from(address).trailing_zeros() >= 32 - u32::from(length)
        }
        std::net::IpAddr::V6(address) => {
            u128::from(address).trailing_zeros() >= 128 - u32::from(length)
        }
    };
    ensure!(canonical, "Specify a network prefix without host bits");
    let expected = format!("{network}/{length}");
    for (label, program, args) in [
        (
            "generated FRR configuration",
            "/bin/cat",
            vec!["/usr/local/etc/frr/frr.conf".to_owned()],
        ),
        (
            "running FRR configuration",
            "/usr/local/bin/vtysh",
            vec!["-c".to_owned(), "show running-config".to_owned()],
        ),
    ] {
        let result = command::execute(client, program.into(), args, vec![], false, limit).await?;
        verify_frr_output(&result, label, &expected)?;
    }
    println!(
        "FRR removed the BGP network {expected} from the generated and running configurations"
    );
    Ok(())
}

fn verify_frr_output(result: &Execution, label: &str, prefix: &str) -> Result<()> {
    ensure!(!result.exit.timed_out, "Reading the {label} timed out");
    let error = String::from_utf8_lossy(&result.stderr);
    if result.exit.code != 0 && error.trim_start().starts_with("ld-elf.so.1:") {
        anyhow::bail!(
            "The FreeBSD loader could not load a required library for the {label}. {}",
            error.trim()
        );
    }
    ensure!(
        result.exit.code == 0
            && !result.exit.stdout_truncated
            && !result.exit.stderr_truncated
            && !result.exit.output_incomplete,
        "Cannot read the {label}. {}",
        error.trim()
    );
    check_route(std::str::from_utf8(&result.stdout)?, prefix)
        .with_context(|| format!("Verify the {label}"))
}

fn check_route(config: &str, prefix: &str) -> Result<()> {
    ensure!(
        config
            .lines()
            .any(|line| line.trim_start().starts_with("router bgp ")),
        "FRR did not report a BGP configuration"
    );
    for line in config.lines() {
        let mut fields = line.split_whitespace();
        ensure!(
            fields.next() != Some("network") || fields.next() != Some(prefix),
            "FRR still advertises the network statement for {prefix}"
        );
    }
    Ok(())
}

pub async fn verify_ipsec(
    client: &Client,
    connection: &str,
    remote: std::net::IpAddr,
    limit: Duration,
) -> Result<()> {
    ensure!(
        !connection.is_empty()
            && connection
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "Specify the IPsec connection identifier"
    );
    let deadline = tokio::time::Instant::now() + limit;
    // OPNsense starts or reloads strongSwan asynchronously.
    let check = async {
        loop {
            let result = command::execute(
                client,
                "/usr/local/sbin/swanctl".into(),
                vec!["--list-conns".into(), "--ike".into(), connection.into()],
                Vec::new(),
                false,
                limit,
            )
            .await?;
            ensure!(
                !result.exit.stdout_truncated && !result.exit.output_incomplete,
                "strongSwan returned incomplete connection details"
            );
            if result.exit.code == 0
                && loaded_peer(std::str::from_utf8(&result.stdout)?, connection, remote)
            {
                println!("strongSwan loaded connection {connection} with remote address {remote}");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::time::timeout_at(deadline, check).await
        .with_context(|| format!("strongSwan did not report {connection} with remote address {remote} within {limit:?}"))?
}

fn loaded_peer(text: &str, connection: &str, remote: std::net::IpAddr) -> bool {
    let mut selected = false;
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            selected = line
                .split_once(':')
                .is_some_and(|(name, _)| name == connection);
        } else if selected && let Some(value) = line.trim_start().strip_prefix("remote:") {
            let address = value.trim().split('[').next();
            return address.and_then(|raw| raw.parse().ok()) == Some(remote);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use opnsense_proto::v1::Exit;

    #[test]
    fn f05_match_the_remote_address_of_the_requested_ipsec_connection() {
        let addresses =
            "first: IKEv2\n  remote: 127.0.0.2[500]\nsecond: IKEv2\n  remote: 127.0.0.3[500]\n";
        let remote = std::net::IpAddr::from([127, 0, 0, 3]);
        assert!(loaded_peer(addresses, "second", remote));
        assert!(!loaded_peer(addresses, "first", remote));
        assert!(!loaded_peer("", "second", remote));
        assert!(!loaded_peer(addresses, "missing", remote));
    }

    #[test]
    fn f12_report_a_missing_library_version_before_evaluating_bgp() {
        let failure = Execution {
            stdout: Vec::new(),
            stderr: b"ld-elf.so.1: libpcre2-8.so.0: version PCRE2_10.47 required by libyang.so.2 not defined\n".to_vec(),
            exit: Exit { code: 1, ..Exit::default() },
        };
        let error =
            verify_frr_output(&failure, "running FRR configuration", "192.0.2.0/24").unwrap_err();
        assert!(error.to_string().contains("FreeBSD loader"));
        assert!(
            error
                .to_string()
                .contains("PCRE2_10.47 required by libyang.so.2")
        );
    }

    #[test]
    fn f07_require_running_bgp_and_check_the_full_network_prefix() {
        let prefix = "192.0.2.0/24";
        assert!(check_route("", prefix).is_err());
        let unrelated = "router bgp 65551\n network 192.0.2.0/25\n";
        assert!(check_route(unrelated, prefix).is_ok());
        let stale = "router bgp 65551\n network 192.0.2.0/24 route-map test\n";
        assert!(check_route(stale, prefix).is_err());
    }

    #[test]
    fn f06_configctl_needs_an_acknowledgment_even_when_the_command_exits_zero() -> Result<()> {
        let mut reply = Execution {
            stdout: b"Action not allowed or missing\n".to_vec(),
            stderr: vec![],
            exit: Exit::default(),
        };
        let error = require_ok(&reply).unwrap_err();
        assert!(error.to_string().contains("Action not allowed or missing"));
        reply.stdout = vec![];
        assert!(require_ok(&reply).is_err());
        reply.stdout = b"OK\n".to_vec();
        require_ok(&reply)?;
        reply.exit.timed_out = true;
        assert!(
            require_ok(&reply)
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        Ok(())
    }
}
