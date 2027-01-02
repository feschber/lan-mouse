use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{
    EmulationHandle, EmulationProxyEvent, InputEmulationProxy, WindowIdentifier,
};
use lan_mouse_proto::{NOT_ENTERED, Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
    },
    /// incoming peer is no longer entered
    Left {
        addr: SocketAddr,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// the emulation backend failed or could not be created, with the reason
    EmulationFailed(String),
    /// emulation was enabled, using the given backend
    EmulationEnabled(input_emulation::Backend),
    /// capture should be released
    ReleaseNotify,
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
}

enum EmulationRequest {
    Reenable,
    SetBackend(Option<input_emulation::Backend>),
    Release(SocketAddr),
    ChangePort(u16),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: LanMouseListener,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let emulation_proxy = InputEmulationProxy::new(backend, window_id, notify_startup);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr) {
        self.request_tx
            .send(EmulationRequest::Release(addr))
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    /// switch to another backend, chosen automatically if it is `None`
    pub(crate) fn set_backend(&self, backend: Option<input_emulation::Backend>) {
        self.request_tx
            .send(EmulationRequest::SetBackend(backend))
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

/// A device that is sending events to us. Input is only accepted while it is
/// entered: the remaining input may still arrive after it was sent back, and
/// we may still be capturing if its [`ProtoEvent::Enter`] got lost.
struct Peer {
    handle: EmulationHandle,
    last_response: Instant,
    /// serial of the last time it entered this device
    serial: Option<u32>,
    entered: bool,
}

impl Peer {
    fn new(handle: EmulationHandle) -> Self {
        Self {
            handle,
            last_response: Instant::now(),
            serial: None,
            entered: false,
        }
    }

    /// Returns `false` if `serial` is not new.
    /// Older versions always send 0, which can't be told apart.
    fn enter(&mut self, serial: u32) -> bool {
        if serial != 0 && self.serial.is_some_and(|last| serial <= last) {
            return false;
        }
        self.serial = Some(serial);
        self.entered = true;
        true
    }

    /// Returns `false` if the device was entered again since.
    fn leave(&mut self, serial: u32) -> bool {
        if serial != 0 && self.serial.is_some_and(|last| serial < last) {
            return false;
        }
        self.serial = Some(serial);
        self.entered = false;
        true
    }

    /// tells the device that we do not accept its input
    fn rejection(&self) -> ProtoEvent {
        ProtoEvent::Leave(self.serial.unwrap_or(NOT_ENTERED))
    }
}

struct ListenTask {
    listener: LanMouseListener,
    emulation_proxy: InputEmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut peers: HashMap<SocketAddr, Peer> = HashMap::new();
        let mut rejected_connections = HashMap::new();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr, handle }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        let peer = peers.entry(addr).or_insert_with(|| Peer::new(handle));
                        peer.last_response = Instant::now();
                        match event {
                            ProtoEvent::Enter { position, serial } => {
                                if !peer.enter(serial) {
                                    continue;
                                }
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.event_tx.send(EmulationEvent::ReleaseNotify).expect("channel closed");
                                    // versions up to v0.12.0 wait for this before they send any input
                                    self.listener.reply(addr, ProtoEvent::Ack(serial)).await;
                                    self.event_tx.send(EmulationEvent::Entered{addr, pos: to_ipc_pos(position), fingerprint}).expect("channel closed");
                                }
                            }
                            ProtoEvent::Leave(serial) => {
                                if peer.leave(serial) {
                                    self.emulation_proxy.remove(handle);
                                    self.event_tx
                                        .send(EmulationEvent::Left { addr })
                                        .expect("channel closed");
                                }
                            }
                            ProtoEvent::Input(event) => {
                                if peer.entered {
                                    self.emulation_proxy.consume(event, handle);
                                } else {
                                    self.listener.reply(addr, peer.rejection()).await;
                                }
                            }
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.is_enabled())).await,
                            // Peer's version handshake reply (or proactive Hello
                            // from an older main build). We already sent our own
                            // Hello on Accept, so record the peer's commit without
                            // echoing again.
                            ProtoEvent::Hello { commit } => {
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, handle, fingerprint }) => {
                        if peers.remove(&addr).is_some_and(|peer| peer.entered) {
                            self.event_tx
                                .send(EmulationEvent::Left { addr })
                                .expect("channel closed");
                        }
                        // release what the peer still held when its last connection
                        // dropped, its timeout no longer does once this one is active
                        self.emulation_proxy.remove(handle);
                        // some backends need time to set up a client's devices
                        self.emulation_proxy.create(handle);
                        // Initiate the version handshake from the listen side: v0.11.0
                        // connect-side receive_loop silently skips unknown EventType::Hello,
                        // whereas v0.11.0 listeners would drop the connection (#559).
                        self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    let event = match event {
                        EmulationProxyEvent::Enabled(backend) => EmulationEvent::EmulationEnabled(backend),
                        EmulationProxyEvent::Disabled => EmulationEvent::EmulationDisabled,
                        EmulationProxyEvent::Failed(reason) => EmulationEvent::EmulationFailed(reason),
                    };
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    EmulationRequest::SetBackend(backend) => self.emulation_proxy.set_backend(backend),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr) => {
                        if let Some(peer) = peers.get_mut(&addr) {
                            // its key-up events are no longer accepted
                            if std::mem::take(&mut peer.entered) {
                                self.emulation_proxy.remove(peer.handle);
                                self.event_tx
                                    .send(EmulationEvent::Left { addr })
                                    .expect("channel closed");
                            }
                            self.listener.reply(addr, peer.rejection()).await;
                        }
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    // if it still sends input afterwards, it has to enter again
                    let timed_out: Vec<_> = peers
                        .extract_if(|_, peer| peer.last_response.elapsed() > Duration::from_secs(1))
                        .collect();
                    for (addr, Peer { handle, .. }) in timed_out {
                        // the peer may already have reconnected from another port
                        if !peers.values().any(|peer| peer.handle == handle) {
                            log::warn!("releasing keys: {addr} not responding!");
                            self.emulation_proxy.remove(handle);
                        }
                        self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                    }
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }
}

fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_and_late_events_are_ignored() {
        let mut peer = Peer::new(0);
        assert_eq!(peer.rejection(), ProtoEvent::Leave(NOT_ENTERED));
        assert!(peer.enter(1));
        // repeated
        assert!(!peer.enter(1));
        assert!(peer.entered);

        // the `Leave` of the first entry arrives after the second one
        assert!(peer.enter(2));
        assert!(!peer.leave(1));
        assert!(peer.entered);

        assert!(peer.leave(2));
        assert!(!peer.enter(2));
        assert!(!peer.enter(1));
        assert!(!peer.entered);
        assert_eq!(peer.rejection(), ProtoEvent::Leave(2));

        // `Enter` got lost
        assert!(peer.leave(3));
        assert!(!peer.enter(3));
        assert!(peer.enter(4));
    }

    #[test]
    fn versions_without_serial_can_enter_again() {
        let mut peer = Peer::new(0);
        for _ in 0..2 {
            assert!(peer.enter(0));
            assert!(peer.entered);
            assert!(peer.leave(0));
            assert!(!peer.entered);
            assert_eq!(peer.rejection(), ProtoEvent::Leave(0));
        }
    }
}
