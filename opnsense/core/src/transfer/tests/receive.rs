use super::*;

#[test]
fn a_partial_write_does_not_advance_the_payload_or_its_digest() {
    let mut payload = super::super::receive::Payload::default();
    let mut short = [0_u8; 2];
    assert!(
        payload
            .append(0, b"abc", None, &mut short.as_mut_slice())
            .is_err()
    );
    assert_eq!(short, *b"ab");
    let mut complete = Vec::new();
    payload.append(0, b"abc", None, &mut complete).unwrap();
    assert_eq!(complete, b"abc");
    assert_eq!(
        payload.receipt().sha256_hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn empty_and_binary_downloads_replace_the_destination_only_after_clean_completion() {
    for data in [b"".as_slice(), b"\0\xffpayload\0"] {
        let fixture = Fixture::new();
        let destination = fixture.write.join("destination");
        fs::write(&destination, b"previous").unwrap();
        let receipt = Receipt::from_bytes(data);
        let mut download = Download::new(&destination, 0o640, Some(receipt.total_bytes)).unwrap();
        for (index, chunk) in data.chunks(4).enumerate() {
            download.write_chunk((index * 4) as u64, chunk).unwrap();
        }
        download.terminal(0, "ok", receipt.clone()).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"previous");
        assert_eq!(download.finish().unwrap(), receipt);
        assert_eq!(fs::read(&destination).unwrap(), data);
        assert_eq!(
            fs::metadata(destination).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}

#[test]
fn download_failure_preserves_the_previous_file_and_removes_temporary_data() {
    let fixture = Fixture::new();
    let destination = fixture.write.join("destination");
    fs::write(&destination, b"previous").unwrap();
    let start = || {
        let mut download = Download::new(&destination, 0o600, Some(4)).unwrap();
        download.write_chunk(0, b"ab").unwrap();
        download
    };
    let preserved = || {
        assert_eq!(fs::read(&destination).unwrap(), b"previous");
        assert_eq!(fs::read_dir(&fixture.write).unwrap().count(), 1);
    };
    drop(start());
    preserved();
    let mut missing = start();
    missing.write_chunk(2, b"cd").unwrap();
    assert!(missing.finish().is_err());
    preserved();
    let mut short = start();
    assert!(short.terminal(0, "ok", Receipt::from_bytes(b"ab")).is_err());
    assert!(short.finish().is_err());
    preserved();
    let mut corrupt = start();
    corrupt.write_chunk(2, b"cd").unwrap();
    assert!(
        corrupt
            .terminal(0, "ok", Receipt::from_bytes(b"bad!"))
            .is_err()
    );
    assert!(corrupt.finish().is_err());
    preserved();
    let mut interrupted = start();
    interrupted.write_chunk(2, b"cd").unwrap();
    interrupted
        .terminal(0, "ok", Receipt::from_bytes(b"abcd"))
        .unwrap();
    drop(interrupted);
    preserved();
}

#[test]
fn download_checks_staged_bytes_even_after_a_matching_final_response() {
    let fixture = Fixture::new();
    let target = fixture.write.join("file");
    fs::write(&target, b"old").unwrap();
    let mut download = Download::new(&target, 0o600, Some(3)).unwrap();
    download.write_chunk(0, b"new").unwrap();
    download
        .terminal(0, "ok", Receipt::from_bytes(b"new"))
        .unwrap();
    let pending = fs::read_dir(&fixture.write)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| *path != target)
        .unwrap();
    fs::write(pending, b"bad").unwrap();
    assert!(download.finish().is_err());
    assert_eq!(fs::read(target).unwrap(), b"old");
}

#[test]
fn configuration_reads_require_one_successful_receipt_for_the_actual_payload() {
    let bytes = vec![0x41; 155 * 1024];
    let receipt = Receipt::from_bytes(&bytes);
    let read = || {
        let mut verifier = Verifier::new(None);
        for (index, data) in bytes.chunks(CHUNK_SIZE).enumerate() {
            verifier
                .write_chunk((index * CHUNK_SIZE) as u64, data)
                .unwrap();
        }
        verifier
    };
    let mut success = read();
    success.terminal(0, "ok", receipt.clone()).unwrap();
    assert_eq!(success.finish().unwrap(), receipt);
    assert!(read().finish().is_err());
    let mut wrong_size = receipt.clone();
    wrong_size.total_bytes -= 1;
    let mut wrong_hash = receipt.clone();
    wrong_hash.sha256_hex = digest(b"different");
    for (code, terminal) in [(0, wrong_size), (0, wrong_hash), (1, receipt.clone())] {
        let mut verifier = read();
        assert!(verifier.terminal(code, "failed", terminal).is_err());
        assert!(verifier.finish().is_err());
    }
    let mut duplicate = read();
    duplicate.terminal(0, "ok", receipt.clone()).unwrap();
    assert!(duplicate.terminal(0, "ok", receipt.clone()).is_err());
    assert!(duplicate.finish().is_err());
    let mut trailing = read();
    trailing.terminal(0, "ok", receipt).unwrap();
    assert!(trailing.write_chunk(bytes.len() as u64, b"more").is_err());
    assert!(trailing.finish().is_err());
}

#[test]
fn a_failed_local_write_invalidates_the_read() {
    let fixture = Fixture::new();
    let destination = fixture.write.join("destination");
    let mut download = Download::new(&destination, 0o600, Some(3)).unwrap();
    download.write_chunk(0, b"new").unwrap();
    download
        .terminal(0, "ok", Receipt::from_bytes(b"new"))
        .unwrap();
    fs::create_dir(&destination).unwrap();
    assert!(download.finish().is_err());
    assert!(destination.is_dir());
    assert_eq!(fs::read_dir(&fixture.write).unwrap().count(), 1);
}
