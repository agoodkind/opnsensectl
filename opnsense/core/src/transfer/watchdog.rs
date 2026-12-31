use std::future::Future;
use std::io;
use std::time::Duration;

use tokio::time::Instant;
use tokio::time::timeout_at;

use super::invalid;

/// Report progress after receiving bytes or an acknowledgment.
/// Waiting for another message alone never extends the deadline.
pub struct Watchdog {
    timeout: Duration,
    deadline: Instant,
}

impl Watchdog {
    pub fn new(timeout: Duration) -> io::Result<Self> {
        if timeout < Duration::from_millis(1) {
            return Err(invalid(
                "The transfer timeout must be at least one millisecond.",
            ));
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| invalid("The transfer timeout exceeds the clock range."))?;
        Ok(Self { timeout, deadline })
    }

    pub fn progress(&mut self) -> io::Result<()> {
        self.check()?;
        *self = Self::new(self.timeout)?;
        Ok(())
    }

    pub async fn wait<T>(&self, future: impl Future<Output = T>) -> io::Result<T> {
        self.check()?;
        let result = timeout_at(self.deadline, future)
            .await
            .map_err(|_| self.stalled())?;
        self.check()?;
        Ok(result)
    }

    fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(self.stalled());
        }
        Ok(())
    }

    fn stalled(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("The transfer stalled for {:?}.", self.timeout),
        )
    }
}
