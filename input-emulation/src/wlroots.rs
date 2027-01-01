use crate::error::EmulationError;

use super::{Emulation, error::WlrootsEmulationCreationError};
use async_trait::async_trait;
use bitflags::bitflags;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use wayland_client::WEnum;
use wayland_client::backend::WaylandError;

use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_keyboard::{self, KeymapFormat, WlKeyboard};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as VpManager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Vp,
};

use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as VkManager,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as Vk,
};

use wayland_client::{
    Connection, Dispatch, DispatchError, EventQueue, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat},
};

use input_event::{Event, KeyboardEvent, PointerEvent, scancode};

use super::EmulationHandle;
use super::error::WaylandBindError;

/// Used until the seat has a keymap, i.e. until a keyboard is connected.
/// The compositor resolves the includes.
const FALLBACK_KEYMAP: &str = r#"xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_types { include "complete" };
    xkb_compat { include "complete" };
    xkb_symbols { include "pc+us+inet(evdev)" };
};
"#;

/// The keymap of the seat, passed on to the virtual keyboards.
struct Keymap {
    format: u32,
    fd: File,
    size: u32,
    /// to tell whether a new keymap is different
    content: Vec<u8>,
}

impl Keymap {
    fn new(format: u32, fd: OwnedFd, size: u32) -> io::Result<Self> {
        let fd = File::from(fd);
        let mut content = vec![0; size as usize];
        // the file offset may be shared with other clients
        fd.read_exact_at(&mut content, 0)?;
        Ok(Self {
            format,
            fd,
            size,
            content,
        })
    }

    fn fallback() -> io::Result<Self> {
        let mut content = FALLBACK_KEYMAP.as_bytes().to_vec();
        content.push(0);
        let fd = rustix::fs::memfd_create("lan-mouse-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
        File::from(fd.try_clone()?).write_all(&content)?;
        Self::new(KeymapFormat::XkbV1.into(), fd, content.len() as u32)
    }

    fn apply(&self, keyboard: &Vk) {
        keyboard.keymap(self.format, self.fd.as_fd(), self.size);
    }
}

/// how long to wait for the compositor to handle all requests on termination
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

struct State {
    keymap: Option<Keymap>,
    /// where the compositor announces the keymap of the seat
    keyboard: Option<WlKeyboard>,
    input_for_client: HashMap<EmulationHandle, VirtualInput>,
    seat: wl_seat::WlSeat,
    qh: QueueHandle<Self>,
    vpm: VpManager,
    vkm: VkManager,
}

// App State, implements Dispatch event handlers
pub(crate) struct WlrootsEmulation {
    last_flush_failed: bool,
    state: Arc<Mutex<State>>,
    conn: Connection,
    event_task: JoinHandle<()>,
}

impl Drop for WlrootsEmulation {
    fn drop(&mut self) {
        self.event_task.abort();
    }
}

/// Handles events from the compositor, in particular changes of the keymap.
///
/// The events have to be read even if they are of no interest: every keymap comes
/// with an fd, which otherwise stays in flight until the user's limit is reached
/// and sending fds fails with ETOOMANYREFS.
async fn handle_events(
    mut queue: EventQueue<State>,
    conn: Connection,
    state: Arc<Mutex<State>>,
) -> Result<(), DispatchError> {
    let fd = conn
        .as_fd()
        .try_clone_to_owned()
        .map_err(WaylandError::Io)?;
    let fd = AsyncFd::new(fd).map_err(WaylandError::Io)?;
    loop {
        queue.dispatch_pending(&mut lock(&state))?;
        match conn.flush() {
            // sent with the next flush
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            r => r?,
        }
        let mut ready = fd.readable().await.map_err(WaylandError::Io)?;
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready()
                }
                r => {
                    r?;
                }
            }
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("lock")
}

impl WlrootsEmulation {
    pub(crate) fn new() -> Result<Self, WlrootsEmulationCreationError> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();

        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 7..=8, ())
            .map_err(|e| WaylandBindError::new(e, "wl_seat 7..=8"))?;

        let vpm: VpManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| WaylandBindError::new(e, "wlr-virtual-pointer-unstable-v1"))?;
        let vkm: VkManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| WaylandBindError::new(e, "virtual-keyboard-unstable-v1"))?;

        let input_for_client: HashMap<EmulationHandle, VirtualInput> = HashMap::new();

        let mut state = State {
            keymap: None,
            keyboard: None,
            input_for_client,
            seat,
            vpm,
            vkm,
            qh,
        };
        // receive the capabilities of the seat, then the keymap of its keyboard
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        // there is none without a keyboard, but the protocol requires one
        if state.keymap.is_none() {
            log::info!("the seat has no keyboard, using a US layout until one is connected");
            state.keymap = Some(Keymap::fallback()?);
        }
        let state = Arc::new(Mutex::new(state));
        let events = handle_events(queue, conn.clone(), state.clone());
        let event_task = tokio::spawn(async move {
            // the connection is unusable, so emulating input fails as well
            if let Err(e) = events.await {
                log::error!("wayland connection failed: {e}");
            }
        });
        Ok(WlrootsEmulation {
            last_flush_failed: false,
            state,
            conn,
            event_task,
        })
    }

    /// waits until the compositor has handled all previous requests
    async fn sync(&self) -> Result<(), WaylandError> {
        let done = Arc::new(Notify::new());
        let qh = lock(&self.state).qh.clone();
        self.conn.display().sync(&qh, done.clone());
        loop {
            match self.conn.flush() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(10)).await
                }
                r => break r?,
            }
        }
        // dispatched by `handle_events`
        done.notified().await;
        Ok(())
    }
}

impl State {
    fn add_client(&mut self, client: EmulationHandle) {
        let pointer: Vp = self.vpm.create_virtual_pointer(None, &self.qh, ());

        let keyboard: Vk = self.vkm.create_virtual_keyboard(&self.seat, &self.qh, ());

        // required by the protocol before any key event, this is the seat's own keymap
        self.keymap.as_ref().expect("no keymap").apply(&keyboard);

        let vinput = VirtualInput {
            pointer,
            keyboard,
            modifiers: Arc::new(Mutex::new(XMods::empty())),
        };

        self.input_for_client.insert(client, vinput);
    }

    fn destroy_client(&mut self, handle: EmulationHandle) {
        if let Some(input) = self.input_for_client.remove(&handle) {
            input.pointer.destroy();
            input.keyboard.destroy();
        }
    }

    fn update_keymap(&mut self, keymap: Keymap) {
        if let Some(current) = &self.keymap {
            // also announced when the active keyboard changes, e.g. to a virtual one
            if current.content == keymap.content {
                return;
            }
            log::debug!("keymap changed");
        }
        for input in self.input_for_client.values() {
            input.set_keymap(&keymap);
        }
        self.keymap = Some(keymap);
    }
}

#[async_trait]
impl Emulation for WlrootsEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        let state = lock(&self.state);
        if let Some(virtual_input) = state.input_for_client.get(&handle) {
            if self.last_flush_failed {
                match self.conn.flush() {
                    Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                        /*
                         * outgoing buffer is full - sending more events
                         * will overwhelm the output buffer and leave the
                         * wayland connection in a broken state
                         */
                        log::warn!("can't keep up, discarding event: ({handle}) - {event:?}");
                        return Ok(());
                    }
                    _ => {}
                }
            }
            virtual_input
                .consume_event(event)
                .unwrap_or_else(|_| panic!("failed to convert event: {event:?}"));
            match self.conn.flush() {
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.last_flush_failed = true;
                    log::warn!("can't keep up, discarding event: ({handle}) - {event:?}");
                }
                Ok(()) => self.last_flush_failed = false,
                Err(e) => Err(e)?,
            }
        }
        Ok(())
    }

    async fn create(&mut self, handle: EmulationHandle) {
        lock(&self.state).add_client(handle);
        if let Err(e) = self.conn.flush() {
            log::error!("{e}");
        }
    }
    async fn destroy(&mut self, handle: EmulationHandle) {
        lock(&self.state).destroy_client(handle);
        if let Err(e) = self.conn.flush() {
            log::error!("{e}");
        }
    }
    async fn terminate(&mut self) {
        // The compositor may drop requests that it has not read yet when the
        // connection is closed. Buttons would then stay pressed.
        match timeout(SYNC_TIMEOUT, self.sync()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("could not release all input: {e}"),
            Err(_) => log::warn!("the compositor does not respond, input may not be released"),
        }
    }
}

struct VirtualInput {
    pointer: Vp,
    keyboard: Vk,
    modifiers: Arc<Mutex<XMods>>,
}

impl VirtualInput {
    fn set_keymap(&self, keymap: &Keymap) {
        keymap.apply(&self.keyboard);
        // a new keymap may reset the modifiers
        if let Ok(mods) = self.modifiers.lock() {
            if !mods.is_empty() {
                self.keyboard
                    .modifiers(mods.mask_pressed().bits(), 0, mods.mask_locks().bits(), 0);
            }
        }
    }

    fn consume_event(&self, event: Event) -> Result<(), ()> {
        // the peer's timestamps use its own clock and unit (libei sends microseconds,
        // windows and macos send 0); clients compare them to detect double clicks
        let now: u32 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32;

        match event {
            Event::Pointer(e) => {
                match e {
                    PointerEvent::Motion { dx, dy, .. } => self.pointer.motion(now, dx, dy),
                    PointerEvent::Button { button, state, .. } => {
                        let state: ButtonState = state.try_into()?;
                        self.pointer.button(now, button, state);
                    }
                    PointerEvent::Axis { axis, value, .. } => {
                        let axis: Axis = (axis as u32).try_into()?;
                        self.pointer.axis(now, axis, value);
                        self.pointer.axis_source(AxisSource::Continuous);
                        self.pointer.frame();
                    }
                    PointerEvent::AxisDiscrete120 { axis, value } => {
                        let axis: Axis = (axis as u32).try_into()?;
                        self.pointer
                            .axis_discrete(now, axis, value as f64 / 8., value / 120);
                        self.pointer.axis_source(AxisSource::Wheel);
                        self.pointer.frame();
                    }
                }
                self.pointer.frame();
            }
            Event::Keyboard(e) => match e {
                KeyboardEvent::Key { key, state, .. } => {
                    self.keyboard.key(now, key, state as u32);
                    if let Ok(mut mods) = self.modifiers.lock() {
                        if mods.update_by_key_event(key, state) {
                            log::trace!("Key triggers modifier change: {mods:?}");
                            self.keyboard.modifiers(
                                mods.mask_pressed().bits(),
                                0,
                                mods.mask_locks().bits(),
                                0,
                            );
                        }
                    }
                }
                KeyboardEvent::Modifiers {
                    depressed: mods_depressed,
                    latched: mods_latched,
                    locked: mods_locked,
                    group,
                } => {
                    // Synchronize internal modifier state, assuming server is authoritative
                    if let Ok(mut mods) = self.modifiers.lock() {
                        mods.update_by_mods_event(e);
                    }
                    self.keyboard
                        .modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            },
        }
        Ok(())
    }
}

delegate_noop!(State: Vp);
delegate_noop!(State: Vk);
delegate_noop!(State: VpManager);
delegate_noop!(State: VkManager);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut State,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<WlCallback, Arc<Notify>> for State {
    fn event(
        _: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        done: &Arc<Notify>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            done.notify_one();
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: <WlKeyboard as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            // the seat (temporarily) has no keymap, keep the last one
            if format != WEnum::Value(KeymapFormat::XkbV1) {
                return;
            }
            match Keymap::new(format.into(), fd, size) {
                Ok(keymap) => state.update_keymap(keymap),
                Err(e) => log::warn!("could not read keymap: {e}"),
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: <WlSeat as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        qhandle: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            // sent again whenever a device is added or removed
            if !capabilities.contains(wl_seat::Capability::Keyboard) {
                if let Some(keyboard) = state.keyboard.take() {
                    keyboard.release();
                }
            } else if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qhandle, ()));
            }
        }
    }
}

// From X11/X.h
bitflags! {
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
    struct XMods: u32 {
        const ShiftMask = (1<<0);
        const LockMask = (1<<1);
        const ControlMask = (1<<2);
        const Mod1Mask = (1<<3);
        const Mod2Mask = (1<<4);
        const Mod3Mask = (1<<5);
        const Mod4Mask = (1<<6);
        const Mod5Mask = (1<<7);
    }
}

impl XMods {
    fn update_by_mods_event(&mut self, evt: KeyboardEvent) {
        if let KeyboardEvent::Modifiers {
            depressed, locked, ..
        } = evt
        {
            *self = XMods::from_bits_truncate(depressed) | XMods::from_bits_truncate(locked);
        }
    }

    fn update_by_key_event(&mut self, key: u32, state: u8) -> bool {
        if let Ok(key) = scancode::Linux::try_from(key) {
            log::trace!("Attempting to process modifier from: {key:#?}");
            let pressed_mask = match key {
                scancode::Linux::KeyLeftShift | scancode::Linux::KeyRightShift => XMods::ShiftMask,
                scancode::Linux::KeyLeftCtrl | scancode::Linux::KeyRightCtrl => XMods::ControlMask,
                scancode::Linux::KeyLeftAlt | scancode::Linux::KeyRightAlt => XMods::Mod1Mask,
                scancode::Linux::KeyLeftMeta | scancode::Linux::KeyRightMeta => XMods::Mod4Mask,
                _ => XMods::empty(),
            };

            let locked_mask = match key {
                scancode::Linux::KeyCapsLock => XMods::LockMask,
                scancode::Linux::KeyNumLock => XMods::Mod2Mask,
                scancode::Linux::KeyScrollLock => XMods::Mod3Mask,
                _ => XMods::empty(),
            };

            // unchanged
            if pressed_mask.is_empty() && locked_mask.is_empty() {
                log::trace!("{key:#?} is not a modifier key");
                return false;
            }
            match state {
                1 => self.insert(pressed_mask),
                _ => {
                    self.remove(pressed_mask);
                    self.toggle(locked_mask);
                }
            }
            true
        } else {
            false
        }
    }

    fn mask_locks(&self) -> XMods {
        *self & (XMods::LockMask | XMods::Mod2Mask | XMods::Mod3Mask)
    }

    fn mask_pressed(&self) -> XMods {
        *self & (XMods::ShiftMask | XMods::ControlMask | XMods::Mod1Mask | XMods::Mod4Mask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_keymap_is_readable_and_terminated() {
        let keymap = Keymap::fallback().unwrap();
        assert_eq!(keymap.fd.metadata().unwrap().len(), keymap.size as u64);
        assert_eq!(
            keymap.content.strip_suffix(b"\0"),
            Some(FALLBACK_KEYMAP.as_bytes())
        );
    }
}
