//! Exercise the shipped binary on a private bus. Never use the login session.
#![cfg(omarchy)]

use lan_mouse::systemd::{CONNECTED, IDLE};
use serde_json::{Value, json};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};
use zbus::{Connection, connection::Builder, fdo, zvariant::OwnedObjectPath};

const BUS: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "/org/freedesktop/systemd1";
const INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "lan-mouse.service";
const PATH: &str = "/org/freedesktop/systemd1/unit/lan_2dmouse_2eservice";
const JOB: &str = "/org/freedesktop/systemd1/job/1";

#[derive(Default)]
struct Fixture {
    subscribed: bool,
    file: Option<&'static str>,
    active: Option<&'static str>,
    sub: &'static str,
    status: &'static str,
    calls: Vec<&'static str>,
    deny: bool,
}

#[derive(Clone, Default)]
struct Manager(Arc<Mutex<Fixture>>);
type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

impl Manager {
    fn act(&self, action: &'static str, name: &str, mode: &str) -> fdo::Result<OwnedObjectPath> {
        assert_eq!((name, mode), (UNIT, "fail"));
        let mut state = self.0.lock().unwrap();
        state.calls.push(action);
        if state.deny {
            return Err(fdo::Error::AccessDenied("fixture denial".into()));
        }
        Ok(JOB.try_into().unwrap())
    }
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn subscribe(&self) {
        self.0.lock().unwrap().subscribed = true;
    }
    fn list_units_by_patterns(&self, states: Vec<String>, patterns: Vec<String>) -> Vec<Unit> {
        assert!(states.is_empty());
        assert_eq!(patterns, [UNIT]);
        let state = self.0.lock().unwrap();
        assert!(state.subscribed);
        state
            .active
            .into_iter()
            .map(|active| {
                (
                    UNIT.into(),
                    "fixture".into(),
                    "loaded".into(),
                    active.into(),
                    state.sub.into(),
                    "".into(),
                    PATH.try_into().unwrap(),
                    0,
                    "".into(),
                    "/".try_into().unwrap(),
                )
            })
            .collect()
    }
    fn get_unit_file_state(&self, name: &str) -> fdo::Result<String> {
        assert_eq!(name, UNIT);
        self.0
            .lock()
            .unwrap()
            .file
            .map(String::from)
            .ok_or_else(|| fdo::Error::FileNotFound("absent".into()))
    }
    fn start_unit(&self, name: &str, mode: &str) -> fdo::Result<OwnedObjectPath> {
        self.act("start", name, mode)
    }
    fn stop_unit(&self, name: &str, mode: &str) -> fdo::Result<OwnedObjectPath> {
        self.act("stop", name, mode)
    }
}

struct Service(Manager);

#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Service {
    #[zbus(property)]
    fn status_text(&self) -> String {
        self.0.0.lock().unwrap().status.to_string()
    }
}

struct Watch {
    runtime: tempfile::TempDir,
    _daemon: Child,
    bus: Connection,
    manager: Manager,
    control: Child,
    output: Lines<BufReader<ChildStdout>>,
}

impl Watch {
    async fn new() -> Self {
        let runtime = tempfile::tempdir().unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                "--nopidfile",
                "--print-address=1",
                "--address=unix:tmpdir=/tmp",
            ])
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let address = BufReader::new(daemon.stdout.take().unwrap())
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        assert!(address.starts_with("unix:"));
        let manager = Manager::default();
        let bus = Builder::address(address.as_str())
            .unwrap()
            .name(BUS)
            .unwrap()
            .serve_at(MANAGER, manager.clone())
            .unwrap()
            .serve_at(PATH, Service(manager.clone()))
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut control = Command::new(env!("CARGO_BIN_EXE_lan-mouse-control"))
            .arg("watch")
            .env_clear()
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(control.stdout.take().unwrap()).lines();
        Self {
            runtime,
            _daemon: daemon,
            bus,
            manager,
            control,
            output,
        }
    }

    async fn expect(&mut self, state: &str, error: Option<&str>) {
        let line = timeout(Duration::from_secs(4), self.output.next_line())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {state}"))
            .unwrap()
            .expect("controller exited");
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"state":state, "error":error})
        );
    }

    async fn click(&mut self) {
        self.control
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"toggle\n")
            .await
            .unwrap();
    }

    async fn file(&self, file: &'static str) {
        self.manager.0.lock().unwrap().file = Some(file);
        self.bus
            .emit_signal(None::<&str>, MANAGER, INTERFACE, "UnitFilesChanged", &())
            .await
            .unwrap();
    }

    async fn change(&self, active: &'static str, status: &'static str) {
        {
            let mut state = self.manager.0.lock().unwrap();
            state.active = Some(active);
            state.status = status;
        }
        let changed =
            std::collections::HashMap::from([("StatusText", zbus::zvariant::Value::from(status))]);
        self.bus
            .emit_signal(
                None::<&str>,
                PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.freedesktop.systemd1.Service",
                    changed,
                    Vec::<&str>::new(),
                ),
            )
            .await
            .unwrap();
    }

    async fn finish(&self, result: &str) {
        let path = OwnedObjectPath::try_from(JOB).unwrap();
        self.bus
            .emit_signal(
                None::<&str>,
                MANAGER,
                INTERFACE,
                "JobRemoved",
                &(1u32, path, UNIT, result),
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn can_stop_a_failing_service_between_automatic_restarts() {
    let mut w = Watch::new().await;
    w.expect("missing", None).await;
    w.manager.0.lock().unwrap().sub = "auto-restart";
    w.change("activating", "").await;
    w.expect("retrying", None).await;
    w.click().await;
    w.expect("stopping", None).await;
    w.change("inactive", "").await;
    w.finish("done").await;
    w.expect("off", None).await;
    assert_eq!(w.manager.0.lock().unwrap().calls, ["stop"]);
}

#[tokio::test]
async fn leaves_standalone_daemons_alone_and_ignores_stale_sockets() {
    let mut w = Watch::new().await;
    w.expect("missing", None).await;
    w.file("disabled").await;
    w.expect("off", None).await;
    let path = w.runtime.path().join("lan-mouse-socket.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    w.expect("external", None).await;
    w.click().await;
    w.expect("external", None).await;
    drop(listener);
    w.click().await;
    w.expect("off", None).await;
    assert!(w.manager.0.lock().unwrap().calls.is_empty());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn tracks_external_changes_and_serializes_clicks() {
    let mut w = Watch::new().await;
    w.expect("missing", None).await;
    w.click().await;
    w.expect("missing", None).await;
    w.file("masked").await;
    w.expect("masked", None).await;
    w.file("disabled").await;
    w.expect("off", None).await;

    w.click().await;
    w.expect("starting", None).await;
    w.click().await;
    w.change("active", IDLE).await;
    w.finish("done").await;
    w.expect("idle", None).await;
    w.change("active", CONNECTED).await;
    w.expect("connected", None).await;
    w.change("active", "<unrecognized>").await;
    w.expect("running", None).await;
    w.click().await;
    w.expect("stopping", None).await;
    w.change("inactive", "").await;
    w.finish("done").await;
    w.expect("off", None).await;
    w.change("activating", "").await;
    w.expect("starting", None).await;
    w.change("active", IDLE).await;
    w.expect("idle", None).await;
    w.change("deactivating", "").await;
    w.expect("stopping", None).await;
    w.change("inactive", "").await;
    w.expect("off", None).await;
    assert_eq!(w.manager.0.lock().unwrap().calls, ["start", "stop"]);
    drop(w.control.stdin.take());
    assert!(
        timeout(Duration::from_secs(3), w.control.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn reports_denied_actions_failed_jobs_and_recovery() {
    let mut w = Watch::new().await;
    w.expect("missing", None).await;
    w.file("enabled").await;
    w.expect("off", None).await;
    w.manager.0.lock().unwrap().deny = true;
    w.click().await;
    w.expect("off", Some("start")).await;
    w.manager.0.lock().unwrap().deny = false;
    w.click().await;
    w.expect("starting", None).await;
    w.change("failed", "").await;
    w.finish("failed").await;
    w.expect("failed", Some("start")).await;
    w.click().await;
    w.expect("starting", None).await;
    w.change("active", CONNECTED).await;
    w.finish("done").await;
    w.expect("connected", None).await;
    w.manager.0.lock().unwrap().deny = true;
    w.click().await;
    w.expect("connected", Some("stop")).await;
    w.change("inactive", "").await;
    w.expect("off", None).await;
    assert_eq!(
        w.manager.0.lock().unwrap().calls,
        ["start", "start", "start", "stop"]
    );
    // Child::wait would otherwise close stdin, racing a normal EOF exit.
    let _stdin = w.control.stdin.take().unwrap();
    w.bus.release_name(BUS).await.unwrap();
    assert!(
        !timeout(Duration::from_secs(3), w.control.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
