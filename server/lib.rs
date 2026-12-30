//! Local HTTP and WebSocket access to the BouBou runtime.

mod detection;
mod discovery;
mod error;
mod generation;
mod host;
mod http;
mod realtime;
mod routes;
mod setup;
mod speech;
mod transcription;

pub use host::{check_startup, desktop, serve};
pub use http::{Options, SHUTDOWN_WAIT, reserve_removal};
pub use routes::Apis;

/// The port the gateway listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 2682;
