use keycode::{KeyMap, KeyState, KeyboardState};
use std::{
    ffi::OsString,
    io::{self, Write},
    process::{Child, Command, Stdio},
};
pub(super) struct Keyboard {
    child: Child,
    state: KeyboardState,
}
impl Keyboard {
    pub(super) fn start(helper: OsString) -> io::Result<Self> {
        let child = Command::new(helper)
            .arg("--hid-keyboard-stdin")
            .stdin(Stdio::piped())
            .spawn()?;
        Ok(Self {
            child,
            state: KeyboardState::new(Some(6)),
        })
    }
    pub(super) fn update(&mut self, key: KeyMap, state: u8) -> io::Result<()> {
        let state = match state {
            0 => KeyState::Released,
            1 => KeyState::Pressed,
            _ => return Ok(()),
        };
        self.state.update_key(key, state);
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(self.state.usb_input_report())
    }
}
impl Drop for Keyboard {
    fn drop(&mut self) {
        if let Some(mut pipe) = self.child.stdin.take() {
            let _ = pipe.write_all(&[0; 8]);
        }
        let _ = self.child.wait();
    }
}
