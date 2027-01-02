use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    future::poll_fn,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use input_event::{Event, KeyboardEvent, PointerEvent};

pub use self::error::{EmulationCreationError, EmulationError, InputEmulationError};
pub use self::proxy::{EmulationProxyEvent, InputEmulationProxy};

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

#[cfg(wlroots)]
mod wlroots;

#[cfg(rdp)]
mod xdg_desktop_portal;

#[cfg(libei)]
mod libei;

#[cfg(any(libei, rdp))]
mod portal;

#[cfg(uinput)]
mod uinput;

#[cfg(target_os = "macos")]
mod macos;

/// fallback input emulation (logs events)
mod dummy;
mod error;
mod proxy;

/// accumulates high-resolution scroll deltas into whole steps
#[cfg(any(rdp, x11, uinput, target_os = "macos"))]
mod scroll_accumulator;

pub type EmulationHandle = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(wlroots)]
    Wlroots,
    #[cfg(libei)]
    Libei,
    #[cfg(rdp)]
    Xdp,
    #[cfg(x11)]
    X11,
    #[cfg(uinput)]
    Uinput,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots)]
            Backend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei)]
            Backend::Libei => write!(f, "libei"),
            #[cfg(rdp)]
            Backend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(uinput)]
            Backend::Uinput => write!(f, "uinput"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "macos"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputEmulation {
    emulation: Box<dyn Emulation>,
    handles: HashSet<EmulationHandle>,
    pressed: HashMap<EmulationHandle, Pressed>,
}

/// Keys and pointer buttons a peer currently holds down on this device.
///
/// Everything recorded here is released when the peer leaves, so input
/// pressed remotely cannot stay held after control returns to the peer.
#[derive(Default)]
struct Pressed {
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
}

impl Pressed {
    /// Records a key or button transition and returns whether it changes the
    /// held state, filtering duplicate presses and releases. Other events pass.
    fn record(&mut self, event: &Event) -> bool {
        let (held, code, pressed) = match *event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                (&mut self.keys, key, state != 0)
            }
            Event::Pointer(PointerEvent::Button { button, state, .. }) => {
                (&mut self.buttons, button, state != 0)
            }
            _ => return true,
        };
        if pressed {
            held.insert(code)
        } else {
            held.remove(&code)
        }
    }

    /// Release events for everything held.
    fn into_releases(self) -> impl Iterator<Item = Event> {
        let keys = self.keys.into_iter().map(|key| {
            if let Ok(key) = input_event::scancode::Linux::try_from(key) {
                log::warn!("releasing stuck key: {key:?}");
            }
            Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key,
                state: 0,
            })
        });
        let buttons = self.buttons.into_iter().map(|button| {
            log::warn!("releasing stuck button: {button:#x}");
            Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: 0,
            })
        });
        keys.chain(buttons)
    }
}

/// identifies the window that portal dialogs are attached to
#[cfg(any(libei, rdp))]
pub use ashpd::WindowIdentifierType as WindowIdentifier;

/// no portal backend available -> there is never a window to attach to
#[cfg(not(any(libei, rdp)))]
#[derive(Clone, Debug)]
pub enum WindowIdentifier {}

impl InputEmulation {
    async fn with_backend(
        backend: Backend,
        _window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    ) -> Result<InputEmulation, EmulationCreationError> {
        let emulation: Box<dyn Emulation> = match backend {
            #[cfg(wlroots)]
            Backend::Wlroots => Box::new(wlroots::WlrootsEmulation::new()?),
            #[cfg(libei)]
            Backend::Libei => Box::new(libei::LibeiEmulation::new(_window_identifier).await?),
            #[cfg(x11)]
            Backend::X11 => Box::new(x11::X11Emulation::new()?),
            #[cfg(uinput)]
            Backend::Uinput => Box::new(uinput::UinputEmulation::new()?),
            #[cfg(rdp)]
            Backend::Xdp => {
                Box::new(xdg_desktop_portal::DesktopPortalEmulation::new(_window_identifier).await?)
            }
            #[cfg(windows)]
            Backend::Windows => Box::new(windows::WindowsEmulation::new()?),
            #[cfg(target_os = "macos")]
            Backend::MacOs => Box::new(macos::MacOSEmulation::new()?),
            Backend::Dummy => Box::new(dummy::DummyEmulation::new()),
        };
        Ok(Self {
            emulation,
            handles: HashSet::new(),
            pressed: HashMap::new(),
        })
    }

    pub async fn new(
        backend: Option<Backend>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    ) -> Result<InputEmulation, EmulationCreationError> {
        if let Some(backend) = backend {
            let b = Self::with_backend(backend, window_identifier).await;
            if b.is_ok() {
                log::info!("using emulation backend: {backend}");
            }
            return b;
        }

        for backend in [
            #[cfg(wlroots)]
            Backend::Wlroots,
            #[cfg(libei)]
            Backend::Libei,
            #[cfg(rdp)]
            Backend::Xdp,
            #[cfg(x11)]
            Backend::X11,
            #[cfg(windows)]
            Backend::Windows,
            #[cfg(target_os = "macos")]
            Backend::MacOs,
            Backend::Dummy,
        ] {
            match Self::with_backend(backend, window_identifier.clone()).await {
                Ok(b) => {
                    log::info!("using emulation backend: {backend}");
                    return Ok(b);
                }
                Err(e) if e.cancelled_by_user() => return Err(e),
                Err(e) => log::warn!("{e}"),
            }
        }

        Err(EmulationCreationError::NoAvailableBackend)
    }

    /// Drive backend lifecycle events even when no input is being received.
    pub async fn dispatch(&mut self) -> Result<(), EmulationError> {
        poll_fn(|cx| self.emulation.poll_dispatch(cx)).await
    }

    pub async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        // Every handle is created before it receives input.
        let forward = self
            .pressed
            .get_mut(&handle)
            .is_some_and(|pressed| pressed.record(&event));
        if forward {
            self.emulation.consume(event, handle).await?;
        }
        Ok(())
    }

    pub async fn create(&mut self, handle: EmulationHandle) -> bool {
        if self.handles.insert(handle) {
            self.pressed.insert(handle, Pressed::default());
            self.emulation.create(handle).await;
            true
        } else {
            false
        }
    }

    pub async fn destroy(&mut self, handle: EmulationHandle) {
        let _ = self.release_pressed(handle).await;
        if self.handles.remove(&handle) {
            self.pressed.remove(&handle);
            self.emulation.destroy(handle).await
        }
    }

    pub async fn terminate(&mut self) {
        for handle in self.handles.iter().cloned().collect::<Vec<_>>() {
            self.destroy(handle).await
        }
        self.emulation.terminate().await
    }

    /// Releases every key and pointer button the peer still holds down.
    async fn release_pressed(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        if let Some(pressed) = self.pressed.get_mut(&handle) {
            for event in std::mem::take(pressed).into_releases() {
                self.emulation.consume(event, handle).await?;
            }
        }

        let event = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        self.emulation.consume(event, handle).await?;
        Ok(())
    }

    pub fn has_pressed_keys(&self, handle: EmulationHandle) -> bool {
        self.pressed
            .get(&handle)
            .is_some_and(|p| !p.keys.is_empty())
    }
}

#[async_trait]
trait Emulation: Send {
    fn poll_dispatch(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), EmulationError>> {
        Poll::Pending
    }

    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError>;
    async fn create(&mut self, handle: EmulationHandle);
    async fn destroy(&mut self, handle: EmulationHandle);
    async fn terminate(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::BTN_LEFT;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Event>>>);

    #[async_trait]
    impl Emulation for Recorder {
        async fn consume(
            &mut self,
            event: Event,
            _: EmulationHandle,
        ) -> Result<(), EmulationError> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
        async fn create(&mut self, _: EmulationHandle) {}
        async fn destroy(&mut self, _: EmulationHandle) {}
        async fn terminate(&mut self) {}
    }

    fn button(state: u32) -> Event {
        Event::Pointer(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state,
        })
    }

    fn emulation() -> (InputEmulation, Arc<Mutex<Vec<Event>>>) {
        let recorder = Recorder::default();
        let events = recorder.0.clone();
        let emulation = InputEmulation {
            emulation: Box::new(recorder),
            handles: HashSet::new(),
            pressed: HashMap::new(),
        };
        (emulation, events)
    }

    fn buttons(events: &Mutex<Vec<Event>>) -> Vec<Event> {
        events
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|e| matches!(e, Event::Pointer(PointerEvent::Button { .. })))
            .collect()
    }

    #[tokio::test]
    async fn held_button_is_released_when_the_peer_leaves() {
        let (mut emulation, events) = emulation();
        emulation.create(0).await;
        emulation.consume(button(1), 0).await.unwrap();
        emulation.destroy(0).await;
        assert_eq!(buttons(&events), [button(1), button(0)]);
    }

    #[tokio::test]
    async fn released_button_is_not_released_again() {
        let (mut emulation, events) = emulation();
        emulation.create(0).await;
        emulation.consume(button(1), 0).await.unwrap();
        emulation.consume(button(0), 0).await.unwrap();
        emulation.consume(button(0), 0).await.unwrap();
        emulation.destroy(0).await;
        assert_eq!(buttons(&events), [button(1), button(0)]);
    }
}
