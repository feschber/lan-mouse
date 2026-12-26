use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    fs::{File, OpenOptions},
    io,
    mem::{size_of, zeroed},
    os::fd::AsRawFd,
};

use async_trait::async_trait;
use input_event::{Event, KeyboardEvent, PointerEvent};
use libc::{Ioctl, KEY_MAX, c_int, c_ulong, input_event as RawEvent, input_id, uinput_setup};

use super::{
    Emulation, EmulationHandle,
    error::{EmulationError, UinputEmulationCreationError},
};

// Linux UAPI (<linux/input.h>, <linux/input-event-codes.h>, <linux/uinput.h>).
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0x00;
const BUS_VIRTUAL: u16 = 0x06;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const BTN_LEFT: u16 = 0x110;
const BTN_TASK: u16 = 0x117;
const POINTER_AXES: [u16; 6] = [
    REL_X,
    REL_Y,
    REL_WHEEL,
    REL_WHEEL_HI_RES,
    REL_HWHEEL,
    REL_HWHEEL_HI_RES,
];

const UINPUT_IOCTL_BASE: u32 = b'U' as u32;
const UI_DEV_CREATE: Ioctl = libc::_IO(UINPUT_IOCTL_BASE, 1);
const UI_DEV_DESTROY: Ioctl = libc::_IO(UINPUT_IOCTL_BASE, 2);
const UI_DEV_SETUP: Ioctl = libc::_IOW::<uinput_setup>(UINPUT_IOCTL_BASE, 3);
const UI_SET_EVBIT: Ioctl = libc::_IOW::<c_int>(UINPUT_IOCTL_BASE, 100);
const UI_SET_KEYBIT: Ioctl = libc::_IOW::<c_int>(UINPUT_IOCTL_BASE, 101);
const UI_SET_RELBIT: Ioctl = libc::_IOW::<c_int>(UINPUT_IOCTL_BASE, 102);

const UNITS_PER_NOTCH: i64 = 120;
// The wlroots backend represents one notch as 15 Wayland axis units (120 / 8).
const HI_RES_PER_AXIS_UNIT: f64 = 8.0;

fn keyboard_key(code: u16) -> bool {
    // Keep the BTN_* blocks off the keyboard, including gamepad and tablet buttons.
    (1..=KEY_MAX).contains(&code) && !matches!(code, 0x100..=0x15f | 0x220..=0x227 | 0x2c0..=0x2e7)
}

fn event(type_: u16, code: u16, value: i32) -> RawEvent {
    // SAFETY: input_event contains only integer fields. With zero timestamps the
    // kernel timestamps the event. libc supplies the target's input-event layout.
    let mut event: RawEvent = unsafe { zeroed() };
    event.type_ = type_;
    event.code = code;
    event.value = value;
    event
}

fn sync() -> RawEvent {
    event(EV_SYN, SYN_REPORT, 0)
}

fn open_uinput() -> Result<File, UinputEmulationCreationError> {
    OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .map_err(UinputEmulationCreationError::Open)
}

fn retry_ioctl(call: impl Fn() -> c_int) -> io::Result<()> {
    loop {
        if call() >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

struct VirtualDevice {
    file: File,
    name: String,
}

impl VirtualDevice {
    fn new(
        name: String,
        keys: impl IntoIterator<Item = u16>,
        axes: &[u16],
    ) -> Result<Self, UinputEmulationCreationError> {
        let file = open_uinput()?;
        Self::setup(&file, &name, keys, axes).map_err(|source| {
            UinputEmulationCreationError::Setup {
                name: name.clone(),
                source,
            }
        })?;
        Ok(Self { file, name })
    }

    fn setup(
        file: &File,
        name: &str,
        keys: impl IntoIterator<Item = u16>,
        axes: &[u16],
    ) -> io::Result<()> {
        let fd = file.as_raw_fd();
        let set_bit = |request, code| {
            // SAFETY: These UI_SET_*BIT requests take the bit number by value.
            retry_ioctl(|| unsafe { libc::ioctl(fd, request, c_ulong::from(code)) })
        };
        set_bit(UI_SET_EVBIT, EV_SYN)?;
        set_bit(UI_SET_EVBIT, EV_KEY)?;
        for key in keys {
            set_bit(UI_SET_KEYBIT, key)?;
        }
        if !axes.is_empty() {
            set_bit(UI_SET_EVBIT, EV_REL)?;
            for &axis in axes {
                set_bit(UI_SET_RELBIT, axis)?;
            }
        }

        let mut setup = uinput_setup {
            id: input_id {
                bustype: BUS_VIRTUAL,
                vendor: 0,
                product: 0,
                version: 1,
            },
            name: [0; libc::UINPUT_MAX_NAME_SIZE],
            ff_effects_max: 0,
        };
        for (slot, byte) in setup.name.iter_mut().zip(name.bytes()) {
            *slot = byte as libc::c_char;
        }
        // SAFETY: UI_DEV_SETUP reads a uinput_setup through this pointer.
        retry_ioctl(|| unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup as *const uinput_setup) })?;
        // SAFETY: UI_DEV_CREATE takes no argument.
        retry_ioctl(|| unsafe { libc::ioctl(fd, UI_DEV_CREATE) })
    }

    fn write_frame(&self, mut frame: &[RawEvent]) -> io::Result<()> {
        // uinput injects events synchronously. Use a blocking fd and retry only
        // at event boundaries, since the kernel accepts complete records.
        while !frame.is_empty() {
            // SAFETY: The slice contains complete C ABI input_event records.
            let written = unsafe {
                libc::write(
                    self.file.as_raw_fd(),
                    frame.as_ptr().cast(),
                    std::mem::size_of_val(frame),
                )
            };
            match written {
                ..0 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                0 => return Err(io::ErrorKind::WriteZero.into()),
                _ => {
                    let written = written as usize;
                    if !written.is_multiple_of(size_of::<RawEvent>()) {
                        return Err(io::Error::other("uinput returned a partial input_event"));
                    }
                    frame = frame
                        .get(written / size_of::<RawEvent>()..)
                        .ok_or_else(|| {
                            io::Error::other("uinput reported more bytes than were written")
                        })?;
                }
            }
        }
        Ok(())
    }

    fn emit_relative(&self, first: RawEvent, second: RawEvent) -> io::Result<()> {
        match (first.value, second.value) {
            (0, 0) => Ok(()),
            (_, 0) => self.write_frame(&[first, sync()]),
            (0, _) => self.write_frame(&[second, sync()]),
            _ => self.write_frame(&[first, second, sync()]),
        }
    }
}

impl Drop for VirtualDevice {
    fn drop(&mut self) {
        if let Err(error) = self.write_frame(&[sync()]) {
            log::warn!(
                "uinput: could not sync {} before destroy: {error}",
                self.name
            );
        }
        // SAFETY: UI_DEV_DESTROY takes no argument.
        if let Err(error) =
            retry_ioctl(|| unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) })
        {
            log::warn!("uinput: could not destroy {}: {error}", self.name);
        }
    }
}

#[derive(Default)]
struct FractionalDelta {
    remainder: f64,
    rounding_error: f64,
}

impl FractionalDelta {
    fn step(&mut self, delta: f64) -> i32 {
        if !delta.is_finite() {
            return 0;
        }
        // Compensate for rounding in repeated additions such as ten 0.1 deltas.
        let adjusted = delta - self.rounding_error;
        let total = self.remainder + adjusted;
        self.rounding_error = (total - self.remainder) - adjusted;
        self.remainder = total.fract();
        total as i32
    }
}

struct Wheel {
    high_res_code: u16,
    legacy_code: u16,
    direction: f64,
    fraction: FractionalDelta,
    notch_remainder: i64,
}

impl Wheel {
    fn axes() -> [Self; 2] {
        // Wayland counts down and right as positive. Evdev counts up and right.
        [
            Self::new(REL_WHEEL_HI_RES, REL_WHEEL, -1.0),
            Self::new(REL_HWHEEL_HI_RES, REL_HWHEEL, 1.0),
        ]
    }

    fn new(high_res_code: u16, legacy_code: u16, direction: f64) -> Self {
        Self {
            high_res_code,
            legacy_code,
            direction,
            fraction: FractionalDelta::default(),
            notch_remainder: 0,
        }
    }

    fn continuous(&mut self, delta: f64) -> (RawEvent, RawEvent) {
        let delta = self
            .fraction
            .step(delta * HI_RES_PER_AXIS_UNIT * self.direction);
        self.events(delta)
    }

    fn discrete(&mut self, delta: i32) -> (RawEvent, RawEvent) {
        self.events((f64::from(delta) * self.direction) as i32)
    }

    fn events(&mut self, delta: i32) -> (RawEvent, RawEvent) {
        // Unlike Scroll120Accumulator, keep signed remainders on reversal so
        // legacy notches stay in sync with the high-resolution wheel stream.
        let total = self.notch_remainder + i64::from(delta);
        self.notch_remainder = total % UNITS_PER_NOTCH;
        (
            event(EV_REL, self.high_res_code, delta),
            event(EV_REL, self.legacy_code, (total / UNITS_PER_NOTCH) as i32),
        )
    }
}

// InputEmulation normally sends releases before destroy. Track kernel writes
// separately so teardown can retry if a frame failed or teardown stopped early.
#[derive(Default)]
struct PressedButtons(BTreeSet<u16>);

impl PressedButtons {
    fn emit(
        &mut self,
        button: u32,
        pressed: bool,
        write: impl FnOnce(&[RawEvent]) -> io::Result<()>,
    ) -> io::Result<()> {
        let Ok(code) = u16::try_from(button) else {
            return Ok(());
        };
        if !(BTN_LEFT..=BTN_TASK).contains(&code) {
            return Ok(());
        }
        // Keep a failed press or release in the set in case the key reached the
        // kernel but its SYN_REPORT did not.
        if pressed {
            self.0.insert(code);
        }
        write(&[event(EV_KEY, code, i32::from(pressed)), sync()])?;
        if !pressed {
            self.0.remove(&code);
        }
        Ok(())
    }

    fn release_frame(&self) -> Vec<RawEvent> {
        self.0
            .iter()
            .map(|&code| event(EV_KEY, code, 0))
            .chain(std::iter::once(sync()))
            .collect()
    }
}

struct PeerDevices {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    buttons: PressedButtons,
    x: FractionalDelta,
    y: FractionalDelta,
    wheels: [Wheel; 2],
}

impl PeerDevices {
    fn new(handle: EmulationHandle) -> Result<Self, UinputEmulationCreationError> {
        Ok(Self {
            keyboard: VirtualDevice::new(
                format!("Lan Mouse keyboard {handle}"),
                (1..=KEY_MAX).filter(|&code| keyboard_key(code)),
                &[],
            )?,
            pointer: VirtualDevice::new(
                format!("Lan Mouse pointer {handle}"),
                BTN_LEFT..=BTN_TASK,
                &POINTER_AXES,
            )?,
            buttons: PressedButtons::default(),
            x: FractionalDelta::default(),
            y: FractionalDelta::default(),
            wheels: Wheel::axes(),
        })
    }

    fn consume(&mut self, input: Event) -> io::Result<()> {
        match input {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                if let Some(code) = u16::try_from(key).ok().filter(|&code| keyboard_key(code)) {
                    self.keyboard
                        .write_frame(&[event(EV_KEY, code, i32::from(state != 0)), sync()])?;
                }
            }
            Event::Keyboard(KeyboardEvent::Modifiers { .. }) => {
                // The compositor derives modifiers from the keyboard's key events.
            }
            Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
                let x = event(EV_REL, REL_X, self.x.step(dx));
                let y = event(EV_REL, REL_Y, self.y.step(dy));
                self.pointer.emit_relative(x, y)?;
            }
            Event::Pointer(PointerEvent::Button { button, state, .. }) => {
                self.buttons
                    .emit(button, state != 0, |frame| self.pointer.write_frame(frame))?;
            }
            Event::Pointer(PointerEvent::Axis { axis, value, .. }) => {
                if let Some(wheel) = self.wheels.get_mut(usize::from(axis)) {
                    let (hi_res, legacy) = wheel.continuous(value);
                    self.pointer.emit_relative(hi_res, legacy)?;
                }
            }
            Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value }) => {
                if let Some(wheel) = self.wheels.get_mut(usize::from(axis)) {
                    let (hi_res, legacy) = wheel.discrete(value);
                    self.pointer.emit_relative(hi_res, legacy)?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for PeerDevices {
    fn drop(&mut self) {
        if !self.buttons.0.is_empty() {
            if let Err(error) = self.pointer.write_frame(&self.buttons.release_frame()) {
                log::warn!(
                    "uinput: could not release buttons on {}: {error}",
                    self.pointer.name
                );
            }
        }
    }
}

pub(crate) struct UinputEmulation {
    devices: HashMap<EmulationHandle, PeerDevices>,
}

impl UinputEmulation {
    pub(crate) fn new() -> Result<Self, UinputEmulationCreationError> {
        open_uinput()?;
        Ok(Self {
            devices: HashMap::new(),
        })
    }
}

#[async_trait]
impl Emulation for UinputEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        if let Some(devices) = self.devices.get_mut(&handle) {
            devices.consume(event)?;
        }
        Ok(())
    }

    async fn create(&mut self, handle: EmulationHandle) {
        if let Entry::Vacant(entry) = self.devices.entry(handle) {
            match PeerDevices::new(handle) {
                Ok(devices) => {
                    entry.insert(devices);
                }
                Err(error) => {
                    log::error!("uinput: could not create devices for peer {handle}: {error}")
                }
            }
        }
    }

    async fn destroy(&mut self, handle: EmulationHandle) {
        self.devices.remove(&handle);
    }

    async fn terminate(&mut self) {
        self.devices.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(event: &RawEvent) -> (u16, u16, i32) {
        (event.type_, event.code, event.value)
    }

    #[test]
    fn motion_preserves_fractional_deltas_in_both_directions() {
        let (mut x, mut y) = (FractionalDelta::default(), FractionalDelta::default());
        assert_eq!((x.step(0.6), y.step(-2.5)), (0, -2));
        assert_eq!((x.step(0.6), y.step(-0.75)), (1, -1));
        assert_eq!((x.step(-0.2), y.step(0.25)), (0, 0));
        assert!(x.remainder.abs() < 1e-12);
        assert_eq!(y.remainder, 0.0);

        for sign in [1, -1] {
            let mut acc = FractionalDelta::default();
            let pixels: i32 = (0..10).map(|_| acc.step(0.1 * f64::from(sign))).sum();
            assert_eq!(pixels, sign);
            assert!(acc.remainder.abs() < 1e-12);
        }
    }

    #[test]
    fn invalid_motion_does_not_poison_the_remainder() {
        let mut acc = FractionalDelta::default();
        assert_eq!(acc.step(0.5), 0);
        assert_eq!(acc.step(f64::NAN), 0);
        assert_eq!(acc.step(f64::INFINITY), 0);
        assert_eq!(acc.step(0.5), 1);
    }

    #[test]
    fn wheel_signs_match_evdev_for_both_scroll_formats() {
        let [mut vertical, mut horizontal] = Wheel::axes();
        for sign in [1, -1] {
            for (hi_res, legacy) in [
                vertical.discrete(sign * 120),
                vertical.continuous(f64::from(sign) * 15.0),
            ] {
                assert_eq!(fields(&hi_res), (EV_REL, REL_WHEEL_HI_RES, -sign * 120));
                assert_eq!(fields(&legacy), (EV_REL, REL_WHEEL, -sign));
            }
            for (hi_res, legacy) in [
                horizontal.discrete(sign * 120),
                horizontal.continuous(f64::from(sign) * 15.0),
            ] {
                assert_eq!(fields(&hi_res), (EV_REL, REL_HWHEEL_HI_RES, sign * 120));
                assert_eq!(fields(&legacy), (EV_REL, REL_HWHEEL, sign));
            }
        }
    }

    #[test]
    fn wheel_fractions_and_notches_accumulate_across_scroll_formats() {
        let [mut vertical, mut horizontal] = Wheel::axes();
        let (hi_res, legacy) = vertical.discrete(119);
        assert_eq!((hi_res.value, legacy.value), (-119, 0));
        let (hi_res, legacy) = vertical.continuous(0.0625);
        assert_eq!((hi_res.value, legacy.value), (0, 0));
        let (hi_res, legacy) = horizontal.discrete(1);
        assert_eq!((hi_res.value, legacy.value), (1, 0));
        let (hi_res, legacy) = vertical.continuous(0.0625);
        assert_eq!((hi_res.value, legacy.value), (-1, -1));
        assert_eq!(vertical.notch_remainder, 0);
        assert_eq!(horizontal.notch_remainder, 1);
    }

    #[test]
    fn reversing_scroll_leaves_no_high_resolution_or_legacy_creep() {
        for mut wheel in Wheel::axes() {
            for direction in [1, -1] {
                for _ in 0..100 {
                    let reports = [
                        wheel.continuous(15.0625 * f64::from(direction)),
                        wheel.discrete(60 * direction),
                        wheel.continuous(-7.5 * f64::from(direction)),
                        wheel.discrete(-60 * direction),
                        wheel.continuous(-7.5625 * f64::from(direction)),
                    ];
                    let mut hi_res_sum = 0;
                    let mut legacy_sum = 0;
                    for (hi_res, legacy) in reports {
                        hi_res_sum += hi_res.value;
                        legacy_sum += legacy.value;
                    }
                    assert_eq!((hi_res_sum, legacy_sum), (0, 0));
                    assert_eq!(wheel.fraction.remainder, 0.0);
                    assert_eq!(wheel.notch_remainder, 0);
                }
            }
        }
    }

    #[test]
    fn large_wheel_deltas_keep_legacy_counts_in_step() {
        let [mut vertical, mut horizontal] = Wheel::axes();
        vertical.discrete(-119);
        horizontal.discrete(-119);
        let (hi_res, legacy) = vertical.discrete(i32::MIN);
        assert_eq!(hi_res.value, i32::MAX);
        assert_eq!(
            i64::from(legacy.value) * 120 + vertical.notch_remainder,
            119 + i64::from(i32::MAX)
        );
        let (hi_res, legacy) = horizontal.discrete(i32::MIN);
        assert_eq!(hi_res.value, i32::MIN);
        assert_eq!(
            i64::from(legacy.value) * 120 + horizontal.notch_remainder,
            -119 + i64::from(i32::MIN)
        );
    }

    #[test]
    fn keyboard_and_pointer_capabilities_are_separate() {
        for key in [1, 248, 0x160, 0x248, 0x2bd, KEY_MAX] {
            assert!(keyboard_key(key), "missing key {key:#x}");
        }
        for key in (0x110..=0x15f).chain([0, 0x100, 0x220, 0x2c0, KEY_MAX + 1]) {
            assert!(!keyboard_key(key), "unexpected key {key:#x}");
        }
        assert!((BTN_LEFT..=BTN_TASK).eq(0x110..=0x117));
        assert_eq!(POINTER_AXES, [0x00, 0x01, 0x08, 0x0b, 0x06, 0x0c]);
    }

    #[test]
    fn peer_teardown_releases_only_its_held_pointer_buttons() {
        let (mut first, mut second) = (PressedButtons::default(), PressedButtons::default());
        let mut frames = Vec::new();
        let mut write = |frame: &[RawEvent]| {
            frames.push(frame.iter().map(fields).collect::<Vec<_>>());
            Ok(())
        };
        first.emit(0x117, true, &mut write).unwrap();
        first.emit(0x110, true, &mut write).unwrap();
        first.emit(0x115, true, &mut write).unwrap();
        first.emit(0x115, false, &mut write).unwrap();
        first.emit(0x1_0110, true, &mut write).unwrap();
        second.emit(0x116, true, &mut write).unwrap();
        assert_eq!(frames.len(), 5);
        assert_eq!(frames[0], [(EV_KEY, 0x117, 1), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(frames[3], [(EV_KEY, 0x115, 0), (EV_SYN, SYN_REPORT, 0)]);
        assert_eq!(
            first.release_frame().iter().map(fields).collect::<Vec<_>>(),
            [
                (EV_KEY, 0x110, 0),
                (EV_KEY, 0x117, 0),
                (EV_SYN, SYN_REPORT, 0)
            ]
        );
        assert_eq!(
            second
                .release_frame()
                .iter()
                .map(fields)
                .collect::<Vec<_>>(),
            [(EV_KEY, 0x116, 0), (EV_SYN, SYN_REPORT, 0)]
        );
        assert_eq!(
            PressedButtons::default()
                .release_frame()
                .iter()
                .map(fields)
                .collect::<Vec<_>>(),
            [(EV_SYN, SYN_REPORT, 0)]
        );
    }

    #[test]
    fn failed_button_frames_still_lead_to_release_on_teardown() {
        let mut buttons = PressedButtons::default();
        let fail = |_: &[RawEvent]| Err(io::ErrorKind::Interrupted.into());
        assert!(buttons.emit(0x110, true, fail).is_err());
        assert!(buttons.emit(0x110, false, fail).is_err());
        assert_eq!(fields(&buttons.release_frame()[0]), (EV_KEY, 0x110, 0));
    }
}
