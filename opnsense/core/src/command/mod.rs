//! Execute one program with explicit arguments and a private process group.
#[cfg(target_os = "freebsd")]
mod guardian;
mod process;

#[cfg(target_os = "freebsd")]
pub use guardian::run_guardian;
#[cfg(target_os = "freebsd")]
pub use guardian::wait_for_guardians;
use std::io;
use std::path::Path;
#[cfg(target_os = "freebsd")]
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub const MAX_TIMEOUT: Duration = Duration::from_secs(3600);
pub const MAX_INPUT: usize = 10 * 1024 * 1024;
pub const MAX_OUTPUT: usize = 10 * 1024 * 1024;
const MAX_ARGUMENT: usize = 4096;

#[derive(Debug)]
pub struct Request {
    pub program: String,
    pub args: Vec<String>,
    pub sudo: bool,
    pub timeout: Duration,
    pub stdin: Vec<u8>,
}

impl Request {
    pub fn validate(&self) -> io::Result<()> {
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        if self.program.is_empty() {
            return Err(invalid("opnsensectl exec requires a program"));
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(invalid(
                "Set a positive command timeout of at most one hour",
            ));
        }
        if self.stdin.len() > MAX_INPUT {
            return Err(invalid("Command input exceeds 10 MiB"));
        }
        for arg in std::iter::once(&self.program).chain(&self.args) {
            if arg.contains('\0') || arg.len() > MAX_ARGUMENT {
                return Err(invalid(
                    "opnsensectl exec arguments cannot contain NUL or exceed 4096 bytes",
                ));
            }
        }
        let program = Path::new(&self.program)
            .file_name()
            .and_then(|s| s.to_str());
        let daemon = program == Some("opnsensed")
            || program == Some("service") && self.args.iter().any(|s| s == "opnsensed");
        if daemon
            && self
                .args
                .iter()
                .any(|s| s.ends_with("restart") || s.ends_with("stop"))
        {
            return Err(invalid(
                "Use opnsensectl daemon restart to restart opnsensed",
            ));
        }
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct Captured {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub elapsed: Duration,
    pub timed_out: bool,
    pub output_incomplete: bool,
    pub stdout: Captured,
    pub stderr: Captured,
}

pub trait Executor: Send + Sync {
    fn execute(&self, request: Request) -> impl Future<Output = io::Result<Output>> + Send;
}

/// Keep the reaper alive if an RPC client disconnects before the child exits.
#[derive(Clone, Default)]
pub struct LocalExecutor {
    stop: CancellationToken,
    tasks: TaskTracker,
    #[cfg(target_os = "freebsd")]
    guardian: Option<guardian::Launcher>,
}

impl LocalExecutor {
    #[cfg(target_os = "freebsd")]
    pub fn guarded(program: PathBuf, control: PathBuf, shutdown_limit: Duration) -> Self {
        Self {
            guardian: Some(guardian::Launcher {
                program,
                control,
                shutdown_limit,
            }),
            ..Self::default()
        }
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

impl Executor for LocalExecutor {
    async fn execute(&self, request: Request) -> io::Result<Output> {
        request.validate()?;
        let cancel = self.stop.child_token();
        let _cancel_if_dropped = cancel.clone().drop_guard();
        #[cfg(target_os = "freebsd")]
        if let Some(guardian) = self.guardian.clone() {
            return self.tasks.spawn(guardian.run(request, cancel)).await?;
        }
        self.tasks.spawn(process::run(request, cancel)).await?
    }
}

#[cfg(test)]
mod tests;
