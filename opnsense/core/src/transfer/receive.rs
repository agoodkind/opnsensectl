use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::path::Path;

use sha2::Digest;
use sha2::Sha256;

use super::corrupt;
use super::files::Location;
use super::files::Pending;
use super::files::validate_mode;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub total_bytes: u64,
    pub sha256_hex: String,
}

impl Receipt {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            total_bytes: bytes.len() as u64,
            sha256_hex: format!("{:x}", Sha256::digest(bytes)),
        }
    }

    pub(super) fn check_size(&self, expected: u64) -> io::Result<()> {
        if self.total_bytes != expected {
            return Err(corrupt(
                "The transfer byte count does not match the payload size.",
            ));
        }
        Ok(())
    }

    pub(super) fn check_digest(&self, expected: &str) -> io::Result<()> {
        if !self.sha256_hex.eq_ignore_ascii_case(expected) {
            return Err(corrupt(
                "The transfer SHA-256 digest does not match the payload.",
            ));
        }
        Ok(())
    }

    pub(super) fn verify_file(&self, file: &mut File) -> io::Result<()> {
        self.check_size(file.metadata()?.len())?;
        file.rewind()?;
        Payload::restore(file, self)?;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Payload {
    pub received: u64,
    hash: Sha256,
}

impl Payload {
    pub fn restore(file: &mut File, prefix: &Receipt) -> io::Result<Self> {
        let mut hash = Sha256::new();
        let received = io::copy(&mut file.take(prefix.total_bytes), &mut hash)?;
        prefix.check_size(received)?;
        let payload = Self { received, hash };
        payload.receipt().check_digest(&prefix.sha256_hex)?;
        Ok(payload)
    }

    pub fn receipt(&self) -> Receipt {
        Receipt {
            total_bytes: self.received,
            sha256_hex: format!("{:x}", self.hash.clone().finalize()),
        }
    }

    pub fn append(
        &mut self,
        offset: u64,
        data: &[u8],
        expected: Option<u64>,
        sink: &mut impl Write,
    ) -> io::Result<()> {
        if offset != self.received {
            return Err(corrupt(
                "The next chunk must start at the received byte count.",
            ));
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| corrupt("The transfer byte count overflowed."))?;
        if expected.is_some_and(|size| end > size) {
            return Err(corrupt("The payload exceeds the declared byte count."));
        }
        sink.write_all(data)?;
        self.hash.update(data);
        self.received = end;
        Ok(())
    }
}

/// Both file and configuration reads require one successful final response
/// followed by clean stream completion. Any protocol error invalidates the read.
pub struct Verifier {
    expected: Option<u64>,
    payload: Option<Payload>,
    completed: Option<Receipt>,
}

impl Verifier {
    pub fn new(expected_bytes: Option<u64>) -> Self {
        Self {
            expected: expected_bytes,
            payload: Some(Payload::default()),
            completed: None,
        }
    }

    pub fn write_chunk(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.append(offset, data, &mut io::sink())
    }

    fn append(&mut self, offset: u64, data: &[u8], sink: &mut impl Write) -> io::Result<()> {
        self.completed = None;
        let mut payload = self
            .payload
            .take()
            .ok_or_else(|| corrupt("The receiver cannot accept data after the final response."))?;
        payload.append(offset, data, self.expected, sink)?;
        self.payload = Some(payload);
        Ok(())
    }

    pub fn terminal(
        &mut self,
        status_code: i32,
        status_message: &str,
        receipt: Receipt,
    ) -> io::Result<()> {
        self.completed = None;
        let payload = self
            .payload
            .take()
            .ok_or_else(|| corrupt("The transfer requires exactly one final response."))?;
        if status_code != 0 {
            return Err(io::Error::other(format!(
                "The sender reported transfer failure {status_code} ({status_message})."
            )));
        }
        let local = payload.receipt();
        if let Some(size) = self.expected {
            local.check_size(size)?;
        }
        local.check_size(receipt.total_bytes)?;
        local.check_digest(&receipt.sha256_hex)?;
        self.completed = Some(local);
        Ok(())
    }

    pub fn finish(self) -> io::Result<Receipt> {
        self.completed
            .ok_or_else(|| corrupt("The transfer ended without a valid final response."))
    }
}

pub struct Download {
    verifier: Verifier,
    target: Location,
    pending: Pending,
    mode: u32,
}

impl Download {
    pub fn new(destination: &Path, mode: u32, expected_bytes: Option<u64>) -> io::Result<Self> {
        validate_mode(mode)?;
        let target = Location::at(destination)?;
        let pending = Pending::new(&target)?;
        Ok(Self {
            verifier: Verifier::new(expected_bytes),
            target,
            pending,
            mode,
        })
    }

    pub fn write_chunk(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.verifier.append(offset, data, &mut self.pending.file)
    }

    pub fn terminal(
        &mut self,
        status_code: i32,
        status_message: &str,
        receipt: Receipt,
    ) -> io::Result<()> {
        self.verifier.terminal(status_code, status_message, receipt)
    }

    /// Call only after the stream ends successfully. Dropping a download
    /// discards its temporary file even after a valid final response.
    pub fn finish(mut self) -> io::Result<Receipt> {
        let receipt = self.verifier.finish()?;
        self.pending.file.flush()?;
        receipt.verify_file(&mut self.pending.file)?;
        self.pending.publish(&self.target, self.mode)?;
        Ok(receipt)
    }
}
