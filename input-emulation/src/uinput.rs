//! Input emulation through uinput: a kernel keyboard and a kernel pointer per
//! client, which the compositor sees as real hardware. Unlike the virtual
//! keyboard protocols, its key bindings (workspace switching, closing windows)
//! then run for the keys a client sends.
//!
//! The devices are named after the client's handle, so the compositor can be
//! configured per client. They are kept when a client leaves: the kernel does not
//! replay events to readers that open a device later, so recreating them on every
//! entry would lose input until the compositor has picked them up.
//!
//! Needs write access to `/dev/uinput` (see the udev rule in the README). Chosen
//! explicitly (`--emulation-backend uinput`), never by default.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;

use async_trait::async_trait;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode};

use input_event::{Event, KeyboardEvent, PointerEvent};

use super::error::{EmulationError, UinputEmulationCreationError};
use super::scroll_accumulator::Scroll120Accumulator;
use super::{Emulation, EmulationHandle};

/// The highest key code the keyboard offers (`KEY_MICMUTE` is 0xf8; the range
/// past it holds the multimedia keys some keyboards send).
const MAX_KEY: u16 = 0x2ff;
/// Hi-res wheel units per notch (the kernel's convention).
const NOTCH: i32 = 120;
/// Wayland's continuous axis units per notch, as libinput reports a wheel click.
const AXIS_PER_NOTCH: f64 = 15.0;

/// The devices made for one client.
struct Devices {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    /// Sub-pixel motion not yet sent.
    rest: (f64, f64),
    /// Hi-res scroll not yet worth a whole notch.
    notches: Scroll120Accumulator,
}

pub(crate) struct UinputEmulation {
    devices: HashMap<EmulationHandle, Devices>,
}

impl UinputEmulation {
    pub(crate) fn new() -> Result<Self, UinputEmulationCreationError> {
        // Fail at creation, not at the first event, if there is no access.
        VirtualDevice::builder().map_err(UinputEmulationCreationError::Open)?;
        Ok(Self {
            devices: HashMap::new(),
        })
    }

    /// The devices of a client, created if it does not have any yet.
    fn devices(&mut self, handle: EmulationHandle) -> io::Result<&mut Devices> {
        Ok(match self.devices.entry(handle) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(make_devices(handle)?),
        })
    }
}

/// Whether `code` is a `BTN_*` rather than a `KEY_*` code. A keyboard must not
/// offer these: older udev versions take it for a joystick, whose events every
/// program of the logged-in user may read.
fn is_button(code: u16) -> bool {
    matches!(
        code,
        0x100..=0x15f // BTN_MISC up to KEY_OK
            | 0x220..=0x223 // BTN_DPAD_*
            | 0x2c0..=0x2e7 // BTN_TRIGGER_HAPPY*
    )
}

fn make_devices(handle: EmulationHandle) -> io::Result<Devices> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in 1..=MAX_KEY {
        if !is_button(code) {
            keys.insert(KeyCode::new(code));
        }
    }
    let keyboard = VirtualDevice::builder()?
        .name(&format!("lan-mouse keyboard {handle:016x}"))
        .with_keys(&keys)?
        .build()?;

    let mut buttons = AttributeSet::<KeyCode>::new();
    for b in [
        KeyCode::BTN_LEFT,
        KeyCode::BTN_RIGHT,
        KeyCode::BTN_MIDDLE,
        KeyCode::BTN_SIDE,
        KeyCode::BTN_EXTRA,
        KeyCode::BTN_FORWARD,
        KeyCode::BTN_BACK,
        KeyCode::BTN_TASK,
    ] {
        buttons.insert(b);
    }
    let mut axes = AttributeSet::<RelativeAxisCode>::new();
    for a in [
        RelativeAxisCode::REL_X,
        RelativeAxisCode::REL_Y,
        RelativeAxisCode::REL_WHEEL,
        RelativeAxisCode::REL_HWHEEL,
        RelativeAxisCode::REL_WHEEL_HI_RES,
        RelativeAxisCode::REL_HWHEEL_HI_RES,
    ] {
        axes.insert(a);
    }
    let pointer = VirtualDevice::builder()?
        .name(&format!("lan-mouse pointer {handle:016x}"))
        .with_keys(&buttons)?
        .with_relative_axes(&axes)?
        .build()?;
    Ok(Devices {
        keyboard,
        pointer,
        rest: (0.0, 0.0),
        notches: Scroll120Accumulator::default(),
    })
}

/// The evdev events for one lan-mouse event, and which device takes them (true:
/// the pointer). `None`: nothing to send (modifiers: the kernel device's own key
/// state is the modifiers' truth).
pub(crate) fn translate(
    event: Event,
    rest: &mut (f64, f64),
    notches: &mut Scroll120Accumulator,
) -> Option<(bool, Vec<InputEvent>)> {
    let rel = |code: RelativeAxisCode, v: i32| InputEvent::new(EventType::RELATIVE.0, code.0, v);
    match event {
        Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
            let (x, y) = (dx + rest.0, dy + rest.1);
            let (ix, iy) = (x.trunc(), y.trunc());
            *rest = (x - ix, y - iy);
            let mut out = Vec::new();
            if ix != 0.0 {
                out.push(rel(RelativeAxisCode::REL_X, ix as i32));
            }
            if iy != 0.0 {
                out.push(rel(RelativeAxisCode::REL_Y, iy as i32));
            }
            (!out.is_empty()).then_some((true, out))
        }
        Event::Pointer(PointerEvent::Button { button, state, .. }) => {
            let value = i32::from(state != 0);
            Some((
                true,
                vec![InputEvent::new(EventType::KEY.0, button as u16, value)],
            ))
        }
        Event::Pointer(PointerEvent::Axis { axis, value, .. }) => {
            let hi_res = (value / AXIS_PER_NOTCH * f64::from(NOTCH)).round() as i32;
            Some((true, scroll(axis, hi_res, notches)))
        }
        Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value }) => {
            Some((true, scroll(axis, value, notches)))
        }
        Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => Some((
            false,
            vec![InputEvent::new(
                EventType::KEY.0,
                key as u16,
                i32::from(state != 0),
            )],
        )),
        Event::Keyboard(KeyboardEvent::Modifiers { .. }) => None,
    }
}

/// A scroll of `hi_res` units (120 a notch; Wayland's direction: positive is
/// down or right) on `axis` (0 vertical, 1 horizontal): the hi-res event, and a
/// whole notch each time the rest reaches one. evdev's vertical wheel counts up.
fn scroll(axis: u8, hi_res: i32, notches: &mut Scroll120Accumulator) -> Vec<InputEvent> {
    let rel = |code: RelativeAxisCode, v: i32| InputEvent::new(EventType::RELATIVE.0, code.0, v);
    let vertical = axis == 0;
    let v = if vertical { -hi_res } else { hi_res };
    let (hi, notch) = if vertical {
        (
            RelativeAxisCode::REL_WHEEL_HI_RES,
            RelativeAxisCode::REL_WHEEL,
        )
    } else {
        (
            RelativeAxisCode::REL_HWHEEL_HI_RES,
            RelativeAxisCode::REL_HWHEEL,
        )
    };
    let mut out = vec![rel(hi, v)];
    let whole = notches.accumulate(axis, v);
    if whole != 0 {
        out.push(rel(notch, whole));
    }
    out
}

#[async_trait]
impl Emulation for UinputEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        let d = self.devices(handle)?;
        if let Some((pointer, events)) = translate(event, &mut d.rest, &mut d.notches) {
            let device = if pointer {
                &mut d.pointer
            } else {
                &mut d.keyboard
            };
            device.emit(&events)?;
        }
        Ok(())
    }

    async fn create(&mut self, handle: EmulationHandle) {
        // `consume` tries again and reports the error.
        if let Err(e) = self.devices(handle) {
            log::error!("uinput: could not create the devices for client {handle:016x}: {e}");
        }
    }

    async fn destroy(&mut self, handle: EmulationHandle) {
        // The devices stay for the next entry, see the module documentation.
        if let Some(d) = self.devices.get_mut(&handle) {
            d.rest = (0.0, 0.0);
            d.notches = Scroll120Accumulator::default();
        }
    }

    async fn terminate(&mut self) {
        // Dropping a VirtualDevice destroys it in the kernel.
        self.devices.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(events: &[InputEvent]) -> Vec<(u16, u16, i32)> {
        events
            .iter()
            .map(|e| (e.event_type().0, e.code(), e.value()))
            .collect()
    }

    const REL: u16 = EventType::RELATIVE.0;
    const KEY: u16 = EventType::KEY.0;

    #[test]
    fn keyboard_has_keys_but_no_buttons() {
        for key in [
            KeyCode::KEY_ESC,
            KeyCode::KEY_MICMUTE,
            KeyCode::KEY_OK,
            KeyCode::KEY_ALS_TOGGLE,
        ] {
            assert!(!is_button(key.0), "{key:?}");
        }
        for button in [
            KeyCode::BTN_0,
            KeyCode::BTN_LEFT,
            KeyCode::BTN_TRIGGER,
            KeyCode::BTN_SOUTH,
            KeyCode::BTN_DPAD_UP,
            KeyCode::BTN_DPAD_RIGHT,
            KeyCode::BTN_TRIGGER_HAPPY1,
            KeyCode::BTN_TRIGGER_HAPPY40,
        ] {
            assert!(is_button(button.0), "{button:?}");
        }
    }

    #[test]
    fn keys_go_to_the_keyboard_as_they_are() {
        let (mut r, mut n) = ((0.0, 0.0), Scroll120Accumulator::default());
        let ev = Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 125,
            state: 1,
        });
        let (pointer, out) = translate(ev, &mut r, &mut n).unwrap();
        assert!(!pointer);
        assert_eq!(codes(&out), [(KEY, 125, 1)]);
        let mods = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 64,
            latched: 0,
            locked: 0,
            group: 0,
        });
        assert!(translate(mods, &mut r, &mut n).is_none());
    }

    #[test]
    fn motion_keeps_its_fractions() {
        let (mut r, mut n) = ((0.0, 0.0), Scroll120Accumulator::default());
        let m = |dx, dy| Event::Pointer(PointerEvent::Motion { time: 0, dx, dy });
        assert!(translate(m(0.6, 0.0), &mut r, &mut n).is_none());
        let (_, out) = translate(m(0.6, -2.5), &mut r, &mut n).unwrap();
        assert_eq!(codes(&out), [(REL, 0, 1), (REL, 1, -2)]);
        assert!((r.0 - 0.2).abs() < 1e-9 && (r.1 + 0.5).abs() < 1e-9);
    }

    #[test]
    fn buttons_and_wheels() {
        let (mut r, mut n) = ((0.0, 0.0), Scroll120Accumulator::default());
        let b = Event::Pointer(PointerEvent::Button {
            time: 0,
            button: 0x110,
            state: 1,
        });
        assert_eq!(
            codes(&translate(b, &mut r, &mut n).unwrap().1),
            [(KEY, 0x110, 1)]
        );
        // One notch down: hi-res -120 and a whole notch -1 (evdev counts up).
        let down = Event::Pointer(PointerEvent::AxisDiscrete120 {
            axis: 0,
            value: 120,
        });
        assert_eq!(
            codes(&translate(down, &mut r, &mut n).unwrap().1),
            [(REL, 0x0b, -120), (REL, 0x08, -1)]
        );
        // Half a notch right twice: the second makes a whole one.
        let half = Event::Pointer(PointerEvent::AxisDiscrete120 { axis: 1, value: 60 });
        assert_eq!(
            codes(&translate(half, &mut r, &mut n).unwrap().1),
            [(REL, 0x0c, 60)]
        );
        assert_eq!(
            codes(&translate(half, &mut r, &mut n).unwrap().1),
            [(REL, 0x0c, 60), (REL, 0x06, 1)]
        );
        // Reversing discards the rest: a notch back counts immediately.
        let v = |value| Event::Pointer(PointerEvent::AxisDiscrete120 { axis: 0, value });
        assert_eq!(
            codes(&translate(v(100), &mut r, &mut n).unwrap().1),
            [(REL, 0x0b, -100)]
        );
        assert_eq!(
            codes(&translate(v(-120), &mut r, &mut n).unwrap().1),
            [(REL, 0x0b, 120), (REL, 0x08, 1)]
        );
        // A touchpad's continuous scroll: 15 units a notch.
        let smooth = Event::Pointer(PointerEvent::Axis {
            time: 0,
            axis: 0,
            value: 15.0,
        });
        assert_eq!(
            codes(&translate(smooth, &mut r, &mut n).unwrap().1),
            [(REL, 0x0b, -120), (REL, 0x08, -1)]
        );
    }
}
