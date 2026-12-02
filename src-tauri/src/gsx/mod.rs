//! GSX Pro (Virtuali) integration: detection, the health post and the read
//! loop (`runner`), GSX's messages and what is kept of them (`msg`,
//! `state`), what got done (`latch`), what waits for the pilot (`waits`), what GSX asks (`message`),
//! whether the pilot chooses a gate (`hands`), the BGL names of a profile
//! (`bgl`), the receipts (`receipt`) and the bills GSX is making (`billing`), the frame block (`block`), the EFB's
//! writes and how a gate is asked for (`commands`), the local log of a
//! turnaround (`timeline`), and the capture mode (`--gsx-record`) that records
//! the local Remote API for fixtures, and the gate test (`--gsx-gate-test`,
//! `gate_test` and `own_menu`).

pub mod bgl;
pub mod billing;
pub mod block;
pub mod client;
pub mod commands;
pub mod detect;
pub mod gate_probe;
pub mod gate_test;
pub mod hands;
pub mod latch;
pub mod message;
pub mod msg;
pub mod own_menu;
pub mod parked;
pub mod port;
pub mod receipt;
pub mod record;
pub mod runner;
pub mod setting;
pub mod state;
pub mod timeline;
pub mod waits;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod replay_tests;
