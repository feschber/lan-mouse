use std::{
    io::{self, BufRead, Write},
    sync::Arc,
    time::Duration,
};

use futures::{StreamExt, stream::select_all};
use lan_mouse::systemd::{CONNECTED, IDLE};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::Serialize;
use thiserror::Error;
use tokio::{
    net::UnixStream,
    sync::{Notify, mpsc},
    time::{Instant, timeout},
};
use zbus::{
    Connection, Proxy,
    connection::Builder,
    zvariant::{OwnedObjectPath, OwnedValue},
};

const BUS: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "/org/freedesktop/systemd1";
const UNIT: &str = "lan-mouse.service";
const PATH: &str = "/org/freedesktop/systemd1/unit/lan_2dmouse_2eservice";

#[derive(Debug, Error)]
pub(super) enum Error {
    #[error("user service manager: {0}")]
    Bus(#[from] zbus::Error),
    #[error("user service manager disconnected")]
    Disconnected,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum State {
    Off,
    Starting,
    Retrying,
    Stopping,
    Running,
    Idle,
    Connected,
    External,
    Failed,
    Missing,
    Masked,
    Unavailable,
}

impl State {
    fn action(self) -> Option<Action> {
        match self {
            Self::Off | Self::Failed => Some(Action::Start),
            Self::Running | Self::Idle | Self::Connected | Self::Retrying => Some(Action::Stop),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Start,
    Stop,
}

impl Action {
    fn method(self) -> &'static str {
        match self {
            Self::Start => "StartUnit",
            Self::Stop => "StopUnit",
        }
    }

    fn progress(self) -> State {
        match self {
            Self::Start => State::Starting,
            Self::Stop => State::Stopping,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
struct Snapshot {
    state: State,
    error: Option<Action>,
}

impl Snapshot {
    fn send(&self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        serde_json::to_writer(&mut out, self)?;
        writeln!(out)?;
        out.flush()
    }
}

struct Job {
    path: OwnedObjectPath,
    action: Action,
    deadline: Instant,
}

async fn job_timeout(job: &Option<Job>) {
    match job {
        Some(job) => tokio::time::sleep_until(job.deadline).await,
        None => std::future::pending().await,
    }
}

// org.freedesktop.systemd1.Manager.ListUnitsByPatterns returns a(ssssssouso).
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

async fn read_state(manager: &Proxy<'_>, properties: &Proxy<'_>) -> zbus::Result<State> {
    let state = read_unit(manager, properties).await?;
    // The GUI can own a daemon independently of systemd. Never start a
    // competing unit or claim we can stop a process we don't manage.
    if matches!(
        state,
        State::Off | State::Failed | State::Missing | State::Masked
    ) {
        if let Ok(path) = lan_mouse_ipc::default_socket_path() {
            match timeout(Duration::from_millis(500), UnixStream::connect(path)).await {
                Ok(Ok(_)) => return Ok(State::External),
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
                _ => return Ok(State::Unavailable),
            }
        }
    }
    Ok(state)
}

fn watch_socket(changed: Arc<Notify>) -> notify::Result<Option<notify::RecommendedWatcher>> {
    let Ok(path) = lan_mouse_ipc::default_socket_path() else {
        return Ok(None);
    };
    let Some(directory) = path.parent().map(ToOwned::to_owned) else {
        return Ok(None);
    };
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event {
            if matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_)
            ) && event.paths.contains(&path)
            {
                changed.notify_one();
            }
        }
    })?;
    watcher.watch(&directory, RecursiveMode::NonRecursive)?;
    Ok(Some(watcher))
}

async fn read_unit(manager: &Proxy<'_>, properties: &Proxy<'_>) -> zbus::Result<State> {
    // Loading an inactive unit on each UnitRemoved would cause a load/GC loop.
    // Only consult the on-disk unit file when the manager has unloaded it.
    let units: Vec<Unit> = manager
        .call("ListUnitsByPatterns", &(Vec::<&str>::new(), vec![UNIT]))
        .await?;
    let Some((_, _, load, active, sub, _, _, _, _, _)) = units.first() else {
        let file: zbus::Result<String> = manager.call("GetUnitFileState", &(UNIT,)).await;
        return match file {
            Ok(s) if matches!(s.as_str(), "masked" | "masked-runtime") => Ok(State::Masked),
            Ok(_) => Ok(State::Off),
            Err(zbus::Error::MethodError(name, ..))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.FileNotFound"
                        | "org.freedesktop.systemd1.NoSuchUnitFile"
                        | "org.freedesktop.systemd1.NoSuchUnit"
                ) =>
            {
                Ok(State::Missing)
            }
            Err(error) => Err(error),
        };
    };

    Ok(match active.as_str() {
        "active" | "reloading" | "refreshing" => {
            let status: zbus::Result<OwnedValue> = properties
                .call("Get", &("org.freedesktop.systemd1.Service", "StatusText"))
                .await;
            match status
                .ok()
                .and_then(|value| String::try_from(value).ok())
                .as_deref()
            {
                Some(CONNECTED) => State::Connected,
                Some(IDLE) => State::Idle,
                // A compatible older unit may have no notification socket.
                _ => State::Running,
            }
        }
        // Restart=on-failure can keep an unhealthy unit activating forever.
        // Leave the user a way to cancel that automatic retry.
        "activating" if sub.starts_with("auto-restart") => State::Retrying,
        "activating" => State::Starting,
        "deactivating" => State::Stopping,
        _ if load == "not-found" => State::Missing,
        _ if load == "masked" => State::Masked,
        "failed" => State::Failed,
        "inactive" if load == "loaded" => State::Off,
        _ => State::Unavailable,
    })
}

fn commands() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel(1);
    // Tokio's stdin reader can block runtime shutdown if the bus dies first.
    std::thread::spawn(move || {
        for command in io::stdin().lock().lines().map_while(Result::ok) {
            if command == "toggle" {
                let _ = tx.try_send(());
            }
        }
    });
    rx
}

pub(super) async fn run(watch: bool) -> Result<(), Error> {
    let bus: Connection = Builder::session()?
        .method_timeout(Duration::from_secs(5))
        .build()
        .await?;
    let manager = Proxy::new(&bus, BUS, MANAGER, "org.freedesktop.systemd1.Manager").await?;
    let properties = Proxy::new(&bus, BUS, PATH, "org.freedesktop.DBus.Properties").await?;
    if !watch {
        return Ok(Snapshot {
            state: read_state(&manager, &properties).await?,
            error: None,
        }
        .send()?);
    }

    // Install matches before Subscribe and before taking the initial snapshot.
    // In particular, a fast JobRemoved can arrive before StartUnit replies.
    // Filter at the bus. A daemon-reload can otherwise fill the signal queue
    // with unrelated units while a state read is waiting for its reply.
    let mut changes = select_all([
        properties.receive_signal("PropertiesChanged").await?,
        manager
            .receive_signal_with_args("UnitNew", &[(0, UNIT)])
            .await?,
        manager
            .receive_signal_with_args("UnitRemoved", &[(0, UNIT)])
            .await?,
        manager.receive_signal("UnitFilesChanged").await?,
        manager.receive_signal("Reloading").await?,
    ]);
    let mut jobs = manager
        .receive_signal_with_args("JobRemoved", &[(2, UNIT)])
        .await?;
    let mut owners = manager.receive_owner_changed().await?;
    manager.call::<_, _, ()>("Subscribe", &()).await?;

    let socket = Arc::new(Notify::new());
    let _watcher = watch_socket(socket.clone()).unwrap_or_else(|error| {
        eprintln!("cannot watch the LAN Mouse socket: {error}");
        None
    });
    let mut input = commands();
    let mut job: Option<Job> = None;
    let mut current = Snapshot {
        state: read_state(&manager, &properties).await?,
        error: None,
    };
    current.send()?;
    loop {
        let mut error = None;
        let mut clicked = false;
        tokio::select! {
            command = input.recv() => {
                if command.is_none() { return Ok(()) }
                if job.is_some() { continue }
                clicked = true;
            }
            change = changes.next() => {
                let signal = change.ok_or(Error::Disconnected)?;
                if signal.header().member().is_some_and(|m| m == "Reloading")
                    && signal.body().deserialize::<bool>()? {
                    continue;
                }
            }
            _ = owners.next() => return Err(Error::Disconnected),
            _ = socket.notified() => {}
            signal = jobs.next() => {
                let signal = signal.ok_or(Error::Disconnected)?;
                let body = signal.body();
                let (_, path, _, result): (u32, OwnedObjectPath, &str, &str) = body.deserialize()?;
                if let Some(completed) = job.take_if(|j| j.path == path).filter(|_| result != "done") {
                    eprintln!("{UNIT}: {} job {result}", completed.action.method());
                    error = Some(completed.action);
                }
            }
            _ = job_timeout(&job) => {
                error = job.take().map(|j| j.action);
                eprintln!("{UNIT}: timed out waiting for systemd job");
            }
        }
        if job.is_some() {
            continue;
        }

        let mut state = read_state(&manager, &properties).await?;
        if clicked {
            // A stale click must not undo a change made outside the widget.
            if let Some(action) = state
                .action()
                .filter(|&a| current.state.action() == Some(a))
            {
                match manager.call(action.method(), &(UNIT, "fail")).await {
                    Ok(path) => {
                        job = Some(Job {
                            path,
                            action,
                            deadline: Instant::now() + Duration::from_secs(30),
                        });
                        state = action.progress();
                    }
                    Err(e) => {
                        eprintln!("{UNIT}: {}: {e}", action.method());
                        error = Some(action);
                    }
                }
            }
        } else if state == current.state && error.is_none() {
            continue;
        }
        current = Snapshot { state, error };
        current.send()?;
    }
}
