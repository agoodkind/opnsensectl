//! Route local byte streams to configured services in a virtual machine.
mod route;
mod session;

pub use route::Connector;
pub use route::Routes;
pub use route::Service;
pub use route::ServiceId;
pub use route::connect;
pub use route::serve;
pub use session::ACK;
pub use session::Decoder;
pub use session::Event;
pub use session::SessionId;
pub use session::encode;
pub use session::marker;
