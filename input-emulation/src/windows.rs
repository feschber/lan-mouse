use super::error::{EmulationError, WindowsEmulationCreationError};
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
    scancode,
};

use async_trait::async_trait;
use std::ops::BitOrAssign;
use std::time::Duration;
use tokio::task::AbortHandle;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_0, KEYEVENTF_EXTENDEDKEY, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

use super::{Emulation, EmulationHandle};

const DEFAULT_REPEAT_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_REPEAT_INTERVAL: Duration = Duration::from_millis(32);

// X11-style modifier bits used by `KeyboardEvent::Modifiers` (see input-capture).
const MOD_SHIFT: u32 = 1 << 0;
const MOD_CTRL: u32 = 1 << 2;
// Mod1 is Alt. Mod5 is ISO_Level3_Shift (AltGr), which is also how Alt is
// reported on some xkb keymaps (e.g. COSMIC, see #450). Treat both as Alt so
// a held Alt key is not released by a Modifiers event carrying only Mod5.
const MOD_ALT: u32 = (1 << 3) | (1 << 7);
const MOD_META: u32 = 1 << 6;

// Linux evdev keycodes of the modifier keys: (mask, left, right).
const MODIFIER_KEYS: [(u32, u32, u32); 4] = [
    (MOD_SHIFT, 42, 54),  // KeyLeftShift, KeyRightShift
    (MOD_CTRL, 29, 97),   // KeyLeftCtrl, KeyRightCtrl
    (MOD_ALT, 56, 100),   // KeyLeftAlt, KeyRightAlt
    (MOD_META, 125, 126), // KeyLeftMeta, KeyRightMeta
];

fn modifier_mask(key: u32) -> Option<u32> {
    MODIFIER_KEYS
        .iter()
        .find(|(_, l, r)| *l == key || *r == key)
        .map(|(m, _, _)| *m)
}

pub(crate) struct WindowsEmulation {
    repeat_task: Option<AbortHandle>,
    /// modifier keys currently held down on this machine, as Linux keycodes
    held_modifiers: Vec<u32>,
}

impl WindowsEmulation {
    pub(crate) fn new() -> Result<Self, WindowsEmulationCreationError> {
        Ok(Self {
            repeat_task: None,
            held_modifiers: Vec::new(),
        })
    }

    fn track_modifier_key(&mut self, key: u32, state: u8) {
        if modifier_mask(key).is_none() {
            return;
        }
        self.held_modifiers.retain(|k| *k != key);
        if state != 0 {
            self.held_modifiers.push(key);
        }
    }

    /// Bring the held modifier keys in line with the modifier state sent by
    /// the peer. Some senders (e.g. a macOS "Hyper key" that posts one
    /// FlagsChanged event carrying Cmd+Opt+Ctrl) only report part of the
    /// chord as key events, so synthesize the missing presses / releases.
    fn sync_modifiers(&mut self, depressed: u32) {
        for (mask, left, right) in MODIFIER_KEYS {
            let wanted = depressed & mask != 0;
            let held: Vec<u32> = self
                .held_modifiers
                .iter()
                .copied()
                .filter(|k| *k == left || *k == right)
                .collect();
            if wanted && held.is_empty() {
                key_event(left, 1);
                self.held_modifiers.push(left);
            } else if !wanted && !held.is_empty() {
                for k in held {
                    key_event(k, 0);
                    self.held_modifiers.retain(|h| *h != k);
                }
            }
        }
    }
}

#[async_trait]
impl Emulation for WindowsEmulation {
    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    rel_mouse(dx as i32, dy as i32);
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => mouse_button(button, state),
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => scroll(axis, value as i32),
                PointerEvent::AxisDiscrete120 { axis, value } => scroll(axis, value),
            },
            Event::Keyboard(keyboard_event) => match keyboard_event {
                KeyboardEvent::Key {
                    time: _,
                    key,
                    state,
                } => {
                    if modifier_mask(key).is_some() {
                        // modifiers never auto-repeat; don't cancel the repeat
                        // of a regular key that is still held
                        self.track_modifier_key(key, state);
                    } else {
                        match state {
                            // pressed
                            0 => self.kill_repeat_task(),
                            1 => self.spawn_repeat_task(key).await,
                            _ => {}
                        }
                    }
                    key_event(key, state)
                }
                KeyboardEvent::Modifiers { depressed, .. } => self.sync_modifiers(depressed),
            },
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _handle: EmulationHandle) {}

    async fn destroy(&mut self, _handle: EmulationHandle) {}

    async fn terminate(&mut self) {}
}

impl WindowsEmulation {
    async fn spawn_repeat_task(&mut self, key: u32) {
        // there can only be one repeating key and it's
        // always the last to be pressed
        self.kill_repeat_task();
        let repeat_task = tokio::task::spawn_local(async move {
            tokio::time::sleep(DEFAULT_REPEAT_DELAY).await;
            loop {
                key_event(key, 1);
                tokio::time::sleep(DEFAULT_REPEAT_INTERVAL).await;
            }
        });
        self.repeat_task = Some(repeat_task.abort_handle());
    }
    fn kill_repeat_task(&mut self) {
        if let Some(task) = self.repeat_task.take() {
            task.abort();
        }
    }
}

/// Follows the desktop that receives input, like Barrier does: the UAC
/// prompt and the sign-in / lock screen live on a separate "Winlogon"
/// desktop, and SendInput only reaches the desktop the calling thread is
/// attached to. Switching needs a SYSTEM process (the Lan Mouse service).
mod desktop {
    use std::{cell::RefCell, time::Instant};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW,
        HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };

    thread_local! {
        static CURRENT: RefCell<Option<(HDESK, String, Instant)>> = const { RefCell::new(None) };
    }

    fn name_of(desk: HDESK) -> String {
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        // SAFETY: valid desktop handle and buffer
        let ok = unsafe {
            GetUserObjectInformationW(
                windows::Win32::Foundation::HANDLE(desk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * 2) as u32,
                Some(&mut needed),
            )
        };
        if ok.is_err() {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// Attach this thread to the input desktop if it changed. With
    /// `force`, check now; otherwise at most once a second.
    pub(super) fn follow(force: bool) {
        CURRENT.with(|cur| {
            let mut cur = cur.borrow_mut();
            if !force {
                if let Some((_, _, checked)) = cur.as_ref() {
                    if checked.elapsed().as_millis() < 1000 {
                        return;
                    }
                }
            }
            // GENERIC_ALL
            let access = DESKTOP_ACCESS_FLAGS(0x1000_0000);
            // SAFETY: plain Win32 call; the handle is closed below or kept
            let Ok(input) = (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) })
            else {
                if let Some(c) = cur.as_mut() {
                    c.2 = Instant::now();
                }
                return;
            };
            let name = name_of(input);
            if cur.as_ref().is_some_and(|(_, n, _)| *n == name) {
                // SAFETY: we own this handle and don't need it
                unsafe {
                    let _ = CloseDesktop(input);
                }
                cur.as_mut().unwrap().2 = Instant::now();
                return;
            }
            // SAFETY: valid handle; fails if this thread owns windows/hooks
            match unsafe { SetThreadDesktop(input) } {
                Ok(()) => {
                    log::info!("input now goes to the \"{name}\" desktop");
                    if let Some((old, _, _)) = cur.replace((input, name, Instant::now())) {
                        // SAFETY: previous handle, no longer used by this thread
                        unsafe {
                            let _ = CloseDesktop(old);
                        }
                    }
                }
                Err(e) => {
                    log::debug!("can't switch to the \"{name}\" desktop: {e}");
                    // SAFETY: our handle
                    unsafe {
                        let _ = CloseDesktop(input);
                    }
                    if let Some(c) = cur.as_mut() {
                        c.2 = Instant::now();
                    }
                }
            }
        });
    }
}

fn send_input_safe(input: INPUT) {
    desktop::follow(false);
    for attempt in 0..3 {
        /* retval = number of successfully submitted events */
        // SAFETY: one valid INPUT
        if unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) } > 0 {
            return;
        }
        // Rejected: usually the input desktop changed (UAC prompt, sign-in
        // screen) or an elevated window has focus. Follow the desktop and
        // retry, but never spin forever: that would freeze Lan Mouse.
        if attempt == 0 {
            desktop::follow(true);
        }
    }
    log::debug!(
        "input rejected by Windows: {}",
        windows::core::Error::from_win32()
    );
}

fn send_mouse_input(mi: MOUSEINPUT) {
    send_input_safe(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    });
}

fn send_keyboard_input(ki: KEYBDINPUT) {
    send_input_safe(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    });
}
fn rel_mouse(dx: i32, dy: i32) {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: MOUSEEVENTF_MOVE,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi);
}

fn mouse_button(button: u32, state: u32) {
    let dw_flags = match state {
        0 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTUP,
            BTN_RIGHT => MOUSEEVENTF_RIGHTUP,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEUP,
            BTN_BACK => MOUSEEVENTF_XUP,
            BTN_FORWARD => MOUSEEVENTF_XUP,
            _ => return,
        },
        1 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTDOWN,
            BTN_RIGHT => MOUSEEVENTF_RIGHTDOWN,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEDOWN,
            BTN_BACK => MOUSEEVENTF_XDOWN,
            BTN_FORWARD => MOUSEEVENTF_XDOWN,
            _ => return,
        },
        _ => return,
    };
    let mouse_data = match button {
        BTN_BACK => XBUTTON1 as u32,
        BTN_FORWARD => XBUTTON2 as u32,
        _ => 0,
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0, // no movement
        mouseData: mouse_data,
        dwFlags: dw_flags,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi);
}

fn scroll(axis: u8, value: i32) {
    // WHEEL is positive up but HWHEEL positive right, like lan-mouse's horizontal axis
    let (event_type, value) = match axis {
        0 => (MOUSEEVENTF_WHEEL, value.saturating_neg()),
        1 => (MOUSEEVENTF_HWHEEL, value),
        _ => return,
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: value as u32,
        dwFlags: event_type,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi);
}

fn key_event(key: u32, state: u8) {
    let scancode = match linux_keycode_to_windows_scancode(key) {
        Some(code) => code,
        None => return,
    };
    let extended = scancode > 0xff;
    let scancode = scancode & 0xff;
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags.bitor_assign(KEYEVENTF_EXTENDEDKEY);
    }
    if state == 0 {
        flags.bitor_assign(KEYEVENTF_KEYUP);
    }
    let ki = KEYBDINPUT {
        wVk: Default::default(),
        wScan: scancode,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    send_keyboard_input(ki);
}

fn linux_keycode_to_windows_scancode(linux_keycode: u32) -> Option<u16> {
    let linux_scancode = match scancode::Linux::try_from(linux_keycode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("unknown keycode: {linux_keycode}");
            return None;
        }
    };
    log::trace!("linux code: {linux_scancode:?}");
    let windows_scancode = match scancode::Windows::try_from(linux_scancode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("failed to translate linux code into windows scancode: {linux_scancode:?}");
            return None;
        }
    };
    log::trace!("windows code: {windows_scancode:?}");
    Some(windows_scancode as u16)
}
