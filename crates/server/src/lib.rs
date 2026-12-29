//! API-only long-lived frontend over the shared batch engine.
#![forbid(unsafe_code)]
mod installations;
mod poller;
mod public;
mod redelivery;
mod reload;
pub mod remote;
mod runtime;
pub mod webhook;
#[cfg(feature = "testing")]
pub use runtime::testing;
pub use runtime::{Authentication, Options, serve};
