use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
    WindowIdentifier,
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
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture).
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
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            state: Default::default(),
            window_identifier,
            notify_startup,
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

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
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

/// delay before a lost capture session is recreated
const RECOVERY_DELAY: Duration = Duration::from_secs(1);

/// why a capture session ended without an error
#[derive(Debug, PartialEq, Eq)]
enum CaptureExit {
    /// the backend should be recreated immediately
    Reenable,
    Cancelled,
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    state: State,
    window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    notify_startup: Option<CancellationToken>,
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
        if let Some(startup) = self.notify_startup.clone() {
            tokio::select! {
                _ = startup.cancelled() => {}
                _ = self.cancellation_token.cancelled() => return,
            }
        }
        loop {
            match self.do_capture().await {
                Ok(CaptureExit::Reenable) => {}
                Ok(CaptureExit::Cancelled) => return,
                Err(e) => {
                    log::warn!("input capture exited: {e}");
                    if !self.wait_for_recovery(e).await {
                        return;
                    }
                }
            }
        }
    }

    /// Waits until capture should be recreated.
    /// Returns `false` if the task was cancelled instead.
    async fn wait_for_recovery(&mut self, error: InputCaptureError) -> bool {
        // A lost session is recreated automatically. Creation failures (including
        // denied permission) still require explicit consent.
        let session_lost = matches!(
            error,
            InputCaptureError::Capture(CaptureError::ActivationClosed | CaptureError::EndOfStream)
        );
        tokio::select! {
            reenable = self.wait_for_reenable() => reenable,
            _ = tokio::time::sleep(RECOVERY_DELAY), if session_lost => true,
        }
    }

    /// Handles requests while there is no backend until capture is reenabled.
    /// Returns `false` if the task was cancelled instead.
    async fn wait_for_reenable(&mut self) -> bool {
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => return false,
                r = self.request_rx.recv() => match r.expect("channel closed") {
                    CaptureRequest::Reenable => return true,
                    CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                    CaptureRequest::Destroy(h) => self.remove_capture(h),
                    CaptureRequest::Release => { /* nothing to do */ }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                },
            }
        }
    }

    async fn do_capture(&mut self) -> Result<CaptureExit, InputCaptureError> {
        let Some(mut capture) = self.create_backend().await? else {
            return Ok(CaptureExit::Cancelled);
        };

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;
        self.report_availability(false);
        if r.is_err() {
            if let Err(e) = self.release_capture(&mut capture).await {
                log::warn!("failed to release capture after session loss: {e}");
            }
        }

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    /// Returns `None` if the task was cancelled before a backend was available.
    async fn create_backend(&mut self) -> Result<Option<InputCapture>, InputCaptureError> {
        loop {
            let create = InputCapture::new(self.backend, self.window_identifier.clone());
            tokio::select! {
                biased;
                reenable = self.wait_for_reenable() => if !reenable {
                    return Ok(None);
                },
                result = create => return Ok(Some(result?)),
            }
            log::info!("restarting pending input capture authorization");
        }
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<CaptureExit, InputCaptureError> {
        let mut availability = capture.availability();
        self.report_availability(
            availability
                .as_mut()
                .is_none_or(|state| *state.borrow_and_update()),
        );
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => return Ok(CaptureExit::Cancelled),
                ready = availability_changed(&mut availability) => {
                    // A watch update can coalesce unavailable -> available.
                    // Release the previous capture before accepting new input.
                    self.release_capture(capture).await?;
                    self.report_availability(ready);
                },
                (handle, event) = self.conn.recv() => {
                    if let Some(active) = self.active_client {
                        if handle != active {
                            // we only care about events coming from the client we are currently connected to
                            // only `Ack` and `Leave` are relevant
                            continue
                        }
                    }

                    match event {
                        // connection acknowlegded => set state to Sending
                        ProtoEvent::Ack(_) => {
                            log::info!("client {handle} acknowledged the connection!");
                            self.state = State::Sending;
                        }
                        // client disconnected
                        ProtoEvent::Leave(_) => {
                            log::info!("releasing capture: left remote client device region");
                            self.release_capture(capture).await?;
                        },
                        _ => {}
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Reenable => {
                        self.release_capture(capture).await?;
                        return Ok(CaptureExit::Reenable);
                    },
                    CaptureRequest::Release => self.release_capture(capture).await?,
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p, t);
                        capture.create(h, p).await?;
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
                            self.release_capture(capture).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                },
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Err(CaptureError::EndOfStream.into()),
                },
            }
        }
    }

    fn report_availability(&self, ready: bool) {
        self.event_tx
            .send(if ready {
                ICaptureEvent::CaptureEnabled
            } else {
                ICaptureEvent::CaptureDisabled
            })
            .expect("channel closed");
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
            self.event_tx
                .send(ICaptureEvent::ClientEntered(handle))
                .expect("channel closed");
        }

        let opposite_pos = to_proto_pos(self.get_pos(handle).opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter(opposite_pos),
                State::Sending => ProtoEvent::Input(e),
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle). The send just failed, so
            // skip the key-up/Leave messages: they fail the same way and
            // each logs a warning on every edge crossing.
            self.release_capture_with(capture, false).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        self.release_capture_with(capture, true).await
    }

    async fn release_capture_with(
        &mut self,
        capture: &mut InputCapture,
        notify_peer: bool,
    ) -> Result<(), CaptureError> {
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing.
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
            if !notify_peer {
                capture.take_pressed_keys();
                return capture.release().await;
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
            for key in capture.take_pressed_keys() {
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
            if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        capture.release().await
    }
}

async fn availability_changed(
    availability: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> bool {
    if let Some(state) = availability {
        if state.changed().await.is_ok() {
            return *state.borrow_and_update();
        }
        *availability = None;
        return false;
    }
    futures::future::pending().await
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use webrtc_dtls::crypto::Certificate;

    fn recovery_task() -> (CaptureTask, Sender<CaptureRequest>) {
        let (request_tx, request_rx) = channel();
        let (event_tx, _event_rx) = channel();
        let cert = Certificate::generate_self_signed(Vec::new()).expect("test certificate");
        let task = CaptureTask {
            active_client: None,
            backend: None,
            cancellation_token: CancellationToken::new(),
            captures: Vec::new(),
            conn: LanMouseConnection::new(cert, crate::client::ClientManager::default()),
            event_tx,
            release_bind: Default::default(),
            request_rx,
            state: State::default(),
            window_identifier: Default::default(),
            notify_startup: None,
        };
        (task, request_tx)
    }

    fn closed_session() -> InputCaptureError {
        CaptureError::ActivationClosed.into()
    }

    #[tokio::test(start_paused = true)]
    async fn closed_capture_session_is_retried_after_a_delay() {
        let (mut task, _tx) = recovery_task();
        let recovery = task.wait_for_recovery(closed_session());
        tokio::pin!(recovery);
        assert!(recovery.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(recovery.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(recovery.await);
    }

    #[tokio::test(start_paused = true)]
    async fn permission_errors_wait_for_manual_reenable() {
        let (mut task, tx) = recovery_task();
        let denied = CaptureError::Io(std::io::ErrorKind::PermissionDenied.into());
        let recovery = task.wait_for_recovery(denied.into());
        tokio::pin!(recovery);
        assert!(recovery.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(recovery.as_mut().now_or_never().is_none());
        tx.send(CaptureRequest::Reenable)
            .expect("recovery receiver");
        assert!(recovery.await);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_stops_pending_capture_recovery() {
        let (mut task, _tx) = recovery_task();
        task.cancellation_token.cancel();
        assert!(!task.wait_for_recovery(closed_session()).await);
    }

    #[tokio::test(start_paused = true)]
    async fn removed_capture_is_not_restored_after_session_loss() {
        let (mut task, tx) = recovery_task();
        task.add_capture(7, Position::Left, CaptureType::Default);
        tx.send(CaptureRequest::Destroy(7))
            .expect("recovery receiver");
        tx.send(CaptureRequest::Reenable)
            .expect("recovery receiver");
        assert!(task.wait_for_recovery(closed_session()).await);
        assert!(task.captures.is_empty());
    }

    #[tokio::test]
    async fn manual_reenable_exits_the_existing_backend_for_recreation() {
        let (mut task, requests) = recovery_task();
        let (events, mut status) = channel();
        task.event_tx = events;
        task.backend = Some(input_capture::Backend::Dummy);
        let capture = task.do_capture();
        tokio::pin!(capture);
        assert!(capture.as_mut().now_or_never().is_none());
        assert!(matches!(
            status.recv().await,
            Some(ICaptureEvent::CaptureEnabled)
        ));
        requests.send(CaptureRequest::Reenable).unwrap();
        assert_eq!(capture.await.unwrap(), CaptureExit::Reenable);
        assert!(matches!(
            status.recv().await,
            Some(ICaptureEvent::CaptureDisabled)
        ));
    }
}
