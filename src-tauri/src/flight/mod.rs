//! The flight measurements: what the simulator says around a take-off and a
//! landing, and per aircraft which values it fills. For the debrief in
//! SkyNexus.
//!
//! All of it is apart from the rest of the Connector: a thread and a
//! SimConnect connection of its own, its own uploads over HTTPS, nothing on
//! the live frames. It runs only while the server allows it (`features.
//! flightLog` in the ticket answer), and a panic in its thread ends only that
//! thread ([`crate::run_log::log_panics`]).
//!
//! - [`vars`]: which variables are asked for; the server can add and drop some.
//! - [`recorder`]: readings in, uploads out. Pure, no clock, no simulator.
//! - [`runner`]: the thread, and the uploads.

pub mod recorder;
#[cfg(windows)]
pub mod runner;
pub mod upload;
pub mod vars;

/// The name of the only thread that may panic without ending the Connector.
pub const THREAD: &str = "flight-watch";
