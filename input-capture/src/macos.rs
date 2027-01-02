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
    base::{CGError, kCGErrorSuccess},
    display::{CGDisplay, CGPoint, CGRect},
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
    sync::{Arc, LazyLock, OnceLock},
    task::{Context, Poll, ready},
    thread::{self},
};
use tokio::sync::{
    Mutex,
    mpsc::{self, Receiver, Sender},
    oneshot, watch,
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    xmin: f64,
    xmax: f64,
    ymin: f64,
    ymax: f64,
}

impl From<CGRect> for Bounds {
    fn from(rect: CGRect) -> Self {
        Self {
            xmin: rect.origin.x,
            xmax: rect.origin.x + rect.size.width,
            ymin: rect.origin.y,
            ymax: rect.origin.y + rect.size.height,
        }
    }
}

impl Bounds {
    fn union(self, other: Self) -> Self {
        Self {
            xmin: self.xmin.min(other.xmin),
            xmax: self.xmax.max(other.xmax),
            ymin: self.ymin.min(other.ymin),
            ymax: self.ymax.max(other.ymax),
        }
    }
}

/// The arrangement of the active displays
#[derive(Debug, PartialEq)]
struct DisplayLayout {
    /// bounds of each display, at least one
    displays: Vec<Bounds>,
    /// bounds of the entire desktop
    desktop: Bounds,
}

impl DisplayLayout {
    /// distance between the captured cursor and the edges of its display
    const EDGE_OFFSET: f64 = 1.0;

    /// Returns `None` if there is no display the cursor could be on.
    fn new(displays: impl Iterator<Item = Bounds>) -> Option<Self> {
        let min_size = 2.0 * Self::EDGE_OFFSET;
        let displays: Vec<_> = displays
            .filter(|d| d.xmax - d.xmin >= min_size && d.ymax - d.ymin >= min_size)
            .collect();
        let desktop = displays.iter().copied().reduce(Bounds::union)?;
        Some(Self { displays, desktop })
    }

    fn current() -> Result<Self, MacosCaptureCreationError> {
        let ids =
            CGDisplay::active_displays().map_err(MacosCaptureCreationError::ActiveDisplays)?;
        Self::new(ids.into_iter().map(|id| CGDisplay::new(id).bounds().into()))
            .ok_or(MacosCaptureCreationError::NoDisplay)
    }

    /// The position closest to `point` where the cursor can be kept while it is
    /// captured at the given edge of the desktop.
    ///
    /// The desktop can contain gaps, so this has to be inside of a display.
    fn anchor(&self, edge: Position, point: CGPoint) -> CGPoint {
        let distance = |p: &CGPoint| (p.x - point.x).hypot(p.y - point.y);
        self.displays
            .iter()
            .filter(|d| match edge {
                Position::Left => d.xmin == self.desktop.xmin,
                Position::Right => d.xmax == self.desktop.xmax,
                Position::Top => d.ymin == self.desktop.ymin,
                Position::Bottom => d.ymax == self.desktop.ymax,
            })
            .map(|d| {
                let (xmin, xmax) = (d.xmin + Self::EDGE_OFFSET, d.xmax - Self::EDGE_OFFSET);
                let (ymin, ymax) = (d.ymin + Self::EDGE_OFFSET, d.ymax - Self::EDGE_OFFSET);
                let (x, y) = (point.x.clamp(xmin, xmax), point.y.clamp(ymin, ymax));
                match edge {
                    Position::Left => CGPoint::new(xmin, y),
                    Position::Right => CGPoint::new(xmax, y),
                    Position::Top => CGPoint::new(x, ymin),
                    Position::Bottom => CGPoint::new(x, ymax),
                }
            })
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .expect("every edge of the desktop belongs to a display")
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
    /// the displays that make up the input capture area
    layout: DisplayLayout,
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
    fn new() -> Result<Self, MacosCaptureCreationError> {
        Ok(Self {
            active_clients: Lazy::new(HashSet::new),
            current_pos: None,
            enter_position: None,
            layout: DisplayLayout::current()?,
            modifier_state: Default::default(),
        })
    }

    fn crossed(&mut self, event: &CGEvent) -> Option<Position> {
        let location = event.location();
        let relative_x = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X);
        let relative_y = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y);
        let desktop = self.layout.desktop;

        // The cursor can rest exactly on the left / top bound, so the motion
        // must also point towards the barrier. Otherwise moving along the
        // edge would count as crossing it.
        for &position in self.active_clients.iter() {
            if (position == Position::Left
                && relative_x < 0.0
                && (location.x + relative_x) <= desktop.xmin)
                || (position == Position::Right
                    && relative_x > 0.0
                    && (location.x + relative_x) >= desktop.xmax)
                || (position == Position::Top
                    && relative_y < 0.0
                    && (location.y + relative_y) <= desktop.ymin)
                || (position == Position::Bottom
                    && relative_y > 0.0
                    && (location.y + relative_y) >= desktop.ymax)
            {
                log::debug!("Crossed barrier into position: {position:?}");
                return Some(position);
            }
        }
        None
    }

    /// Use a new display layout and keep a captured cursor inside of it.
    fn set_layout(&mut self, layout: DisplayLayout) {
        // macOS reports a change once per display
        if self.layout == layout {
            return;
        }
        log::info!("display layout changed: {layout:?}");
        self.layout = layout;
        if let (Some(edge), Some(anchor)) = (self.current_pos, self.enter_position) {
            self.enter_position = Some(self.layout.anchor(edge, anchor));
            self.reset_cursor().unwrap_or_else(|e| log::warn!("{e}"));
        }
    }

    /// Start the input capture by hiding the cursor and keeping it at the edge.
    ///
    /// Takes effect immediately, so that the next event is already captured
    /// instead of being checked for crossing a (possibly different) barrier.
    fn start_capture(&mut self, event: &CGEvent, position: Position) -> Result<(), CaptureError> {
        self.hide_cursor()?;
        self.current_pos = Some(position);
        // not updated while nothing is captured, e.g. when the keys of the
        // release bind are released
        self.modifier_state = pressed_modifiers(event);
        self.enter_position = Some(self.layout.anchor(position, event.location()));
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

fn event_tap_thread(
    client_state: Arc<Mutex<InputCaptureState>>,
    event_tx: Sender<(Position, CaptureEvent)>,
    notify_tx: Sender<ProducerEvent>,
    ready: std::sync::mpsc::Sender<Result<CFRunLoop, MacosCaptureCreationError>>,
    exit: oneshot::Sender<()>,
) {
    let _tap = match create_event_tap(client_state, notify_tx, event_tx) {
        Err(e) => {
            ready.send(Err(e)).expect("channel closed");
            return;
        }
        Ok(tap) => {
            let run_loop = CFRunLoop::get_current();
            ready.send(Ok(run_loop)).expect("channel closed");
            tap
        }
    };

    log::debug!("running CFRunLoop...");
    CFRunLoop::run_current();
    log::debug!("event tap thread exiting!...");

    let _ = exit.send(());
}

/// notifies about changes of the display layout
static DISPLAY_CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(Default::default);

/// Subscribe to changes of the display layout.
///
/// The notifications are only delivered while the main thread runs the
/// AppKit event loop.
fn display_changes() -> Result<watch::Receiver<()>, MacosCaptureCreationError> {
    // once for the lifetime of the process
    static REGISTRATION: LazyLock<CGError> = LazyLock::new(|| unsafe {
        CGDisplayRegisterReconfigurationCallback(
            display_reconfiguration_callback,
            std::ptr::null_mut(),
        )
    });
    let changes = DISPLAY_CHANGES.subscribe();
    match *REGISTRATION {
        e if e == kCGErrorSuccess => Ok(changes),
        e => Err(MacosCaptureCreationError::DisplayCallback(e)),
    }
}

/// Quartz display-reconfiguration callback. Fires twice per change:
/// once with `kCGDisplayBeginConfigurationFlag` set (BEFORE the
/// change is applied — the bounds are still stale at this point),
/// then again afterwards with the actual change flags (Add, Remove,
/// Mode, DesktopShapeChanged, etc.). Skip the begin phase.
extern "C" fn display_reconfiguration_callback(_display: u32, flags: u32, _user_info: *mut c_void) {
    const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
    if flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG != 0 {
        return;
    }
    DISPLAY_CHANGES.send_replace(());
}

pub struct MacOSInputCapture {
    event_rx: Receiver<(Position, CaptureEvent)>,
    notify_tx: Sender<ProducerEvent>,
    run_loop: CFRunLoop,
}

impl MacOSInputCapture {
    pub async fn new() -> Result<Self, MacosCaptureCreationError> {
        request_macos_capture_permissions()?;

        // subscribe before querying the displays to not miss a change in between
        let mut display_changes = display_changes()?;
        let state = Arc::new(Mutex::new(InputCaptureState::new()?));
        let (event_tx, event_rx) = mpsc::channel(32);
        let (notify_tx, mut notify_rx) = mpsc::channel(32);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tap_exit_tx, mut tap_exit_rx) = oneshot::channel();

        unsafe {
            configure_cf_settings()?;
        }

        log::info!("Enabling CGEvent tap");
        let event_tap_thread_state = state.clone();
        let event_tap_notify = notify_tx.clone();
        thread::spawn(move || {
            event_tap_thread(
                event_tap_thread_state,
                event_tx,
                event_tap_notify,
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
                    Ok(()) = display_changes.changed() => {
                        // queried without holding the lock, which would delay mouse events
                        match DisplayLayout::current() {
                            Ok(layout) => state.lock().await.set_layout(layout),
                            Err(e) => log::warn!("failed to refresh the display layout: {e}"),
                        }
                    }
                    _ = &mut tap_exit_rx => break,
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

    fn display(x: f64, y: f64, width: f64, height: f64) -> Bounds {
        Bounds {
            xmin: x,
            xmax: x + width,
            ymin: y,
            ymax: y + height,
        }
    }

    fn layout<const N: usize>(displays: [Bounds; N]) -> DisplayLayout {
        DisplayLayout::new(displays.into_iter()).unwrap()
    }

    fn anchor(layout: &DisplayLayout, edge: Position, x: f64, y: f64) -> (f64, f64) {
        let anchor = layout.anchor(edge, CGPoint::new(x, y));
        (anchor.x, anchor.y)
    }

    #[test]
    fn desktop_spans_all_displays() {
        let layout = layout([
            display(0.0, 0.0, 1800.0, 1169.0),
            display(-1280.0, 369.0, 1280.0, 800.0),
            display(520.0, -800.0, 1280.0, 800.0),
        ]);
        assert_eq!(layout.desktop, display(-1280.0, -800.0, 3080.0, 1969.0));
    }

    #[test]
    fn desktop_does_not_have_to_contain_the_origin() {
        let only = display(500.0, 200.0, 800.0, 600.0);
        assert_eq!(layout([only]).desktop, only);
    }

    #[test]
    fn displays_without_an_area_are_ignored() {
        let empty = display(-50.0, 0.0, 0.0, 0.0);
        let real = display(0.0, 0.0, 800.0, 600.0);
        assert_eq!(layout([empty, real]), layout([real]));
        assert_eq!(DisplayLayout::new([empty].into_iter()), None);
    }

    #[test]
    fn anchor_keeps_the_position_along_the_edge() {
        let layout = layout([display(0.0, 0.0, 800.0, 600.0)]);
        assert_eq!(anchor(&layout, Position::Left, 0.0, 70.0), (1.0, 70.0));
        assert_eq!(anchor(&layout, Position::Right, 800.0, 70.0), (799.0, 70.0));
        assert_eq!(anchor(&layout, Position::Top, 70.0, 0.0), (70.0, 1.0));
        assert_eq!(
            anchor(&layout, Position::Bottom, 70.0, 600.0),
            (70.0, 599.0)
        );
    }

    #[test]
    fn anchor_avoids_gaps_beside_a_display() {
        let layout = layout([
            display(0.0, 0.0, 1800.0, 1169.0),
            display(520.0, -800.0, 1280.0, 800.0),
        ]);
        assert_eq!(anchor(&layout, Position::Top, 100.0, 1.0), (521.0, -799.0));
    }

    #[test]
    fn anchor_uses_the_closest_display_at_the_edge() {
        let layout = layout([
            display(0.0, 0.0, 1800.0, 1169.0),
            display(1800.0, 369.0, 1280.0, 800.0),
        ]);
        let anchor = anchor(&layout, Position::Bottom, 2500.0, 1000.0);
        assert_eq!(anchor, (2500.0, 1168.0));
    }

    #[test]
    fn anchor_moves_to_a_remaining_display() {
        let layout = layout([display(0.0, 0.0, 1800.0, 1169.0)]);
        let anchor = anchor(&layout, Position::Right, 3079.0, 700.0);
        assert_eq!(anchor, (1799.0, 700.0));
    }

    #[test]
    fn rearranging_displays_moves_the_anchor_within_the_same_desktop() {
        let center = display(0.0, 0.0, 100.0, 100.0);
        let before = layout([
            center,
            display(-100.0, -100.0, 100.0, 100.0),
            display(100.0, 0.0, 100.0, 100.0),
        ]);
        let after = layout([
            center,
            display(-100.0, 0.0, 100.0, 100.0),
            display(100.0, -100.0, 100.0, 100.0),
        ]);
        assert_eq!(before.desktop, after.desktop);
        assert_ne!(before, after);
        assert_eq!(anchor(&before, Position::Top, -50.0, -99.0), (-50.0, -99.0));
        assert_eq!(anchor(&after, Position::Top, -50.0, -99.0), (101.0, -99.0));
    }
}
