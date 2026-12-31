use crate::command;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Args;
use opnsense_proto::Client;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::time::Duration;

const DNS_PORT: u16 = 53;
const UNBOUND_CONFIG: &str = "/var/unbound/unbound.conf";

#[derive(Args)]
pub struct ValidationSpec {
    /// Unbound forward zone to verify.
    #[arg(long)]
    pub zone: String,
    /// Absolute path to the generated Unbound include.
    #[arg(long)]
    pub include: PathBuf,
    /// IPv4 address of the plain DNS forwarder.
    #[arg(long)]
    pub upstream: Ipv4Addr,
    /// Port of the plain DNS forwarder.
    #[arg(long, default_value_t = DNS_PORT)]
    pub upstream_port: u16,
    /// Name of an uncached probe record within the forward zone.
    #[arg(long)]
    pub record: String,
    /// Expected IPv4 address in the probe's A record.
    #[arg(long)]
    pub expected: Ipv4Addr,
}

pub async fn validate(client: &Client, spec: &ValidationSpec, limit: Duration) -> Result<()> {
    ensure!(
        spec.include.is_absolute(),
        "Specify an absolute Unbound include path"
    );
    let include = spec
        .include
        .to_str()
        .context("Specify a UTF-8 Unbound include path")?;
    ensure!(spec.upstream_port != 0, "Specify a nonzero DNS port");

    let zone = dns_name(&spec.zone)?;
    let record = dns_name(&spec.record)?;
    ensure!(
        record != "."
            && (zone == "."
                || record == zone
                || record
                    .strip_suffix(&zone)
                    .is_some_and(|prefix| prefix.ends_with('.'))),
        "Specify a probe record within {zone}"
    );
    let upstream = SocketAddrV4::new(spec.upstream, spec.upstream_port);
    let text = output(client, "/bin/cat", &[include], limit)
        .await
        .with_context(|| format!("Cannot read the generated Unbound include {include}"))?;
    check_include(&text, &zone, upstream)
        .with_context(|| format!("Generated Unbound include {include}"))?;

    let forwards = output(
        client,
        "/usr/local/sbin/unbound-control",
        &["-c", UNBOUND_CONFIG, "list_forwards"],
        limit,
    )
    .await
    .context("Cannot read the running Unbound forwarders")?;
    check_runtime(&forwards, &zone, upstream)?;

    let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, DNS_PORT);
    let (direct, forwarded) = tokio::join!(
        query(client, upstream, &record, spec.expected, limit),
        query(client, local, &record, spec.expected, limit),
    );
    direct.with_context(|| format!("Direct DNS query to {upstream} failed"))?;
    forwarded.context("Forwarded DNS query through Unbound failed")?;
    Ok(())
}

fn dns_name(name: &str) -> Result<String> {
    if name == "." {
        return Ok(name.to_owned());
    }
    let name = name.trim_end_matches('.');
    ensure!(
        name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            }),
        "Specify an ordinary DNS name"
    );
    Ok(format!("{}.", name.to_ascii_lowercase()))
}

fn same_name(first: &str, second: &str) -> bool {
    first
        .trim_end_matches('.')
        .eq_ignore_ascii_case(second.trim_end_matches('.'))
}

fn endpoint(value: &str) -> Option<SocketAddrV4> {
    match value.split_once('@') {
        Some((address, port)) => Some(SocketAddrV4::new(address.parse().ok()?, port.parse().ok()?)),
        None => Some(SocketAddrV4::new(value.parse().ok()?, DNS_PORT)),
    }
}

#[derive(Default)]
struct ForwardZone<'a> {
    name: &'a str,
    addresses: Vec<&'a str>,
    unsupported: bool,
}

fn generated_zones(text: &str) -> Vec<ForwardZone<'_>> {
    let mut zones = Vec::new();
    let mut current: Option<ForwardZone<'_>> = None;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
    {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value
            .split_whitespace()
            .next()
            .filter(|word| !word.starts_with('#'));
        let Some(value) = value else {
            zones.extend(current.take());
            if key == "forward-zone" {
                current = Some(ForwardZone::default());
            }
            continue;
        };
        let Some(zone) = current.as_mut() else {
            continue;
        };
        let value = value.trim_matches('"');
        match key {
            "name" => zone.name = value,
            "forward-addr" => zone.addresses.push(value),
            "forward-host" => zone.unsupported = true,
            "forward-first"
            | "forward-tcp-upstream"
            | "forward-tls-upstream"
            | "forward-ssl-upstream"
                if value == "yes" =>
            {
                zone.unsupported = true
            }
            _ => {}
        }
    }
    zones.extend(current);
    zones
}

fn check_include(text: &str, name: &str, upstream: SocketAddrV4) -> Result<()> {
    let zones = generated_zones(text);
    let mut matching = zones.iter().filter(|zone| same_name(zone.name, name));
    let zone = matching
        .next()
        .with_context(|| format!("Missing forward zone {name}"))?;
    ensure!(
        matching.next().is_none(),
        "Multiple generated definitions for forward zone {name}"
    );
    ensure!(
        !zone.unsupported
            && matches!(zone.addresses.as_slice(), [address] if endpoint(address) == Some(upstream)),
        "Expected one plain DNS forwarder at {upstream} for {name}"
    );
    Ok(())
}

fn check_runtime(text: &str, name: &str, upstream: SocketAddrV4) -> Result<()> {
    let mut active = text.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        if !same_name(fields.next()?, name) || fields.next()? != "IN" || fields.next()? != "forward"
        {
            return None;
        }
        let mut address = fields.next()?;
        if address == "+i" {
            address = fields.next()?;
        }
        Some((address, fields.next()))
    });
    let Some((address, None)) = active.next() else {
        anyhow::bail!("Running Unbound does not report a single forwarder for {name}");
    };
    // Some Unbound releases omit nonstandard ports in list_forwards.
    let matches = if address.contains('@') {
        endpoint(address) == Some(upstream)
    } else {
        address.parse::<Ipv4Addr>().ok().as_ref() == Some(upstream.ip())
    };
    ensure!(
        matches && active.next().is_none(),
        "Running Unbound does not forward {name} to {upstream} as configured"
    );
    if !address.contains('@') {
        println!(
            "Unbound reports the address for {name} without its port. The direct query uses port {}.",
            upstream.port()
        );
    }
    Ok(())
}

async fn query(
    client: &Client,
    server: SocketAddrV4,
    name: &str,
    expected: Ipv4Addr,
    limit: Duration,
) -> Result<()> {
    let port = server.port().to_string();
    let address = format!("@{}", server.ip());
    let reply = output(
        client,
        "/usr/bin/drill",
        &["-4", "-u", "-p", &port, name, &address, "A"],
        limit,
    )
    .await?;
    check_answer(&reply, name, expected)
}

fn check_answer(reply: &str, name: &str, expected: Ipv4Addr) -> Result<()> {
    let rcode = reply
        .lines()
        .find_map(|line| line.split_once("rcode: "))
        .and_then(|(_, value)| value.split([',', ' ']).next())
        .context("DNS response omitted its status")?;
    ensure!(rcode == "NOERROR", "DNS returned {rcode} for {name}");
    let mut answers = reply
        .lines()
        .skip_while(|line| *line != ";; ANSWER SECTION:");
    answers
        .next()
        .context("DNS response omitted its answer section")?;
    let found = answers
        .take_while(|line| !line.starts_with(';'))
        .any(|line| {
            let mut fields = line.split_whitespace();
            fields.next().is_some_and(|owner| same_name(owner, name))
                && fields.nth(1) == Some("IN")
                && fields.next() == Some("A")
                && fields.next().and_then(|value| value.parse().ok()) == Some(expected)
        });
    ensure!(
        found,
        "DNS did not return the expected A record {name} {expected}"
    );
    Ok(())
}

async fn output(client: &Client, program: &str, args: &[&str], limit: Duration) -> Result<String> {
    let result = command::execute(
        client,
        program.to_owned(),
        args.iter().map(|arg| (*arg).to_owned()).collect(),
        Vec::new(),
        false,
        limit,
    )
    .await
    .with_context(|| format!("Cannot run {program} on OPNsense"))?;
    let exit = result.exit;
    ensure!(!exit.timed_out, "{program} timed out");
    ensure!(
        !exit.stdout_truncated && !exit.stderr_truncated && !exit.output_incomplete,
        "{program} returned incomplete output"
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    ensure!(
        exit.code == 0,
        "{program} exited with {}. {}",
        exit.code,
        stderr.trim()
    );
    String::from_utf8(result.stdout).with_context(|| format!("{program} returned invalid text"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZONE: &str = "oss162.test.";
    const RECORD: &str = "probe.oss162.test.";
    const UPSTREAM: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 15), 5353);
    const EXPECTED: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 25);

    #[test]
    fn distinguish_missing_generated_zone_from_stale_runtime() -> Result<()> {
        let include = "forward-zone:\n  name: \"oss162.test.\"\n  forward-addr: 192.0.2.15@5353\n";
        let missing = check_include("# no generated zone\n", ZONE, UPSTREAM)
            .err()
            .context("Accepted a missing forward zone")?;
        assert!(missing.to_string().contains("Missing forward zone"));
        check_include(include, ZONE, UPSTREAM)?;
        let stale = check_runtime("oss162.test. IN forward 192.0.2.15@53\n", ZONE, UPSTREAM)
            .err()
            .context("Accepted the stale port")?;
        assert!(stale.to_string().contains("Running Unbound"));
        check_runtime("oss162.test. IN forward 192.0.2.15\n", ZONE, UPSTREAM)?;
        assert!(check_runtime("oss162.test. IN forward 192.0.2.16\n", ZONE, UPSTREAM).is_err());
        check_runtime(
            "oss162.test. IN forward +i 192.0.2.15@5353\n",
            ZONE,
            UPSTREAM,
        )
    }

    #[test]
    fn require_dns_answer_for_the_requested_name_and_address() -> Result<()> {
        let response = ";; ->>HEADER<<- opcode: QUERY, rcode: NOERROR, id: 42\n;; ANSWER SECTION:\nprobe.oss162.test. 0 IN A 192.0.2.25\n\n;; AUTHORITY SECTION:\n";
        check_answer(response, RECORD, EXPECTED)?;
        let refused = response.replace("NOERROR", "SERVFAIL");
        let error = check_answer(&refused, RECORD, EXPECTED)
            .err()
            .context("Accepted SERVFAIL")?;
        assert!(error.to_string().contains("SERVFAIL"));
        let authority_only = response.replace(";; ANSWER SECTION:", ";; AUTHORITY SECTION:");
        assert!(check_answer(&authority_only, RECORD, EXPECTED).is_err());
        let wrong_address = response.replace("192.0.2.25", "192.0.2.26");
        assert!(check_answer(&wrong_address, RECORD, EXPECTED).is_err());
        Ok(())
    }
}
