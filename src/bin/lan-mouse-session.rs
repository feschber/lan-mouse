#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let session = tokio::task::LocalSet::new();
    match session.run_until(lan_mouse::windows_session::run()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            lan_mouse::windows_session::show_start_error(&error.to_string());
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("lan-mouse-session requires Windows.");
    ExitCode::FAILURE
}
