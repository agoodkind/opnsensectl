use std::cell::Cell;

use super::*;

const NAME: &str = "pre-upgrade-26x-1700000000";
const TASK: &str = "UPID:local:00001234:0000ABCD:ABCDEF12:qmsnapshot:162:root@pam:";

#[derive(Debug, Eq, PartialEq, Copy, Clone)]
enum Fault {
    Busy,
    Active,
    Abandoned,
    Successful,
    MissingTask,
    Frozen,
    Preexisting,
    Unproven,
    Interrupted,
    Newer,
    Stuck,
    Timeout,
}

struct FakeRunner {
    fault: Fault,
    attempted: Cell<bool>,
    thaws: Cell<usize>,
    inspections: Cell<usize>,
}

fn adapter(fault: Fault) -> Commands<FakeRunner> {
    Commands {
        runner: FakeRunner {
            fault,
            attempted: Cell::new(false),
            thaws: Cell::new(0),
            inspections: Cell::new(0),
        },
        qm: "/test/qm".to_owned(),
        pvesh: "/test/pvesh".to_owned(),
        scope: "/test/systemd-run".to_owned(),
    }
}

impl Runner for FakeRunner {
    fn node(&self) -> Result<String> {
        Ok("local".to_owned())
    }

    async fn run(
        &self,
        program: &str,
        args: &[&str],
        wait: Duration,
        detached: bool,
    ) -> Result<String> {
        assert_eq!(detached, program == "/test/systemd-run");
        assert_eq!(wait, if detached { TASK_WAIT } else { PROBE });
        let started = self.attempted.get();
        let reply = match (program, args) {
            ("/test/qm", ["config", "162"]) => match self.fault {
                Fault::Busy => "agent: 1\nlock: snapshot",
                Fault::Active | Fault::Abandoned if started => "agent: 1\nlock: snapshot-delete",
                _ => "agent: enabled=1",
            },
            (
                "/test/pvesh",
                [
                    "get",
                    "/nodes/local/tasks",
                    "--output-format",
                    "json",
                    "--source",
                    "active",
                    "--vmid",
                    "162",
                    "--limit",
                    "0",
                ],
            ) => {
                if self.fault == Fault::Busy
                    || (started && matches!(self.fault, Fault::Active | Fault::Interrupted))
                {
                    r#"[{"upid":"another-task"}]"#
                } else {
                    "[]"
                }
            }
            ("/test/qm", ["guest", "cmd", "162", "fsfreeze-status"]) => {
                self.inspections.set(self.inspections.get() + 1);
                if self.fault == Fault::Preexisting
                    || (started
                        && !matches!(self.fault, Fault::Successful | Fault::MissingTask)
                        && (self.thaws.get() == 0 || self.fault == Fault::Stuck))
                {
                    "frozen"
                } else {
                    "thawed"
                }
            }
            ("/test/qm", ["guest", "cmd", "162", "fsfreeze-thaw"]) => {
                self.thaws.set(self.thaws.get() + 1);
                "1"
            }
            (
                "/test/systemd-run",
                [
                    "--scope",
                    "--quiet",
                    "--collect",
                    "/test/pvesh",
                    "create",
                    "/nodes/local/qemu/162/snapshot",
                    "--snapname",
                    NAME,
                    "--vmstate",
                    "0",
                    "--output-format",
                    "json",
                ],
            ) => {
                assert!(!self.attempted.replace(true));
                let progress = "freeze guest filesystem\nsnapshotting 'drive-scsi1'\ninternal qemu snapshot\nthaw guest filesystem\n";
                if self.fault == Fault::MissingTask {
                    return Ok(progress.to_owned());
                }
                return Ok(format!("{progress}{}\n", serde_json::to_string(TASK)?));
            }
            (
                "/test/systemd-run",
                [
                    "--scope",
                    "--quiet",
                    "--collect",
                    "/test/qm",
                    "delsnapshot",
                    "162",
                    NAME,
                ],
            ) => {
                assert!(!self.attempted.replace(true));
                bail!("Proxmox could not delete the disk snapshot.");
            }
            ("/test/pvesh", ["get", path, "--output-format", "json"])
                if *path == format!("/nodes/local/tasks/{TASK}/status") =>
            {
                match self.fault {
                    Fault::Successful => r#"{"status":"stopped","exitstatus":"OK"}"#,
                    Fault::Timeout => r#"{"status":"running"}"#,
                    _ => r#"{"status":"stopped","exitstatus":"disk snapshot failed"}"#,
                }
            }
            ("/test/pvesh", ["get", path, "--output-format", "json", "--limit", "0"])
                if *path == format!("/nodes/local/tasks/{TASK}/log") =>
            {
                if self.fault == Fault::Unproven {
                    r#"[{"t":"issuing guest-agent fs-freeze command"}]"#
                } else {
                    r#"[{"t":"guest-agent fs-freeze command succeeded"}]"#
                }
            }
            (
                "/test/pvesh",
                [
                    "get",
                    "/nodes/local/tasks",
                    "--output-format",
                    "json",
                    "--source",
                    "all",
                    "--vmid",
                    "162",
                    "--limit",
                    "1",
                ],
            ) => {
                if self.fault == Fault::Newer {
                    r#"[{"upid":"newer-task"}]"#
                } else {
                    return Ok(serde_json::json!([{"upid": TASK}]).to_string());
                }
            }
            _ => panic!("Unexpected local operation {program} {args:?}"),
        };
        Ok(reply.to_owned())
    }
}

#[tokio::test(start_paused = true)]
async fn g18_snapshot_requests_disk_only_in_a_detached_scope() -> Result<()> {
    let commands = adapter(Fault::Successful);
    commands.create("162", NAME).await?;
    assert!(commands.runner.attempted.get());
    assert_eq!(commands.runner.inspections.get(), 2);
    assert_eq!(commands.runner.thaws.get(), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn snapshot_progress_without_a_task_identifier_fails() {
    let commands = adapter(Fault::MissingTask);
    let error = commands.create("162", NAME).await.unwrap_err();
    assert!(format!("{error:#}").contains("did not return a snapshot task ID"));
    assert_eq!(commands.runner.thaws.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn g21_distinguish_active_and_abandoned_locks_after_a_failed_delete() {
    for (fault, reason) in [
        (Fault::Active, "active Proxmox task"),
        (Fault::Abandoned, "abandoned lock"),
    ] {
        let commands = adapter(fault);
        let error = commands
            .change("162", "delsnapshot", NAME)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(reason));
        assert!(format!("{error:#}").contains("could not delete the disk snapshot"));
        assert!(commands.runner.attempted.get());
    }
}

#[tokio::test(start_paused = true)]
async fn g21_stop_waiting_for_an_unfinished_task_without_thawing_or_unlocking() {
    let commands = adapter(Fault::Timeout);
    let start = tokio::time::Instant::now();
    let error = commands.create("162", NAME).await.unwrap_err();
    assert!(format!("{error:#}").contains("expired"));
    assert_eq!(start.elapsed(), TASK_WAIT);
    assert_eq!(commands.runner.thaws.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn g22_never_launch_a_snapshot_when_another_operation_owns_the_lock() {
    let commands = adapter(Fault::Busy);
    let error = commands.create("162", NAME).await.unwrap_err();
    assert!(error.to_string().contains("active Proxmox task"));
    assert!(!commands.runner.attempted.get());
}

#[tokio::test(start_paused = true)]
async fn g23_confirm_freeze_ownership_then_thaw_and_verify_the_result() {
    for fault in [Fault::Frozen, Fault::Stuck] {
        let commands = adapter(fault);
        let error = commands.create("162", NAME).await.unwrap_err();
        assert!(format!("{error:#}").contains("disk snapshot failed"));
        assert_eq!(
            format!("{error:#}").contains("did not restore"),
            fault == Fault::Stuck
        );
        assert_eq!(commands.runner.thaws.get(), 1);
        assert_eq!(commands.runner.inspections.get(), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn g23_preserve_preexisting_concurrent_and_unproven_freezes() {
    for fault in [
        Fault::Preexisting,
        Fault::Interrupted,
        Fault::Newer,
        Fault::Unproven,
    ] {
        let commands = adapter(fault);
        assert!(commands.create("162", NAME).await.is_err());
        assert_eq!(commands.runner.thaws.get(), 0, "{fault:?}");
        assert_eq!(commands.runner.attempted.get(), fault != Fault::Preexisting);
    }
}
