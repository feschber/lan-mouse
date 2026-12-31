use std::{
    cell::Cell,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use input_capture::{
    CaptureEvent, CaptureHandle, CaptureProxyEvent, InputCaptureProxy, Position, WindowIdentifier,
};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::connect::LanMouseConnection;

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    /// the capture backend failed or could not be created, with the reason
    CaptureFailed(String),
    /// capture enabled, using the given backend
    CaptureEnabled(input_capture::Backend),
    /// A (new) client was entered and is connected.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is not triggered for unreachable clients and only
    /// when the capture was explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, end or failure of the capture, or destroy of
    /// the active capture), provided that the client was entered before.
    ClientLeft(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Clone, Debug)]
enum CaptureRequest {
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// change the backend
    SetBackend(Option<input_capture::Backend>),
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            capture: InputCaptureProxy::new(backend, window_identifier, notify_startup),
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            request_rx,
            release_bind,
            serial: 0,
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    /// switch to another backend, chosen automatically if it is `None`
    pub(crate) fn set_backend(&self, backend: Option<input_capture::Backend>) {
        self.request_tx
            .send(CaptureRequest::SetBackend(backend))
            .expect("channel closed");
    }

    /// Leaves the active client and returns the events that are still to be handled.
    pub(crate) async fn terminate(&mut self) -> Vec<ICaptureEvent> {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
        let mut events = vec![];
        while let Some(event) = self.event_rx.recv().await {
            events.push(event);
        }
        events
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    capture: InputCaptureProxy,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Vec<scancode::Linux>,
    request_rx: Receiver<CaptureRequest>,
    /// serial of the last [`ProtoEvent::Enter`]
    serial: u32,
}

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> Position {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    fn get_type(&self, handle: CaptureHandle) -> CaptureType {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .2
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                event = self.capture.event() => match event {
                    CaptureProxyEvent::Enabled(backend) => {
                        self.send_event(ICaptureEvent::CaptureEnabled(backend))
                    }
                    CaptureProxyEvent::Disabled => {
                        self.send_event(ICaptureEvent::CaptureDisabled);
                        // the active client does not notice that capture failed
                        self.release_capture().await;
                    }
                    CaptureProxyEvent::Failed(reason) => {
                        self.send_event(ICaptureEvent::CaptureFailed(reason))
                    }
                    CaptureProxyEvent::Capture(handle, event) => {
                        self.handle_capture_event(handle, event).await
                    }
                },
                (handle, event) = self.conn.recv() => self.handle_response(handle, event).await,
                r = self.request_rx.recv() => self.handle_request(r.expect("channel closed")).await,
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        self.release_capture().await;
        self.capture.terminate().await;
    }

    fn send_event(&self, event: ICaptureEvent) {
        self.event_tx.send(event).expect("channel closed");
    }

    async fn handle_request(&mut self, request: CaptureRequest) {
        match request {
            CaptureRequest::Reenable => self.capture.reenable(),
            CaptureRequest::SetBackend(backend) => self.capture.set_backend(backend),
            CaptureRequest::Release => self.release_capture().await,
            CaptureRequest::Create(h, p, t) => {
                self.add_capture(h, p, t);
                self.capture.create(h, p);
            }
            CaptureRequest::Destroy(h) => {
                // If the capture we're tearing down is the
                // currently-active one, treat this as a
                // release for hook purposes. The release_capture
                // path also clears active_client and flushes
                // pressed-key state to the peer; without this,
                // `cli deactivate` (or a hostname change
                // re-creating the client) would skip leave_hook.
                if self.active_client == Some(h) {
                    self.release_capture().await;
                }
                self.remove_capture(h);
                self.capture.destroy(h);
            }
            CaptureRequest::SetReleaseBind(bind) => self.release_bind = bind,
        }
    }

    async fn handle_response(&mut self, handle: CaptureHandle, event: ProtoEvent) {
        // we only care about events coming from the client we are currently connected to
        if self.active_client != Some(handle) {
            return;
        }

        // only `Leave` is relevant
        if let ProtoEvent::Leave(serial) = event {
            // older versions always send 0
            if serial == 0 || serial == self.serial {
                log::info!("releasing capture: left remote client device region");
                self.release_capture().await;
            } else {
                // refers to an earlier entry => `Enter` got lost or did not arrive yet
                log::debug!("client {handle} does not know that it was entered");
                self.send(self.enter_event(handle), handle).await;
            }
        }
    }

    fn enter_event(&self, handle: CaptureHandle) -> ProtoEvent {
        ProtoEvent::Enter {
            position: to_proto_pos(self.get_pos(handle).opposite()),
            serial: self.serial,
        }
    }

    async fn handle_capture_event(&mut self, handle: CaptureHandle, event: CaptureEvent) {
        log::trace!("({handle}): {event:?}");

        if self.capture.keys_pressed(&self.release_bind) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture().await;
        }

        if event == CaptureEvent::Begin {
            self.send_event(ICaptureEvent::CaptureBegin(handle));
            // already released, e.g. by another capture at this position
            if !self.capture.is_active() {
                return;
            }
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                self.capture.release();
            }
            // we dont care about events from incoming handles except for releasing the capture
            return;
        }

        match event {
            CaptureEvent::Begin => {
                self.serial += 1;
                // activated a new client
                if self.send(self.enter_event(handle), handle).await
                    && self.active_client.replace(handle) != Some(handle)
                {
                    self.send_event(ICaptureEvent::ClientEntered(handle));
                }
            }
            CaptureEvent::Input(e) => {
                self.send(ProtoEvent::Input(e), handle).await;
            }
            CaptureEvent::End => {
                log::info!("releasing capture: no longer capturing");
                self.release_capture().await;
            }
        }
    }

    /// Releases the capture and returns `false` if the client can not be reached.
    async fn send(&mut self, event: ProtoEvent, handle: CaptureHandle) -> bool {
        let result = self.conn.send(event, handle).await;
        if let Err(e) = &result {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle). The send just failed, so
            // skip the key-up/Leave messages: they fail the same way and
            // each logs a warning on every edge crossing.
            self.release_capture_with(false).await;
        }
        result.is_ok()
    }

    async fn release_capture(&mut self) {
        self.release_capture_with(true).await
    }

    async fn release_capture_with(&mut self, notify_peer: bool) {
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing.
            self.send_event(ICaptureEvent::ClientLeft(handle));
            if !notify_peer {
                self.capture.take_pressed_keys();
                self.capture.release();
                return;
            }
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in self.capture.take_pressed_keys() {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.conn.send(ProtoEvent::Leave(self.serial), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        self.capture.release();
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
    }
}
