use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    sync::{Arc, Mutex},
    task::{Poll, ready},
};

use async_trait::async_trait;
use futures::StreamExt;
use futures_core::Stream;

use input_event::{Event, KeyboardEvent, scancode};

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};
pub use proxy::{CaptureProxyEvent, InputCaptureProxy};

pub mod error;
mod proxy;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// input event coming from capture handle
    Input(Event),
    /// The capture ended without being released, e.g. because the compositor
    /// did not lock the pointer. Pressed keys may still have to be released.
    End,
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
            CaptureEvent::End => write!(f, "end capture"),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputCapture {
    /// capture backend
    capture: Box<dyn Capture>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from position to ids
    position_map: HashMap<Position, Vec<CaptureHandle>>,
    /// map from id to position
    id_map: HashMap<CaptureHandle, Position>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureEvent)>,
    /// currently active capture (if any)
    active: Option<Position>,
}

/// identifies the window that portal dialogs are attached to
#[cfg(libei)]
pub use ashpd::WindowIdentifierType as WindowIdentifier;

/// no portal backend available -> there is never a window to attach to
#[cfg(not(libei))]
#[derive(Clone, Debug)]
pub enum WindowIdentifier {}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(&mut self, id: CaptureHandle, pos: Position) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));

        self.id_map.insert(id, pos);

        if let Some(v) = self.position_map.get_mut(&pos) {
            v.push(id);
            Ok(())
        } else {
            self.position_map.insert(pos, vec![id]);
            self.capture.create(pos).await
        }
    }

    pub fn active_pos(&self) -> Option<Position> {
        self.active
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");

        log::debug!("destroying capture {id} @ {pos}");
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);
        self.pending.retain(|&(i, _)| i != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.capture.destroy(pos).await?;
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.active.take();
        self.pressed_keys.clear();
        self.pending.clear();
        self.capture.release().await
    }

    /// Release mouse and move the local pointer inward from `pos` when `inset` is set.
    pub async fn release_with_inset(
        &mut self,
        inset: Option<Position>,
    ) -> Result<(), CaptureError> {
        self.release().await?;
        if let Some(pos) = inset {
            if let Err(e) = self.capture.inset_pointer(pos) {
                log::warn!("could not move pointer away from {pos} barrier: {e}");
            }
        }
        Ok(())
    }

    /// Start capturing at `pos` as if the pointer had moved onto the
    /// screen edge at that position. Used by frontends to enter a
    /// client from a key binding or IPC request instead of moving the
    /// mouse across the barrier.
    ///
    /// Ignored while a capture is already active. The event stream
    /// produces the same [`CaptureEvent::Begin`] a physical edge
    /// crossing would, so downstream handling (enter hooks, release
    /// bind, protocol `Enter`) is unchanged.
    pub async fn activate(&mut self, pos: Position) -> Result<(), CaptureError> {
        if self.active.is_some() {
            return Ok(());
        }
        if !self.position_map.contains_key(&pos) {
            return Err(CaptureError::NoCaptureAtPosition(pos));
        }
        self.capture.activate(pos)
    }

    /// Whether the active capture backend supports [`InputCapture::activate`].
    pub fn can_activate(&self) -> bool {
        self.capture.can_activate()
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(
        backend: Option<Backend>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    ) -> Result<Self, CaptureCreationError> {
        let capture = create(backend, window_identifier).await?;
        Ok(Self {
            active: None,
            capture,
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
        })
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(e) = self.pending.pop_front() {
            return Poll::Ready(Some(Ok(e)));
        }

        loop {
            // ready
            let event = ready!(self.capture.poll_next_unpin(cx));

            // stream closed
            let event = match event {
                Some(e) => e,
                None => return Poll::Ready(None),
            };

            // error occurred
            let (pos, event) = match event {
                Ok(e) => e,
                Err(e) => return Poll::Ready(Some(Err(e))),
            };

            match event {
                // note active capture
                CaptureEvent::Begin => self.active = Some(pos),
                // backends may still have queued events when the capture is released
                CaptureEvent::Input(_) | CaptureEvent::End if self.active.is_none() => continue,
                // handle key presses
                CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) => {
                    self.update_pressed_keys(key, state)
                }
                CaptureEvent::Input(_) => {}
                CaptureEvent::End => self.active = None,
            }

            // every capture at this position receives the event
            let this = &mut *self;
            let ids = this.position_map.get(&pos).into_iter().flatten();
            this.pending.extend(ids.map(|&id| (id, event)));
            if let Some(e) = this.pending.pop_front() {
                return Poll::Ready(Some(Ok(e)));
            }
        }
    }
}

#[async_trait]
trait Capture: Stream<Item = Result<(Position, CaptureEvent), CaptureError>> + Unpin {
    /// create a new client with the given id
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    /// start capturing at `pos` without a pointer crossing.
    ///
    /// Backends that can only observe the pointer (libei, for example,
    /// delivers no input while no capture is active) leave the default
    /// implementation in place and report [`CaptureError::ActivateUnsupported`].
    fn activate(&mut self, _pos: Position) -> Result<(), CaptureError> {
        Err(CaptureError::ActivateUnsupported)
    }

    /// whether [`Capture::activate`] is supported by this backend
    fn can_activate(&self) -> bool {
        false
    }

    /// move the local pointer inward from `pos` after releasing an
    /// IPC-activated capture so it does not stay parked on the barrier.
    fn inset_pointer(&mut self, _pos: Position) -> Result<(), CaptureError> {
        Ok(())
    }

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;
}

async fn create_backend(
    backend: Backend,
    _window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
) -> Result<Box<dyn Capture>, CaptureCreationError> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(Box::new(
            libei::LibeiInputCapture::new(_window_identifier).await?,
        )),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(Box::new(layer_shell::LayerShellInputCapture::new()?)),
        #[cfg(x11)]
        Backend::X11 => Ok(Box::new(x11::X11InputCapture::new()?)),
        #[cfg(windows)]
        Backend::Windows => Ok(Box::new(windows::WindowsInputCapture::new())),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(Box::new(macos::MacOSInputCapture::new().await?)),
        Backend::Dummy => Ok(Box::new(dummy::DummyInputCapture::new())),
    }
}

async fn create(
    backend: Option<Backend>,
    window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
) -> Result<Box<dyn Capture>, CaptureCreationError> {
    if let Some(backend) = backend {
        let b = create_backend(backend, window_identifier).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
    ] {
        match create_backend(backend, window_identifier.clone()).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::Pin, task::Context, time::Duration};
    use tokio::{
        sync::mpsc,
        task::{LocalSet, spawn_local},
        time::timeout,
    };

    struct TestCapture(mpsc::Receiver<(Position, CaptureEvent)>);

    impl Stream for TestCapture {
        type Item = Result<(Position, CaptureEvent), CaptureError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx).map(|e| e.map(Ok))
        }
    }

    #[async_trait]
    impl Capture for TestCapture {
        async fn create(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn destroy(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn terminate(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn event_without_capture_does_not_stall_the_stream() {
        let (tx, rx) = mpsc::channel(10);
        let mut capture = InputCapture {
            capture: Box::new(TestCapture(rx)),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        };
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Right).await.unwrap();
        capture.destroy(1).await.unwrap();

        // still queued by the backend when the capture was destroyed
        tx.send((Position::Left, CaptureEvent::Begin))
            .await
            .unwrap();
        let test = async {
            // in its own task, so that only the stream can wake it
            let next = spawn_local(async move { capture.next().await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send((Position::Right, CaptureEvent::Begin))
                .await
                .unwrap();
            let event = timeout(Duration::from_secs(1), next).await;
            let event = event.expect("stalled").unwrap().unwrap().unwrap();
            assert_eq!(event, (2, CaptureEvent::Begin));
        };
        LocalSet::new().run_until(test).await;
    }

    #[tokio::test]
    async fn only_input_after_a_release_is_ignored() {
        let (tx, rx) = mpsc::channel(10);
        let mut capture = InputCapture {
            capture: Box::new(TestCapture(rx)),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        };
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Top).await.unwrap();
        let key = |state| {
            CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: scancode::Linux::KeyA as u32,
                state,
            }))
        };

        // macOS may report a second position in a corner, but keep the first one
        for event in [
            (Position::Left, CaptureEvent::Begin),
            (Position::Top, CaptureEvent::Begin),
            (Position::Left, key(1)),
        ] {
            tx.send(event).await.unwrap();
        }
        for expected in [
            (1, CaptureEvent::Begin),
            (2, CaptureEvent::Begin),
            (1, key(1)),
        ] {
            let event = timeout(Duration::from_secs(1), capture.next()).await;
            assert_eq!(event.expect("ignored").unwrap().unwrap(), expected);
        }
        assert!(capture.keys_pressed(&[scancode::Linux::KeyA]));

        capture.release().await.unwrap();
        tx.send((Position::Left, key(0))).await.unwrap();
        tx.send((Position::Left, CaptureEvent::Begin))
            .await
            .unwrap();
        let event = timeout(Duration::from_secs(1), capture.next()).await;
        let expected = (1, CaptureEvent::Begin);
        assert_eq!(event.expect("stalled").unwrap().unwrap(), expected);
    }

    #[tokio::test]
    async fn activate_checks_position_backend_support_and_active_state() {
        let (tx, rx) = mpsc::channel(10);
        let mut capture = InputCapture {
            capture: Box::new(TestCapture(rx)),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        };
        capture.create(1, Position::Left).await.unwrap();

        assert!(!capture.can_activate());
        assert!(matches!(
            capture.activate(Position::Right).await,
            Err(CaptureError::NoCaptureAtPosition(Position::Right))
        ));
        assert!(matches!(
            capture.activate(Position::Left).await,
            Err(CaptureError::ActivateUnsupported)
        ));

        tx.send((Position::Left, CaptureEvent::Begin))
            .await
            .unwrap();
        let event = timeout(Duration::from_secs(1), capture.next()).await;
        assert_eq!(
            event.expect("stalled").unwrap().unwrap(),
            (1, CaptureEvent::Begin)
        );
        assert!(capture.active_pos().is_some());
        assert!(capture.activate(Position::Right).await.is_ok());
        assert!(capture.activate(Position::Left).await.is_ok());
    }
}
