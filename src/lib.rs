mod capture;
pub mod capture_test;
pub mod client;
pub mod config;
mod connect;
mod crypto;
mod dns;
mod emulation;
pub mod emulation_test;
mod listen;
pub mod service;
#[cfg(omarchy)]
pub mod systemd;

// 0.11.0 ignores unknown replies but disconnects on unknown requests. Let
// the listener advertise Hello support before sending that event to it.
const LISTENER_GREETS_FIRST: bool = cfg!(omarchy);
