use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{
    EmulationHandle, EmulationProxyEvent, InputEmulationProxy, WindowIdentifier,
};
use input_event::Event;
use lan_mouse_proto::{Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::{
    collections::{HashMap, HashSet},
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
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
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
            state: ListenState::new(event_tx),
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

trait EmulationSink {
    fn create(&self, handle: EmulationHandle);
    fn consume(&self, event: Event, handle: EmulationHandle);
    fn remove(&self, handle: EmulationHandle);
}

impl EmulationSink for InputEmulationProxy {
    fn create(&self, handle: EmulationHandle) {
        InputEmulationProxy::create(self, handle);
    }

    fn consume(&self, event: Event, handle: EmulationHandle) {
        InputEmulationProxy::consume(self, event, handle);
    }

    fn remove(&self, handle: EmulationHandle) {
        InputEmulationProxy::remove(self, handle);
    }
}

struct ListenState {
    event_tx: Sender<EmulationEvent>,
    /// Peers currently entered on this device. Cleared on `Leave` and `Accept`,
    /// but kept across the 1s idle watchdog so pausing input while still entered
    /// lazily recreates the emulation handle on the next event.
    entered: HashSet<EmulationHandle>,
    last_response: HashMap<SocketAddr, (Instant, EmulationHandle)>,
}

impl ListenState {
    fn new(event_tx: Sender<EmulationEvent>) -> Self {
        Self {
            event_tx,
            entered: HashSet::new(),
            last_response: HashMap::new(),
        }
    }

    fn record_activity(&mut self, addr: SocketAddr, handle: EmulationHandle, now: Instant) {
        self.last_response.insert(addr, (now, handle));
    }

    fn on_enter(
        &mut self,
        addr: SocketAddr,
        handle: EmulationHandle,
        pos: Position,
        fingerprint: String,
    ) {
        self.entered.insert(handle);
        self.event_tx
            .send(EmulationEvent::ReleaseNotify)
            .expect("channel closed");
        self.event_tx
            .send(EmulationEvent::Entered {
                addr,
                pos: to_ipc_pos(pos),
                fingerprint,
            })
            .expect("channel closed");
    }

    fn on_leave(&mut self, handle: EmulationHandle, proxy: &impl EmulationSink) {
        self.entered.remove(&handle);
        proxy.remove(handle);
    }

    fn on_input(&self, event: Event, handle: EmulationHandle, proxy: &impl EmulationSink) {
        if self.entered.contains(&handle) {
            proxy.consume(event, handle);
        }
    }

    fn on_accept(
        &mut self,
        addr: SocketAddr,
        handle: EmulationHandle,
        fingerprint: String,
        proxy: &impl EmulationSink,
    ) {
        self.entered.remove(&handle);
        // release what the peer still held when its last connection
        // dropped, its timeout no longer does once this one is active
        proxy.remove(handle);
        // some backends need time to set up a client's devices
        proxy.create(handle);
        self.event_tx
            .send(EmulationEvent::Connected { addr, fingerprint })
            .expect("channel closed");
    }

    fn expire_idle(&mut self, now: Instant, proxy: &impl EmulationSink) {
        let timed_out: Vec<_> = self
            .last_response
            .extract_if(|_, (instant, _)| {
                now.saturating_duration_since(*instant) > Duration::from_secs(1)
            })
            .collect();
        for (addr, (_, handle)) in timed_out {
            // the peer may already have reconnected from another port
            if !self.last_response.values().any(|&(_, h)| h == handle) {
                log::warn!("releasing keys: {addr} not responding!");
                proxy.remove(handle);
            }
            self.event_tx
                .send(EmulationEvent::Disconnected { addr })
                .expect("channel closed");
        }
    }
}

struct ListenTask {
    listener: LanMouseListener,
    emulation_proxy: InputEmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    state: ListenState,
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut rejected_connections = HashMap::new();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr, handle }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        self.state.record_activity(addr, handle, Instant::now());
                        match event {
                            ProtoEvent::Enter(pos) => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.state.on_enter(addr, handle, pos, fingerprint);
                                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                }
                            }
                            ProtoEvent::Leave(_) => {
                                self.state.on_leave(handle, &self.emulation_proxy);
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                            }
                            ProtoEvent::Input(event) => self.state.on_input(event, handle, &self.emulation_proxy),
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.is_enabled())).await,
                            // Peer's version handshake reply (or proactive Hello
                            // from an older main build). We already sent our own
                            // Hello on Accept, so record the peer's commit without
                            // echoing again.
                            ProtoEvent::Hello { commit } => {
                                self.state.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, handle, fingerprint }) => {
                        self.state.on_accept(addr, handle, fingerprint, &self.emulation_proxy);
                        // Initiate the version handshake from the listen side: v0.11.0
                        // connect-side receive_loop silently skips unknown EventType::Hello,
                        // whereas v0.11.0 listeners would drop the connection (#559).
                        self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.state.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    let event = match event {
                        EmulationProxyEvent::Enabled => EmulationEvent::EmulationEnabled,
                        EmulationProxyEvent::Disabled => EmulationEvent::EmulationDisabled,
                    };
                    self.state.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr) => self.listener.reply(addr, ProtoEvent::Leave(0)).await,
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.state.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    self.state.expire_idle(Instant::now(), &self.emulation_proxy);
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
    use futures::FutureExt;
    use input_event::KeyboardEvent;
    use std::cell::RefCell;

    const HANDLE: EmulationHandle = 42;
    const KEY_DOWN: Event = Event::Keyboard(KeyboardEvent::Key {
        time: 1,
        key: 29,
        state: 1,
    });
    const MODS_DIRTY: Event = Event::Keyboard(KeyboardEvent::Modifiers {
        depressed: 0x04,
        latched: 0,
        locked: 0,
        group: 0,
    });

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Call {
        Create(EmulationHandle),
        Input(Event, EmulationHandle),
        Remove(EmulationHandle),
    }

    #[derive(Default)]
    struct RecordingProxy(RefCell<Vec<Call>>);

    impl RecordingProxy {
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut *self.0.borrow_mut())
        }
    }

    impl EmulationSink for RecordingProxy {
        fn create(&self, handle: EmulationHandle) {
            self.0.borrow_mut().push(Call::Create(handle));
        }

        fn consume(&self, event: Event, handle: EmulationHandle) {
            self.0.borrow_mut().push(Call::Input(event, handle));
        }

        fn remove(&self, handle: EmulationHandle) {
            self.0.borrow_mut().push(Call::Remove(handle));
        }
    }

    fn peer_addr() -> SocketAddr {
        "127.0.0.1:4242".parse().unwrap()
    }

    fn state() -> (ListenState, Receiver<EmulationEvent>, RecordingProxy) {
        let (event_tx, event_rx) = channel();
        (
            ListenState::new(event_tx),
            event_rx,
            RecordingProxy::default(),
        )
    }

    #[test]
    fn trailing_input_after_leave_is_ignored() {
        let (mut state, _events, proxy) = state();
        let addr = peer_addr();

        state.on_accept(addr, HANDLE, "fp".to_owned(), &proxy);
        state.on_enter(addr, HANDLE, Position::Left, "fp".to_owned());
        state.on_input(KEY_DOWN, HANDLE, &proxy);
        state.on_leave(HANDLE, &proxy);
        assert_eq!(
            proxy.take(),
            [
                Call::Remove(HANDLE),
                Call::Create(HANDLE),
                Call::Input(KEY_DOWN, HANDLE),
                Call::Remove(HANDLE),
            ]
        );

        // Trailing post-Leave Modifiers must not be forwarded to the proxy,
        // otherwise ProxyTask lazily recreates the handle after release_pressed().
        state.on_input(MODS_DIRTY, HANDLE, &proxy);
        assert!(proxy.take().is_empty());
    }

    #[test]
    fn input_before_enter_is_ignored() {
        let (mut state, _events, proxy) = state();
        state.on_accept(peer_addr(), HANDLE, "fp".to_owned(), &proxy);
        let _ = proxy.take();

        state.on_input(KEY_DOWN, HANDLE, &proxy);
        assert!(proxy.take().is_empty());
    }

    #[test]
    fn reenter_after_leave_forwards_input_again() {
        let (mut state, _events, proxy) = state();
        let addr = peer_addr();

        state.on_accept(addr, HANDLE, "fp".to_owned(), &proxy);
        state.on_enter(addr, HANDLE, Position::Left, "fp".to_owned());
        state.on_leave(HANDLE, &proxy);
        let _ = proxy.take();

        state.on_input(MODS_DIRTY, HANDLE, &proxy);
        assert!(proxy.take().is_empty());

        state.on_enter(addr, HANDLE, Position::Left, "fp".to_owned());
        state.on_input(KEY_DOWN, HANDLE, &proxy);
        assert_eq!(proxy.take(), [Call::Input(KEY_DOWN, HANDLE)]);
    }

    #[test]
    fn idle_timeout_keeps_entered_peer_active_for_later_input() {
        let (mut state, mut events, proxy) = state();
        let addr = peer_addr();
        let t0 = Instant::now();

        state.on_accept(addr, HANDLE, "fp".to_owned(), &proxy);
        state.on_enter(addr, HANDLE, Position::Left, "fp".to_owned());
        state.record_activity(addr, HANDLE, t0);
        state.on_input(KEY_DOWN, HANDLE, &proxy);
        let _ = proxy.take();

        state.expire_idle(t0 + Duration::from_secs(2), &proxy);
        assert_eq!(proxy.take(), [Call::Remove(HANDLE)]);
        let mut disconnected = false;
        while let Some(ev) = events.recv().now_or_never().flatten() {
            if matches!(ev, EmulationEvent::Disconnected { addr: a } if a == addr) {
                disconnected = true;
            }
        }
        assert!(disconnected);

        // Pausing >1s while still entered must still allow resuming typing.
        state.on_input(KEY_DOWN, HANDLE, &proxy);
        assert_eq!(proxy.take(), [Call::Input(KEY_DOWN, HANDLE)]);
    }

    #[test]
    fn accept_clears_entered_state_before_new_enter() {
        let (mut state, _events, proxy) = state();
        let addr = peer_addr();

        state.on_accept(addr, HANDLE, "fp".to_owned(), &proxy);
        state.on_enter(addr, HANDLE, Position::Left, "fp".to_owned());
        state.on_accept(addr, HANDLE, "fp".to_owned(), &proxy);
        let _ = proxy.take();

        state.on_input(KEY_DOWN, HANDLE, &proxy);
        assert!(proxy.take().is_empty());
    }
}
