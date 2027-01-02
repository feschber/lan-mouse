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
    GetKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MAPVK_VSC_TO_VK_EX, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_ADD, VK_APPS, VK_BROWSER_BACK,
    VK_BROWSER_FAVORITES, VK_BROWSER_FORWARD, VK_BROWSER_HOME, VK_BROWSER_REFRESH,
    VK_BROWSER_SEARCH, VK_BROWSER_STOP, VK_CLEAR, VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN,
    VK_END, VK_HOME, VK_INSERT, VK_LAUNCH_APP1, VK_LAUNCH_APP2, VK_LAUNCH_MAIL, VK_LEFT, VK_LWIN,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_MULTIPLY,
    VK_NEXT, VK_NUMLOCK, VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_NUMPAD5,
    VK_NUMPAD6, VK_NUMPAD7, VK_NUMPAD8, VK_NUMPAD9, VK_PAUSE, VK_PRIOR, VK_RETURN, VK_RIGHT,
    VK_RWIN, VK_SLEEP, VK_SNAPSHOT, VK_SUBTRACT, VK_UP, VK_VOLUME_DOWN, VK_VOLUME_MUTE,
    VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, XBUTTON1, XBUTTON2,
};

use super::{Emulation, EmulationHandle};

const DEFAULT_REPEAT_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_REPEAT_INTERVAL: Duration = Duration::from_millis(32);

pub(crate) struct WindowsEmulation {
    repeat_task: Option<AbortHandle>,
    /// sub-pixel remainder of relative motion not yet injected
    motion_remainder: (f64, f64),
}

impl WindowsEmulation {
    pub(crate) fn new() -> Result<Self, WindowsEmulationCreationError> {
        Ok(Self {
            repeat_task: None,
            motion_remainder: (0.0, 0.0),
        })
    }
}

#[async_trait]
impl Emulation for WindowsEmulation {
    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    // SendInput takes whole pixels; casting used to truncate
                    // every event, losing fractional motion from senders that
                    // report it (macOS, libinput). Carry the remainder instead.
                    let (rx, ry) = &mut self.motion_remainder;
                    *rx += dx;
                    *ry += dy;
                    let (ix, iy) = (rx.trunc(), ry.trunc());
                    *rx -= ix;
                    *ry -= iy;
                    if ix != 0.0 || iy != 0.0 {
                        rel_mouse(ix as i32, iy as i32);
                    }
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
                    match state {
                        // pressed
                        0 => self.kill_repeat_task(),
                        1 => self.spawn_repeat_task(key).await,
                        _ => {}
                    }
                    key_event(key, state)
                }
                KeyboardEvent::Modifiers { .. } => {}
            },
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _handle: EmulationHandle) {}

    async fn destroy(&mut self, _handle: EmulationHandle) {
        self.motion_remainder = (0.0, 0.0);
    }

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

fn send_input_safe(input: INPUT) {
    unsafe {
        loop {
            /* retval = number of successfully submitted events */
            if SendInput(&[input], std::mem::size_of::<INPUT>() as i32) > 0 {
                break;
            }
        }
    }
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

fn foreground_keyboard_layout() -> HKL {
    unsafe {
        let hwnd = GetForegroundWindow();
        let tid = if !hwnd.0.is_null() {
            GetWindowThreadProcessId(hwnd, None)
        } else {
            0
        };
        GetKeyboardLayout(tid)
    }
}

fn is_numlock_on() -> bool {
    unsafe { (GetKeyState(VK_NUMLOCK.0 as i32) & 1) != 0 }
}

fn explicit_virtual_key(
    win_sc: scancode::Windows,
    numlock_on: impl FnOnce() -> bool,
) -> Option<VIRTUAL_KEY> {
    let vk = match win_sc {
        scancode::Windows::KeyPause => VK_PAUSE,
        scancode::Windows::KeyPrintScreen => VK_SNAPSHOT,
        scancode::Windows::KeyLeftGUI => VK_LWIN,
        scancode::Windows::KeyRightGUI => VK_RWIN,
        scancode::Windows::KeyApplication => VK_APPS,
        scancode::Windows::SystemSleep => VK_SLEEP,
        scancode::Windows::KeypadEnter => VK_RETURN,
        scancode::Windows::KeypadSlash => VK_DIVIDE,
        scancode::Windows::KeypadStar => VK_MULTIPLY,
        scancode::Windows::KeypadDash => VK_SUBTRACT,
        scancode::Windows::KeypadPlus => VK_ADD,
        scancode::Windows::Keypad0Insert => {
            if numlock_on() {
                VK_NUMPAD0
            } else {
                VK_INSERT
            }
        }
        scancode::Windows::Keypad1End => {
            if numlock_on() {
                VK_NUMPAD1
            } else {
                VK_END
            }
        }
        scancode::Windows::Keypad2DownArrow => {
            if numlock_on() {
                VK_NUMPAD2
            } else {
                VK_DOWN
            }
        }
        scancode::Windows::Keypad3PageDn => {
            if numlock_on() {
                VK_NUMPAD3
            } else {
                VK_NEXT
            }
        }
        scancode::Windows::Keypad4LeftArrow => {
            if numlock_on() {
                VK_NUMPAD4
            } else {
                VK_LEFT
            }
        }
        scancode::Windows::Keypad5 => {
            if numlock_on() {
                VK_NUMPAD5
            } else {
                VK_CLEAR
            }
        }
        scancode::Windows::Keypad6RightArrow => {
            if numlock_on() {
                VK_NUMPAD6
            } else {
                VK_RIGHT
            }
        }
        scancode::Windows::Keypad7Home => {
            if numlock_on() {
                VK_NUMPAD7
            } else {
                VK_HOME
            }
        }
        scancode::Windows::Keypad8UpArrow => {
            if numlock_on() {
                VK_NUMPAD8
            } else {
                VK_UP
            }
        }
        scancode::Windows::Keypad9PageUp => {
            if numlock_on() {
                VK_NUMPAD9
            } else {
                VK_PRIOR
            }
        }
        scancode::Windows::KeypadDot => {
            if numlock_on() {
                VK_DECIMAL
            } else {
                VK_DELETE
            }
        }
        scancode::Windows::KeyScanNextTrack => VK_MEDIA_NEXT_TRACK,
        scancode::Windows::KeyScanPreviousTrack => VK_MEDIA_PREV_TRACK,
        scancode::Windows::KeyStop => VK_MEDIA_STOP,
        scancode::Windows::KeyPlayPause => VK_MEDIA_PLAY_PAUSE,
        scancode::Windows::KeyMute => VK_VOLUME_MUTE,
        scancode::Windows::KeyVolumeUp => VK_VOLUME_UP,
        scancode::Windows::KeyVolumeDown => VK_VOLUME_DOWN,
        scancode::Windows::ALEmailReader => VK_LAUNCH_MAIL,
        scancode::Windows::ALCalculator => VK_LAUNCH_APP2,
        scancode::Windows::ALLocalMachineBrowser => VK_LAUNCH_APP1,
        scancode::Windows::ACSearch => VK_BROWSER_SEARCH,
        scancode::Windows::ACHome => VK_BROWSER_HOME,
        scancode::Windows::ACBack => VK_BROWSER_BACK,
        scancode::Windows::ACForward => VK_BROWSER_FORWARD,
        scancode::Windows::ACStop => VK_BROWSER_STOP,
        scancode::Windows::ACRefresh => VK_BROWSER_REFRESH,
        scancode::Windows::ACBookmarks => VK_BROWSER_FAVORITES,
        _ => return None,
    };
    Some(vk)
}

fn build_keybd_input(
    win_sc: scancode::Windows,
    state: u8,
    hkl: impl FnOnce() -> HKL,
    numlock_on: impl FnOnce() -> bool,
) -> KEYBDINPUT {
    let raw_code = win_sc as u32;
    let extended = (raw_code & 0xffff_ff00) == 0xe000;
    let scan_byte = (raw_code & 0xff) as u16;

    // Resolve the virtual key code via the foreground window's layout so Windows
    // routes the keystroke through the active IME instead of bypassing it with
    // KEYEVENTF_SCANCODE.
    let vk = explicit_virtual_key(win_sc, numlock_on).or_else(|| {
        let mapped = unsafe { MapVirtualKeyExW(raw_code & 0xffff, MAPVK_VSC_TO_VK_EX, Some(hkl())) };
        if mapped != 0 {
            Some(VIRTUAL_KEY(mapped as u16))
        } else {
            None
        }
    });

    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags.bitor_assign(KEYEVENTF_EXTENDEDKEY);
    }
    if state == 0 {
        flags.bitor_assign(KEYEVENTF_KEYUP);
    }

    if let Some(w_vk) = vk {
        KEYBDINPUT {
            wVk: w_vk,
            wScan: scan_byte,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        }
    } else {
        flags.bitor_assign(KEYEVENTF_SCANCODE);
        KEYBDINPUT {
            wVk: Default::default(),
            wScan: scan_byte,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        }
    }
}

fn key_event(key: u32, state: u8) {
    let Some(win_sc) = linux_keycode_to_windows_scancode(key) else {
        return;
    };
    let ki = build_keybd_input(win_sc, state, foreground_keyboard_layout, is_numlock_on);
    send_keyboard_input(ki);
}

fn linux_keycode_to_windows_scancode(linux_keycode: u32) -> Option<scancode::Windows> {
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
    Some(windows_scancode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LSHIFT, VK_RMENU, VK_RSHIFT};

    fn current_thread_hkl() -> HKL {
        unsafe { GetKeyboardLayout(0) }
    }

    #[test]
    fn letter_key_resolves_vk_without_scancode_flag() {
        let ki = build_keybd_input(scancode::Windows::KeyA, 1, current_thread_hkl, || true);
        assert_ne!(ki.wVk.0, 0);
        assert_eq!(ki.wScan, scancode::Windows::KeyA as u16);
        assert_eq!(ki.dwFlags & KEYEVENTF_SCANCODE, KEYBD_EVENT_FLAGS(0));
        assert_eq!(ki.dwFlags & KEYEVENTF_EXTENDEDKEY, KEYBD_EVENT_FLAGS(0));
        assert_eq!(ki.dwFlags & KEYEVENTF_KEYUP, KEYBD_EVENT_FLAGS(0));
    }

    #[test]
    fn right_alt_preserves_rmenu_and_extended_flag() {
        let ki = build_keybd_input(
            scancode::Windows::KeyRightAlt,
            1,
            current_thread_hkl,
            || true,
        );
        assert_eq!(ki.wVk, VK_RMENU);
        assert_eq!(ki.dwFlags & KEYEVENTF_EXTENDEDKEY, KEYEVENTF_EXTENDEDKEY);
        assert_eq!(ki.dwFlags & KEYEVENTF_SCANCODE, KEYBD_EVENT_FLAGS(0));
    }

    #[test]
    fn left_and_right_shift_are_distinguished() {
        let left = build_keybd_input(
            scancode::Windows::KeyLeftShift,
            1,
            current_thread_hkl,
            || true,
        );
        let right = build_keybd_input(
            scancode::Windows::KeyRightShift,
            0,
            current_thread_hkl,
            || true,
        );
        assert_eq!(left.wVk, VK_LSHIFT);
        assert_eq!(right.wVk, VK_RSHIFT);
        assert_eq!(right.dwFlags & KEYEVENTF_KEYUP, KEYEVENTF_KEYUP);
    }

    #[test]
    fn pause_is_not_marked_as_e0_extended() {
        let ki = build_keybd_input(scancode::Windows::KeyPause, 1, current_thread_hkl, || true);
        assert_eq!(ki.wVk, VK_PAUSE);
        assert_eq!(ki.dwFlags & KEYEVENTF_EXTENDEDKEY, KEYBD_EVENT_FLAGS(0));
    }

    #[test]
    fn keypad_respects_numlock_state_and_enter_extended_flag() {
        let with_numlock = build_keybd_input(
            scancode::Windows::Keypad0Insert,
            1,
            current_thread_hkl,
            || true,
        );
        let without_numlock = build_keybd_input(
            scancode::Windows::Keypad0Insert,
            1,
            current_thread_hkl,
            || false,
        );
        let kp_enter = build_keybd_input(
            scancode::Windows::KeypadEnter,
            1,
            current_thread_hkl,
            || true,
        );
        assert_eq!(with_numlock.wVk, VK_NUMPAD0);
        assert_eq!(without_numlock.wVk, VK_INSERT);
        assert_eq!(kp_enter.wVk, VK_RETURN);
        assert_eq!(
            kp_enter.dwFlags & KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_EXTENDEDKEY
        );
    }
}
