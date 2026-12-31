use std::net::IpAddr;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Result;
use anyhow::ensure;

use crate::Machine;
use crate::Snapshot;

#[derive(Default, Debug)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub truncated: bool,
}

impl Output {
    pub(crate) fn success(self, command: &str) -> Result<Vec<u8>> {
        ensure!(
            self.exit_code == 0,
            "{command} exited with status {}.",
            self.exit_code
        );
        Ok(self.stdout)
    }
}

/// Each instance controls one router through its serial connection.
pub trait Guest {
    fn exec(
        &mut self,
        command: &str,
        args: &[&str],
        timeout: Duration,
    ) -> impl Future<Output = Result<Output>>;
    fn version(&mut self) -> impl Future<Output = Result<String>>;

    /// Discard the previous client even when it still appears connected.
    fn reconnect(&mut self) -> impl Future<Output = Result<()>>;
}

pub trait Host {
    fn machine(&mut self, vmid: u32) -> impl Future<Output = Result<Machine>>;
    fn snapshots(&mut self, vmid: u32) -> impl Future<Output = Result<Vec<Snapshot>>>;
    fn snapshot(&mut self, vmid: u32, name: &str) -> impl Future<Output = Result<()>>;
    fn delete(&mut self, vmid: u32, name: &str) -> impl Future<Output = Result<()>>;
    fn rollback(&mut self, vmid: u32, name: &str) -> impl Future<Output = Result<()>>;
    fn running(&mut self, vmid: u32) -> impl Future<Output = Result<bool>>;
    fn start(&mut self, vmid: u32) -> impl Future<Output = Result<()>>;
    fn ping(&mut self, target: IpAddr) -> impl Future<Output = Result<()>>;
}

pub trait Clock {
    fn now(&self) -> SystemTime;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug)]
pub struct Event {
    pub kind: &'static str,
    pub vmid: String,
    pub level: Level,
    pub message: String,
    pub resolve: bool,
}

pub trait Observer {
    fn event(&mut self, event: &Event);
    fn notify(&mut self, event: &Event) -> impl Future<Output = Result<()>>;
}

impl Observer for () {
    fn event(&mut self, _: &Event) {}

    async fn notify(&mut self, _: &Event) -> Result<()> {
        Ok(())
    }
}
