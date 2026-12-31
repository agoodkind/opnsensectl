//! Cancel real configuration requests after the test worker flushes the first XML chunk.
use crate::process::decode_reply;
use crate::process::guest;
use crate::process::private_file;
use crate::process::run_with_input;
use crate::services::Storage;
use crate::setup;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use opnsense_proto::Client;
use opnsense_proto::v1;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use tokio::runtime::Runtime;
use tokio::time::timeout;
use v1::download_response::Body as Download;
use v1::edit_request::Operation;

const SOCKET: &str = "/run/transport-host-162/opnsense.sock";
const ROOT: &str = "/tmp/oss162-validation/xml";
const CONFIG: &str = "/tmp/oss162-validation/xml/config.xml";
const BACKUPS: &str = "/tmp/oss162-validation/xml/backup";
const WORKER: &str = "/tmp/oss162-validation/xml/worker.pid";
const ARM: &str = "/tmp/oss162-validation/xml/arm";
const READY: &str = "/tmp/oss162-validation/xml/ready.json";
const CANCELLED: &str = "/tmp/oss162-validation/xml/cancelled.json";
const LIMIT: Duration = Duration::from_secs(15);
const CHUNK: u64 = 16 * 1024;

#[derive(Debug, Eq, PartialEq, Serialize)]
struct Fingerprint {
    bytes: u64,
    sha256: String,
}

type Inventory = BTreeMap<String, Fingerprint>;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Marker {
    operation: String,
    path: String,
    bytes: u64,
}

fn names(directory: &str) -> Result<Vec<String>> {
    let names = guest(&["/bin/ls", "-1A", directory])?;
    Ok(names.lines().map(str::to_owned).collect())
}

fn inventory() -> Result<Inventory> {
    let mut paths = vec![CONFIG.to_owned()];
    for name in names(BACKUPS)? {
        ensure!(
            name.ends_with(".xml")
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
            "Unexpected file in the XML backup directory"
        );
        paths.push(format!("{BACKUPS}/{name}"));
    }
    let mut stat = vec!["/usr/bin/stat", "-f", "%HT %z"];
    let mut digest = vec!["/sbin/sha256", "-q"];
    stat.extend(paths.iter().map(String::as_str));
    digest.extend(paths.iter().map(String::as_str));
    let sizes = guest(&stat)?;
    let hashes = guest(&digest)?;
    ensure!(
        sizes.lines().count() == paths.len() && hashes.lines().count() == paths.len(),
        "QEMU Guest Agent did not return a measurement for every XML file"
    );
    let mut files = Inventory::new();
    for ((path, size), hash) in paths.into_iter().zip(sizes.lines()).zip(hashes.lines()) {
        let bytes = size
            .strip_prefix("Regular File ")
            .context("Expected a regular XML file")?
            .parse()?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid guest XML digest"
        );
        files.insert(
            path,
            Fingerprint {
                bytes,
                sha256: hash.to_owned(),
            },
        );
    }
    Ok(files)
}

fn verify_backups(before: &Inventory, after: &Inventory, created: bool) -> Result<()> {
    for (path, original) in before {
        if path != CONFIG {
            ensure!(
                after.get(path) == Some(original),
                "A previous recovery copy changed"
            );
        }
    }
    let mut new = after.iter().filter(|(path, _)| !before.contains_key(*path));
    if created {
        let (path, copy) = new
            .next()
            .context("The XML edit did not save its recovery copy")?;
        ensure!(
            path.starts_with(BACKUPS) && *copy == before[CONFIG],
            "The new recovery copy differs from the original XML"
        );
    }
    ensure!(
        new.next().is_none(),
        "Unexpected additional XML recovery file"
    );
    Ok(())
}

async fn serial_xml(client: &Client, expected: &Fingerprint) -> Result<String> {
    let mut replies = client
        .transfers()
        .download(v1::DownloadRequest {
            source: Some(v1::download_request::Source::Configuration(true)),
        })
        .await?
        .into_inner();
    let mut data = Vec::new();
    ensure!(
        matches!(replies.message().await?.and_then(|reply| reply.body),
        Some(Download::TotalBytes(bytes)) if bytes == expected.bytes),
        "Wrong XML fixture size"
    );
    loop {
        match replies.message().await?.and_then(|reply| reply.body) {
            Some(Download::Chunk(chunk)) => {
                ensure!(
                    chunk.offset == data.len() as u64 && !chunk.data.is_empty(),
                    "Invalid XML chunk"
                );
                data.extend_from_slice(&chunk.data);
                ensure!(data.len() as u64 <= expected.bytes, "Unexpected XML data");
            }
            Some(Download::Finish(receipt)) => {
                ensure!(
                    receipt.total_bytes == expected.bytes
                        && receipt.sha256 == expected.sha256
                        && data.len() as u64 == expected.bytes
                        && format!("{:x}", Sha256::digest(&data)) == expected.sha256,
                    "The serial XML does not match the guest fixture"
                );
                ensure!(
                    replies.message().await?.is_none(),
                    "Unexpected data after the XML receipt"
                );
                return Ok(String::from_utf8(data)?);
            }
            _ => bail!("Incomplete XML download"),
        }
    }
}

fn arm(input: &Path) -> Result<()> {
    let response = run_with_input(
        15,
        &[
            "qm",
            "guest",
            "exec",
            "162",
            "--pass-stdin",
            "1",
            "--timeout",
            "10",
            "--",
            "/usr/bin/tee",
            ARM,
        ],
        input,
    )?;
    ensure!(
        decode_reply(response.as_bytes())? == std::fs::read_to_string(input)?,
        "The worker marker differs from the requested operation"
    );
    Ok(())
}

fn wait_marker(path: &str) -> Result<Marker> {
    let start = Instant::now();
    loop {
        let files = names(ROOT)?;
        if files.iter().any(|name| format!("{ROOT}/{name}") == path) {
            return Ok(serde_json::from_str(&guest(&["/bin/cat", path])?)?);
        }
        ensure!(start.elapsed() < LIMIT, "Timed out waiting for {path}");
    }
}

fn verify_stage(marker: &Marker, action: &str) -> Result<()> {
    let path = Path::new(&marker.path);
    let parent = if action == "backup" { BACKUPS } else { ROOT };
    ensure!(
        marker.operation == action
            && marker.bytes == CHUNK
            && path.parent() == Some(Path::new(parent))
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".opnsensed-xml.") && name.ends_with(".tmp")),
        "Unexpected XML staging report"
    );
    let observed = guest(&["/usr/bin/stat", "-f", "%HT %z", &marker.path])?;
    ensure!(
        observed.trim() == format!("Regular File {CHUNK}"),
        "The staged XML did not contain exactly 16 KiB"
    );
    Ok(())
}

struct Trial<'a> {
    runtime: Runtime,
    dir: &'a Path,
    client: Client,
}

impl Trial<'_> {
    fn verify_worker(&self) -> Result<()> {
        let active = guest(&["/usr/bin/pgrep", "-F", WORKER])?
            .trim()
            .parse::<u32>()?;
        ensure!(
            active == self.client.identity().process_id,
            "The fixture PID does not identify the active serial worker"
        );
        Ok(())
    }

    fn xml(&self, files: &Inventory) -> Result<String> {
        self.runtime
            .block_on(async { timeout(LIMIT, serial_xml(&self.client, &files[CONFIG])).await? })
    }

    fn edit_gateway(&self, operation: Operation) -> Result<()> {
        self.verify_worker()?;
        let before = inventory()?;
        let reply = self
            .runtime
            .block_on(async {
                timeout(
                    LIMIT,
                    self.client.configuration().edit(v1::EditRequest {
                        operation: Some(operation),
                    }),
                )
                .await
            })??
            .into_inner();
        ensure!(
            reply.changed_count == 1,
            "The unarmed gateway edit did not change exactly one entry"
        );
        let after = inventory()?;
        verify_backups(&before, &after, true)?;
        ensure!(
            before[CONFIG] != after[CONFIG],
            "The gateway edit did not change the fixture"
        );
        Ok(())
    }

    fn cancel(&self, label: &str, operation: Option<Operation>) -> Result<()> {
        self.verify_worker()?;
        let before = inventory()?;
        let fixture = self.xml(&before)?;
        ensure!(
            fixture.contains("<name>before</name>"),
            "Unexpected fixture name"
        );
        let inject = matches!(operation, Some(Operation::InjectGatewayV6(_)));
        ensure!(
            fixture.contains("<gatewayv6>lab</gatewayv6>") != inject,
            "Unexpected gateway state"
        );
        let action = if operation.is_some() {
            "edit"
        } else {
            "backup"
        };
        let mut api = self.client.configuration();
        let input = self.dir.join(format!("{label}.arm"));
        private_file(&input)?.write_all(action.as_bytes())?;
        let baseline = names(ROOT)?;
        ensure!(
            !baseline
                .iter()
                .any(|name| matches!(name.as_str(), "ready.json" | "arm" | "cancelled.json")),
            "Clear stale markers in the private XML fixture"
        );
        let result = (|| {
            arm(&input)?;
            let task = self.runtime.spawn(async move {
                if let Some(operation) = operation {
                    api.edit(v1::EditRequest {
                        operation: Some(operation),
                    })
                    .await?;
                } else {
                    api.backup(v1::BackupRequest {
                        label: "standalone".into(),
                    })
                    .await?;
                }
                Ok::<_, tonic::Status>(())
            });
            let ready = wait_marker(READY).and_then(|marker| {
                verify_stage(&marker, action)?;
                ensure!(
                    self.xml(&before)? == fixture,
                    "A concurrent read did not return the original XML while the write was pending"
                );
                Ok(marker)
            });
            task.abort();
            let outcome = self.runtime.block_on(task);
            ensure!(
                matches!(&outcome, Err(error) if error.is_cancelled()),
                "The XML RPC returned before the caller aborted it. {outcome:?}"
            );
            let ready = ready?;
            let observed = wait_marker(CANCELLED)?;
            ensure!(
                ready == observed,
                "A different writer observed cancellation"
            );
            self.verify_worker()?;
            Ok::<_, anyhow::Error>(observed)
        })();
        let cleanup = guest(&["/bin/rm", "-f", ARM, READY, CANCELLED]);
        if let Err(cleanup_error) = cleanup {
            return match result {
                Err(error) => {
                    Err(error).context(format!("XML marker cleanup failed. {cleanup_error:#}"))
                }
                Ok(_) => Err(cleanup_error),
            };
        }
        let observed = result?;
        let after = inventory()?;
        ensure!(
            before[CONFIG] == after[CONFIG],
            "Cancellation changed live fixture XML"
        );
        verify_backups(&before, &after, action == "edit")?;
        ensure!(
            names(ROOT)? == baseline,
            "The XML writer left a temporary file or recovery record"
        );
        ensure!(
            self.xml(&after)? == fixture,
            "The serial XML changed after cancellation"
        );
        let result = json!({
            "case": label, "worker": self.client.identity().process_id,
            "concurrent_read_matched": true, "cancellation": observed,
            "before": before, "after": after
        });
        serde_json::to_writer_pretty(
            private_file(&self.dir.join(format!("{label}.json")))?,
            &result,
        )?;
        println!("{result}");
        Ok(())
    }
}

pub fn run(dir: &Path) -> Result<()> {
    let _lock = setup::Lab::lock_vm(Storage::Protected)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let client = runtime.block_on(Client::connect(Path::new(SOCKET), LIMIT))?;
    let trial = Trial {
        runtime,
        dir,
        client,
    };
    trial.verify_worker()?;
    for path in [ROOT, BACKUPS, CONFIG, WORKER] {
        ensure!(
            guest(&["/bin/realpath", path])?.trim() == path,
            "Expected the dedicated XML fixture path {path}"
        );
    }
    let initial = inventory()?;
    let original = trial.xml(&initial)?;
    ensure!(
        initial[CONFIG].bytes > 3 * CHUNK
            && original.contains("<name>before</name>")
            && original.contains("<gatewayv6>lab</gatewayv6>"),
        "Prepare a large isolated configuration with the original name and gateway"
    );
    setup::new_dir(dir)?;
    trial.cancel(
        "set",
        Some(Operation::Set(v1::Assignment {
            xpath: "/opnsense/name".into(),
            value: "changed".into(),
        })),
    )?;
    trial.cancel("delete", Some(Operation::Delete("/opnsense/name".into())))?;
    trial.cancel("strip", Some(Operation::StripGatewayV6(true)))?;
    trial.edit_gateway(Operation::StripGatewayV6(true))?;
    let injected = trial.cancel("inject", Some(Operation::InjectGatewayV6("lab".into())));
    let restored = trial.edit_gateway(Operation::InjectGatewayV6("lab".into()));
    if let Err(restore_error) = restored {
        return match injected {
            Err(error) => {
                Err(error).context(format!("Restoring the gateway failed. {restore_error:#}"))
            }
            Ok(()) => Err(restore_error),
        };
    }
    injected?;
    trial.cancel("backup", None)?;
    ensure!(
        inventory()?[CONFIG] == initial[CONFIG],
        "The original XML digest changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_lost_prior_backups_and_partial_or_extra_recovery_copies() -> Result<()> {
        let fingerprint = |bytes| Fingerprint {
            bytes,
            sha256: "a".repeat(64),
        };
        let previous = format!("{BACKUPS}/previous.xml");
        let new = format!("{BACKUPS}/new.xml");
        let before = Inventory::from([
            (CONFIG.to_owned(), fingerprint(65_536)),
            (previous.clone(), fingerprint(50_000)),
        ]);
        let mut after = Inventory::from([
            (CONFIG.to_owned(), fingerprint(65_536)),
            (previous.clone(), fingerprint(50_000)),
        ]);
        verify_backups(&before, &after, false)?;
        assert!(verify_backups(&before, &after, true).is_err());
        after.insert(new.clone(), fingerprint(CHUNK));
        assert!(verify_backups(&before, &after, true).is_err());
        after.insert(new, fingerprint(65_536));
        verify_backups(&before, &after, true)?;
        assert!(verify_backups(&before, &after, false).is_err());
        after.get_mut(&previous).unwrap().sha256 = "b".repeat(64);
        assert!(verify_backups(&before, &after, true).is_err());
        after.remove(&previous);
        assert!(verify_backups(&before, &after, true).is_err());
        Ok(())
    }
}
