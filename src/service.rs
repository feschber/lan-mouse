use crate::{
    capture::{Capture, CaptureType, ICaptureEvent},
    client::ClientManager,
    config::{CaptureBackend, Config, ConfigClient, EmulationBackend, SelectableBackend},
    connect::LanMouseConnection,
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    listen::{LanMouseListener, ListenerCreationError},
};
use futures::StreamExt;
use lan_mouse_ipc::{
    AsyncFrontendListener, Backends, ClientHandle, FrontendEvent, FrontendRequest, IpcError,
    IpcListenerCreationError, Position, Status,
};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// selected capture backend (`None`: chosen automatically)
    capture_backend: Option<CaptureBackend>,
    /// capture backend in use
    active_capture_backend: Option<CaptureBackend>,
    /// why capture is disabled
    capture_error: Option<String>,
    /// selected emulation backend (`None`: chosen automatically)
    emulation_backend: Option<EmulationBackend>,
    /// emulation backend in use
    active_emulation_backend: Option<EmulationBackend>,
    /// why emulation is disabled
    emulation_error: Option<String>,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    capture_window_id: Arc<Mutex<Option<input_capture::WindowIdentifier>>>,
    emulation_window_id: Arc<Mutex<Option<input_emulation::WindowIdentifier>>>,
    /// triggered once the frontend reported its window id (or that it has none);
    /// a token instead of `Notify` so the signal is not lost if it arrives early
    notify_window_id: Option<CancellationToken>,
    hooks: HookCommands,
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
}

/// how long to wait for the frontend to report its window identifier
/// before starting input capture / emulation without one
const WINDOW_ID_TIMEOUT: Duration = Duration::from_secs(5);

/// `None` if there is no portal backend that could make use of the identifier
fn to_emulation_window_id(
    handle: Option<lan_mouse_ipc::WindowIdentifier>,
) -> Option<input_emulation::WindowIdentifier> {
    #[cfg(any(libei_emulation, rdp_emulation))]
    return handle.map(|handle| match handle {
        lan_mouse_ipc::WindowIdentifier::Wayland(handle) => {
            input_emulation::WindowIdentifier::Wayland(handle)
        }
        lan_mouse_ipc::WindowIdentifier::X11(xid) => {
            input_emulation::WindowIdentifier::X11(xid.into())
        }
    });
    #[cfg(not(any(libei_emulation, rdp_emulation)))]
    handle.and(None)
}

/// `None` if there is no portal backend that could make use of the identifier
fn to_capture_window_id(
    handle: Option<lan_mouse_ipc::WindowIdentifier>,
) -> Option<input_capture::WindowIdentifier> {
    #[cfg(libei_capture)]
    return handle.map(|handle| match handle {
        lan_mouse_ipc::WindowIdentifier::Wayland(handle) => {
            input_capture::WindowIdentifier::Wayland(handle)
        }
        lan_mouse_ipc::WindowIdentifier::X11(xid) => {
            input_capture::WindowIdentifier::X11(xid.into())
        }
    });
    #[cfg(not(libei_capture))]
    handle.and(None)
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        let conn = LanMouseConnection::new(cert.clone(), client_manager.clone());

        // input capture + emulation
        let capture_backend = config.capture_backend();
        let capture_window_id = Arc::new(Mutex::new(None));
        let emulation_window_id = Arc::new(Mutex::new(None));
        let notify_window_id = config.wait_for_window().then(CancellationToken::new);
        if let Some(startup) = notify_window_id.clone() {
            // fallback in case the frontend never reports a window id (e.g. it crashed)
            tokio::task::spawn_local(async move {
                tokio::select! {
                    _ = startup.cancelled() => {}
                    _ = tokio::time::sleep(WINDOW_ID_TIMEOUT) => {
                        log::warn!("no window identifier received after {WINDOW_ID_TIMEOUT:?}, starting without");
                        startup.cancel();
                    }
                }
            });
        }
        let capture = Capture::new(
            capture_backend.map(Into::into),
            conn,
            config.release_bind(),
            Arc::clone(&capture_window_id),
            notify_window_id.clone(),
        );
        let emulation_backend = config.emulation_backend();
        let emulation = Emulation::new(
            emulation_backend.map(Into::into),
            listener,
            Arc::clone(&emulation_window_id),
            notify_window_id.clone(),
        );

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let port = config.port();
        let service = Self {
            config,
            capture,
            emulation,
            frontend_listener,
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            capture_backend,
            active_capture_backend: None,
            capture_error: None,
            emulation_backend,
            active_emulation_backend: None,
            emulation_error: None,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            capture_window_id,
            emulation_window_id,
            notify_window_id,
            hooks: HookCommands::default(),
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        #[cfg(windows)]
        let close_requested = crate::close_request::listen()?;
        #[cfg(unix)]
        let close_requested = listen_for_sigterm()?;

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                event = self.resolver.event() => self.handle_resolver_event(event),
                changed = self.client_manager.connection_changed() => {
                    for handle in changed {
                        self.broadcast_client(handle);
                    }
                }
                _ = self.config.changed() => self.handle_config_change(),
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
                _ = close_requested.cancelled() => {
                    log::info!("asked to exit by the system");
                    break;
                }
            }
        }

        log::info!("terminating service ...");
        log::debug!("terminating capture ...");
        for event in self.capture.terminate().await {
            self.handle_capture_event(event);
        }
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;
        // hooks that did not start yet would be lost
        self.hooks.finish().await;

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::SetCaptureBackend(name) => match parse_backend(name) {
                Ok(backend) => {
                    self.config.set_capture_backend(backend);
                    self.set_capture_backend(backend);
                    self.save_config();
                }
                Err(e) => self.notify_frontend(FrontendEvent::Error(e)),
            },
            FrontendRequest::SetEmulationBackend(name) => match parse_backend(name) {
                Ok(backend) => {
                    self.config.set_emulation_backend(backend);
                    self.set_emulation_backend(backend);
                    self.save_config();
                }
                Err(e) => self.notify_frontend(FrontendEvent::Error(e)),
            },
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook);
                self.save_config();
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook);
                self.save_config();
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::WindowIdentifier(handle) => {
                log::info!("window identifier: {handle:?}");
                self.update_window_identifier(handle);
            }
        }
    }

    fn update_window_identifier(&self, handle: Option<lan_mouse_ipc::WindowIdentifier>) {
        // `None` clears a previous identifier, e.g. when the frontend window was closed
        // and its handle is no longer valid
        *self.capture_window_id.lock().unwrap() = to_capture_window_id(handle.clone());
        *self.emulation_window_id.lock().unwrap() = to_emulation_window_id(handle);
        // release capture / emulation even if no identifier is available
        if let Some(ref startup) = self.notify_window_id {
            startup.cancel();
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        // setting the same backend again would retry if it is disabled,
        // e.g. because the user denied the request
        let backend = self.config.capture_backend();
        if backend != self.capture_backend {
            self.set_capture_backend(backend);
        }
        let backend = self.config.emulation_backend();
        if backend != self.emulation_backend {
            self.set_emulation_backend(backend);
        }
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    let handle = self.update_incoming(addr, pos, fingerprint);
                    self.capture.set_incoming_entered(handle, true);
                }
            }
            EmulationEvent::Left { addr } => {
                if let Some((&handle, _)) = self
                    .incoming_conn_info
                    .iter()
                    .find(|(_, incoming)| incoming.addr == addr)
                {
                    self.capture.set_incoming_entered(handle, false);
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    let changed = self.port != port;
                    self.port = port;
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                    // keep a port set in the window across restarts
                    if changed {
                        self.config.set_port(port);
                        self.save_config();
                    }
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
                self.active_emulation_backend = None;
                self.notify_emulation_backends();
            }
            EmulationEvent::EmulationFailed(reason) => {
                self.emulation_error = Some(reason);
                self.notify_emulation_backends();
            }
            EmulationEvent::EmulationEnabled(backend) => {
                self.emulation_error = None;
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
                self.active_emulation_backend = EmulationBackend::from_backend(backend);
                self.notify_emulation_backends();
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Connected { addr, fingerprint } => {
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
                // the last lookup may have failed (e.g. network / mDNS not
                // ready yet) or its result may be outdated (e.g. new DHCP
                // lease) => retry instead of staying unreachable
                if self.client_manager.needs_lookup(handle) {
                    self.resolve(handle);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
                self.active_capture_backend = None;
                self.notify_capture_backends();
            }
            ICaptureEvent::CaptureFailed(reason) => {
                self.capture_error = Some(reason);
                self.notify_capture_backends();
            }
            ICaptureEvent::CaptureEnabled(backend) => {
                self.capture_error = None;
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
                self.active_capture_backend = CaptureBackend::from_backend(backend);
                self.notify_capture_backends();
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Enter);
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Leave);
            }
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                match ips {
                    Ok(ips) => self.client_manager.set_dns_ips(handle, ips),
                    // keep the previous addresses, they may still be valid
                    Err(e) => log::warn!("could not resolve {hostname}: {e}"),
                }
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_capture_backends();
        self.notify_emulation_backends();
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn set_capture_backend(&mut self, backend: Option<CaptureBackend>) {
        self.capture_backend = backend;
        self.capture_error = None;
        self.capture.set_backend(backend.map(Into::into));
        self.notify_capture_backends();
    }

    fn set_emulation_backend(&mut self, backend: Option<EmulationBackend>) {
        self.emulation_backend = backend;
        self.emulation_error = None;
        self.emulation.set_backend(backend.map(Into::into));
        self.notify_emulation_backends();
    }

    fn notify_capture_backends(&mut self) {
        let backends = Backends {
            error: self.capture_error.clone(),
            ..CaptureBackend::backends(self.capture_backend, self.active_capture_backend)
        };
        self.notify_frontend(FrontendEvent::CaptureBackends(backends));
    }

    fn notify_emulation_backends(&mut self) {
        let backends = Backends {
            error: self.emulation_error.clone(),
            ..EmulationBackend::backends(self.emulation_backend, self.active_emulation_backend)
        };
        self.notify_frontend(FrontendEvent::EmulationBackends(backends));
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
    ) -> ClientHandle {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
            },
        );
        handle
    }

    fn update_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
    ) -> ClientHandle {
        let (&handle, incoming) = self
            .incoming_conn_info
            .iter()
            .find(|(_, i)| i.addr == addr)
            .expect("no such client");
        let changed = incoming.fingerprint != fingerprint || incoming.pos != pos;
        if changed {
            self.remove_incoming(addr);
            let new_handle = self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
            new_handle
        } else {
            handle
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        let fp = fp.to_lowercase();
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        let fp = fp.to_lowercase();
        self.authorized_keys.write().expect("lock").remove(&fp);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if port == 0 {
            // binding to port 0 would listen on a random port chosen by the OS
            log::warn!("rejecting invalid listen port 0");
            self.notify_frontend(FrontendEvent::PortChanged(
                self.port,
                Some("port 0 is not a valid listen port".into()),
            ));
        } else if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&mut self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        self.hooks.spawn(handle, kind, cmd);
    }
}

/// The backend with the given name, `None` if it is to be chosen automatically.
fn parse_backend<T: SelectableBackend>(name: Option<String>) -> Result<Option<T>, String> {
    name.map(|name| T::from_name(&name).ok_or(format!("unknown backend: {name}")))
        .transpose()
}

/// Returns a token that is cancelled on `SIGTERM`, e.g. when systemd stops the service.
#[cfg(unix)]
fn listen_for_sigterm() -> io::Result<CancellationToken> {
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let token = CancellationToken::new();
    let close_requested = token.clone();
    tokio::task::spawn_local(async move {
        sigterm.recv().await;
        close_requested.cancel();
    });
    Ok(token)
}

/// how long later hooks wait for a hook to exit
const HOOK_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs hooks one after the other, in the order they were spawned.
struct HookCommands {
    last: Option<tokio::task::JoinHandle<()>>,
    /// A hook that takes longer keeps running, but does not hold up later hooks:
    /// a leave hook may be what stops the program started by an enter hook.
    timeout: Duration,
}

impl Default for HookCommands {
    fn default() -> Self {
        Self {
            last: None,
            timeout: HOOK_TIMEOUT,
        }
    }
}

impl HookCommands {
    /// Waits for the spawned hooks, but no longer than a later hook would.
    async fn finish(&mut self) {
        if let Some(last) = self.last.take() {
            if let Err(e) = last.await {
                log::warn!("hook task failed: {e}");
            }
        }
    }

    fn spawn(&mut self, handle: ClientHandle, kind: HookKind, cmd: String) {
        // Capture the predecessor before spawning so execution follows event order,
        // including leave/enter transitions between different clients.
        let previous = self.last.take();
        let timeout = self.timeout;
        self.last = Some(tokio::task::spawn_local(async move {
            if let Some(previous) = previous {
                if let Err(e) = previous.await {
                    log::warn!("previous hook task failed: {e}");
                }
            }
            log::info!("spawning {kind} hook for client {handle}");
            let mut command = Command::new("sh");
            command.arg("-c").arg(cmd.as_str());
            // without a console to share, the shell would open its own window
            #[cfg(windows)]
            if !crate::logging::has_stderr() {
                command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match tokio::time::timeout(timeout, child.wait()).await {
                Ok(status) => log_hook_exit(handle, kind, &cmd, status),
                Err(_) => {
                    log::warn!(
                        "{kind} hook for client {handle} ({cmd}) is still running after {timeout:?}, \
                         no longer waiting for it. Add `&` to the command if it is meant to keep running."
                    );
                    // still log its exit
                    tokio::task::spawn_local(async move {
                        let status = child.wait().await;
                        log_hook_exit(handle, kind, &cmd, status);
                    });
                }
            }
        }));
    }
}

fn log_hook_exit(
    handle: ClientHandle,
    kind: HookKind,
    cmd: &str,
    status: io::Result<std::process::ExitStatus>,
) {
    match status {
        Ok(s) if s.success() => {
            log::info!("{kind} hook for client {handle} ({cmd}) exited successfully")
        }
        Ok(s) => log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}"),
        Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

#[cfg(all(test, unix))]
mod hook_tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn hook_commands(timeout: Duration) -> HookCommands {
        HookCommands {
            last: None,
            timeout,
        }
    }

    /// long enough to never be reached, even on a busy machine
    const NO_TIMEOUT: Duration = Duration::from_secs(60);

    struct Output(PathBuf);

    impl Output {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "lan-mouse-hooks-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn command(&self, body: &str) -> String {
            format!("{} >> '{}'", body, self.0.join("events").display())
        }

        fn read(&self) -> String {
            fs::read_to_string(self.0.join("events")).unwrap()
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn leave_waits_for_slow_enter() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let mut hooks = hook_commands(NO_TIMEOUT);
                hooks.spawn(
                    0,
                    HookKind::Enter,
                    output.command("sleep 0.2; printf enter"),
                );
                hooks.spawn(0, HookKind::Leave, output.command("printf leave"));
                hooks.last.take().unwrap().await.unwrap();
                assert_eq!(output.read(), "enterleave");
            })
            .await;
    }

    #[tokio::test]
    async fn failed_hook_does_not_skip_later_hooks_across_clients() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let mut hooks = hook_commands(NO_TIMEOUT);
                hooks.spawn(0, HookKind::Enter, "exit 1".into());
                hooks.spawn(
                    0,
                    HookKind::Leave,
                    output.command("sleep 0.2; printf leave0"),
                );
                hooks.spawn(1, HookKind::Enter, output.command("printf enter1"));
                hooks.spawn(1, HookKind::Leave, output.command("printf leave1"));
                hooks.last.take().unwrap().await.unwrap();
                assert_eq!(output.read(), "leave0enter1leave1");
            })
            .await;
    }

    #[tokio::test]
    async fn long_running_hook_does_not_block_later_hooks() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let dir = output.0.display();
                let mut hooks = hook_commands(Duration::from_millis(50));
                // only exits once the leave hook ran (or the test is over)
                hooks.spawn(
                    0,
                    HookKind::Enter,
                    format!("while [ -d '{dir}' ] && [ ! -e '{dir}/events' ]; do sleep 0.05; done"),
                );
                hooks.spawn(0, HookKind::Leave, output.command("printf leave"));
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !output.0.join("events").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("leave hook did not run");
            })
            .await;
    }
}
