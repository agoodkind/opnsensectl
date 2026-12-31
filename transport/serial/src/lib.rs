//! Translate between a persistent virtual serial device and application streams.
mod device;
mod link;
mod mux;
pub use device::Device;
pub use mux::Client;
pub use mux::run_guest;
pub use mux::run_host;
