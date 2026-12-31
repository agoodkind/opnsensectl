//! OPNsense firmware upgrades use the serial management service and disk snapshots.

mod adapters;
mod engine;
mod firmware;
mod hardware;
mod options;
mod prepare;
mod proxmox;
mod recovery;
mod snapshots;
mod state;
#[cfg(test)]
mod tests;
mod validate;

pub use adapters::Clock;
pub use adapters::Event;
pub use adapters::Guest;
pub use adapters::Host;
pub use adapters::Level;
pub use adapters::Observer;
pub use adapters::Output;
pub use adapters::SystemClock;
pub use engine::Engine;
pub use engine::RunOutcome;
pub use hardware::HardwareMismatch;
pub use hardware::Machine;
pub use options::Options;
pub use proxmox::Proxmox;
pub use recovery::GcResult;
pub use recovery::ResetPlan;
pub use snapshots::Snapshot;
pub use state::Phase;
pub use state::State;
pub use validate::Check;
pub use validate::Validation;
