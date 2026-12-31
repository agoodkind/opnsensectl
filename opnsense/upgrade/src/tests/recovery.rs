use std::fs;

use super::*;

const CHILD: &str = "pre-upgrade-26x-1700000001";

#[tokio::test(start_paused = true)]
async fn g17_auto_rollback_starts_stopped_router_and_redials_until_guest_answers() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.guest.fail = "egress_ipv4";
    let outcome = engine.run().await?;
    assert_eq!(outcome.reached, Phase::RolledBack);
    assert!(outcome.auto_rollback);
    assert_eq!(engine.guest.reconnects, 2);
    assert_eq!(engine.guest.probes, 1);
    assert!(engine.host.running);
    assert!(engine.host.actions.ends_with(&[
        format!("rollback {BASELINE}"),
        "running".to_owned(),
        "start".to_owned(),
    ]));
    assert!(engine.validate().await.is_err());
    assert_eq!(engine.store.current()?.phase, Phase::RolledBack);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g17_probe_only_after_a_fresh_serial_connection_and_bound_retries() -> Result<()> {
    for offline in [2, usize::MAX] {
        let (_dir, mut engine) = setup()?;
        engine.prepare().await?;
        engine.guest.offline = offline;
        engine.options.post_rollback_wait = Duration::from_secs(5);
        let result = engine.rollback().await;
        if offline == 2 {
            assert_eq!(result?.phase, Phase::RolledBack);
            assert_eq!(engine.guest.probes, 1);
        } else {
            assert!(result.is_err());
            assert_eq!(engine.store.current()?.phase, Phase::RollbackFailed);
            assert_eq!(engine.guest.probes, 0);
            assert!(engine.prepare().await.is_err());
            assert!(engine.observer.0.contains(&(
                crate::engine::ROLLBACK_FAILED,
                Level::Error,
                false
            )));
        }
        assert_eq!(engine.guest.reconnects, 3);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g18_reject_saved_memory_and_unknown_snapshot_type_before_any_deletion() -> Result<()> {
    for vmstate in [Some(1), None] {
        let (_dir, mut engine) = setup()?;
        engine.prepare().await?;
        engine
            .host
            .tree
            .iter_mut()
            .find(|s| s.name == BASELINE)
            .unwrap()
            .vmstate = vmstate;
        engine
            .host
            .tree
            .push(snapshot("known-good-child", Some(BASELINE)));
        engine.host.actions.clear();
        engine.options.reset_confirm = true;
        assert!(engine.rollback().await.is_err());
        assert!(engine.reset().await.is_err());
        assert_eq!(engine.host.actions, ["list", "list"]);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g19_select_watchdog_descendants_only_and_delete_deepest_first() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.prepare().await?;
    engine.host.tree = vec![
        snapshot("root", None),
        snapshot(BASELINE, Some("root")),
        snapshot("pre-deploy-child", Some(BASELINE)),
        snapshot("copy-of-known-good", Some(BASELINE)),
        snapshot("operator", Some("pre-deploy-child")),
        snapshot("known-good-grandchild", Some("operator")),
        snapshot("known-good-sibling", Some("root")),
        snapshot("current", Some("known-good-grandchild")),
    ];
    engine.host.actions.clear();
    engine.rollback().await?;
    assert_eq!(
        engine.host.actions,
        [
            "list",
            "delete known-good-grandchild",
            "delete pre-deploy-child",
            "rollback pre-upgrade-26x-1700000000",
            "running",
            "start",
        ]
    );
    assert!(
        engine
            .host
            .tree
            .iter()
            .any(|s| s.name == "known-good-sibling")
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g19_refuse_missing_ambiguous_or_cyclic_ancestry() -> Result<()> {
    for invalid in [
        snapshot("known-good-orphan", Some("absent")),
        snapshot("known-good-duplicate", None),
        snapshot("known-good-cycle", Some("known-good-cycle")),
        snapshot(BASELINE, Some("root")),
        snapshot("known-good-current", Some("current")),
    ] {
        let (_dir, mut engine) = setup()?;
        engine.prepare().await?;
        engine
            .host
            .tree
            .push(snapshot("known-good-child", Some(BASELINE)));
        engine.host.tree.push(invalid);
        engine.host.actions.clear();
        assert!(engine.rollback().await.is_err());
        assert_eq!(engine.host.actions, ["list"]);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g20_preserve_active_failed_recent_and_unrelated_snapshots() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    let mut state = engine.prepare().await?;
    state.phase = Phase::RollbackFailed;
    state.snapshot = "pre-upgrade-26x-11".to_owned();
    engine.store.save(&mut state, engine.clock.now())?;
    engine.host.tree.extend([
        snapshot("pre-upgrade-26x-10", Some(BASELINE)),
        snapshot(&state.snapshot, Some(BASELINE)),
        snapshot("keep-pre-upgrade-26x-1", Some(BASELINE)),
        snapshot("pre-upgrade-26x-invalid", Some(BASELINE)),
        snapshot("known-good-1", Some(BASELINE)),
        snapshot("pre-upgrade-26x-2400000000", Some(BASELINE)),
    ]);
    engine.options.gc_older_than = Duration::from_secs(60);
    engine.options.dry_run_gc = true;
    let result = engine.gc().await?;
    assert_eq!(result.deleted, ["pre-upgrade-26x-10"]);
    assert!(result.skipped.contains(&state.snapshot));
    assert!(
        !engine
            .host
            .actions
            .iter()
            .any(|action| action.starts_with("delete "))
    );
    engine.options.dry_run_gc = false;
    assert_eq!(engine.gc().await?.deleted, result.deleted);
    assert!(
        engine
            .host
            .tree
            .iter()
            .all(|s| s.name != "pre-upgrade-26x-10")
    );
    for preserved in [
        &state.snapshot[..],
        BASELINE,
        "keep-pre-upgrade-26x-1",
        "pre-upgrade-26x-invalid",
        "known-good-1",
    ] {
        assert!(engine.host.tree.iter().any(|s| s.name == preserved));
    }
    fs::write(engine.store.path(), b"invalid state")?;
    engine.host.actions.clear();
    assert!(engine.gc().await.is_err());
    assert!(engine.host.actions.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g20_refuse_cleanup_when_the_active_baseline_disappears() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.run().await?;
    let prior = fs::read(engine.store.path())?;
    engine.host.actions.clear();
    engine.host.tree = vec![
        snapshot("pre-upgrade-26x-1", None),
        snapshot("current", Some("pre-upgrade-26x-1")),
    ];
    assert!(engine.gc().await.is_err());
    assert!(engine.commit().await.is_err());
    assert_eq!(engine.host.actions, ["list", "list"]);
    assert_eq!(fs::read(engine.store.path())?, prior);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g25_g26_g29_committed_reset_only_releases_snapshots_and_validation_refuses() -> Result<()>
{
    for keep in [false, true] {
        let (_dir, mut engine) = setup()?;
        engine.options.keep_snapshot = keep;
        engine.options.reset_confirm = true;
        engine.run().await?;
        engine.commit().await?;
        engine.host.actions.clear();
        let record = fs::read(engine.store.path())?;
        assert_eq!(engine.commit().await?.phase, Phase::Committed);
        assert!(engine.validate().await.is_err());
        assert!(engine.rollback().await.is_err());
        assert_eq!(record, fs::read(engine.store.path())?);
        assert!(engine.host.actions.is_empty());
        let plan = engine.reset().await?;
        assert_eq!(plan.nothing_to_do, !keep);
        assert_eq!(plan.applied, keep);
        assert!(plan.rollback_target.is_empty());
        assert_eq!(engine.guest.core, HOTFIX);
        assert_eq!(engine.store.path().exists(), !keep);
        assert!(
            !engine
                .host
                .actions
                .iter()
                .any(|s| s.starts_with("rollback"))
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g27_refuse_both_confirmations_and_rollback_without_contacting_proxmox() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.run().await?;
    engine.host.tree.push(snapshot(CHILD, Some(BASELINE)));
    let prior = fs::read(engine.store.path())?;
    engine.host.actions.clear();
    for confirm in [false, true] {
        engine.options.reset_confirm = confirm;
        assert!(
            engine
                .reset()
                .await
                .unwrap_err()
                .to_string()
                .contains("passed validation")
        );
        assert!(engine.rollback().await.is_err());
        assert_eq!(fs::read(engine.store.path())?, prior);
        assert!(engine.host.actions.is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g24_to_g29_reset_every_phase_with_and_without_the_baseline() -> Result<()> {
    for phase in [
        None,
        Some(Phase::Prepared),
        Some(Phase::Executing),
        Some(Phase::Executed),
        Some(Phase::ExecuteFailed),
        Some(Phase::ExecuteHung),
        Some(Phase::ValidatedPass),
        Some(Phase::ValidatedPartial),
        Some(Phase::ValidatedFail),
        Some(Phase::RolledBack),
        Some(Phase::RollbackFailed),
        Some(Phase::Committed),
    ] {
        for present in [false, true] {
            let (_dir, mut engine) = setup()?;
            let mut state = engine.prepare().await?;
            if let Some(phase) = phase {
                state.phase = phase;
                engine.store.save(&mut state, engine.clock.now())?;
            } else {
                fs::remove_file(engine.store.path())?;
            }
            if !present {
                engine.host.tree = vec![snapshot("current", None)];
            }
            engine.host.actions.clear();
            let result = engine.reset().await;
            match phase {
                Some(Phase::ValidatedPass) => {
                    assert!(result.is_err());
                    assert!(engine.host.actions.is_empty());
                }
                Some(Phase::Committed) | None => {
                    let plan = result?;
                    assert!(plan.rollback_target.is_empty());
                    assert_eq!(plan.nothing_to_do, !present);
                }
                Some(_) if !present => assert!(result.is_err()),
                Some(_) => {
                    assert_eq!(result?.rollback_target, BASELINE);
                    assert_eq!(engine.host.actions, ["list"]);
                    engine.options.reset_confirm = true;
                    assert!(engine.reset().await?.applied);
                    assert!(!engine.store.path().exists());
                    assert_eq!(engine.guest.probes, 1);
                }
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g28_reset_keeps_recovery_record_after_a_failed_delete_or_restore() -> Result<()> {
    for failure in [
        "delete pre-upgrade-26x-1700000001",
        "rollback pre-upgrade-26x-1700000000",
    ] {
        let (_dir, mut engine) = setup()?;
        engine.options.reset_confirm = true;
        let state = engine.prepare().await?;
        let before = fs::read(engine.store.path())?;
        engine.host.tree.push(snapshot(CHILD, Some(BASELINE)));
        engine.host.fail = failure;
        assert!(engine.reset().await.is_err());
        assert_eq!(fs::read(engine.store.path())?, before);
        let failure_file = engine
            .store
            .root
            .join(state.deploy_id)
            .join("reset-failure.json");
        assert!(fs::read_to_string(failure_file)?.contains(failure));
        assert_eq!(engine.host.actions.last().unwrap(), failure);
        engine.host.fail = "";
        assert!(engine.reset().await?.applied);
        assert!(engine.state()?.is_none());
    }
    Ok(())
}
