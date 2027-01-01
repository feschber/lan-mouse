use std::{
    cell::Cell,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use input_capture::{
    CaptureEvent, CaptureHandle, CaptureProxyEvent, InputCaptureProxy, Position, WindowIdentifier,
};
use input_event::{Event, KeyboardEvent, PointerEvent, scancode};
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
    /// capture disabled
    CaptureEnabled,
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
    /// start capturing at a position without a pointer crossing
    Activate(lan_mouse_ipc::Position),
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
            pending_inset: None,
            ipc_active_pos: None,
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

    /// enter the client at `pos` without moving the pointer there.
    pub(crate) fn activate(&self, pos: lan_mouse_ipc::Position) {
        self.request_tx
            .send(CaptureRequest::Activate(pos))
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
    pending_inset: Option<(Position, Instant)>,
    ipc_active_pos: Option<Position>,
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
                    CaptureProxyEvent::Enabled => self.send_event(ICaptureEvent::CaptureEnabled),
                    CaptureProxyEvent::Disabled => {
                        self.send_event(ICaptureEvent::CaptureDisabled);
                        // the active client does not notice that capture failed
                        self.release_capture().await;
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
            CaptureRequest::Release => self.release_capture().await,
            CaptureRequest::Activate(pos) => {
                if self.active_client.is_some() {
                    log::debug!("already capturing, ignoring activate request for {pos}");
                } else {
                    log::info!("activating capture at {pos}");
                    let capture_pos = to_capture_pos(pos);
                    if self.capture.can_activate() {
                        self.pending_inset = Some((capture_pos, Instant::now()));
                    }
                    self.capture.activate(capture_pos);
                }
            }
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

        match event {
            // The peer has torn down its own capture by now, so the pointer is
            // no longer locked to the barrier. Older versions always send 0.
            ProtoEvent::Ack(serial) if serial == 0 || serial == self.serial => {
                self.send_pending_inset(handle).await;
            }
            ProtoEvent::Leave(serial) => {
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
            _ => {}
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
                if self.send(self.enter_event(handle), handle).await {
                    let pos = self.get_pos(handle);
                    if self
                        .pending_inset
                        .is_some_and(|(p, at)| p == pos && at.elapsed() < Duration::from_secs(2))
                    {
                        self.ipc_active_pos = Some(pos);
                    } else {
                        self.ipc_active_pos = None;
                    }
                    if self.active_client.replace(handle) != Some(handle) {
                        self.send_event(ICaptureEvent::ClientEntered(handle));
                    }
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

    /// Move the peer's pointer into its screen after an IPC-triggered
    /// entry is acknowledged.
    ///
    /// This must run after the `Ack`, not with the initial `Enter`: the
    /// peer releases its own capture (and the pointer lock on the 1-px
    /// barrier) in response to `Enter`, and a motion sent before that is
    /// clamped to the barrier. Waiting for the acknowledgement gives the
    /// peer time to tear its capture down, so the pointer ends up inside
    /// the screen instead of on the edge.
    async fn send_pending_inset(&mut self, handle: CaptureHandle) {
        if let Some((pos, at)) = self.pending_inset.take() {
            if pos == self.get_pos(handle) && at.elapsed() < Duration::from_secs(2) {
                let (dx, dy) = ipc_enter_inset(pos);
                let motion =
                    ProtoEvent::Input(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy }));
                if let Err(e) = self.conn.send(motion, handle).await {
                    log::warn!("failed to move client {handle} pointer inside: {e}");
                }
            }
        }
    }

    fn release_local_capture(&mut self, inset: Option<Position>) {
        if let Some(pos) = inset {
            self.capture.release_with_inset(pos);
        } else {
            self.capture.release();
        }
    }

    async fn release_capture(&mut self) {
        self.release_capture_with(true).await
    }

    async fn release_capture_with(&mut self, notify_peer: bool) {
        self.pending_inset = None;
        let return_inset = self.ipc_active_pos.take();
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing.
            self.send_event(ICaptureEvent::ClientLeft(handle));
            if !notify_peer {
                self.capture.take_pressed_keys();
                self.release_local_capture(return_inset);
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
        self.release_local_capture(return_inset);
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

/// Distance, in the peer's logical screen coordinates, that an
/// IPC-triggered entry moves the peer's pointer into its screen.
const IPC_ENTER_INSET: f64 = 540.0;

/// Relative motion that moves the peer's pointer away from the edge it
/// entered from.
///
/// `pos` is the position of the client on this screen, i.e. the side the
/// pointer crossed towards. The peer is entered through the opposite
/// edge, so the inward direction is the direction of `pos` itself: a
/// client on the left is entered from the peer's right edge and the
/// pointer moves left.
fn ipc_enter_inset(pos: input_capture::Position) -> (f64, f64) {
    match pos {
        input_capture::Position::Left => (-IPC_ENTER_INSET, 0.0),
        input_capture::Position::Right => (IPC_ENTER_INSET, 0.0),
        input_capture::Position::Top => (0.0, -IPC_ENTER_INSET),
        input_capture::Position::Bottom => (0.0, IPC_ENTER_INSET),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_inset_moves_inward_from_the_entry_edge() {
        // A client to the left is entered through the peer's right edge,
        // so the pointer has to move left to go inside.
        assert_eq!(
            ipc_enter_inset(input_capture::Position::Left),
            (-540.0, 0.0)
        );
        assert_eq!(
            ipc_enter_inset(input_capture::Position::Right),
            (540.0, 0.0)
        );
        assert_eq!(ipc_enter_inset(input_capture::Position::Top), (0.0, -540.0));
        assert_eq!(
            ipc_enter_inset(input_capture::Position::Bottom),
            (0.0, 540.0)
        );
    }
}
