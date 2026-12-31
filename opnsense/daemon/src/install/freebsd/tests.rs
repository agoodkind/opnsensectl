use super::*;

const TRANSPORT: &str =
    "/usr/local/sbin/transport-guest --config /usr/local/etc/transport-guest.toml";
const RUNNING: &str = "3729 1 0 daemon: /usr/local/sbin/transport-guest[4023] (daemon)
4023 3729 0 /usr/local/sbin/transport-guest --config /usr/local/etc/transport-guest.toml";

fn job() -> Result<Service> {
    Ok(Service {
        name: "transport_guest",
        definition: "",
        command: TRANSPORT,
        pair: identify(TRANSPORT, RUNNING)?,
    })
}

#[test]
fn recover_a_live_reader_before_starting_a_replacement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transport_guest.pid");
    let mut stops = Vec::new();
    let service = job()?;
    check_port(
        "USER CMD PID FD\nroot transport-guest 4023 10",
        service.pair,
    )?;
    service.stop_with(
        &path,
        || Ok(Some(i32::from(recorded(&path)? != Some(3729)))),
        || Ok(RUNNING.to_owned()),
        |active| {
            assert!(matches!(
                File::open(&path)?.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            stops.push(active);
            Ok(())
        },
    )?;
    assert_eq!(
        stops,
        [Pair {
            supervisor: 3729,
            child: 4023
        }]
    );
    assert!(!path.try_exists()?);
    Ok(())
}

#[test]
fn refuse_an_extra_retrying_supervisor_or_an_unrelated_reader() -> Result<()> {
    let duplicate =
        format!("{RUNNING}\n4261 1 0 daemon: /usr/local/sbin/transport-guest[6214] (daemon)");
    assert!(identify(TRANSPORT, &duplicate).is_err());
    assert!(identify(TRANSPORT, &RUNNING.replace("4023 3729", "4023 1")).is_err());
    assert!(check_port("USER CMD PID FD\nroot another 4973 12", job()?.pair).is_err());
    Ok(())
}

#[test]
fn never_stop_a_replacement_or_delete_its_supervisor_record() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transport_guest.pid");
    let service = job()?;
    let result = service.stop_with(
        &path,
        || {
            fs::remove_file(&path)?;
            fs::write(&path, "4777")?;
            Ok(Some(0))
        },
        || Ok(RUNNING.to_owned()),
        |_| panic!("Unexpected service stop"),
    );
    assert!(result.is_err());
    assert_eq!(recorded(&path)?, Some(4777));
    assert!(
        service
            .stop_with(
                &path,
                || panic!("Unexpected status query"),
                || panic!("Unexpected identity query"),
                |_| panic!("Unexpected service stop")
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn distinguish_a_clean_install_from_a_changed_process_pair() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transport_guest.pid");
    let mut service = job()?;
    assert!(
        service
            .stop_with(
                &path,
                || Ok(Some(0)),
                || Ok(RUNNING.replace("4023", "5000")),
                |_| panic!("Unexpected service stop")
            )
            .is_err()
    );
    assert!(!path.try_exists()?);
    service.pair = None;
    service.stop_with(
        &path,
        || Ok(Some(1)),
        || Ok(String::new()),
        |_| panic!("Unexpected service stop"),
    )?;
    assert!(!path.try_exists()?);
    Ok(())
}

#[test]
fn reject_a_worker_exit_or_replacement_after_successful_status() -> Result<()> {
    let service = job()?;
    let check = |listing: &str| service.check_records(listing, Some(3729), Some(4023));
    check(RUNNING)?;
    assert!(check("").is_err());
    assert!(check(&RUNNING.replace("4023", "7001")).is_err());
    assert!(check(&RUNNING.replacen("4023", "7001", 1)).is_err());
    assert!(service.check_records(RUNNING, Some(3729), None).is_err());
    Ok(())
}

#[test]
fn publication_keeps_an_existing_record_and_survives_interruption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("service.pid");
    let published = publish_record(&path, 3729)?;
    assert_eq!(recorded(&path)?, Some(3729));
    assert!(matches!(
        File::open(&path)?.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    assert!(publish_record(&path, 8000).is_err());
    drop(published);
    let mut stopped = false;
    job()?.stop_with(
        &path,
        || Ok(Some(0)),
        || Ok(RUNNING.to_owned()),
        |_| {
            stopped = true;
            Ok(())
        },
    )?;
    assert!(stopped);
    assert_eq!(recorded(&path)?, Some(3729));
    Ok(())
}

#[test]
fn reject_first_start_while_a_supervisor_or_orphaned_worker_runs() -> Result<()> {
    let supervisor = format!(
        "86934 1 0 daemon: /usr/local/sbin/opnsensed[87820] (daemon)\n87820 86934 0 {MANAGEMENT}"
    );
    assert!(require_idle(&supervisor).is_err());
    assert!(require_idle("1302 1 0 /var/db/opnsensed/releases/binary --config /usr/local/etc/opnsensed.toml worker").is_err());
    require_idle("2200 1 0 /usr/local/sbin/opnsensed install")?;
    Ok(())
}
