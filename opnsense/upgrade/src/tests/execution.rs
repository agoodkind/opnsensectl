use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::Value;

use super::*;
use crate::state::read_json;

fn restart(engine: TestEngine) -> Result<TestEngine> {
    Engine::new(
        engine.options,
        engine.guest,
        engine.host,
        engine.observer,
        FakeClock,
    )
}

#[tokio::test(start_paused = true)]
async fn g01_g02_g24_resume_serial_phases_and_prepare_after_commit() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    let first = engine.prepare().await?;
    let deployment = engine.store.root.join(&first.deploy_id);
    assert_eq!(
        fs::metadata(engine.store.path())?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(deployment.join("config.xml.pre"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        fs::read_to_string(deployment.join("config.xml.pre.sha256"))?
            .ends_with("  config.xml.pre\n")
    );
    let mut engine = restart(engine)?;
    assert_eq!(engine.execute().await?.deploy_id, first.deploy_id);
    let mut engine = restart(engine)?;
    assert!(engine.validate().await?.1.all_pass);
    assert_eq!(engine.guest.calls("/bin/hostname", &[]), 1);
    let mut engine = restart(engine)?;
    assert_eq!(engine.commit().await?.phase, Phase::Committed);
    let mut engine = restart(engine)?;
    let second = engine.prepare().await?;
    assert_ne!(second.deploy_id, first.deploy_id);
    assert_eq!(second.phase, Phase::Prepared);
    assert!(
        engine
            .observer
            .0
            .contains(&(crate::engine::VALIDATE, Level::Info, true))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g03_require_configuration_firmware_and_snapshot() -> Result<()> {
    for failure in ["/bin/cat", UPGRADE, "snapshot"] {
        let (_dir, mut engine) = setup()?;
        engine.guest.fail = failure;
        engine.host.fail = failure;
        assert!(engine.prepare().await.is_err());
        assert!(engine.state()?.is_none());
        assert_eq!(
            engine.host.actions.iter().any(|a| a == "snapshot"),
            failure == "snapshot"
        );
        assert_eq!(
            engine.observer.0.last(),
            Some(&(crate::engine::PREPARE, Level::Error, false))
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g04_metadata_links_snapshot_and_optional_diagnostic_failures() -> Result<()> {
    for (command, field) in [
        ("/usr/bin/netstat", "netstat_rn_inet6"),
        ("/usr/local/bin/vtysh", "bgp_status"),
        ("/sbin/bectl", "bectl"),
    ] {
        let (_dir, mut engine) = setup()?;
        engine.options.use_boot_environment = true;
        engine.guest.fail = command;
        let state = engine.prepare().await?;
        let dir = engine.store.root.join(state.deploy_id);
        let metadata: Value = read_json(&dir.join("metadata.json"))?;
        assert_eq!(metadata["snapshot"], BASELINE);
        assert!(
            metadata["diagnostics"][field]
                .as_str()
                .unwrap()
                .contains(command)
        );
        if field == "bgp_status" {
            let status: Value = read_json(&dir.join("bgp_status.json"))?;
            assert_eq!(status["captured"], false);
            assert!(status["reason"].as_str().unwrap().contains(command));
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g05_g06_g10_g11_apply_package_revision_with_upgrade_deadline_and_verify_hotfix()
-> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.exec_timeout = Duration::from_secs(300);
    engine.guest.long_upgrade = true;
    engine.prepare().await?;
    engine.execute().await?;
    assert_eq!(engine.guest.calls(UPGRADE, &["-p", "-t", "opnsense"]), 1);
    assert_eq!(engine.guest.calls(UPGRADE, &["-bk", "-c"]), 1);
    assert_eq!(engine.guest.calls(UPGRADE, &["-bk"]), 0);
    assert!(engine.guest.commands.iter().any(|(name, args, timeout)| {
        name == UPGRADE && args[0] == "-p" && *timeout == engine.options.upgrade_timeout
    }));
    assert_eq!(engine.guest.core, HOTFIX);
    assert!(!engine.guest.reboot);
    engine.guest.core = INITIAL.to_owned();
    let (state, report) = engine.validate().await?;
    assert_eq!(state.phase, Phase::ValidatedFail);
    assert_eq!(state.failing_check, ["firmware"]);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.note.contains(HOTFIX))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g06_stop_an_unresponsive_update_at_its_own_deadline() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.target = "27.1".to_owned();
    engine.prepare().await?;
    engine.guest.hang = UPGRADE;
    let start = tokio::time::Instant::now();
    assert!(engine.execute().await.is_err());
    assert_eq!(start.elapsed(), engine.options.upgrade_timeout);
    assert_eq!(engine.store.current()?.phase, Phase::ExecuteHung);
    assert!(!engine.guest.reboot);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g05_g08_g12_stage_major_release_then_wait_for_new_boot_before_reading_versions()
-> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.target = "27.1".to_owned();
    engine.guest.delayed_shutdown = 3;
    let outcome = engine.run().await?;
    assert_eq!(outcome.reached, Phase::ValidatedPass);
    assert_eq!(engine.guest.calls(UPGRADE, &["-u", "-r", "27.1"]), 1);
    assert_eq!(engine.guest.calls(UPGRADE, &["-p", "-t", "opnsense"]), 0);
    assert_eq!(engine.guest.calls(SHUTDOWN, &["-r", "+0"]), 1);
    assert_eq!(engine.guest.calls(BOOT, &["-nx", "kern.boot_id"]), 5);
    assert_eq!(engine.guest.core, "27.1");
    assert_eq!(engine.guest.base, "27.1");
    assert_eq!(engine.guest.kernel, "27.1");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g09_preview_pending_packages_and_sets_without_install_or_reboot() -> Result<()> {
    for target in ["", "27.1"] {
        let (_dir, mut engine) = setup()?;
        engine.options.dry_run_execute = true;
        engine.options.target = target.to_owned();
        engine.guest.available_sets = NEW_SETS.to_owned();
        engine.guest.fail = "egress_ipv4";
        let outcome = engine.run().await?;
        let dir = engine.store.root.join(outcome.state.deploy_id);
        let plan: Value = read_json(&dir.join("firmware.plan.json"))?;
        assert_eq!(plan["kernel_pending"], true);
        assert_eq!(plan["core_pending"], true);
        assert_eq!(plan["reboot_required"], true);
        assert_eq!(outcome.reached, Phase::Executed);
        assert!(!outcome.auto_rollback);
        assert!(!engine.guest.reboot);
        assert!(engine.guest.staged.is_empty());
        assert_eq!(engine.guest.core, INITIAL);
        assert!(!dir.join("firmware.post.json").exists());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g10_apply_always_reboot_only_when_packages_changed() -> Result<()> {
    for changed in [false, true] {
        let (_dir, mut engine) = setup()?;
        engine.guest.always_reboot = true;
        if !changed {
            engine.guest.desired = INITIAL.to_owned();
        }
        engine.prepare().await?;
        engine.execute().await?;
        assert_eq!(engine.guest.reboot, changed);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g13_clock_changes_cannot_prove_reboot() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.target = "27.1".to_owned();
    engine.guest.delayed_shutdown = usize::MAX;
    engine.prepare().await?;
    let error = engine.execute().await.unwrap_err();
    assert!(error.to_string().contains("boot ID"));
    assert!(engine.guest.clock_steps > 1);
    assert!(!engine.guest.new_boot);
    assert_eq!(engine.guest.calls(UPGRADE, &["-vk"]), 1);
    assert!(engine.validate().await.is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g08_g14_record_every_stale_component_after_reboot() -> Result<()> {
    for target in ["", "27.1"] {
        for component in ["core", "base", "kernel"] {
            let (_dir, mut engine) = setup()?;
            engine.options.target = target.to_owned();
            engine.guest.available_sets = NEW_SETS.to_owned();
            engine.guest.stale_component = component;
            let prepared = engine.prepare().await?;
            assert!(engine.execute().await.is_err());
            let state = engine.store.current()?;
            assert_eq!(state.phase, Phase::ExecuteFailed);
            assert!(state.error.unwrap().contains(component));
            assert!(
                engine
                    .store
                    .root
                    .join(prepared.deploy_id)
                    .join("firmware.post.json")
                    .exists()
            );
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g22_a_concurrent_controller_cannot_replace_the_record() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    let lock = engine.store.lock()?;
    assert!(engine.prepare().await.is_err());
    assert!(engine.host.actions.is_empty());
    assert!(engine.state()?.is_none());
    drop(lock);
    engine.host.fail = "config";
    assert!(engine.prepare().await.is_err());
    assert_eq!(engine.host.actions, ["config"]);
    assert!(engine.guest.commands.is_empty());
    assert!(engine.state()?.is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g30_check_each_hardware_source_before_preparation_update_and_reboot() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.guest.extra = true;
    assert!(engine.prepare().await.unwrap_err().is::<HardwareMismatch>());
    assert!(engine.state()?.is_none());

    for changed_host in [false, true] {
        let (_dir, mut engine) = setup()?;
        engine.prepare().await?;
        engine.guest.extra = true;
        if changed_host {
            engine
                .host
                .devices
                .insert("net2".to_owned(), "virtio=00:00:00:00:00:03".to_owned());
        }
        assert!(engine.execute().await.unwrap_err().is::<HardwareMismatch>());
        assert_eq!(engine.guest.calls("/usr/local/sbin/pkg", &["update"]), 0);
        assert_eq!(engine.guest.core, INITIAL);
        assert!(!engine.guest.reboot);
    }

    let (_dir, mut engine) = setup()?;
    engine.guest.extra_after_update = true;
    engine.guest.available_sets = NEW_SETS.to_owned();
    assert!(engine.run().await.unwrap_err().is::<HardwareMismatch>());
    assert!(!engine.guest.reboot);
    assert_eq!(engine.store.current()?.failing_check, ["hardware"]);
    assert!(engine.host.tree.iter().any(|entry| entry.name == BASELINE));
    assert!(
        !engine
            .host
            .actions
            .iter()
            .any(|action| action.starts_with("rollback"))
    );
    assert!(engine.validate().await.is_err());
    Ok(())
}
