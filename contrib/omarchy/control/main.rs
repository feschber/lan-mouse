//! One long-lived, line-oriented controller per Quickshell instance.
#[cfg(omarchy)]
mod controller;

#[cfg(omarchy)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let mut args = std::env::args().skip(1);
    let command = args.next();
    if args.next().is_some() || !matches!(command.as_deref(), Some("watch" | "status")) {
        eprintln!("Usage: lan-mouse-control <watch|status>");
        return ExitCode::from(2);
    }
    match controller::run(command.as_deref() == Some("watch")).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lan-mouse-control: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(omarchy))]
fn main() -> std::process::ExitCode {
    eprintln!("lan-mouse-control requires Linux with a systemd user manager");
    std::process::ExitCode::FAILURE
}
