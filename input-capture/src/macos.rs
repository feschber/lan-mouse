use super::{Capture, CaptureError, CaptureEvent, Position, error::MacosCaptureCreationError};
use async_trait::async_trait;
use bitflags::bitflags;
use core_foundation::{
    base::{CFRelease, TCFType, kCFAllocatorDefault},
    date::CFTimeInterval,
    number::{CFBooleanRef, kCFBooleanTrue},
    runloop::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes},
    string::{CFStringCreateWithCString, CFStringRef, kCFStringEncodingUTF8},
};
use core_graphics::{
    base::{CGError, kCGErrorFailure, kCGErrorSuccess},
    display::{CGDirectDisplayID, CGDisplay, CGPoint, CGRect},
    event::{
        CGEvent, CGEventField, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions,
        CGEventTapPlacement, CGEventTapProxy, CGEventType, CallbackResult, EventField,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
};
use futures_core::Stream;
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};
use keycode::{KeyMap, KeyMapping};
use libc::c_void;
use once_cell::unsync::Lazy;
use std::{
    collections::HashSet,
    ffi::{CString, c_char},
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll, ready},
    thread::{self},
};
use tokio::sync::{
    Mutex, Notify,
    mpsc::{self, Receiver, Sender},
    oneshot,
};

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Bounds {
    xmin: f64,
    xmax: f64,
    ymin: f64,
    ymax: f64,
}

impl Bounds {
    fn from_displays(displays: impl Iterator<Item = CGRect>) -> Option<Self> {
        let mut displays = displays.filter(|rect| rect.size.width > 0.0 && rect.size.height > 0.0);
        let first = displays.next()?;
        let mut bounds = Self {
            xmin: first.origin.x,
            xmax: first.origin.x + first.size.width,
            ymin: first.origin.y,
            ymax: first.origin.y + first.size.height,
        };
        for rect in displays {
            bounds.xmin = bounds.xmin.min(rect.origin.x);
            bounds.xmax = bounds.xmax.max(rect.origin.x + rect.size.width);
            bounds.ymin = bounds.ymin.min(rect.origin.y);
            bounds.ymax = bounds.ymax.max(rect.origin.y + rect.size.height);
        }
        Some(bounds)
    }

    fn capture_anchor(
        &self,
        displays: impl Iterator<Item = CGRect>,
        position: Position,
        point: CGPoint,
    ) -> Option<CGPoint> {
        displays
            .filter(|rect| rect.size.width >= 2.0 && rect.size.height >= 2.0)
            .filter_map(|rect| {
                let (xmin, ymin) = (rect.origin.x, rect.origin.y);
                let (xmax, ymax) = (xmin + rect.size.width, ymin + rect.size.height);
                match position {
                    Position::Left if xmin == self.xmin => Some(CGPoint::new(
                        xmin + 1.0,
                        point.y.clamp(ymin + 1.0, ymax - 1.0),
                    )),
                    Position::Right if xmax == self.xmax => Some(CGPoint::new(
                        xmax - 1.0,
                        point.y.clamp(ymin + 1.0, ymax - 1.0),
                    )),
                    Position::Top if ymin == self.ymin => Some(CGPoint::new(
                        point.x.clamp(xmin + 1.0, xmax - 1.0),
                        ymin + 1.0,
                    )),
                    Position::Bottom if ymax == self.ymax => Some(CGPoint::new(
                        point.x.clamp(xmin + 1.0, xmax - 1.0),
                        ymax - 1.0,
                    )),
                    _ => None,
                }
            })
            .min_by(|a, b| {
                let distance = |p: &CGPoint| {
                    let (dx, dy) = (p.x - point.x, p.y - point.y);
                    dx * dx + dy * dy
                };
                distance(a).total_cmp(&distance(b))
            })
    }
}

#[derive(Debug)]
struct InputCaptureState {
    /// active capture positions
    active_clients: Lazy<HashSet<Position>>,
    /// the currently entered capture position, if any
    current_pos: Option<Position>,
    /// position where the cursor was captured
    enter_position: Option<CGPoint>,
    /// bounds of the input capture area
    bounds: Bounds,
    /// Reused scratch space for querying displays without allocating on each refresh.
    display_ids: Vec<CGDirectDisplayID>,
    /// current state of modifier keys
    modifier_state: XMods,
}

#[derive(Debug)]
enum ProducerEvent {
    Release,
    Create(Position),
    Destroy(Position),
    EventTapDisabled,
}

impl InputCaptureState {
    fn new() -> Self {
        Self {
            active_clients: Lazy::new(HashSet::new),
            current_pos: None,
            enter_position: None,
            bounds: Bounds::default(),
            display_ids: Vec::new(),
            modifier_state: Default::default(),
        }
    }

    fn crossed(&mut self, event: &CGEvent) -> Option<Position> {
        let location = event.location();
        let relative_x = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X);
        let relative_y = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y);

        // The cursor can rest exactly on the left / top bound, so the motion
        // must also point towards the barrier. Otherwise moving along the
        // edge would count as crossing it.
        for &position in self.active_clients.iter() {
            if (position == Position::Left
                && relative_x < 0.0
                && (location.x + relative_x) <= self.bounds.xmin)
                || (position == Position::Right
                    && relative_x > 0.0
                    && (location.x + relative_x) >= self.bounds.xmax)
                || (position == Position::Top
                    && relative_y < 0.0
                    && (location.y + relative_y) <= self.bounds.ymin)
                || (position == Position::Bottom
                    && relative_y > 0.0
                    && (location.y + relative_y) >= self.bounds.ymax)
            {
                log::debug!("Crossed barrier into position: {position:?}");
                return Some(position);
            }
        }
        None
    }

    fn update_bounds(&mut self) -> Result<(), MacosCaptureCreationError> {
        let mut count = 0;
        let result = unsafe { CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) };
        if result != kCGErrorSuccess {
            return Err(MacosCaptureCreationError::ActiveDisplays(result));
        }
        self.display_ids.resize(count as usize, 0);
        let result =
            unsafe { CGGetActiveDisplayList(count, self.display_ids.as_mut_ptr(), &mut count) };
        if result != kCGErrorSuccess {
            return Err(MacosCaptureCreationError::ActiveDisplays(result));
        }
        self.display_ids.truncate(count as usize);
        let bounds = Bounds::from_displays(
            self.display_ids
                .iter()
                .map(|&id| CGDisplay::new(id).bounds()),
        )
        .ok_or(MacosCaptureCreationError::ActiveDisplays(kCGErrorFailure))?;
        if self.bounds != bounds {
            log::info!("Updated displays bounds: {bounds:?}");
        }
        self.bounds = bounds;

        // A removed or rearranged display can invalidate the hidden cursor's
        // anchor even when the desktop's overall bounding rectangle is unchanged.
        if let (Some(position), Some(old_anchor)) = (self.current_pos, self.enter_position) {
            let anchor = self.bounds.capture_anchor(
                self.display_ids
                    .iter()
                    .map(|&id| CGDisplay::new(id).bounds()),
                position,
                old_anchor,
            );
            if let Some(anchor) = anchor {
                if anchor.x != old_anchor.x || anchor.y != old_anchor.y {
                    match CGDisplay::warp_mouse_cursor_position(anchor) {
                        Ok(()) => self.enter_position = Some(anchor),
                        Err(e) => {
                            log::warn!("failed to move capture anchor after display change: {e:?}")
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Start the input capture by hiding the cursor and keeping it at the edge.
    ///
    /// Takes effect immediately, so that the next event is already captured
    /// instead of being checked for crossing a (possibly different) barrier.
    fn start_capture(&mut self, event: &CGEvent, position: Position) -> Result<(), CaptureError> {
        let anchor = self
            .bounds
            .capture_anchor(
                self.display_ids
                    .iter()
                    .map(|&id| CGDisplay::new(id).bounds()),
                position,
                event.location(),
            )
            .ok_or(CaptureError::CoreGraphics(kCGErrorFailure))?;
        self.hide_cursor()?;
        self.current_pos = Some(position);
        // not updated while nothing is captured, e.g. when the keys of the
        // release bind are released
        self.modifier_state = pressed_modifiers(event);
        self.enter_position = Some(anchor);
        self.reset_cursor()
    }

    /// resets the cursor to the position, where the capture started
    fn reset_cursor(&mut self) -> Result<(), CaptureError> {
        let pos = self.enter_position.expect("capture active");
        log::trace!("Resetting cursor position to: {}, {}", pos.x, pos.y);
        CGDisplay::warp_mouse_cursor_position(pos).map_err(CaptureError::WarpCursor)
    }

    fn hide_cursor(&self) -> Result<(), CaptureError> {
        CGDisplay::hide_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)
    }

    fn show_cursor(&self) -> Result<(), CaptureError> {
        CGDisplay::show_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)
    }

    async fn handle_producer_event(
        &mut self,
        producer_event: ProducerEvent,
    ) -> Result<(), CaptureError> {
        log::debug!("handling event: {producer_event:?}");
        match producer_event {
            ProducerEvent::Release => {
                if self.current_pos.is_some() {
                    self.show_cursor()?;
                    self.current_pos = None;
                }
            }
            ProducerEvent::Create(p) => {
                self.active_clients.insert(p);
            }
            ProducerEvent::Destroy(p) => {
                if let Some(current) = self.current_pos {
                    if current == p {
                        self.show_cursor()?;
                        self.current_pos = None;
                    };
                }
                self.active_clients.remove(&p);
            }
            ProducerEvent::EventTapDisabled => {
                // Tap death can happen mid-capture (TCC Accessibility
                // revoked, tap-timeout, etc). Release state so we
                // don't leave the cursor hidden even if the outer
                // task only logs this error rather than propagating.
                if self.current_pos.is_some() {
                    self.show_cursor()?;
                    self.current_pos = None;
                }
                return Err(CaptureError::EventTapDisabled);
            }
        };
        Ok(())
    }
}

/// the modifiers that are held or locked at the time of the event
fn pressed_modifiers(ev: &CGEvent) -> XMods {
    let cg_flags = ev.get_flags();
    let mut depressed = XMods::empty();
    if cg_flags.contains(CGEventFlags::CGEventFlagShift) {
        depressed |= XMods::ShiftMask;
    }
    if cg_flags.contains(CGEventFlags::CGEventFlagControl) {
        depressed |= XMods::ControlMask;
    }
    if cg_flags.contains(CGEventFlags::CGEventFlagAlternate) {
        depressed |= XMods::Mod1Mask;
    }
    if cg_flags.contains(CGEventFlags::CGEventFlagCommand) {
        depressed |= XMods::Mod4Mask;
    }
    if cg_flags.contains(CGEventFlags::CGEventFlagAlphaShift) {
        depressed |= XMods::LockMask;
    }
    depressed
}

fn get_events(
    ev_type: &CGEventType,
    ev: &CGEvent,
    result: &mut Vec<CaptureEvent>,
    modifier_state: &mut XMods,
) -> Result<(), CaptureError> {
    /// Send the device's motion before pointer speed and acceleration: the
    /// receiving machine applies its own, as it does for a local mouse.
    fn map_pointer_event(ev: &CGEvent) -> PointerEvent {
        // kCGEventUnacceleratedPointerMovementX/Y (macOS 10.15.1+), not in the
        // core-graphics crate.
        const UNACCELERATED_POINTER_MOVEMENT_X: CGEventField = 170;
        const UNACCELERATED_POINTER_MOVEMENT_Y: CGEventField = 171;
        let dx = ev.get_integer_value_field(UNACCELERATED_POINTER_MOVEMENT_X);
        let dy = ev.get_integer_value_field(UNACCELERATED_POINTER_MOVEMENT_Y);
        let (dx, dy) = if dx != 0 || dy != 0 {
            (dx as f64, dy as f64)
        } else {
            // Older macOS, or an event without device motion (synthetic):
            // the accelerated delta is all there is.
            (
                ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X),
                ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y),
            )
        };
        PointerEvent::Motion { time: 0, dx, dy }
    }

    fn map_key(ev: &CGEvent) -> Result<u32, CaptureError> {
        let code = ev.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
        match KeyMap::from_key_mapping(KeyMapping::Mac(code as u16)) {
            Ok(k) => Ok(k.evdev as u32),
            Err(()) => Err(CaptureError::KeyMapError(code)),
        }
    }

    match ev_type {
        CGEventType::KeyDown => {
            let k = map_key(ev)?;
            result.push(CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: k,
                state: 1,
            })));
        }
        CGEventType::KeyUp => {
            let k = map_key(ev)?;
            result.push(CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: k,
                state: 0,
            })));
        }
        CGEventType::FlagsChanged => {
            let depressed = pressed_modifiers(ev);
            let mods_locked = depressed & XMods::LockMask;

            // check if pressed or released
            let state = if depressed > *modifier_state { 1 } else { 0 };
            *modifier_state = depressed;

            if let Ok(key) = map_key(ev) {
                let key_event = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state,
                }));
                result.push(key_event);
            }

            let modifier_event = KeyboardEvent::Modifiers {
                depressed: depressed.bits(),
                latched: 0,
                locked: mods_locked.bits(),
                group: 0,
            };

            result.push(CaptureEvent::Input(Event::Keyboard(modifier_event)));
        }
        CGEventType::MouseMoved => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::LeftMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::RightMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::OtherMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::LeftMouseDown => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_LEFT,
                state: 1,
            })))
        }
        CGEventType::LeftMouseUp => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_LEFT,
                state: 0,
            })))
        }
        CGEventType::RightMouseDown => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_RIGHT,
                state: 1,
            })))
        }
        CGEventType::RightMouseUp => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_RIGHT,
                state: 0,
            })))
        }
        CGEventType::OtherMouseDown => {
            let btn_num = ev.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match btn_num {
                3 => BTN_BACK,
                4 => BTN_FORWARD,
                _ => BTN_MIDDLE,
            };
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: 1,
            })))
        }
        CGEventType::OtherMouseUp => {
            let btn_num = ev.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match btn_num {
                3 => BTN_BACK,
                4 => BTN_FORWARD,
                _ => BTN_MIDDLE,
            };
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: 0,
            })))
        }
        CGEventType::ScrollWheel => {
            // macOS scroll deltas use the opposite sign convention
            // from evdev when Natural Scrolling is OFF. When it is ON
            // the system already negates the deltas, matching evdev.
            // Field 137 = isDirectionInvertedFromDevice (non-zero when
            // Natural Scrolling is active).
            const DIRECTION_INVERTED_FROM_DEVICE: CGEventField = 137;
            let natural = ev.get_integer_value_field(DIRECTION_INVERTED_FROM_DEVICE) != 0;
            let sign: i64 = if natural { 1 } else { -1 };

            if ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0 {
                let v = -sign
                    * ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1);
                let h = -sign
                    * ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2);
                if v != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Axis {
                        time: 0,
                        axis: 0, // Vertical
                        value: v as f64,
                    })));
                }
                if h != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Axis {
                        time: 0,
                        axis: 1, // Horizontal
                        value: h as f64,
                    })));
                }
            } else {
                // line based scrolling
                const LINES_PER_STEP: i32 = 3;
                const V120_STEPS_PER_LINE: i32 = 120 / LINES_PER_STEP;
                let v =
                    sign * ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
                let h =
                    sign * ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
                if v != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(
                        PointerEvent::AxisDiscrete120 {
                            axis: 0, // Vertical
                            value: V120_STEPS_PER_LINE * v as i32,
                        },
                    )));
                }
                if h != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(
                        PointerEvent::AxisDiscrete120 {
                            axis: 1, // Horizontal
                            value: V120_STEPS_PER_LINE * h as i32,
                        },
                    )));
                }
            }
        }
        _ => (),
    }
    Ok(())
}

fn create_event_tap<'a>(
    client_state: Arc<Mutex<InputCaptureState>>,
    notify_tx: Sender<ProducerEvent>,
    event_tx: Sender<(Position, CaptureEvent)>,
) -> Result<CGEventTap<'a>, MacosCaptureCreationError> {
    // Shared slot for the tap's mach port pointer. Stored as `usize`
    // because raw pointers aren't `Send`, but the integer
    // representation is — and CGEventTapEnable is documented as
    // thread-safe. Set immediately after CGEventTap::new returns;
    // read by the callback to recover from a TapDisabledByTimeout.
    let tap_mach_port: Arc<OnceLock<usize>> = Arc::new(OnceLock::new());
    let tap_mach_port_cb = Arc::clone(&tap_mach_port);

    let cg_events_of_interest: Vec<CGEventType> = vec![
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ];

    let event_tap_callback = move |_proxy: CGEventTapProxy,
                                   event_type: CGEventType,
                                   cg_ev: &CGEvent| {
        log::trace!("Got event from tap: {event_type:?}");
        let mut state = client_state.blocking_lock();
        let mut capture_position = None;
        let mut res_events = vec![];

        if matches!(event_type, CGEventType::TapDisabledByTimeout) {
            // The kernel disables the tap when our callback runs
            // longer than ~1s on a single event — typical causes
            // are heavy load, scheduler contention, or this
            // process being briefly suspended (e.g. App Nap on a
            // long idle). It is NOT a fatal condition: Apple's
            // documented recovery is to call CGEventTapEnable
            // and resume processing. Re-enable in place and KEEP
            // existing capture state so the user doesn't see the
            // cursor pop back to the local screen mid-session.
            if let Some(&port) = tap_mach_port_cb.get() {
                log::warn!("CGEventTap disabled by timeout — re-enabling");
                unsafe {
                    CGEventTapEnable(port as *mut c_void, true);
                }
            } else {
                log::error!(
                    "CGEventTap disabled by timeout, but mach port not yet stored — cannot re-enable"
                );
            }
            return CallbackResult::Keep;
        }

        if matches!(event_type, CGEventType::TapDisabledByUserInput) {
            // Deliberate kill — secure-input mode (e.g. password
            // field), TCC Accessibility revoked mid-session, or
            // the user disabling event-monitoring. We can't
            // recover from this; drop captured state synchronously
            // and return Keep on this event. Otherwise the
            // `current_pos.is_some()` branch below would drop this
            // event (and any racing callback still in flight) back
            // into `CallbackResult::Drop`, silently eating the
            // user's clicks and keypresses while the tap winds
            // down. Clear state + show the cursor here, then
            // notify the producer loop so the service can tear
            // down cleanly.
            log::error!("CGEventTap disabled by user input, releasing capture state");
            if let Some(pos) = state.current_pos.take() {
                let _ = CGDisplay::show_cursor(&CGDisplay::main());
                // fails if the capture was already dropped, then nobody needs the event
                let _ = event_tx.blocking_send((pos, CaptureEvent::End));
            }
            notify_tx
                .blocking_send(ProducerEvent::EventTapDisabled)
                .unwrap_or_else(|e| {
                    log::error!("Failed to send notification: {e}");
                });
            return CallbackResult::Keep;
        }

        // Are we in a client?
        if let Some(current_pos) = state.current_pos {
            capture_position = Some(current_pos);
            get_events(
                &event_type,
                cg_ev,
                &mut res_events,
                &mut state.modifier_state,
            )
            .unwrap_or_else(|e| {
                log::error!("Failed to get events: {e}");
            });

            // Keep (hidden) cursor at the edge of the screen
            if matches!(
                event_type,
                CGEventType::MouseMoved
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDragged
                    | CGEventType::OtherMouseDragged
            ) {
                state.reset_cursor().unwrap_or_else(|e| log::warn!("{e}"));
            }
        } else if matches!(event_type, CGEventType::MouseMoved) {
            // Did we cross a barrier?
            if let Some(new_pos) = state.crossed(cg_ev) {
                capture_position = Some(new_pos);
                state
                    .start_capture(cg_ev, new_pos)
                    .unwrap_or_else(|e| log::warn!("{e}"));
                res_events.push(CaptureEvent::Begin);
            }
        }

        if let Some(pos) = capture_position {
            res_events.iter().for_each(|e| {
                // error must be ignored, since the event channel
                // may already be closed when the InputCapture instance is dropped.
                let _ = event_tx.blocking_send((pos, *e));
            });
            // Returning Drop should stop the event from being processed
            // but core fundation still returns the event
            cg_ev.set_type(CGEventType::Null);
            CallbackResult::Drop
        } else {
            CallbackResult::Keep
        }
    };

    let tap = CGEventTap::new(
        CGEventTapLocation::Session,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        cg_events_of_interest,
        event_tap_callback,
    )
    .map_err(|_| MacosCaptureCreationError::EventTapCreation)?;

    // Hand the mach port pointer to the callback so it can re-enable
    // the tap on TapDisabledByTimeout. The pointer is valid for the
    // lifetime of `tap` (which lives on the event-tap thread until
    // the run loop exits).
    let port_ptr = tap.mach_port().as_concrete_TypeRef() as usize;
    let _ = tap_mach_port.set(port_ptr);

    let tap_source: CFRunLoopSource = tap
        .mach_port()
        .create_runloop_source(0)
        .expect("Failed creating loop source");

    unsafe {
        CFRunLoop::get_current().add_source(&tap_source, kCFRunLoopCommonModes);
    }

    Ok(tap)
}

struct DisplayChangeRegistration {
    notify: Arc<Notify>,
}

impl DisplayChangeRegistration {
    fn new(notify: Arc<Notify>) -> Result<Self, MacosCaptureCreationError> {
        let result = unsafe {
            CGDisplayRegisterReconfigurationCallback(
                display_reconfiguration_callback,
                Arc::as_ptr(&notify).cast_mut().cast(),
            )
        };
        if result != kCGErrorSuccess {
            return Err(MacosCaptureCreationError::DisplayCallback(result));
        }
        Ok(Self { notify })
    }
}

impl Drop for DisplayChangeRegistration {
    fn drop(&mut self) {
        let result = unsafe {
            CGDisplayRemoveReconfigurationCallback(
                display_reconfiguration_callback,
                Arc::as_ptr(&self.notify).cast_mut().cast(),
            )
        };
        if result != kCGErrorSuccess {
            log::error!("failed to unregister display callback: {result:?}");
            // Keep the callback context alive if Quartz still holds its pointer.
            std::mem::forget(Arc::clone(&self.notify));
        }
    }
}

fn event_tap_thread(
    client_state: Arc<Mutex<InputCaptureState>>,
    event_tx: Sender<(Position, CaptureEvent)>,
    notify_tx: Sender<ProducerEvent>,
    display_changed: Arc<Notify>,
    ready: std::sync::mpsc::Sender<Result<CFRunLoop, MacosCaptureCreationError>>,
    exit: oneshot::Sender<()>,
) {
    let _tap = match create_event_tap(client_state.clone(), notify_tx, event_tx) {
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
        Ok(tap) => tap,
    };
    let display_changes = match DisplayChangeRegistration::new(display_changed) {
        Ok(registration) => registration,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    // Subscribe before the initial snapshot so startup changes remain pending.
    if let Err(e) = client_state.blocking_lock().update_bounds() {
        let _ = ready.send(Err(e));
        return;
    }
    if ready.send(Ok(CFRunLoop::get_current())).is_err() {
        return;
    }

    log::debug!("running CFRunLoop with display-change notifications");
    CFRunLoop::run_current();
    log::debug!("event tap thread exiting!...");
    drop(display_changes);
    let _ = exit.send(());
}

/// Ignore the begin phase: CoreGraphics reports the updated layout in the
/// completion callback. Only signal here; query the layout in the producer task.
extern "C" fn display_reconfiguration_callback(_display: u32, flags: u32, user_info: *mut c_void) {
    const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
    if flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG != 0 {
        return;
    }
    if user_info.is_null() {
        return;
    }
    // SAFETY: DisplayChangeRegistration owns this Notify until after the callback
    // is unregistered. notify_one is nonblocking and retains a pending permit.
    let notify = unsafe { &*user_info.cast::<Notify>() };
    notify.notify_one();
}

pub struct MacOSInputCapture {
    event_rx: Receiver<(Position, CaptureEvent)>,
    notify_tx: Sender<ProducerEvent>,
    run_loop: CFRunLoop,
}

impl MacOSInputCapture {
    pub async fn new() -> Result<Self, MacosCaptureCreationError> {
        request_macos_capture_permissions()?;

        let state = Arc::new(Mutex::new(InputCaptureState::new()));
        let (event_tx, event_rx) = mpsc::channel(32);
        let (notify_tx, mut notify_rx) = mpsc::channel(32);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tap_exit_tx, mut tap_exit_rx) = oneshot::channel();
        let display_changed = Arc::new(Notify::new());

        unsafe {
            configure_cf_settings()?;
        }

        log::info!("Enabling CGEvent tap");
        let event_tap_thread_state = state.clone();
        let event_tap_notify = notify_tx.clone();
        let event_tap_display_changed = Arc::clone(&display_changed);
        thread::spawn(move || {
            event_tap_thread(
                event_tap_thread_state,
                event_tx,
                event_tap_notify,
                event_tap_display_changed,
                ready_tx,
                tap_exit_tx,
            )
        });

        // wait for event tap creation result
        let run_loop = ready_rx.recv().expect("channel closed")?;

        let _tap_task: tokio::task::JoinHandle<()> = tokio::task::spawn_local(async move {
            loop {
                tokio::select! {
                    producer_event = notify_rx.recv() => {
                        let Some(producer_event) = producer_event else {
                            break;
                        };
                        let mut state = state.lock().await;
                        state.handle_producer_event(producer_event).await.unwrap_or_else(|e| {
                            log::error!("Failed to handle producer event: {e}");
                        })
                    }
                    _ = &mut tap_exit_rx => break,
                    _ = display_changed.notified() => {
                        let mut state = state.lock().await;
                        match state.update_bounds() {
                            Ok(()) => log::info!("display reconfigured: {:?}", state.bounds),
                            Err(e) => log::warn!("failed to refresh display layout: {e}"),
                        }
                    },
                }
            }
            // show cursor
            let _ = CGDisplay::show_cursor(&CGDisplay::main());
        });

        Ok(Self {
            event_rx,
            notify_tx,
            run_loop,
        })
    }
}

fn request_macos_capture_permissions() -> Result<(), MacosCaptureCreationError> {
    // Call both request functions unconditionally so macOS surfaces both
    // TCC prompts on the very first launch. TCC always returns `false` the
    // first time a permission is requested (the grant only becomes visible
    // on the next process launch), so returning early on the first failure
    // would skip the second prompt and force the user through an extra
    // relaunch just to see it.
    let accessibility = request_accessibility_permission();
    let input_monitoring = request_input_monitoring_permission();

    if !accessibility {
        return Err(MacosCaptureCreationError::AccessibilityPermission);
    }
    if !input_monitoring {
        return Err(MacosCaptureCreationError::InputMonitoringPermission);
    }
    Ok(())
}

fn request_accessibility_permission() -> bool {
    // Silent check. The GUI owns the one-time user-visible prompt at
    // startup (see lan_mouse_gtk::macos_privacy) so retries triggered by
    // clicking the "Reenable" button don't pop a fresh Accessibility
    // alert every time.
    unsafe { AXIsProcessTrusted() }
}

fn request_input_monitoring_permission() -> bool {
    // Silent check, same reasoning as above.
    unsafe { CGPreflightListenEventAccess() }
}

impl Drop for MacOSInputCapture {
    fn drop(&mut self) {
        self.run_loop.stop();
    }
}

#[async_trait]
impl Capture for MacOSInputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        let notify_tx = self.notify_tx.clone();
        tokio::task::spawn_local(async move {
            log::debug!("creating capture, {pos}");
            let _ = notify_tx.send(ProducerEvent::Create(pos)).await;
            log::debug!("done !");
        });
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        let notify_tx = self.notify_tx.clone();
        tokio::task::spawn_local(async move {
            log::debug!("destroying capture {pos}");
            let _ = notify_tx.send(ProducerEvent::Destroy(pos)).await;
            log::debug!("done !");
        });
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        let notify_tx = self.notify_tx.clone();
        tokio::task::spawn_local(async move {
            log::debug!("notifying Release");
            let _ = notify_tx.send(ProducerEvent::Release).await;
        });
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}

impl Stream for MacOSInputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.event_rx.poll_recv(cx)) {
            None => Poll::Ready(None),
            Some(e) => Poll::Ready(Some(Ok(e))),
        }
    }
}

type CGSConnectionID = u32;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGSSetConnectionProperty(
        cid: CGSConnectionID,
        targetCID: CGSConnectionID,
        key: CFStringRef,
        value: CFBooleanRef,
    ) -> CGError;
    fn _CGSDefaultConnection() -> CGSConnectionID;
}

extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> CGError;
    fn CGEventSourceSetLocalEventsSuppressionInterval(
        event_source: CGEventSource,
        seconds: CFTimeInterval,
    );
    fn CGPreflightListenEventAccess() -> bool;
    /// Re-enable an event tap that was disabled by a
    /// `kCGEventTapDisabledByTimeout` event. The Apple-documented
    /// recovery path: see Quartz Event Services Reference. The `tap`
    /// argument is a `CFMachPortRef`; we pass the raw pointer so we
    /// can store it as `usize` for cross-thread sharing.
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);

    /// Register a callback invoked when the display configuration
    /// changes (monitor add/remove, resolution change, mirror,
    /// rearrange, etc). See Quartz Display Services Reference.
    fn CGDisplayRegisterReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

unsafe fn configure_cf_settings() -> Result<(), MacosCaptureCreationError> {
    // When we warp the cursor using CGWarpMouseCursorPosition local events are suppressed for a short time
    // this leeds to the cursor not flowing when crossing back from a clinet, set this to to 0 stops the warp
    // from working, set a low value by trial and error, 0.05s seems good. 0.25s is the default
    let event_source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .map_err(|_| MacosCaptureCreationError::EventSourceCreation)?;
    CGEventSourceSetLocalEventsSuppressionInterval(event_source, 0.05);
    // FIXME Memory Leak

    // This is a private settings that allows the cursor to be hidden while in the background.
    // It is used by Barrier and other apps.
    let key = CString::new("SetsCursorInBackground").unwrap();
    let cf_key = CFStringCreateWithCString(
        kCFAllocatorDefault,
        key.as_ptr() as *const c_char,
        kCFStringEncodingUTF8,
    );
    if CGSSetConnectionProperty(
        _CGSDefaultConnection(),
        _CGSDefaultConnection(),
        cf_key,
        kCFBooleanTrue,
    ) != kCGErrorSuccess
    {
        return Err(MacosCaptureCreationError::CGCursorProperty);
    }
    CFRelease(cf_key as *const c_void);
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::display::CGSize;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(&CGPoint::new(x, y), &CGSize::new(width, height))
    }

    #[test]
    fn bounds_include_displays_on_both_sides_and_above() {
        let displays = [
            rect(0.0, 0.0, 1800.0, 1169.0),
            rect(-1280.0, 369.0, 1280.0, 800.0),
            rect(520.0, -800.0, 1280.0, 800.0),
            rect(1800.0, 369.0, 1280.0, 800.0),
        ];
        assert_eq!(
            Bounds::from_displays(displays.into_iter()),
            Some(Bounds {
                xmin: -1280.0,
                xmax: 3080.0,
                ymin: -800.0,
                ymax: 1169.0
            })
        );
    }

    #[test]
    fn single_display_bounds_do_not_include_the_origin_or_old_displays() {
        assert_eq!(
            Bounds::from_displays([rect(500.0, 200.0, 800.0, 600.0)].into_iter()),
            Some(Bounds {
                xmin: 500.0,
                xmax: 1300.0,
                ymin: 200.0,
                ymax: 800.0
            })
        );
    }

    #[test]
    fn empty_or_inactive_display_snapshots_have_no_bounds() {
        assert_eq!(
            Bounds::from_displays([rect(0.0, 0.0, 0.0, 0.0)].into_iter()),
            None
        );
    }

    #[test]
    fn top_anchor_avoids_the_gap_beside_an_upper_display() {
        let displays = [
            rect(0.0, 0.0, 1800.0, 1169.0),
            rect(520.0, -800.0, 1280.0, 800.0),
        ];
        let bounds = Bounds::from_displays(displays.into_iter()).unwrap();
        let anchor = bounds
            .capture_anchor(
                displays.into_iter(),
                Position::Top,
                CGPoint::new(100.0, 1.0),
            )
            .unwrap();
        assert_eq!((anchor.x, anchor.y), (521.0, -799.0));
    }

    #[test]
    fn removed_display_anchor_moves_back_to_a_remaining_screen() {
        let displays = [rect(0.0, 0.0, 1800.0, 1169.0)];
        let bounds = Bounds::from_displays(displays.into_iter()).unwrap();
        let anchor = bounds
            .capture_anchor(
                displays.into_iter(),
                Position::Right,
                CGPoint::new(3079.0, 700.0),
            )
            .unwrap();
        assert_eq!((anchor.x, anchor.y), (1799.0, 700.0));
    }

    #[test]
    fn rearrangement_with_unchanged_outer_bounds_relocates_the_anchor() {
        let before = [
            rect(0.0, 0.0, 100.0, 100.0),
            rect(-100.0, -100.0, 100.0, 100.0),
            rect(100.0, 0.0, 100.0, 100.0),
        ];
        let after = [
            rect(0.0, 0.0, 100.0, 100.0),
            rect(-100.0, 0.0, 100.0, 100.0),
            rect(100.0, -100.0, 100.0, 100.0),
        ];
        let bounds = Bounds::from_displays(before.into_iter()).unwrap();
        assert_eq!(Some(bounds), Bounds::from_displays(after.into_iter()));
        let anchor = bounds
            .capture_anchor(after.into_iter(), Position::Top, CGPoint::new(-50.0, -99.0))
            .unwrap();
        assert_eq!((anchor.x, anchor.y), (101.0, -99.0));
    }

    #[test]
    fn left_anchor_clamps_to_the_display_on_the_outer_edge() {
        let displays = [
            rect(0.0, 0.0, 1800.0, 1169.0),
            rect(-1280.0, 369.0, 1280.0, 800.0),
        ];
        let bounds = Bounds::from_displays(displays.into_iter()).unwrap();
        let anchor = bounds
            .capture_anchor(
                displays.into_iter(),
                Position::Left,
                CGPoint::new(0.0, 100.0),
            )
            .unwrap();
        assert_eq!((anchor.x, anchor.y), (-1279.0, 370.0));
    }

    #[test]
    fn bottom_anchor_uses_the_nearest_matching_screen() {
        let displays = [
            rect(0.0, 0.0, 1800.0, 1169.0),
            rect(1800.0, 369.0, 1280.0, 800.0),
        ];
        let bounds = Bounds::from_displays(displays.into_iter()).unwrap();
        let anchor = bounds
            .capture_anchor(
                displays.into_iter(),
                Position::Bottom,
                CGPoint::new(2500.0, 1000.0),
            )
            .unwrap();
        assert_eq!((anchor.x, anchor.y), (2500.0, 1168.0));
    }
}
