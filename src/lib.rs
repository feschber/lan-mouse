mod capture;
pub mod capture_test;
pub mod client;
#[cfg(windows)]
mod close_request;
pub mod config;
mod connect;
mod crypto;
mod dns;
mod emulation;
pub mod emulation_test;
mod listen;
#[cfg(windows)]
pub mod logging;
pub mod service;
#[cfg(all(feature = "tray", unix, not(target_os = "macos")))]
mod tray;
#[cfg(not(all(feature = "tray", unix, not(target_os = "macos"))))]
#[path = "tray_stub.rs"]
mod tray;
