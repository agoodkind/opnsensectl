use super::*;

#[test]
fn checkpoint_failure_preserves_the_last_durable_offset() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(8);
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    let record = fixture.record(&id);
    let previous = fixture.state.join("saved");
    fs::rename(&record, &previous).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(upload.write_chunk(4, b"efgh").is_err());
    assert_eq!(upload.status().committed_offset, 4);
    drop(upload);
    fs::remove_dir(&record).unwrap();
    fs::rename(previous, &record).unwrap();
    let resumed = manager.start(spec, Some(&id)).unwrap();
    assert_eq!(resumed.status().received_offset, 4);
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcd");
}

#[test]
fn startup_removes_records_when_the_destination_directory_disappears() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut upload = manager.start(fixture.spec(8), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    drop(upload);
    fs::remove_file(fixture.partial(&id)).unwrap();
    fs::remove_dir(&fixture.write).unwrap();
    let restarted = fixture.manager();
    assert!(restarted.status(&id).unwrap().is_none());
    assert!(!fixture.record(&id).exists());
}

#[test]
fn invalid_record_metadata_cannot_authorize_a_resume_or_cancellation() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(8);
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    drop(upload);
    let path = fixture.record(&id);
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["prefix_sha256"] = "invalid".into();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(manager.status(&id).is_err());
    assert!(manager.start(spec, Some(&id)).is_err());
    assert!(manager.cancel(&id).is_err());
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcd");
}

#[test]
fn restart_recovers_only_committed_bytes_and_publishes_the_last_short_chunk() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut spec = fixture.spec(7);
    spec.sha256_hex = Some(digest(b"abcd\0\xffg"));
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let status = upload.write_chunk(0, b"ab").unwrap();
    assert_eq!((status.received_offset, status.committed_offset), (2, 0));
    assert_eq!(manager.status(&status.transfer_id).unwrap(), Some(status));
    let status = upload.write_chunk(2, b"cd").unwrap();
    assert_eq!((status.received_offset, status.committed_offset), (4, 4));
    let id = status.transfer_id;
    upload.write_chunk(4, b"zz").unwrap();
    drop(upload);
    drop(manager);
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcdzz");
    let restarted = fixture.manager();
    let mut resumed = restarted.start(spec.clone(), Some(&id)).unwrap();
    assert_eq!(resumed.status().received_offset, 4);
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"abcd");
    resumed.write_chunk(4, b"\0\xffg").unwrap();
    let completed = resumed
        .finish(&digest(b"abcd\0\xffg").to_uppercase())
        .unwrap();
    assert_eq!(completed.receipt, Receipt::from_bytes(b"abcd\0\xffg"));
    assert!(restarted.status(&id).unwrap().is_none());
    assert!(!fixture.partial(&id).exists());
    let mut actual = Vec::new();
    restarted
        .open_read(&spec.path)
        .unwrap()
        .read_to_end(&mut actual)
        .unwrap();
    assert_eq!(actual, b"abcd\0\xffg");
    assert_eq!(
        fs::metadata(spec.path).unwrap().permissions().mode() & 0o777,
        spec.mode
    );
}

#[test]
fn resume_rejects_corruption_before_truncation_and_rejects_changed_parameters() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(8);
    fs::write(&spec.path, b"original").unwrap();
    let mut upload = manager.start(spec.clone(), None).unwrap();
    upload.write_chunk(0, b"abc").unwrap();
    let id = upload.checkpoint().unwrap().transfer_id;
    drop(upload);
    for changed in [
        UploadSpec {
            path: fixture.write.join("other"),
            ..spec.clone()
        },
        UploadSpec {
            total_bytes: 12,
            ..spec.clone()
        },
        UploadSpec {
            mode: 0o777,
            ..spec.clone()
        },
        UploadSpec {
            sha256_hex: Some(digest(b"different")),
            ..spec.clone()
        },
        UploadSpec {
            finish: FinishStep::Stage,
            ..spec.clone()
        },
    ] {
        assert!(manager.start(changed, Some(&id)).is_err());
    }
    for damaged in [b"xyztail".as_slice(), b"ab"] {
        fs::write(fixture.partial(&id), damaged).unwrap();
        assert!(
            matches!(manager.start(spec.clone(), Some(&id)), Err(error) if error.kind() == ErrorKind::InvalidData)
        );
        assert_eq!(fs::read(fixture.partial(&id)).unwrap(), damaged);
        assert_eq!(fs::read(&spec.path).unwrap(), b"original");
    }
}

#[test]
fn final_size_and_both_digests_must_match_before_replacement() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut spec = fixture.spec(8);
    fs::write(&spec.path, b"original").unwrap();
    for (size, declared, end) in [
        (8, None, digest(b"abcd")),
        (4, None, digest(b"wrong")),
        (4, Some(digest(b"wrong")), digest(b"abcd")),
    ] {
        spec.total_bytes = size;
        spec.sha256_hex = declared;
        let mut upload = manager.start(spec.clone(), None).unwrap();
        let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
        assert_eq!(
            upload.finish(&end).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&spec.path).unwrap(), b"original");
        assert!(!fixture.record(&id).exists());
        assert!(!fixture.partial(&id).exists());
    }
}

#[test]
fn staged_bytes_must_match_the_received_data_even_without_a_restart() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(4);
    fs::write(&spec.path, b"original").unwrap();
    let mut upload = manager.start(spec.clone(), None).unwrap();
    let id = upload.write_chunk(0, b"abcd").unwrap().transfer_id;
    fs::write(fixture.partial(&id), b"bad!").unwrap();
    assert!(upload.finish(&digest(b"abcd")).is_err());
    assert_eq!(fs::read(&spec.path).unwrap(), b"original");
}

#[test]
fn upload_rejects_gaps_duplicates_and_excess_bytes() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(4);
    for (offset, data) in [(3, b"cd".as_slice()), (0, b"ab"), (2, b"cde")] {
        let mut upload = manager.start(spec.clone(), None).unwrap();
        let id = upload.write_chunk(0, b"ab").unwrap().transfer_id;
        assert!(upload.write_chunk(offset, data).is_err());
        assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"ab");
        assert!(upload.finish(&digest(b"ab")).is_err());
        assert!(!spec.path.exists());
    }
}

#[test]
fn concurrent_workers_cannot_resume_or_restore_a_canceled_transfer() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let spec = fixture.spec(4);
    let mut first = manager.start(spec.clone(), None).unwrap();
    let id = first.write_chunk(0, b"ab").unwrap().transfer_id;
    let other = fixture.manager();
    assert!(
        matches!(other.start(spec.clone(), Some(&id)), Err(error) if error.kind() == ErrorKind::WouldBlock)
    );
    let mut second = other.start(spec.clone(), None).unwrap();
    let other_id = second.write_chunk(0, b"next").unwrap().transfer_id;
    assert!(other.cancel(&id).unwrap());
    assert!(!manager.cancel(&id).unwrap());
    assert!(!fixture.record(&id).exists());
    assert!(!fixture.partial(&id).exists());
    assert!(first.checkpoint().is_err());
    assert!(first.finish(&digest(b"ab")).is_err());
    assert!(manager.status(&id).unwrap().is_none());
    assert!(fixture.partial(&other_id).exists());
    second.finish(&digest(b"next")).unwrap();
    assert_eq!(fs::read(spec.path).unwrap(), b"next");
}

#[test]
fn startup_discards_unrecoverable_data_and_keeps_deployment_slots() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut upload = manager.start(fixture.spec(4), None).unwrap();
    let id = upload.write_chunk(0, b"ab").unwrap().transfer_id;
    drop(upload);
    let slots = [
        "opnsensed.current",
        "opnsensed.previous",
        "opnsensed.staged",
        ".other.upload.data",
    ];
    for name in slots {
        fs::write(fixture.write.join(name), b"keep").unwrap();
    }
    let restarted = fixture.manager();
    assert!(restarted.status(&id).unwrap().is_none());
    assert!(!fixture.partial(&id).exists());
    for name in slots {
        assert_eq!(fs::read(fixture.write.join(name)).unwrap(), b"keep");
    }
}

#[test]
fn expiration_removes_only_matching_inactive_data_outside_the_executable_directory() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut stale = manager.start(fixture.spec(8), None).unwrap();
    let stale_id = stale.write_chunk(0, b"part").unwrap().transfer_id;
    drop(stale);
    let mut active = manager.start(fixture.spec(4), None).unwrap();
    let active_id = active.write_chunk(0, b"live").unwrap().transfer_id;
    let mut fresh = manager.start(fixture.spec(4), None).unwrap();
    let fresh_id = fresh.write_chunk(0, b"keep").unwrap().transfer_id;
    drop(fresh);
    for id in [&stale_id, &active_id] {
        fs::File::open(fixture.record(id))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
    }
    fs::write(fixture.state.join("unrelated.json"), b"unrelated").unwrap();
    assert_eq!(manager.gc().unwrap(), 1);
    assert_eq!(manager.gc().unwrap(), 0);
    assert!(!fixture.partial(&stale_id).exists());
    assert!(!fixture.record(&stale_id).exists());
    for id in [&active_id, &fresh_id] {
        assert!(fixture.partial(id).exists());
        assert!(fixture.record(id).exists());
    }
    assert_eq!(
        fs::read(fixture.state.join("unrelated.json")).unwrap(),
        b"unrelated"
    );
}

#[test]
fn cancellation_cannot_delete_a_replacement_for_the_partial_file() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let upload = manager.start(fixture.spec(4), None).unwrap();
    let id = upload.status().transfer_id;
    fs::rename(fixture.partial(&id), fixture.write.join("moved")).unwrap();
    fs::write(fixture.partial(&id), b"unrelated").unwrap();
    assert!(manager.cancel(&id).is_err());
    assert_eq!(fs::read(fixture.partial(&id)).unwrap(), b"unrelated");
}

#[test]
fn stage_and_snapshot_preserve_existing_content_and_accept_empty_payloads() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let mut spec = fixture.spec(0);
    spec.finish = FinishStep::Stage;
    fs::write(&spec.path, b"old").unwrap();
    let stage = manager
        .start(spec.clone(), None)
        .unwrap()
        .finish(&digest(b""))
        .unwrap();
    assert_eq!(fs::read(&spec.path).unwrap(), b"old");
    assert!(fs::read(stage.staged_path.unwrap()).unwrap().is_empty());
    spec.finish = FinishStep::SnapshotThenReplace;
    spec.label = "../other".into();
    assert!(manager.start(spec.clone(), None).is_err());
    spec.label = "test".into();
    let replaced = manager
        .start(spec.clone(), None)
        .unwrap()
        .finish(&digest(b""))
        .unwrap();
    let backup = replaced.backup_path.unwrap();
    assert_eq!(fs::read(&backup).unwrap(), b"old");
    assert!(backup.to_str().unwrap().ends_with("-test.bak"));
    assert!(fs::read(spec.path).unwrap().is_empty());
}

#[test]
fn expired_deployment_upload_preserves_active_previous_and_staged_executables() -> anyhow::Result<()>
{
    use crate::deployment::Releases;

    let fixture = Fixture::new();
    let manager = fixture.manager();
    let releases = Releases::new(fixture.write.join("state"), fixture.write.join("releases"))?;
    let source = fixture.write.join("opnsensed.staged");
    let mut slots = Vec::new();
    for contents in [b"previous", b"selected"] {
        fs::write(&source, contents)?;
        let hash = digest(contents);
        releases.activate(&source, &hash)?;
        let (_, path) = releases.select()?;
        releases.confirm(&hash, &hash)?;
        slots.push((path, contents));
    }
    fs::write(&source, b"next")?;
    let mut spec = fixture.spec(8);
    spec.path = fixture.write.join("opnsensed");
    spec.finish = FinishStep::Stage;
    let mut stale = manager.start(spec, None)?;
    let id = stale.write_chunk(0, b"part")?.transfer_id;
    drop(stale);
    fs::File::open(fixture.record(&id))?.set_modified(SystemTime::UNIX_EPOCH)?;
    assert_eq!(manager.gc()?, 1);
    assert!(manager.status(&id)?.is_none());
    assert!(
        !fixture
            .write
            .join(format!(".opnsensed.upload.{id}"))
            .exists()
    );
    assert_eq!(fs::read(source)?, b"next");
    for (slot, contents) in slots {
        assert_eq!(fs::read(slot)?, contents);
    }
    assert_eq!(releases.status()?.active, digest(b"selected"));
    assert_eq!(releases.revert()?.active, digest(b"previous"));
    Ok(())
}
