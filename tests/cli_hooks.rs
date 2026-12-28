//! Runs a daemon with the dummy backends and configures it with the cli.
#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lan_mouse(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lan-mouse"));
    command
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .arg("--config")
        .arg(dir.join("config.toml"))
        .arg("--cert-path")
        .arg(dir.join("lan-mouse.pem"));
    command
}

#[test]
fn hooks_added_with_the_cli_are_saved() {
    let dir = std::env::temp_dir().join(format!("lan-mouse-hooks-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();

    let daemon = lan_mouse(&dir)
        .args(["--port", "0"])
        .args(["--capture-backend", "dummy"])
        .args(["--emulation-backend", "dummy"])
        .arg("daemon")
        .spawn()
        .unwrap();
    let daemon = Daemon(daemon);

    let socket = dir.join("lan-mouse-socket.sock");
    let start = Instant::now();
    while UnixStream::connect(&socket).is_err() {
        assert!(start.elapsed() < Duration::from_secs(10), "no daemon");
        thread::sleep(Duration::from_millis(10));
    }

    // the cli only exits after the daemon has handled all of its requests
    let status = lan_mouse(&dir)
        .args(["cli", "add-client"])
        .args(["--enter-hook", "echo entered"])
        .args(["--leave-hook", "echo left"])
        .status()
        .unwrap();
    assert!(status.success());
    drop(daemon);

    let config = fs::read_to_string(dir.join("config.toml")).unwrap();
    let config: toml::Value = toml::from_str(&config).unwrap();
    let hook = |name: &str| config["clients"][0].get(name).and_then(toml::Value::as_str);
    assert_eq!(hook("enter_hook"), Some("echo entered"));
    assert_eq!(hook("leave_hook"), Some("echo left"));

    fs::remove_dir_all(&dir).unwrap();
}
