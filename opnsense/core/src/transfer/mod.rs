//! File transfers use blocking filesystem calls. Async callers should use
//! `spawn_blocking` for the manager, uploads, downloads and atomic writes.

mod files;
mod receive;
mod store;
mod upload;
mod watchdog;

#[cfg(test)]
mod tests;

use std::io;
use std::io::ErrorKind;
use std::time::Duration;

pub use std::io::Error as TransferError;

pub(crate) use files::Location;
pub use files::PathPolicy;
pub(crate) use files::Pending;
pub(crate) use files::XML_PREFIX;
pub use files::atomic_write;
pub use receive::Download;
pub use receive::Receipt;
pub use receive::Verifier;
pub use store::TransferManager;
pub use upload::Completion;
pub use upload::FinishStep;
pub use upload::TransferStatus;
pub use upload::Upload;
pub use upload::UploadSpec;
pub use watchdog::Watchdog;

pub const CHUNK_SIZE: usize = 16 << 10;
pub const CHECKPOINT_BYTES: u64 = 16 << 20;
pub const GC_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const STATE_DIR: &str = "/var/db/opnsensed/transfers";

pub fn new_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn corrupt(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, message)
}
