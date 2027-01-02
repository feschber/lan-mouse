use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::StreamExt;
use input_event::{Event, KeyboardEvent, PointerEvent, scancode};
use tokio::{
    sync::{
        Notify,
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        watch,
    },
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    Backend, CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
    WindowIdentifier,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CaptureProxyEvent {
    /// input capture is now available
    Enabled,
    /// Input capture is no longer available. Keys that were pressed until then
    /// are still returned by [`InputCaptureProxy::take_pressed_keys`].
    Disabled,
    /// event from the given capture
    Capture(CaptureHandle, CaptureEvent),
}

/// Facade for an [`InputCapture`] that may not be available, e.g. because no
/// backend could be created, the user denied the request or the backend failed.
///
/// Captures can be created and destroyed at any time. They are remembered while
/// input capture is unavailable and set up as soon as it is (re-)enabled.
/// A lost session is recreated automatically. Other errors, including a denied
/// request, disable the capture until [`InputCaptureProxy::reenable`] is called.
///
/// The capture runs in its own task, which terminates the backend when the proxy
/// is terminated or dropped. Must be created within a [`tokio::task::LocalSet`].
pub struct InputCaptureProxy {
    request_tx: UnboundedSender<(u64, CaptureRequest)>,
    events: Rc<EventQueue>,
    task: JoinHandle<()>,
    cancellation_token: CancellationToken,
    _cancel_on_drop: DropGuard,
    /// number of the last request
    last_request: u64,
    /// number of the last release request
    released: u64,
    /// captures and the number of the request that created them
    captures: HashMap<CaptureHandle, u64>,
    /// updated by [`InputCaptureProxy::event`]
    active: bool,
    /// keys pressed according to the events returned by [`InputCaptureProxy::event`]
    pressed_keys: HashSet<scancode::Linux>,
}

enum CaptureRequest {
    Create(CaptureHandle, Position),
    Destroy(CaptureHandle),
    Release,
    Reenable,
}

impl InputCaptureProxy {
    /// Creates a new proxy and requests input capture,
    /// once `notify_startup` is cancelled (immediately if it is `None`).
    pub fn new(
        backend: Option<Backend>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        Self::spawn(notify_startup, move || {
            InputCapture::new(backend, window_identifier.clone())
        })
    }

    fn spawn<F, Fut, E>(notify_startup: Option<CancellationToken>, new_capture: F) -> Self
    where
        F: FnMut() -> Fut + 'static,
        Fut: Future<Output = Result<InputCapture, E>> + 'static,
        E: Into<InputCaptureError> + 'static,
    {
        let (request_tx, request_rx) = unbounded_channel();
        let events = Rc::new(EventQueue::default());
        let cancellation_token = CancellationToken::new();
        let task = ProxyTask {
            new_capture,
            cancellation_token: cancellation_token.clone(),
            request_rx,
            events: events.clone(),
            captures: Default::default(),
            last_request: 0,
            enabled: false,
        };
        Self {
            request_tx,
            events,
            task: spawn_local(task.run(notify_startup)),
            _cancel_on_drop: cancellation_token.clone().drop_guard(),
            cancellation_token,
            last_request: 0,
            released: 0,
            captures: Default::default(),
            active: false,
            pressed_keys: Default::default(),
        }
    }

    /// Next event. This method is cancel safe.
    ///
    /// Every capture at the entered position receives [`CaptureEvent::Begin`],
    /// even if the mouse was released in the meantime, e.g. in response to the
    /// `Begin` of another one. [`InputCaptureProxy::is_active`] is `false` then.
    pub async fn event(&mut self) -> CaptureProxyEvent {
        loop {
            let (request, event) = self.events.pop().await;
            match event {
                // the new backend starts without any pressed keys
                CaptureProxyEvent::Enabled => self.pressed_keys.clear(),
                // pressed keys are kept, so that they can still be released
                CaptureProxyEvent::Disabled => self.active = false,
                CaptureProxyEvent::Capture(handle, event) => {
                    // captured before this capture was created
                    if self.captures.get(&handle).is_none_or(|&c| request < c) {
                        continue;
                    }
                    if request >= self.released {
                        self.update_state(event);
                    } else if event != CaptureEvent::Begin {
                        continue;
                    }
                }
            }
            return event;
        }
    }

    fn update_state(&mut self, event: CaptureEvent) {
        match event {
            CaptureEvent::Begin => self.active = true,
            // pressed keys are kept, so that they can still be released
            CaptureEvent::End => self.active = false,
            CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) => {
                if let Ok(key) = scancode::Linux::try_from(key) {
                    match state {
                        1 => self.pressed_keys.insert(key),
                        _ => self.pressed_keys.remove(&key),
                    };
                }
            }
            _ => {}
        }
    }

    /// whether a capture was entered and not released since
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Request input capture again, if it is disabled. This also replaces a request
    /// that is still pending, e.g. because its dialog was missed.
    pub fn reenable(&mut self) {
        self.request(CaptureRequest::Reenable);
    }

    /// create a new capture with the given handle
    pub fn create(&mut self, handle: CaptureHandle, pos: Position) {
        let request = self.request(CaptureRequest::Create(handle, pos));
        self.captures.insert(handle, request);
    }

    /// destroy the capture with the given handle
    pub fn destroy(&mut self, handle: CaptureHandle) {
        if self.captures.remove(&handle).is_some() {
            self.request(CaptureRequest::Destroy(handle));
        }
    }

    /// Release the mouse. Input captured until then is discarded.
    pub fn release(&mut self) {
        self.active = false;
        self.pressed_keys.clear();
        self.released = self.request(CaptureRequest::Release);
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    /// Drain and return every key that was reported as down but not as up.
    /// See [`InputCapture::take_pressed_keys`].
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// terminate the input capture
    pub async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        if !self.task.is_finished() {
            if let Err(e) = (&mut self.task).await {
                log::warn!("{e}");
            }
        }
    }

    fn request(&mut self, request: CaptureRequest) -> u64 {
        self.last_request += 1;
        // only fails if the capture was terminated
        let _ = self.request_tx.send((self.last_request, request));
        self.last_request
    }
}

/// number of queued events after which pointer motion is merged
const MAX_QUEUED_EVENTS: usize = 32;

/// Events along with the last request that was handled before they were captured.
///
/// If the consumer can't keep up, consecutive pointer motion is merged instead of
/// building up latency. All other events are kept.
#[derive(Default)]
struct EventQueue {
    events: RefCell<VecDeque<(u64, CaptureProxyEvent)>>,
    pushed: Notify,
}

impl EventQueue {
    fn push(&self, request: u64, event: CaptureProxyEvent) {
        let mut events = self.events.borrow_mut();
        if events.len() < MAX_QUEUED_EVENTS || !merge_motion(&mut events, request, &event) {
            events.push_back((request, event));
        }
        self.pushed.notify_one();
    }

    async fn pop(&self) -> (u64, CaptureProxyEvent) {
        loop {
            if let Some(event) = self.events.borrow_mut().pop_front() {
                return event;
            }
            self.pushed.notified().await;
        }
    }
}

fn motion(event: &mut CaptureProxyEvent) -> Option<(CaptureHandle, &mut f64, &mut f64)> {
    match event {
        CaptureProxyEvent::Capture(
            handle,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. })),
        ) => Some((*handle, dx, dy)),
        _ => None,
    }
}

/// Merges `event` into queued motion of the same capture, unless there is any
/// other event in between. Captures at the same position take turns.
fn merge_motion(
    events: &mut VecDeque<(u64, CaptureProxyEvent)>,
    request: u64,
    event: &CaptureProxyEvent,
) -> bool {
    let mut event = *event;
    let Some((handle, &mut dx, &mut dy)) = motion(&mut event) else {
        return false;
    };
    for (queued_request, queued) in events.iter_mut().rev() {
        match motion(queued) {
            Some((h, x, y)) if *queued_request == request => {
                if h == handle {
                    *x += dx;
                    *y += dy;
                    return true;
                }
            }
            _ => return false,
        }
    }
    false
}

struct ProxyTask<F> {
    new_capture: F,
    cancellation_token: CancellationToken,
    request_rx: UnboundedReceiver<(u64, CaptureRequest)>,
    events: Rc<EventQueue>,
    captures: Vec<(CaptureHandle, Position)>,
    /// number of the last request that was handled
    last_request: u64,
    /// whether capture was last reported as available
    enabled: bool,
}

/// delay before a lost session is recreated
const RECOVERY_DELAY: Duration = Duration::from_secs(1);

/// why a capture ended without an error
enum Exit {
    /// the backend should be recreated immediately
    Reenable,
    Cancelled,
}

impl<F, Fut, E> ProxyTask<F>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<InputCapture, E>>,
    E: Into<InputCaptureError>,
{
    async fn run(mut self, notify_startup: Option<CancellationToken>) {
        let cancellation_token = self.cancellation_token.clone();
        if let Some(startup) = notify_startup {
            tokio::select! {
                _ = startup.cancelled() => {}
                _ = cancellation_token.cancelled() => return,
            }
        }
        loop {
            match self.do_capture().await {
                Ok(Exit::Reenable) => {}
                Ok(Exit::Cancelled) => return,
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
    /// Returns `false` if the proxy was terminated instead.
    async fn wait_for_recovery(&mut self, error: InputCaptureError) -> bool {
        // Creation failures (including denied permission) require explicit consent.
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
    /// Returns `false` if the proxy was terminated instead.
    async fn wait_for_reenable(&mut self) -> bool {
        let cancellation_token = self.cancellation_token.clone();
        loop {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return false,
                request = self.next_request() => match request {
                    CaptureRequest::Reenable => return true,
                    CaptureRequest::Create(h, p) => self.captures.push((h, p)),
                    CaptureRequest::Destroy(h) => self.captures.retain(|&(c, _)| c != h),
                    CaptureRequest::Release => { /* nothing to do */ }
                },
            }
        }
    }

    async fn do_capture(&mut self) -> Result<Exit, InputCaptureError> {
        let mut capture = loop {
            let new_capture = (self.new_capture)();
            tokio::select! {
                biased;
                reenable = self.wait_for_reenable() => if !reenable {
                    return Ok(Exit::Cancelled);
                },
                capture = new_capture => break capture.map_err(Into::into)?,
            }
            log::info!("restarting pending input capture request");
        };
        let result = self.do_capture_session(&mut capture).await;
        // FIXME replace with async drop when stabilized
        let terminated = capture.terminate().await;
        self.set_enabled(false);
        let exit = result?;
        if let Err(e) = terminated {
            log::warn!("failed to terminate input capture: {e}");
        }
        Ok(exit)
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<Exit, CaptureError> {
        let mut availability = capture.availability();
        self.set_enabled(availability.as_ref().is_none_or(|a| *a.borrow()));
        for &(handle, pos) in &self.captures {
            capture.create(handle, pos).await?;
        }
        let cancellation_token = self.cancellation_token.clone();
        loop {
            tokio::select! {
                // hand out an event to all captures before handling a release
                biased;
                _ = cancellation_token.cancelled() => return Ok(Exit::Cancelled),
                available = availability_changed(&mut availability) => self.set_enabled(available),
                event = capture.next() => match event {
                    Some(event) => {
                        let (handle, event) = event?;
                        self.push(CaptureProxyEvent::Capture(handle, event));
                    }
                    None => return Err(CaptureError::EndOfStream),
                },
                request = self.next_request() => match request {
                    CaptureRequest::Reenable if self.enabled => { /* already active */ }
                    CaptureRequest::Reenable => return Ok(Exit::Reenable),
                    CaptureRequest::Create(h, p) => {
                        self.captures.push((h, p));
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        self.captures.retain(|&(c, _)| c != h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::Release => capture.release().await?,
                },
            }
        }
    }

    async fn next_request(&mut self) -> CaptureRequest {
        match self.request_rx.recv().await {
            Some((number, request)) => {
                self.last_request = number;
                request
            }
            // proxy dropped -> about to be cancelled
            None => std::future::pending().await,
        }
    }

    fn push(&self, event: CaptureProxyEvent) {
        self.events.push(self.last_request, event);
    }

    fn set_enabled(&mut self, enabled: bool) {
        if std::mem::replace(&mut self.enabled, enabled) != enabled {
            self.push(match enabled {
                true => CaptureProxyEvent::Enabled,
                false => CaptureProxyEvent::Disabled,
            });
        }
    }
}

/// Waits until a backend becomes (un-)available. Cancel safe.
async fn availability_changed(availability: &mut Option<watch::Receiver<bool>>) -> bool {
    if let Some(availability) = availability {
        if availability.changed().await.is_ok() {
            return *availability.borrow_and_update();
        }
    }
    // always available or about to end
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Capture, CaptureCreationError};
    use async_trait::async_trait;
    use futures_core::Stream;
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };
    use tokio::{
        sync::mpsc::{Receiver, Sender, channel},
        task::LocalSet,
        time::timeout,
    };

    type BackendEvent = Result<(Position, CaptureEvent), CaptureError>;

    /// Like the libei backend, this must be terminated before it is dropped.
    struct TestCapture {
        events: Receiver<BackendEvent>,
        terminated: Arc<Mutex<bool>>,
        availability: Option<watch::Receiver<bool>>,
    }

    impl Drop for TestCapture {
        fn drop(&mut self) {
            assert!(
                *self.terminated.lock().unwrap(),
                "dropped without being terminated"
            );
        }
    }

    impl Stream for TestCapture {
        type Item = BackendEvent;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.events.poll_recv(cx)
        }
    }

    #[async_trait]
    impl Capture for TestCapture {
        fn availability(&self) -> Option<watch::Receiver<bool>> {
            self.availability.clone()
        }
        async fn create(&mut self, _: Position) -> Result<(), CaptureError> {
            tokio::task::yield_now().await;
            Ok(())
        }
        async fn destroy(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn terminate(&mut self) -> Result<(), CaptureError> {
            tokio::task::yield_now().await;
            *self.terminated.lock().unwrap() = true;
            Ok(())
        }
    }

    fn test_capture(
        events: Receiver<BackendEvent>,
        terminated: Arc<Mutex<bool>>,
        availability: Option<watch::Receiver<bool>>,
    ) -> InputCapture {
        InputCapture {
            capture: Box::new(TestCapture {
                events,
                terminated,
                availability,
            }),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        }
    }

    /// the first backend is controlled by the returned sender, later ones fail to start
    fn proxy() -> (InputCaptureProxy, Sender<BackendEvent>, Arc<Mutex<bool>>) {
        let (tx, events) = channel(1000);
        let terminated = Arc::new(Mutex::new(false));
        let mut capture = Some(test_capture(events, terminated.clone(), None));
        let proxy = InputCaptureProxy::spawn(None, move || {
            let capture = capture.take();
            async move { capture.ok_or(CaptureCreationError::NoAvailableBackend) }
        });
        (proxy, tx, terminated)
    }

    fn motion(dx: f64) -> CaptureEvent {
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx,
            dy: 0.,
        }))
    }

    fn key(key: scancode::Linux, state: u8) -> CaptureEvent {
        CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: key as u32,
            state,
        }))
    }

    fn send(tx: &Sender<BackendEvent>, event: CaptureEvent) {
        tx.try_send(Ok((Position::Left, event))).unwrap();
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    async fn is_idle(proxy: &mut InputCaptureProxy) -> bool {
        timeout(Duration::from_millis(20), proxy.event())
            .await
            .is_err()
    }

    async fn local<F: Future>(test: F) -> F::Output {
        LocalSet::new().run_until(test).await
    }

    #[tokio::test]
    async fn waits_for_startup_and_remembers_captures() {
        local(async {
            let startup = CancellationToken::new();
            let mut proxy = InputCaptureProxy::new(
                Some(Backend::Dummy),
                Default::default(),
                Some(startup.clone()),
            );
            proxy.create(1, Position::Right);
            proxy.create(2, Position::Left);
            proxy.destroy(1);
            assert!(is_idle(&mut proxy).await);

            startup.cancel();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            // the dummy backend enters on the left
            let begin = CaptureProxyEvent::Capture(2, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, begin);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn error_disables_and_reenable_retries() {
        local(async {
            let (mut proxy, tx, terminated) = proxy();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            tx.try_send(Err(CaptureError::EndOfStream)).unwrap();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
            assert!(*terminated.lock().unwrap());
            // the test backend can't be created again, which must not be fatal
            proxy.reenable();
            assert!(is_idle(&mut proxy).await);
            proxy.terminate().await;
            // must not panic
            proxy.release();
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn error_resets_active_but_keeps_pressed_keys() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            proxy.create(1, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            send(&tx, key(scancode::Linux::KeyA, 1));
            proxy.event().await;
            proxy.event().await;
            assert!(proxy.is_active());
            assert!(proxy.keys_pressed(&[scancode::Linux::KeyA]));

            tx.try_send(Err(CaptureError::EndOfStream)).unwrap();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
            assert!(!proxy.is_active());
            // must still be released on the remote device
            let pressed = proxy.take_pressed_keys();
            assert_eq!(pressed, HashSet::from([scancode::Linux::KeyA]));
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn end_keeps_pressed_keys_and_ignores_later_input() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            proxy.create(1, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            send(&tx, key(scancode::Linux::KeyA, 1));
            send(&tx, CaptureEvent::End);
            // the keyboard may still be focused
            send(&tx, key(scancode::Linux::KeyB, 1));
            for event in [
                CaptureEvent::Begin,
                key(scancode::Linux::KeyA, 1),
                CaptureEvent::End,
            ] {
                assert_eq!(proxy.event().await, CaptureProxyEvent::Capture(1, event));
            }
            assert!(!proxy.is_active());
            assert!(is_idle(&mut proxy).await);
            let pressed = proxy.take_pressed_keys();
            assert_eq!(pressed, HashSet::from([scancode::Linux::KeyA]));

            // entering again works
            send(&tx, CaptureEvent::Begin);
            let event = CaptureProxyEvent::Capture(1, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, event);
            assert!(proxy.is_active());
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn nothing_captured_before_release_is_returned() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            proxy.create(1, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            send(&tx, key(scancode::Linux::KeyA, 1));
            send(&tx, motion(1.));
            proxy.event().await;
            proxy.event().await;
            assert!(proxy.keys_pressed(&[scancode::Linux::KeyA]));
            settle().await; // motion is queued in the proxy
            send(&tx, motion(2.)); // still queued in the backend
            proxy.release();
            assert!(!proxy.is_active());
            assert!(proxy.take_pressed_keys().is_empty());
            assert!(is_idle(&mut proxy).await);

            // entering again works
            send(&tx, CaptureEvent::Begin);
            send(&tx, motion(3.));
            let event = CaptureProxyEvent::Capture(1, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, event);
            let event = CaptureProxyEvent::Capture(1, motion(3.));
            assert_eq!(proxy.event().await, event);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn release_does_not_hide_begin_from_other_captures() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            proxy.create(1, Position::Left);
            proxy.create(2, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            send(&tx, motion(1.));
            let event = CaptureProxyEvent::Capture(1, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, event);
            assert!(proxy.is_active());
            proxy.release();

            let event = CaptureProxyEvent::Capture(2, CaptureEvent::Begin);
            let received = timeout(Duration::from_secs(1), proxy.event()).await;
            assert_eq!(received, Ok(event));
            assert!(!proxy.is_active());
            assert!(is_idle(&mut proxy).await);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn recreated_capture_does_not_receive_old_events() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            proxy.create(1, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            settle().await;
            proxy.destroy(1);
            proxy.create(1, Position::Right);
            assert!(is_idle(&mut proxy).await);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn backlog_merges_motion_but_keeps_order() {
        local(async {
            let (mut proxy, tx, _) = proxy();
            // both captures receive every event
            proxy.create(1, Position::Left);
            proxy.create(2, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            settle().await;
            send(&tx, CaptureEvent::Begin);
            for _ in 0..200 {
                send(&tx, motion(1.));
            }
            send(&tx, key(scancode::Linux::KeyA, 1));
            for _ in 0..200 {
                send(&tx, motion(1.));
            }
            settle().await;
            assert!(proxy.events.events.borrow().len() < MAX_QUEUED_EVENTS + 8);

            let (mut before, mut after, mut pressed) = (0., 0., false);
            while let Ok(event) = timeout(Duration::from_millis(20), proxy.event()).await {
                match event {
                    CaptureProxyEvent::Capture(
                        1,
                        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, .. })),
                    ) if pressed => after += dx,
                    CaptureProxyEvent::Capture(
                        1,
                        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, .. })),
                    ) => before += dx,
                    CaptureProxyEvent::Capture(1, CaptureEvent::Input(Event::Keyboard(_))) => {
                        pressed = true
                    }
                    _ => {}
                }
            }
            assert_eq!((before, after, pressed), (200., 200., true));
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn dropping_the_proxy_terminates_the_backend() {
        local(async {
            let (mut proxy, _tx, terminated) = proxy();
            proxy.create(1, Position::Left);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            drop(proxy);
            settle().await;
            assert!(*terminated.lock().unwrap());
        })
        .await
    }

    /// Proxy that can create any number of backends, along with their senders.
    fn restartable_proxy(
        mut availability: impl FnMut() -> Option<watch::Receiver<bool>> + 'static,
    ) -> (InputCaptureProxy, UnboundedReceiver<Sender<BackendEvent>>) {
        let (backend_tx, backends) = unbounded_channel();
        let proxy = InputCaptureProxy::spawn(None, move || {
            let (tx, events) = channel(10);
            backend_tx.send(tx).unwrap();
            let capture = test_capture(events, Default::default(), availability());
            async move { Ok::<_, CaptureCreationError>(capture) }
        });
        (proxy, backends)
    }

    #[tokio::test(start_paused = true)]
    async fn lost_session_is_recreated_after_a_delay() {
        local(async {
            let (mut proxy, mut backends) = restartable_proxy(|| None);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            for error in [CaptureError::EndOfStream, CaptureError::ActivationClosed] {
                let lost = tokio::time::Instant::now();
                let backend = backends.recv().await.unwrap();
                backend.try_send(Err(error)).unwrap();
                assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
                assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
                assert_eq!(lost.elapsed(), RECOVERY_DELAY);
            }
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn other_errors_wait_for_reenable() {
        local(async {
            let (mut proxy, mut backends) = restartable_proxy(|| None);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            let denied = std::io::ErrorKind::PermissionDenied;
            let backend = backends.recv().await.unwrap();
            backend
                .try_send(Err(CaptureError::Io(denied.into())))
                .unwrap();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
            let wait = timeout(Duration::from_secs(60), proxy.event()).await;
            assert!(wait.is_err());
            proxy.reenable();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn reenable_replaces_a_pending_request() {
        local(async {
            let mut pending = true;
            let mut proxy = InputCaptureProxy::spawn(None, move || {
                let pending = std::mem::replace(&mut pending, false);
                async move {
                    if pending {
                        // the user never answers
                        std::future::pending::<()>().await;
                    }
                    InputCapture::new(Some(Backend::Dummy), Default::default()).await
                }
            });
            proxy.create(1, Position::Left);
            assert!(is_idle(&mut proxy).await);
            proxy.reenable();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            // created while the first request was pending
            let begin = CaptureProxyEvent::Capture(1, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, begin);
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn backend_can_be_replaced_while_it_is_unavailable() {
        local(async {
            let (available_tx, available) = watch::channel(false);
            let (mut proxy, mut backends) = restartable_proxy(move || Some(available.clone()));
            let first = backends.recv().await.unwrap();
            assert!(is_idle(&mut proxy).await);
            available_tx.send_replace(true);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            // does not interrupt a working backend
            proxy.reenable();
            assert!(is_idle(&mut proxy).await);
            assert!(!first.is_closed());

            available_tx.send_replace(false);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
            proxy.reenable();
            backends.recv().await.unwrap();
            assert!(first.is_closed());
            available_tx.send_replace(true);
            assert_eq!(proxy.event().await, CaptureProxyEvent::Enabled);
            proxy.terminate().await;
        })
        .await
    }
}
