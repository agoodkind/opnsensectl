use super::*;
use crate::process::run;
use std::fs;
use std::time::Instant;
use tokio::time::sleep;

const SERVICE: &str = "/usr/sbin/service";
const AGENT: &str = "/sbin/sysctl";
const DEPLOYMENT: &str = "/usr/local/sbin/opnsensed";

fn boot() -> Result<String> {
    let id = guest(&[AGENT, "-nx", "kern.boot_id"])?;
    ensure!(
        id.contains("Dump:0x"),
        "FreeBSD omitted the boot identifier"
    );
    Ok(id)
}

async fn reboot() -> Result<()> {
    let old = boot()?;
    run(60, &["qm", "shutdown", "162", "--timeout", "50"])?;
    run(60, &["qm", "start", "162"])?;
    let start = Instant::now();
    loop {
        match boot() {
            Ok(next) if next != old => return Ok(()),
            Ok(_) => anyhow::bail!("FreeBSD reported the original boot identifier"),
            Err(error) if start.elapsed() > Duration::from_secs(180) => return Err(error),
            Err(_) => sleep(Duration::from_secs(2)).await,
        }
    }
}

async fn version(previous: &Client) -> Result<Client> {
    let next = connect().await?;
    ensure!(
        previous.identity().executable_sha256 == next.identity().executable_sha256,
        "Restart changed the selected executable"
    );
    ensure!(
        previous.identity().process_id != next.identity().process_id,
        "The original worker still answered after restart"
    );
    ensure!(
        next.identity().process_id == worker()?,
        "The PID file does not identify the running worker"
    );
    Ok(next)
}

async fn trial(case: &str, lab: &setup::Lab) -> Result<serde_json::Value> {
    let data = (0_u8..=255).cycle().take(SIZE).collect::<Vec<_>>();
    let digest = format!("{:x}", Sha256::digest(&data));
    let client = connect().await?;
    let prior = client.identity().process_id;
    let service = client
        .deployment()
        .inspect(v1::InspectRequest {})
        .await?
        .into_inner();
    let destination = format!("/conf/oss162-resume-{}", std::process::id());
    let executable = matches!(case, "stop-executable" | "restart-executable");
    let target = if executable {
        v1::upload::Target::ExecutableVersion("transfer-case".to_owned())
    } else {
        v1::upload::Target::File(destination.clone())
    };
    let mut header = v1::Upload {
        target: Some(target),
        total_bytes: SIZE as u64,
        sha256: digest.clone(),
        mode: 0o600,
        resume_id: None,
    };
    let mut transfer = start(&client, header.clone()).await?;
    let id = transfer.progress.transfer_id.clone();
    let path = if executable { DEPLOYMENT } else { &destination };
    let stage = stage_path(path, &id)?;
    let end = match case {
        "reboot" | "resume-stop" => CHECKPOINT + CHUNK,
        "crash" | "stop-executable" | "restart-executable" => SIZE / 2,
        "acknowledged" | "cancel" => CHUNK,
        _ => anyhow::bail!("Unknown upload lifecycle case"),
    };
    transfer.send(&data, end).await?;
    let committed = transfer.progress.committed_offset;
    ensure!(
        transfer.progress.received_offset == end as u64,
        "Guest did not acknowledge the intended byte count"
    );
    let observed = guest(&["/usr/bin/stat", "-f", "%z", &stage])?;
    ensure!(
        observed.trim().parse::<usize>()? == end,
        "Staging data changed before interruption"
    );
    if case == "cancel" {
        transfer
            .outgoing
            .send(v1::UploadRequest {
                body: Some(Request::Chunk(v1::Chunk {
                    offset: end as u64,
                    data: data[end..end + CHUNK].to_vec(),
                })),
            })
            .await?;
        let cancelled = timeout(
            WAIT,
            client.transfers().cancel(v1::CancelRequest {
                transfer_id: id.clone(),
            }),
        )
        .await??;
        ensure!(
            cancelled.into_inner().removed,
            "Guest never cancelled the active upload"
        );
        drop(transfer);
        lab.check_connection()?;
        let after = connect().await?;
        ensure!(
            after.identity() == client.identity(),
            "Cancellation changed the worker identity"
        );
        guest(&["/bin/test", "!", "-e", &stage])?;
        return Ok(
            json!({"case": case, "cancelled_with_unread_progress": true, "acknowledged": end,
                "follow_up_hostname_matches": true}),
        );
    }

    match case {
        "reboot" => reboot().await?,
        "crash" => {
            ensure!(
                worker()? == prior,
                "The worker exited before the test could stop it"
            );
            guest(&["/bin/kill", "-KILL", &prior.to_string()])?;
        }
        "restart-executable" => {
            timeout(WAIT, client.deployment().restart(v1::RestartRequest {})).await??;
        }
        _ => {
            guest(&[SERVICE, "opnsensed", "stop"])?;
            guest(&[SERVICE, "opnsensed", "start"])?;
        }
    }
    let disconnected = timeout(WAIT, transfer.incoming.message()).await?;
    ensure!(
        !matches!(disconnected, Ok(Some(_))),
        "The interrupted client still received data"
    );
    drop(transfer);
    let replacement = version(&client).await?;
    let state = replacement
        .deployment()
        .inspect(v1::InspectRequest {})
        .await?
        .into_inner();
    ensure!(
        state == service,
        "Interrupted upload changed the deployment selection"
    );
    let mut result = json!({"case":case, "acknowledged":end, "committed":committed,
        "prior_worker":prior, "new_worker":replacement.identity().process_id, "deployment_unchanged":true});
    if committed == 0 {
        guest(&["/bin/test", "!", "-e", &stage])?;
        let status = replacement
            .transfers()
            .status(v1::StatusRequest { transfer_id: id })
            .await;
        ensure!(
            matches!(status, Err(error) if error.code() == tonic::Code::NotFound),
            "The guest retained a transfer without a checkpoint"
        );
        result["partial_removed"] = true.into();
        return Ok(result);
    }
    ensure!(
        committed == CHECKPOINT as u64,
        "The saved checkpoint differs from the intended offset"
    );
    header.resume_id = Some(id);
    let mut resume = start(&replacement, header.clone()).await?;
    ensure!(
        resume.progress.received_offset == committed,
        "The resumed upload kept an uncommitted suffix"
    );
    if case == "resume-stop" {
        resume.send(&data, CHECKPOINT + 2 * CHUNK).await?;
        guest(&[SERVICE, "opnsensed", "stop"])?;
        guest(&[SERVICE, "opnsensed", "start"])?;
        drop(resume);
        let last = version(&replacement).await?;
        resume = start(&last, header).await?;
        ensure!(
            resume.progress.received_offset == committed,
            "Interrupted resume changed its checkpoint"
        );
        result["worker_after_second_stop"] = last.identity().process_id.into();
    }
    resume.send(&data, SIZE).await?;
    resume
        .finish(
            v1::Receipt {
                total_bytes: SIZE as u64,
                sha256: digest.clone(),
            },
            true,
        )
        .await?;
    ensure!(
        guest(&["/sbin/sha256", "-q", &destination])?.trim() == digest,
        "The final digest changed across the interruption"
    );
    guest(&["/bin/rm", &destination])?;
    result["final_digest_matches"] = true.into();
    Ok(result)
}

pub fn lifecycle(dir: &Path, case: &str) -> Result<()> {
    let lab = setup::Lab::open(Storage::Protected)?;
    ensure!(
        matches!(
            case,
            "crash"
                | "reboot"
                | "resume-stop"
                | "acknowledged"
                | "cancel"
                | "stop-executable"
                | "restart-executable"
        ),
        "Unknown upload lifecycle case"
    );
    setup::new_dir(dir)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(trial(case, &lab))?;
    fs::write(dir.join("result.json"), serde_json::to_vec_pretty(&result)?)?;
    println!("{result}");
    Ok(())
}
