//! Delivers events that must not get lost despite packet loss.
//!
//! If a key or button event gets lost, a click is missing or a key stays pressed.
//! Lost motion and scrolling are not worth repeating.
//!
//! Each event is sent at once, together with all previous ones the peer did not
//! acknowledge yet. So a lost packet delays nothing but the events in it, and
//! only until the next one is sent.

use crate::{MAX_EVENT_SIZE, ProtoEvent};
use input_event::{Event as InputEvent, PointerEvent};
use std::collections::VecDeque;

/// First byte of a packet that contains events: the number of the first one (u32)
/// and the events, each padded to [`MAX_EVENT_SIZE`].
///
/// This is not an [`EventType`](crate::EventType), as a packet is no single event.
const EVENTS: u8 = 0x82;
/// First byte of an acknowledgement: the number of the next expected event (u32).
const ACK: u8 = 0x83;
const HEADER_SIZE: usize = size_of::<u8>() + size_of::<u32>();
const MAX_EVENTS: usize = 50;

/// maximum size of a packet, small enough to not be fragmented
pub const MAX_PACKET_SIZE: usize = HEADER_SIZE + MAX_EVENTS * MAX_EVENT_SIZE;

/// The sending side of a connection.
#[derive(Default)]
pub struct Outbox {
    /// whether the peer understands these packets
    supported: bool,
    /// number of the first of `events`
    first: u32,
    /// events the peer did not acknowledge yet
    events: VecDeque<ProtoEvent>,
}

impl Outbox {
    /// Returns the packet to send in place of `event`, or `None` if `event` is to
    /// be sent as is: it may get lost or the peer runs an older version.
    pub fn push(&mut self, event: ProtoEvent) -> Option<Vec<u8>> {
        if !self.supported || !must_arrive(&event) {
            return None;
        }
        // `Enter` is repeated on each motion until the peer responds
        let repeated = matches!(event, ProtoEvent::Enter(_)) && self.events.back() == Some(&event);
        if !repeated {
            self.events.push_back(event);
        }
        self.unacknowledged()
    }

    /// Returns the packet to send again, or `None` if everything arrived.
    pub fn unacknowledged(&self) -> Option<Vec<u8>> {
        if self.events.is_empty() {
            return None;
        }
        let mut packet = vec![EVENTS];
        packet.extend(self.first.to_be_bytes());
        for &event in self.events.iter().take(MAX_EVENTS) {
            let (event, _): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            packet.extend(event);
        }
        Some(packet)
    }

    /// Returns false if `datagram` is not an acknowledgement.
    pub fn acknowledge(&mut self, datagram: &[u8]) -> bool {
        let &[ACK, a, b, c, d, ..] = datagram else {
            return false;
        };
        self.supported = true;
        let next = u32::from_be_bytes([a, b, c, d]);
        let arrived = next.wrapping_sub(self.first) as usize;
        // an acknowledgement that was overtaken by a later one is out of range
        if arrived <= self.events.len() {
            self.events.drain(..arrived);
            self.first = next;
        }
        true
    }
}

fn must_arrive(event: &ProtoEvent) -> bool {
    matches!(
        event,
        // these must not be overtaken by keys and buttons, or overtake them
        ProtoEvent::Enter(_)
            | ProtoEvent::Leave(_)
            | ProtoEvent::Input(
                InputEvent::Keyboard(_) | InputEvent::Pointer(PointerEvent::Button { .. })
            )
    )
}

/// The receiving side of a connection.
#[derive(Default)]
pub struct Inbox {
    /// number of the next expected event
    next: u32,
}

impl Inbox {
    /// Returns the events that did not arrive before, or `None` if `datagram` is
    /// not a packet of an [`Outbox`].
    pub fn receive(&mut self, datagram: &[u8]) -> Option<Vec<ProtoEvent>> {
        let (first, events) = datagram.strip_prefix(&[EVENTS])?.split_first_chunk()?;
        // The peer starts at an event that was not acknowledged, so never at a later
        // one than `next`. If it does anyway, this is large and all are skipped.
        let known = self.next.wrapping_sub(u32::from_be_bytes(*first)) as usize;
        let new = events.as_chunks::<MAX_EVENT_SIZE>().0.iter().skip(known);
        self.next = self.next.wrapping_add(new.len() as u32);
        // events of a type we don't know are skipped, as without an `Outbox`
        Some(new.filter_map(|&event| event.try_into().ok()).collect())
    }

    /// The reply to each packet. This also tells the peer that it can use an
    /// [`Outbox`], so it has to be sent once before, e.g. in reply to a ping.
    pub fn acknowledgement(&self) -> [u8; HEADER_SIZE] {
        let [a, b, c, d] = self.next.to_be_bytes();
        [ACK, a, b, c, d]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventType, Position};
    use input_event::KeyboardEvent;

    fn key(key: u32) -> ProtoEvent {
        ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state: 1,
        }))
    }

    fn connected() -> (Outbox, Inbox) {
        let (mut outbox, inbox) = (Outbox::default(), Inbox::default());
        assert!(outbox.acknowledge(&inbox.acknowledgement()));
        (outbox, inbox)
    }

    /// If this needs changing, peers running older versions no longer understand us.
    #[test]
    fn packets_match_wire_format() {
        let (mut outbox, mut inbox) = connected();
        outbox.first = 0x0102_0304;
        inbox.next = 0x0102_0304;
        let packet = outbox.push(ProtoEvent::Leave(5)).unwrap();
        let mut expected = vec![0x82, 1, 2, 3, 4, 9, 0, 0, 0, 5];
        expected.resize(HEADER_SIZE + MAX_EVENT_SIZE, 0);
        assert_eq!(packet, expected);
        assert_eq!(inbox.receive(&packet), Some(vec![ProtoEvent::Leave(5)]));
        assert_eq!(inbox.acknowledgement(), [0x83, 1, 2, 3, 5]);
    }

    #[test]
    fn packets_are_no_events() {
        assert!(EventType::try_from(EVENTS).is_err());
        assert!(EventType::try_from(ACK).is_err());
        let (mut outbox, mut inbox) = connected();
        let (ping, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
        assert!(!outbox.acknowledge(&ping[..len]));
        assert_eq!(inbox.receive(&ping[..len]), None);
    }

    #[test]
    fn older_peers_get_plain_events() {
        assert_eq!(Outbox::default().push(key(1)), None);
    }

    #[test]
    fn only_events_that_leave_no_state_may_get_lost() {
        let lost = |event| connected().0.push(event).is_none();
        let pointer = |event| ProtoEvent::Input(InputEvent::Pointer(event));
        let (time, button, state, axis) = (0, input_event::BTN_LEFT, 0, 0);
        let modifiers = KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        };
        assert!(!lost(key(1)));
        assert!(!lost(ProtoEvent::Input(InputEvent::Keyboard(modifiers))));
        assert!(!lost(pointer(PointerEvent::Button {
            time,
            button,
            state
        })));
        assert!(!lost(ProtoEvent::Enter(Position::Left)));
        assert!(!lost(ProtoEvent::Leave(0)));

        assert!(lost(pointer(PointerEvent::Motion {
            time,
            dx: 1.,
            dy: 1.
        })));
        assert!(lost(pointer(PointerEvent::Axis {
            time,
            axis,
            value: 1.
        })));
        assert!(lost(pointer(PointerEvent::AxisDiscrete120 {
            axis,
            value: 120
        })));
        assert!(lost(ProtoEvent::Ping));
    }

    #[test]
    fn enter_is_queued_once() {
        let (mut outbox, mut inbox) = connected();
        let enter = ProtoEvent::Enter(Position::Left);
        outbox.push(enter).unwrap();
        let packet = outbox.push(enter).unwrap();
        assert_eq!(inbox.receive(&packet), Some(vec![enter]));
    }

    #[test]
    fn repeated_and_overtaken_packets_change_nothing() {
        let (mut outbox, mut inbox) = connected();
        // numbers start over at some point
        outbox.first = u32::MAX;
        inbox.next = u32::MAX;
        let old_ack = inbox.acknowledgement();
        let first = outbox.push(key(1)).unwrap();
        let both = outbox.push(key(2)).unwrap();
        assert_eq!(inbox.receive(&both), Some(vec![key(1), key(2)]));
        assert_eq!(inbox.receive(&first), Some(vec![]));
        assert_eq!(inbox.receive(&both), Some(vec![]));
        assert!(outbox.acknowledge(&inbox.acknowledgement()));
        assert!(outbox.acknowledge(&old_ack));
        assert_eq!(outbox.unacknowledged(), None);
        let third = outbox.push(key(3)).unwrap();
        assert_eq!(inbox.receive(&third), Some(vec![key(3)]));
    }

    #[test]
    fn more_events_than_fit_in_a_packet_arrive() {
        let (mut outbox, mut inbox) = connected();
        for i in 0..2 * MAX_EVENTS as u32 + 1 {
            assert!(outbox.push(key(i)).unwrap().len() <= MAX_PACKET_SIZE);
        }
        let mut received = vec![];
        while let Some(packet) = outbox.unacknowledged() {
            received.extend(inbox.receive(&packet).unwrap());
            outbox.acknowledge(&inbox.acknowledgement());
        }
        let expected: Vec<_> = (0..2 * MAX_EVENTS as u32 + 1).map(key).collect();
        assert_eq!(received, expected);
    }
}
