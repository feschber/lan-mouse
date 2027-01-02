use crate::capture_test::TestCaptureArgs;
use crate::emulation_test::TestEmulationArgs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env::{self, VarError};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use lan_mouse_cli::CliArgs;
use lan_mouse_ipc::{BackendInfo, Backends, DEFAULT_PORT, Position};

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

use shadow_rs::shadow;

shadow!(build);

/// Local build's 8-byte ASCII short commit hash, suitable for use
/// in [`lan_mouse_proto::ProtoEvent::Hello`]. Pads with `'?'` if
/// shadow_rs returns an unexpected length so the field is always
/// well-formed on the wire.
pub fn local_commit() -> [u8; 8] {
    let bytes = build::SHORT_COMMIT.as_bytes();
    let mut out = [b'?'; 8];
    let n = bytes.len().min(8);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

const CONFIG_FILE_NAME: &str = "config.toml";
const CERT_FILE_NAME: &str = "lan-mouse.pem";

pub(crate) fn default_path() -> Result<PathBuf, VarError> {
    #[cfg(unix)]
    let default_path = {
        let xdg_config_home =
            env::var("XDG_CONFIG_HOME").unwrap_or(format!("{}/.config", env::var("HOME")?));
        format!("{xdg_config_home}/lan-mouse/")
    };

    #[cfg(not(unix))]
    let default_path = {
        let app_data =
            env::var("LOCALAPPDATA").unwrap_or(format!("{}/.config", env::var("USERPROFILE")?));
        format!("{app_data}\\lan-mouse\\")
    };
    Ok(PathBuf::from(default_path))
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct ConfigToml {
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    cert_path: Option<PathBuf>,
    clients: Option<Vec<TomlClient>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    /// IP address the DTLS listener binds to (default 0.0.0.0)
    listen_addr: Option<IpAddr>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    host_name: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    leave_hook: Option<String>,
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }
}

#[derive(Parser, Debug)]
#[command(author, version=build::CLAP_LONG_VERSION, about, long_about = None)]
struct Args {
    /// the listen port for lan-mouse
    #[arg(short, long)]
    port: Option<u16>,

    /// wait for a window to overlay the capture / emulation dialogs
    /// used internally
    #[arg(long, hide = true)]
    pub(crate) wait_for_window: bool,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// subcommands
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// test input emulation
    TestEmulation(TestEmulationArgs),
    /// test input capture
    TestCapture(TestCaptureArgs),
    /// Lan Mouse commandline interface
    Cli(CliArgs),
    /// run in daemon mode
    Daemon,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum CaptureBackend {
    #[cfg(libei_capture)]
    #[serde(rename = "input-capture-portal")]
    InputCapturePortal,
    #[cfg(layer_shell_capture)]
    #[serde(rename = "layer-shell")]
    LayerShell,
    #[cfg(x11_capture)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11_capture)]
            CaptureBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            CaptureBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => write!(f, "MacOS"),
            CaptureBackend::Dummy => write!(f, "dummy"),
        }
    }
}

impl From<CaptureBackend> for input_capture::Backend {
    fn from(backend: CaptureBackend) -> Self {
        match backend {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => Self::InputCapturePortal,
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => Self::LayerShell,
            #[cfg(x11_capture)]
            CaptureBackend::X11 => Self::X11,
            #[cfg(windows)]
            CaptureBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => Self::MacOs,
            CaptureBackend::Dummy => Self::Dummy,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum EmulationBackend {
    #[cfg(wlroots_emulation)]
    #[serde(rename = "wlroots")]
    Wlroots,
    #[cfg(libei_emulation)]
    #[serde(rename = "libei")]
    Libei,
    #[cfg(rdp_emulation)]
    #[serde(rename = "xdp")]
    Xdp,
    #[cfg(x11_emulation)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(uinput_emulation)]
    #[serde(rename = "uinput")]
    Uinput,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl From<EmulationBackend> for input_emulation::Backend {
    fn from(backend: EmulationBackend) -> Self {
        match backend {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => Self::Wlroots,
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => Self::Libei,
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => Self::Xdp,
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => Self::X11,
            #[cfg(uinput_emulation)]
            EmulationBackend::Uinput => Self::Uinput,
            #[cfg(windows)]
            EmulationBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => Self::MacOs,
            EmulationBackend::Dummy => Self::Dummy,
        }
    }
}

impl Display for EmulationBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => write!(f, "libei"),
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => write!(f, "X11"),
            #[cfg(uinput_emulation)]
            EmulationBackend::Uinput => write!(f, "uinput"),
            #[cfg(windows)]
            EmulationBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => write!(f, "macos"),
            EmulationBackend::Dummy => write!(f, "dummy"),
        }
    }
}

/// A backend that can be selected in the config file and by frontends.
pub(crate) trait SelectableBackend: ValueEnum + Serialize + PartialEq + 'static {
    /// the corresponding type of the capture / emulation crate
    type Backend: From<Self> + PartialEq;

    /// whether the backend is offered to the user
    fn is_offered(&self) -> bool;

    /// what the backend uses and where it is supported
    fn description(&self) -> &'static str;

    /// name in the config file
    fn name(&self) -> String {
        match toml::Value::try_from(self) {
            Ok(toml::Value::String(name)) => name,
            _ => unreachable!("backends are serialized as strings"),
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        let mut variants = Self::value_variants().iter();
        variants.find(|b| b.name() == name).cloned()
    }

    fn from_backend(backend: Self::Backend) -> Option<Self> {
        let mut variants = Self::value_variants().iter();
        variants.find(|&b| backend == b.clone().into()).cloned()
    }

    /// state of the backends for frontends
    fn backends(selected: Option<Self>, active: Option<Self>) -> Backends {
        Backends {
            available: Self::value_variants()
                .iter()
                .filter(|&b| b.is_offered() || selected.as_ref() == Some(b))
                .map(|b| BackendInfo {
                    name: b.name(),
                    description: b.description().into(),
                })
                .collect(),
            selected: selected.map(|b| b.name()),
            active: active.map(|b| b.name()),
            error: None,
        }
    }
}

impl SelectableBackend for CaptureBackend {
    type Backend = input_capture::Backend;

    fn is_offered(&self) -> bool {
        match self {
            // not implemented yet
            #[cfg(x11_capture)]
            Self::X11 => false,
            // only useful for testing
            Self::Dummy => false,
            #[allow(unreachable_patterns)]
            _ => true,
        }
    }

    fn description(&self) -> &'static str {
        match self {
            #[cfg(libei_capture)]
            Self::InputCapturePortal => {
                "Captures input through the Input Capture desktop portal, using libei. \
                 Requires a desktop that supports this portal, e.g. GNOME or KDE Plasma."
            }
            #[cfg(layer_shell_capture)]
            Self::LayerShell => {
                "Captures input with thin windows at the edges of the screen, using the \
                 layer-shell protocol. Supported by most Wayland compositors, except GNOME."
            }
            #[cfg(x11_capture)]
            Self::X11 => "Not implemented yet.",
            #[cfg(windows)]
            Self::Windows => "Captures input with low-level mouse and keyboard hooks.",
            #[cfg(target_os = "macos")]
            Self::MacOs => "Captures input with an event tap.",
            Self::Dummy => "Does not capture any input. Only useful for testing.",
        }
    }
}

impl SelectableBackend for EmulationBackend {
    type Backend = input_emulation::Backend;

    fn is_offered(&self) -> bool {
        // only useful for testing
        *self != Self::Dummy
    }

    fn description(&self) -> &'static str {
        match self {
            #[cfg(wlroots_emulation)]
            Self::Wlroots => {
                "Emulates input through the virtual pointer and virtual keyboard Wayland \
                 protocols. Supported by most wlroots based compositors, e.g. Sway, and by \
                 some others, e.g. Hyprland."
            }
            #[cfg(libei_emulation)]
            Self::Libei => {
                "Emulates input with libei, after asking for permission through the Remote \
                 Desktop portal. Requires a desktop that supports both, e.g. GNOME or KDE Plasma."
            }
            #[cfg(rdp_emulation)]
            Self::Xdp => {
                "Emulates input through the Remote Desktop portal, without libei. \
                 Requires a desktop that supports this portal, e.g. GNOME or KDE Plasma."
            }
            #[cfg(x11_emulation)]
            Self::X11 => "Emulates input through the XTest extension. For X11 sessions.",
            #[cfg(uinput_emulation)]
            Self::Uinput => {
                "Creates a virtual mouse and keyboard in the Linux kernel. Works with any \
                 desktop, but requires write access to /dev/uinput."
            }
            #[cfg(windows)]
            Self::Windows => "Emulates input through the SendInput function.",
            #[cfg(target_os = "macos")]
            Self::MacOs => "Emulates input by posting Core Graphics events.",
            Self::Dummy => "Discards all input. Only useful for testing.",
        }
    }
}

#[derive(Debug)]
pub struct Config {
    /// command line arguments
    args: Args,
    /// path to the certificate file used
    cert_path: PathBuf,
    /// path to the config file used
    config_path: PathBuf,
    /// path to config directory (parent of above)
    config_dir: PathBuf,
    /// the (optional) toml config and it's path
    config_toml: Option<ConfigToml>,
    /// filesystem watcher
    watcher: notify::RecommendedWatcher,
    /// channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub leave_hook: Option<String>,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let leave_hook = toml.leave_hook;
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        Self {
            ips,
            hostname,
            port,
            pos,
            active,
            enter_hook,
            leave_hook,
        }
    }
}

impl From<ConfigClient> for TomlClient {
    fn from(client: ConfigClient) -> Self {
        let hostname = client.hostname;
        let host_name = None;
        let mut ips = client.ips.into_iter().collect::<Vec<_>>();
        ips.sort();
        let ips = Some(ips);
        let port = if client.port == DEFAULT_PORT {
            None
        } else {
            Some(client.port)
        };
        let position = Some(client.pos);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let leave_hook = client.leave_hook;
        Self {
            hostname,
            host_name,
            ips,
            port,
            position,
            activate_on_startup,
            enter_hook,
            leave_hook,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Var(#[from] VarError),
    #[error(transparent)]
    Watcher(#[from] notify::Error),
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

/// Name of the log file for the command we were started with, `None` for
/// commands that do not keep running.
#[cfg(windows)]
pub(crate) fn log_name() -> Option<&'static str> {
    match Args::try_parse().ok()?.command {
        None => Some("gui"),
        Some(Command::Daemon) => Some("daemon"),
        Some(_) => None,
    }
}

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        let args = Args::parse();

        // --config <file> overrules default location
        let config_path = args
            .config
            .clone()
            .unwrap_or(default_path()?.join(CONFIG_FILE_NAME));
        let config_dir = config_path
            .parent()
            .expect("config directory")
            .to_path_buf();

        // Ensure the config directory exists and write a default config file
        // if none is present. Runs on every Config::new(), regardless of which
        // entry path (GUI main, spawned daemon, CLI, test commands) we're on,
        // so a fresh Mac never hits "No such file or directory" on config.toml
        // and notify::Watcher (which requires the dir to exist on macOS
        // FSEvents and some Linux backends) has a concrete path to watch.
        fs::create_dir_all(&config_dir)?;
        if !config_path.exists() {
            let default_toml = toml::to_string_pretty(&ConfigToml::default())
                .expect("default ConfigToml serialization cannot fail");
            fs::write(&config_path, default_toml)?;
        }

        let config_toml = match ConfigToml::new(&config_path) {
            Err(e) => {
                log::warn!("{config_path:?}: {e}");
                log::warn!("Continuing without config file ...");
                None
            }
            Ok(c) => Some(c),
        };

        // --cert-path <file> overrules default location
        let cert_path = args
            .cert_path
            .clone()
            .or(config_toml.as_ref().and_then(|c| c.cert_path.clone()))
            .unwrap_or(default_path()?.join(CERT_FILE_NAME));

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        let mut config = Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            watcher,
            watch_rx,
        };
        config.watch()?;
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        self.watcher
            .watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        Ok(())
    }

    fn unwatch(&mut self) -> Result<(), notify::Error> {
        self.watcher.unwatch(&self.config_dir)?;
        Ok(())
    }

    pub async fn changed(&mut self) -> Result<(), notify::Error> {
        loop {
            let event = self.watch_rx.recv().await.expect("channel closed");
            let event = event.expect("filesystem event");
            // `Name` is a new file renamed over the config, as many editors save it
            if event.paths.contains(&self.config_path)
                && matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Modify(ModifyKind::Data(_))
                        | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Any))
                        | EventKind::Remove(_)
                )
                && self.read_from_disk()?
            {
                return Ok(());
            }
        }
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// public key fingerprints authorized for connection
    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.as_ref())
            .into_iter()
            .flatten()
            // peers are matched against the lowercase output of `generate_fingerprint`
            .map(|(fingerprint, desc)| (fingerprint.to_lowercase(), desc.clone()))
            .collect()
    }

    /// path to certificate
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// optional input-capture backend override
    pub fn capture_backend(&self) -> Option<CaptureBackend> {
        self.args
            .capture_backend
            .or(self.config_toml.as_ref().and_then(|c| c.capture_backend))
    }

    /// optional input-emulation backend override
    pub fn emulation_backend(&self) -> Option<EmulationBackend> {
        self.args
            .emulation_backend
            .or(self.config_toml.as_ref().and_then(|c| c.emulation_backend))
    }

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    pub fn wait_for_window(&self) -> bool {
        self.args.wait_for_window
    }

    /// address the listener binds to (config listen_addr, default 0.0.0.0)
    pub fn listen_addr(&self) -> IpAddr {
        self.config_toml
            .as_ref()
            .and_then(|c| c.listen_addr)
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
    }

    /// list of configured clients
    pub fn clients(&self) -> Vec<ConfigClient> {
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .collect()
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        // an empty list has to be stored too, otherwise removed clients come back
        self.config_toml.as_mut().expect("config").clients =
            Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .authorized_fingerprints = Some(fingerprints);
    }

    /// set the capture backend, replaces an override by the command line arguments
    pub fn set_capture_backend(&mut self, backend: Option<CaptureBackend>) {
        self.args.capture_backend = None;
        self.config_toml
            .get_or_insert_with(Default::default)
            .capture_backend = backend;
    }

    /// set the emulation backend, replaces an override by the command line arguments
    pub fn set_emulation_backend(&mut self, backend: Option<EmulationBackend>) {
        self.args.emulation_backend = None;
        self.config_toml
            .get_or_insert_with(Default::default)
            .emulation_backend = backend;
    }

    /// set the listen port
    pub fn set_port(&mut self, port: u16) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").port = Some(port);
    }

    pub fn read_from_disk(&mut self) -> Result<bool, io::Error> {
        log::info!("reading config from {:?}", self.config_path);

        let current_config = fs::read_to_string(&self.config_path)?;
        let current_config = match current_config.parse::<DocumentMut>() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("{:?} {e}", self.config_path());
                return Ok(false);
            }
        };
        let mut changed = false;
        match toml_edit::de::from_document::<ConfigToml>(current_config) {
            Ok(current_config) => {
                changed = self
                    .config_toml
                    .as_ref()
                    .is_none_or(|c| c != &current_config);
                self.config_toml.replace(current_config);
            }
            Err(e) => log::warn!("{:?} {e}", self.config_path()),
        };
        if changed {
            log::info!("config changed");
        } else {
            log::info!("config unchanged");
        }
        Ok(changed)
    }

    pub fn write_back(&mut self) -> Result<(), io::Error> {
        log::info!("writing config to {:?}", self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let new_config = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        /*
         * TODO merge with current config file to preserve comments
         * => eventually we might want to split this up into clients configured
         * via the config file and clients managed through the GUI / frontend.
         * The latter should be saved to $XDG_DATA_HOME instead of $XDG_CONFIG_HOME,
         * and clients configured through .config could be made permanent.
         * For now we just override the config file.
         */

        let _ = self.unwatch();
        /* write new config to file */
        if let Some(p) = self.config_path().parent() {
            fs::create_dir_all(p)?;
        }
        {
            let mut f = File::create(self.config_path())?;
            f.write_all(new_config.as_bytes())?;
            f.sync_all()?;
        }

        let _ = self.watch();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn config_is_reloaded_when_replaced_by_rename() {
        let dir = env::temp_dir().join(format!("lan-mouse-reload-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join(CONFIG_FILE_NAME);
        let new_path = dir.join("config.toml.new");
        fs::write(&config_path, "port = 4242\n").unwrap();
        fs::write(&new_path, "port = 4243\n").unwrap();

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )
        .unwrap();
        let mut config = Config {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: PathBuf::new(),
            config_path: config_path.clone(),
            config_dir: dir.clone(),
            config_toml: Some(toml::from_str("port = 4242\n").unwrap()),
            watcher,
            watch_rx,
        };
        config.watch().unwrap();

        fs::rename(&new_path, &config_path).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), config.changed())
            .await
            .expect("config not reloaded")
            .unwrap();

        assert_eq!(config.port(), 4243);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn authorized_fingerprints_ignore_case() {
        let config_toml =
            toml::from_str("[authorized_fingerprints]\n\"BC:05:AB:7A\" = \"laptop\"\n").unwrap();
        let (_tx, watch_rx) = tokio::sync::mpsc::channel(1);
        let config = Config {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: PathBuf::new(),
            config_path: PathBuf::new(),
            config_dir: PathBuf::new(),
            config_toml: Some(config_toml),
            watcher: RecommendedWatcher::new(
                |_: notify::Result<notify::Event>| {},
                notify::Config::default(),
            )
            .unwrap(),
            watch_rx,
        };

        assert_eq!(
            config.authorized_fingerprints(),
            HashMap::from([("bc:05:ab:7a".to_string(), "laptop".to_string())])
        );
    }

    #[test]
    fn backend_names_match_the_config_file() {
        for backend in CaptureBackend::value_variants() {
            let config: ConfigToml =
                toml::from_str(&format!("capture_backend = \"{}\"", backend.name())).unwrap();
            assert_eq!(config.capture_backend, Some(*backend));
            assert_eq!(CaptureBackend::from_name(&backend.name()), Some(*backend));
            let converted = CaptureBackend::from_backend((*backend).into());
            assert_eq!(converted, Some(*backend));
        }
        for backend in EmulationBackend::value_variants() {
            let config: ConfigToml =
                toml::from_str(&format!("emulation_backend = \"{}\"", backend.name())).unwrap();
            assert_eq!(config.emulation_backend, Some(*backend));
            assert_eq!(EmulationBackend::from_name(&backend.name()), Some(*backend));
            let converted = EmulationBackend::from_backend((*backend).into());
            assert_eq!(converted, Some(*backend));
        }
        assert_eq!(CaptureBackend::from_name("unknown"), None);
    }

    #[test]
    fn hidden_backends_are_offered_if_selected() {
        let backends = CaptureBackend::backends(None, None);
        assert!(!backends.available.iter().any(|b| b.name == "dummy"));
        let backends = CaptureBackend::backends(Some(CaptureBackend::Dummy), None);
        assert!(backends.available.iter().any(|b| b.name == "dummy"));
        assert_eq!(backends.selected.as_deref(), Some("dummy"));
    }

    #[test]
    fn removing_the_last_client_is_saved() {
        let config_toml = toml::from_str("[[clients]]\nhostname = \"iridium\"\n").unwrap();
        let (_tx, watch_rx) = tokio::sync::mpsc::channel(1);
        let mut config = Config {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: PathBuf::new(),
            config_path: PathBuf::new(),
            config_dir: PathBuf::new(),
            config_toml: Some(config_toml),
            watcher: RecommendedWatcher::new(
                |_: notify::Result<notify::Event>| {},
                notify::Config::default(),
            )
            .unwrap(),
            watch_rx,
        };

        config.set_clients(Vec::new());

        assert!(config.clients().is_empty());
    }
}
