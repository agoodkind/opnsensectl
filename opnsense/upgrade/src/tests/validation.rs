use super::*;

#[tokio::test(start_paused = true)]
async fn g07_timeout_identifies_each_unresponsive_serial_check() -> Result<()> {
    for (command, check) in [
        ("version", "daemon_version"),
        ("/bin/hostname", "exec_hostname"),
    ] {
        let (_dir, mut engine) = setup()?;
        engine.prepare().await?;
        engine.execute().await?;
        engine.guest.hang = command;
        let start = tokio::time::Instant::now();
        let (state, report) = engine.validate().await?;
        assert_eq!(state.failing_check, [check]);
        assert!(
            report
                .checks
                .iter()
                .any(|item| item.name == check && item.note.contains("timed out"))
        );
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g15_check_egress_daemon_and_guest_independently() -> Result<()> {
    for (failure, check) in [
        ("", ""),
        ("egress_ipv4", "egress_ipv4"),
        ("egress_ipv6", "egress_ipv6"),
        ("version", "daemon_version"),
        ("/bin/hostname", "exec_hostname"),
    ] {
        let (_dir, mut engine) = setup()?;
        engine.guest.desired = INITIAL.to_owned();
        engine.prepare().await?;
        engine.execute().await?;
        engine.guest.fail = failure;
        let (state, report) = engine.validate().await?;
        assert_eq!(report.checks.len(), 4);
        if check.is_empty() {
            assert!(report.all_pass);
            assert_eq!(state.phase, Phase::ValidatedPass);
            assert!(state.failing_check.is_empty());
        } else {
            assert!(report.any_fail);
            assert!(report.partial);
            assert_eq!(state.phase, Phase::ValidatedFail);
            assert_eq!(state.failing_check, [check]);
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn g15_opt_in_to_manual_decision_on_partial_validation() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.accept_partial = true;
    engine.guest.fail = "egress_ipv6";
    let outcome = engine.run().await?;
    assert_eq!(outcome.reached, Phase::ValidatedPartial);
    assert!(!outcome.auto_rollback);
    assert!(engine.commit().await.is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn h12_egress_requires_the_intended_router_interface() -> Result<()> {
    let (_dir, mut engine) = setup()?;
    engine.options.egress_interface = Some("vtnet1".to_owned());
    engine.guest.target_interface = Some("vtnet0");
    engine.prepare().await?;
    engine.execute().await?;
    let (state, report) = engine.validate().await?;
    assert_eq!(state.failing_check, ["egress_ipv4", "egress_ipv6"]);
    assert_eq!(
        engine
            .guest
            .calls("/sbin/ping", &["-n", "-c", "1", "-t", "5", "192.0.2.1"]),
        0
    );
    assert!(
        report.checks[..2]
            .iter()
            .all(|check| check.note.contains("Expected vtnet1"))
    );
    assert!(report.checks[2..].iter().all(|check| check.pass));
    Ok(())
}

#[test]
fn g16_validate_each_address_family_and_explicit_vm_before_any_connection() {
    let options = |id, ipv4: &str, ipv6: &str| Options::new(id, "/state".into(), ipv4, ipv6);
    assert!(options(VMID, "192.0.2.1", "2001:db8::1").is_ok());
    for value in ["", " ", "2001:db8::1"] {
        assert!(
            options(VMID, value, "::1")
                .unwrap_err()
                .to_string()
                .contains("ping_target_ipv4")
        );
    }
    for value in ["", " ", "192.0.2.1"] {
        assert!(
            options(VMID, "192.0.2.1", value)
                .unwrap_err()
                .to_string()
                .contains("ping_target_ipv6")
        );
    }
    for id in [0, 99, 1_000_000_000] {
        assert!(
            options(id, "192.0.2.1", "2001:db8::1")
                .unwrap_err()
                .to_string()
                .contains("vmid")
        );
    }
    assert!(Proxmox::new("qm", "/usr/bin/pvesh", "/usr/bin/systemd-run").is_err());
}
