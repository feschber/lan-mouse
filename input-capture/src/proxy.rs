use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    future::Future,
    rc::Rc,
    sync::{Arc, Mutex},
};

use futures::StreamExt;
use input_event::{Event, KeyboardEvent, PointerEvent, scancode};
use tokio::{
    sync::{
        Notify,
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    },
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    Backend, CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
    WindowIdentifier,
};

#[derive(Clone, Debug, PartialEq)]
pub enum CaptureProxyEvent {
    /// input capture is now available, using the given backend
    Enabled(Backend),
    /// Input capture is no longer available. Keys that were pressed until then
    /// are still returned by [`InputCaptureProxy::take_pressed_keys`].
    Disabled,
    /// The backend could not be created or failed, with the reason.
    /// Sent after [`CaptureProxyEvent::Disabled`] if input capture was available.
    Failed(String),
    /// event from the given capture
    Capture(CaptureHandle, CaptureEvent),
}

/// Facade for an [`InputCapture`] that may not be available, e.g. because no
/// backend could be created, the user denied the request or the backend failed.
///
/// Captures can be created and destroyed at any time. They are remembered while
/// input capture is unavailable and set up as soon as it is (re-)enabled.
/// Errors disable the capture until [`InputCaptureProxy::reenable`] or
/// [`InputCaptureProxy::set_backend`] is called.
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
    SetBackend(Option<Backend>),
}

impl InputCaptureProxy {
    /// Creates a new proxy and requests input capture,
    /// once `notify_startup` is cancelled (immediately if it is `None`).
    pub fn new(
        backend: Option<Backend>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        Self::spawn(backend, notify_startup, move |backend| {
            InputCapture::new(backend, window_identifier.clone())
        })
    }

    fn spawn<F, Fut, E>(
        backend: Option<Backend>,
        notify_startup: Option<CancellationToken>,
        new_capture: F,
    ) -> Self
    where
        F: FnMut(Option<Backend>) -> Fut + 'static,
        Fut: Future<Output = Result<InputCapture, E>> + 'static,
        E: Into<InputCaptureError> + 'static,
    {
        let (request_tx, request_rx) = unbounded_channel();
        let events = Rc::new(EventQueue::default());
        let cancellation_token = CancellationToken::new();
        let task = ProxyTask {
            new_capture,
            backend,
            restart: false,
            cancellation_token: cancellation_token.clone(),
            request_rx,
            events: events.clone(),
            captures: Default::default(),
            last_request: 0,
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
                CaptureProxyEvent::Enabled(_) => self.pressed_keys.clear(),
                // pressed keys are kept, so that they can still be released
                CaptureProxyEvent::Disabled => self.active = false,
                CaptureProxyEvent::Failed(_) => {}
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

    /// request input capture again, if it is disabled
    pub fn reenable(&mut self) {
        self.request(CaptureRequest::Reenable);
    }

    /// Switch to the given backend, or choose one automatically if it is `None`.
    /// Requests input capture again, if it is disabled.
    pub fn set_backend(&mut self, backend: Option<Backend>) {
        self.request(CaptureRequest::SetBackend(backend));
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
    fn push(&self, request: u64, mut event: CaptureProxyEvent) {
        let mut events = self.events.borrow_mut();
        if events.len() < MAX_QUEUED_EVENTS || !merge_motion(&mut events, request, &mut event) {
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
    event: &mut CaptureProxyEvent,
) -> bool {
    let Some((handle, &mut dx, &mut dy)) = motion(event) else {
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
    /// backend to use, chosen automatically if `None`
    backend: Option<Backend>,
    /// the backend was changed => start again without waiting for a request
    restart: bool,
    cancellation_token: CancellationToken,
    request_rx: UnboundedReceiver<(u64, CaptureRequest)>,
    events: Rc<EventQueue>,
    captures: Vec<(CaptureHandle, Position)>,
    /// number of the last request that was handled
    last_request: u64,
}

impl<F, Fut, E> ProxyTask<F>
where
    F: FnMut(Option<Backend>) -> Fut,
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
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
                // the outer error only tells whether creating or using the backend failed
                let reason = e.source().map_or(e.to_string(), |e| e.to_string());
                self.push(CaptureProxyEvent::Failed(reason));
            }
            // wait for reenable request
            while !self.restart {
                tokio::select! {
                    request = self.next_request() => match request {
                        CaptureRequest::Reenable => break,
                        CaptureRequest::SetBackend(backend) => {
                            self.backend = backend;
                            break;
                        }
                        request => self.handle_while_disabled(request),
                    },
                    _ = cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        self.restart = false;
        let Some(capture) = self.create_capture().await else {
            return Ok(());
        };
        let mut capture = capture.map_err(Into::into)?;
        self.push(CaptureProxyEvent::Enabled(capture.backend()));
        let result = self.do_capture_session(&mut capture).await;
        // FIXME replace with async drop when stabilized
        let terminated = capture.terminate().await;
        self.push(CaptureProxyEvent::Disabled);
        result?;
        Ok(terminated?)
    }

    /// Returns `None` if the proxy is terminated or the backend is changed in the
    /// meantime, e.g. while the user is still being asked for permission.
    async fn create_capture(&mut self) -> Option<Result<InputCapture, E>> {
        let cancellation_token = self.cancellation_token.clone();
        let capture = (self.new_capture)(self.backend);
        tokio::pin!(capture);
        while !self.restart {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return None,
                request = self.next_request() => self.handle_while_disabled(request),
                capture = &mut capture => return Some(capture),
            }
        }
        None
    }

    fn handle_while_disabled(&mut self, request: CaptureRequest) {
        match request {
            CaptureRequest::Create(h, p) => self.captures.push((h, p)),
            CaptureRequest::Destroy(h) => self.captures.retain(|&(c, _)| c != h),
            CaptureRequest::Release => { /* nothing to do */ }
            CaptureRequest::Reenable => { /* already requested */ }
            CaptureRequest::SetBackend(backend) => self.change_backend(backend),
        }
    }

    fn change_backend(&mut self, backend: Option<Backend>) {
        if self.backend != backend {
            self.backend = backend;
            self.restart = true;
        }
    }

    async fn do_capture_session(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        for &(handle, pos) in &self.captures {
            capture.create(handle, pos).await?;
        }
        let cancellation_token = self.cancellation_token.clone();
        loop {
            tokio::select! {
                // hand out an event to all captures before handling a release
                biased;
                _ = cancellation_token.cancelled() => return Ok(()),
                event = capture.next() => match event {
                    Some(event) => {
                        let (handle, event) = event?;
                        self.push(CaptureProxyEvent::Capture(handle, event));
                    }
                    None => return Ok(()),
                },
                request = self.next_request() => match request {
                    CaptureRequest::Reenable => { /* already active */ }
                    CaptureRequest::Create(h, p) => {
                        self.captures.push((h, p));
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        self.captures.retain(|&(c, _)| c != h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::Release => capture.release().await?,
                    CaptureRequest::SetBackend(backend) => {
                        self.change_backend(backend);
                        if self.restart {
                            return Ok(());
                        }
                    }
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

    /// the first backend is controlled by the returned sender, later ones fail to start
    fn proxy() -> (InputCaptureProxy, Sender<BackendEvent>, Arc<Mutex<bool>>) {
        let (tx, events) = channel(1000);
        let terminated = Arc::new(Mutex::new(false));
        let mut capture = Some(InputCapture {
            capture: Box::new(TestCapture {
                events,
                terminated: terminated.clone(),
            }),
            backend: Backend::Dummy,
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        });
        let proxy = InputCaptureProxy::spawn(None, None, move |_| {
            let capture = capture.take();
            async move { capture.ok_or(CaptureCreationError::NoAvailableBackend) }
        });
        (proxy, tx, terminated)
    }

    const ENABLED: CaptureProxyEvent = CaptureProxyEvent::Enabled(Backend::Dummy);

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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
            tx.try_send(Err(CaptureError::EndOfStream)).unwrap();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Disabled);
            assert!(*terminated.lock().unwrap());
            let reason = CaptureError::EndOfStream.to_string();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Failed(reason));
            // the test backend can't be created again, which must not be fatal
            proxy.reenable();
            let reason = CaptureCreationError::NoAvailableBackend.to_string();
            assert_eq!(proxy.event().await, CaptureProxyEvent::Failed(reason));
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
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
            assert_eq!(proxy.event().await, ENABLED);
            drop(proxy);
            settle().await;
            assert!(*terminated.lock().unwrap());
        })
        .await
    }

    #[tokio::test]
    async fn changing_the_backend_restarts_the_capture() {
        local(async {
            let backend = Some(Backend::Dummy);
            let mut proxy = InputCaptureProxy::new(backend, Default::default(), None);
            proxy.create(1, Position::Left);
            let begin = CaptureProxyEvent::Capture(1, CaptureEvent::Begin);
            assert_eq!(proxy.event().await, ENABLED);
            assert_eq!(proxy.event().await, begin);

            // `None` differs from an explicit choice of the same backend
            proxy.set_backend(None);
            proxy.set_backend(backend);
            while proxy.event().await != CaptureProxyEvent::Disabled {}
            assert_eq!(proxy.event().await, ENABLED);
            // the capture is remembered
            assert_eq!(proxy.event().await, begin);

            // not a change
            proxy.set_backend(backend);
            settle().await;
            while let Ok(event) = timeout(Duration::from_millis(1), proxy.event()).await {
                assert!(matches!(event, CaptureProxyEvent::Capture(..)));
                if proxy.events.events.borrow().is_empty() {
                    break;
                }
            }
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn backend_can_be_changed_while_another_one_is_pending() {
        local(async {
            // e.g. waiting for the user to respond to a dialog
            let mut proxy = InputCaptureProxy::spawn(None, None, |backend| async move {
                if backend.is_none() {
                    std::future::pending::<()>().await;
                }
                InputCapture::new(backend, Default::default()).await
            });
            assert!(is_idle(&mut proxy).await);
            proxy.set_backend(Some(Backend::Dummy));
            let event = timeout(Duration::from_secs(1), proxy.event()).await;
            assert_eq!(event, Ok(ENABLED));
            proxy.terminate().await;
        })
        .await
    }

    #[tokio::test]
    async fn changing_the_backend_enables_a_disabled_capture() {
        local(async {
            let mut proxy = InputCaptureProxy::spawn(None, None, |backend| async move {
                match backend {
                    None => Err(CaptureCreationError::NoAvailableBackend),
                    _ => InputCapture::new(backend, Default::default()).await,
                }
            });
            let event = proxy.event().await;
            assert!(matches!(event, CaptureProxyEvent::Failed(_)));
            proxy.set_backend(Some(Backend::Dummy));
            let event = timeout(Duration::from_secs(1), proxy.event()).await;
            assert_eq!(event, Ok(ENABLED));
            proxy.terminate().await;
        })
        .await
    }
}
