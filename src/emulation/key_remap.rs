use crate::config::IncomingKeyRemaps;
use input_event::{Event, KeyboardEvent, PointerEvent, scancode::Linux};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::LazyLock,
};
use thiserror::Error;

pub(super) const REMAP_SUPER_CV_ENV: &str = "LAN_MOUSE_REMAP_SUPER_CV_FINGERPRINTS";

const MOD_SHIFT: u32 = 1 << 0;
const MOD_LOCK: u32 = 1 << 1;
const MOD_CTRL: u32 = 1 << 2;
const MOD_ALT: u32 = 1 << 3;
const MOD_SUPER: u32 = 1 << 6;
const COMBO_MODS: u32 = MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER;

const MODIFIER_KEYS: [(u32, [u32; 2]); 4] = [
    (
        MOD_SHIFT,
        [Linux::KeyLeftShift as u32, Linux::KeyRightShift as u32],
    ),
    (
        MOD_CTRL,
        [Linux::KeyLeftCtrl as u32, Linux::KeyRightCtrl as u32],
    ),
    (
        MOD_ALT,
        [Linux::KeyLeftAlt as u32, Linux::KeyRightAlt as u32],
    ),
    (
        MOD_SUPER,
        [Linux::KeyLeftMeta as u32, Linux::KeyRightMeta as u32],
    ),
];

fn modifier_mask(key: u32) -> Option<u32> {
    MODIFIER_KEYS
        .iter()
        .find_map(|(mask, keys)| keys.contains(&key).then_some(*mask))
}

/// Lock keys never take part in a chord: they are rejected as rule keys and
/// reported as the `MOD_LOCK` modifier bit instead.
fn is_lock_key(key: u32) -> bool {
    const LOCK_KEYS: [u32; 3] = [
        Linux::KeyCapsLock as u32,
        Linux::KeyNumLock as u32,
        Linux::KeyScrollLock as u32,
    ];
    LOCK_KEYS.contains(&key)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Combo {
    mods: u32,
    key: u32,
}

#[derive(Debug, Error)]
enum ComboError<'a> {
    #[error("unknown modifier {0:?}")]
    UnknownModifier(&'a str),
    #[error("duplicate modifier {0:?}")]
    DuplicateModifier(&'a str),
    #[error("expected a non-modifier key, got {0:?}")]
    InvalidKey(&'a str),
    #[error("the source must include a modifier")]
    MissingSourceModifier,
}

static KEY_NAMES: LazyLock<HashMap<String, Linux>> = LazyLock::new(|| {
    (1..Linux::KeyCount as u32)
        .filter_map(|code| Linux::try_from(code).ok())
        .filter_map(|key| {
            let name = format!("{key:?}");
            name.strip_prefix("Key")
                .map(|name| (name.to_ascii_lowercase(), key))
        })
        .collect()
});

impl Combo {
    fn parse(text: &str, source: bool) -> Result<Self, ComboError<'_>> {
        let mut parts = text.split('+').map(str::trim);
        let key_name = parts
            .next_back()
            .expect("split always yields at least one part");
        let mut mods = 0;
        for name in parts {
            let bit = match name.to_ascii_lowercase().as_str() {
                "super" | "meta" | "cmd" | "command" | "win" => MOD_SUPER,
                "ctrl" | "control" => MOD_CTRL,
                "alt" | "option" | "opt" => MOD_ALT,
                "shift" => MOD_SHIFT,
                _ => return Err(ComboError::UnknownModifier(name)),
            };
            if mods & bit != 0 {
                return Err(ComboError::DuplicateModifier(name));
            }
            mods |= bit;
        }
        let name = key_name.to_ascii_lowercase();
        let name = match name.strip_prefix("key").unwrap_or(&name) {
            "return" => "enter",
            "escape" => "esc",
            "del" => "delete",
            "pgup" => "pageup",
            "pgdn" => "pagedown",
            name => name,
        };
        let key = KEY_NAMES
            .get(name)
            .filter(|&&key| modifier_mask(key as u32).is_none() && !is_lock_key(key as u32))
            .ok_or(ComboError::InvalidKey(key_name))?;
        if source && mods == 0 {
            return Err(ComboError::MissingSourceModifier);
        }
        Ok(Self {
            mods,
            key: *key as u32,
        })
    }
}

type Rules = HashMap<Combo, Combo>;

pub(super) struct PeerRemaps {
    legacy_fingerprints: HashSet<String>,
    configured: HashMap<String, Rules>,
    labels: HashMap<String, String>,
    peers: HashMap<SocketAddr, Peer>,
}

struct Peer {
    fingerprint: String,
    rules: Rules,
    remapper: Remapper,
}

fn normalize(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn parse_rules(config: &IncomingKeyRemaps) -> HashMap<String, Rules> {
    let mut configured = HashMap::<String, Rules>::new();
    for (peer, rules) in config {
        for (source, target) in rules {
            let rule = Combo::parse(source, true)
                .and_then(|source| Ok((source, Combo::parse(target, false)?)));
            match rule {
                Ok((source, target)) => {
                    configured
                        .entry(normalize(peer))
                        .or_default()
                        .insert(source, target);
                }
                Err(error) => log::warn!(
                    "ignoring incoming key remap for {peer:?} ({source:?} -> {target:?}): {error}"
                ),
            }
        }
    }
    configured
}

fn peer_labels(authorized: &HashMap<String, String>) -> HashMap<String, String> {
    authorized
        .iter()
        .map(|(fingerprint, label)| (normalize(fingerprint), normalize(label)))
        .collect()
}

fn legacy_rules() -> Rules {
    [Linux::KeyC as u32, Linux::KeyV as u32]
        .into_iter()
        .map(|key| {
            (
                Combo {
                    mods: MOD_SUPER,
                    key,
                },
                Combo {
                    mods: MOD_CTRL,
                    key,
                },
            )
        })
        .collect()
}

fn resolve_rules(
    fingerprint: &str,
    legacy_fingerprints: &HashSet<String>,
    configured: &HashMap<String, Rules>,
    labels: &HashMap<String, String>,
) -> Rules {
    let mut rules = if legacy_fingerprints.contains(fingerprint) {
        legacy_rules()
    } else {
        Rules::new()
    };
    let label_rules = labels.get(fingerprint).and_then(|label| {
        // A table named for another authorized fingerprint belongs to that peer.
        if labels.contains_key(label) {
            return None;
        }
        configured.get(label)
    });
    if let Some(label_rules) = label_rules {
        rules.extend(label_rules);
    }
    if let Some(fingerprint_rules) = configured.get(fingerprint) {
        rules.extend(fingerprint_rules);
    }
    rules
}

impl PeerRemaps {
    pub(super) fn new(
        config: &IncomingKeyRemaps,
        authorized: &HashMap<String, String>,
        legacy: Option<&str>,
    ) -> Self {
        Self {
            legacy_fingerprints: legacy
                .unwrap_or_default()
                .split(',')
                .map(normalize)
                .filter(|fingerprint| !fingerprint.is_empty())
                .collect(),
            configured: parse_rules(config),
            labels: peer_labels(authorized),
            peers: HashMap::new(),
        }
    }

    pub(super) fn set_rules(
        &mut self,
        config: &IncomingKeyRemaps,
        authorized: &HashMap<String, String>,
        mut release: impl FnMut(SocketAddr),
    ) {
        self.configured = parse_rules(config);
        self.labels = peer_labels(authorized);
        for (&addr, peer) in &mut self.peers {
            let rules = resolve_rules(
                &peer.fingerprint,
                &self.legacy_fingerprints,
                &self.configured,
                &self.labels,
            );
            if rules != peer.rules {
                release(addr);
                peer.remapper = Remapper::default();
                peer.rules = rules;
            }
        }
    }

    /// Returns whether an existing peer used this address with a different identity.
    pub(super) fn cache_peer(&mut self, addr: SocketAddr, fingerprint: &str) -> bool {
        let fingerprint = normalize(fingerprint);
        if self
            .peers
            .get(&addr)
            .is_some_and(|peer| peer.fingerprint == fingerprint)
        {
            return false;
        }
        let rules = resolve_rules(
            &fingerprint,
            &self.legacy_fingerprints,
            &self.configured,
            &self.labels,
        );
        if !rules.is_empty() {
            log::info!(
                "applying {} incoming key remap(s) for {addr} ({fingerprint})",
                rules.len()
            );
        }
        self.peers
            .insert(
                addr,
                Peer {
                    fingerprint,
                    rules,
                    remapper: Remapper::default(),
                },
            )
            .is_some()
    }

    pub(super) fn remove_peer(&mut self, addr: SocketAddr) -> bool {
        self.peers.remove(&addr).is_some()
    }

    pub(super) fn reset(&mut self) {
        for peer in self.peers.values_mut() {
            peer.remapper = Remapper::default();
        }
    }

    pub(super) fn consume(&mut self, addr: SocketAddr, event: Event, mut emit: impl FnMut(Event)) {
        match self.peers.get_mut(&addr) {
            Some(peer) if !peer.rules.is_empty() => peer.remapper.consume(&peer.rules, event, emit),
            _ => emit(event),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Pending,
    Remapped {
        source: u32,
        target: u32,
    },
    Passthrough,
}

#[derive(Default)]
struct Remapper {
    state: State,
    modifiers: Modifiers,
    // Keep the original press and order so deferred real keys can be restored.
    physical_modifiers: Vec<ModifierPress>,
    emitted_modifiers: Vec<EmittedModifier>,
    remapped_keys: HashMap<u32, u32>,
    passthrough_keys: HashSet<u32>,
}

#[derive(Clone, Copy)]
struct ModifierPress {
    time: u32,
    key: u32,
    mask: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EmittedModifier {
    key: u32,
    synthetic: bool,
}

#[derive(Clone, Copy, Default)]
struct Modifiers {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

impl Modifiers {
    fn with_depressed(self, depressed: u32) -> Event {
        Event::Keyboard(KeyboardEvent::Modifiers {
            depressed,
            latched: self.latched,
            locked: self.locked,
            group: self.group,
        })
    }
}

fn key_event(time: u32, key: u32, state: u8) -> Event {
    Event::Keyboard(KeyboardEvent::Key { time, key, state })
}

impl Remapper {
    fn consume(&mut self, rules: &Rules, event: Event, mut emit: impl FnMut(Event)) {
        match event {
            Event::Keyboard(KeyboardEvent::Modifiers {
                depressed,
                latched,
                locked,
                group,
            }) => {
                self.modifiers = Modifiers {
                    depressed,
                    latched,
                    locked,
                    group,
                };
                // A mask-only release also ends a hold if the sender omits a key-up.
                self.physical_modifiers
                    .retain(|press| depressed & press.mask != 0);
                self.update_modifiers(rules, event, 0, &mut emit);
            }
            Event::Keyboard(KeyboardEvent::Key { time, key, state }) => {
                if let Some(mask) = modifier_mask(key) {
                    if state == 0 {
                        self.physical_modifiers.retain(|press| press.key != key);
                        if self.physical_mask() & mask == 0 {
                            self.modifiers.depressed &= !mask;
                        }
                    } else if !self.physical_modifiers.iter().any(|press| press.key == key) {
                        self.physical_modifiers
                            .push(ModifierPress { time, key, mask });
                    }
                    self.update_modifiers(rules, event, time, &mut emit);
                } else {
                    self.consume_key(rules, time, key, state, &mut emit);
                }
            }
            Event::Pointer(PointerEvent::Motion { .. }) => emit(event),
            Event::Pointer(pointer) => {
                let time = match pointer {
                    PointerEvent::Button { time, .. } | PointerEvent::Axis { time, .. } => time,
                    _ => 0,
                };
                self.flush_deferred(time, None, &mut emit);
                emit(event);
            }
        }
    }

    fn physical_mask(&self) -> u32 {
        self.physical_modifiers
            .iter()
            .fold(0, |mask, press| mask | press.mask)
    }

    fn held_mods(&self) -> u32 {
        ((self.modifiers.depressed | self.physical_mask()) & !MOD_LOCK)
            | (self.modifiers.latched & COMBO_MODS)
    }

    fn remapped_mask(&self, target: u32) -> Event {
        self.modifiers
            .with_depressed(target | (self.modifiers.depressed & MOD_LOCK))
    }

    fn update_modifiers(
        &mut self,
        rules: &Rules,
        event: Event,
        time: u32,
        emit: &mut impl FnMut(Event),
    ) {
        let held = self.held_mods();
        let prefix = held != 0 && rules.keys().any(|source| held & !source.mods == 0);
        let from_mask = matches!(event, Event::Keyboard(KeyboardEvent::Modifiers { .. }));
        match self.state {
            State::Remapped { source, target } if held == source => {
                let changed = self.reconcile_modifiers(target, false, None, time, emit);
                if from_mask || changed {
                    emit(self.remapped_mask(target));
                }
            }
            State::Remapped { .. } if prefix || held == 0 => {
                // Keep the rest of the source chord deferred for the next key.
                self.reconcile_modifiers(0, false, None, time, emit);
                emit(self.remapped_mask(0));
                self.state = if prefix { State::Pending } else { State::Idle };
            }
            State::Idle | State::Pending if prefix => self.state = State::Pending,
            State::Pending if held == 0 => {
                self.state = State::Idle;
                if from_mask {
                    emit(event);
                }
            }
            State::Pending | State::Remapped { .. } => {
                self.flush_deferred(time, Some(event), emit);
                self.forward_modifier(event, emit);
            }
            State::Idle | State::Passthrough => {
                self.forward_modifier(event, emit);
                // Keep passthrough until the modifier hold ends, even if it
                // becomes a valid prefix again after a partial release.
                self.state = if held == 0 {
                    State::Idle
                } else {
                    State::Passthrough
                };
            }
        }
    }

    fn consume_key(
        &mut self,
        rules: &Rules,
        time: u32,
        key: u32,
        state: u8,
        emit: &mut impl FnMut(Event),
    ) {
        // A lock key neither joins nor interrupts the chord in progress.
        if is_lock_key(key) {
            return emit(key_event(time, key, state));
        }
        let held = self.held_mods();
        let source = Combo { mods: held, key };
        let rule = if matches!(self.state, State::Pending | State::Remapped { .. }) {
            rules.get(&source)
        } else {
            None
        };
        if let Some(&target) = self.remapped_keys.get(&key) {
            if state == 0 {
                self.remapped_keys.remove(&key);
                // Multiple sources (including the physical target itself) may
                // share the same scancode on the emulation handle.
                if self.target_is_held(target) {
                    return;
                }
            } else if let Some(rule) = rule.filter(|rule| rule.key == target) {
                self.activate_remap(held, rule.mods, time, emit);
            }
            emit(key_event(time, target, state));
        } else if let Some(target) =
            rule.filter(|_| state == 1 && !self.passthrough_keys.contains(&key))
        {
            self.activate_remap(held, target.mods, time, emit);
            self.remapped_keys.insert(key, target.key);
            emit(key_event(time, target.key, state));
        } else {
            self.flush_deferred(time, None, emit);
            match state {
                0 => {
                    self.passthrough_keys.remove(&key);
                    if self.target_is_held(key) {
                        return;
                    }
                }
                1 => {
                    self.passthrough_keys.insert(key);
                }
                _ => {}
            }
            emit(key_event(time, key, state));
        }
    }

    fn target_is_held(&self, target: u32) -> bool {
        self.passthrough_keys.contains(&target)
            || self.remapped_keys.values().any(|&key| key == target)
    }

    fn activate_remap(
        &mut self,
        source: u32,
        target: u32,
        time: u32,
        emit: &mut impl FnMut(Event),
    ) {
        let state = State::Remapped { source, target };
        if self.state != state {
            self.reconcile_modifiers(target, false, None, time, emit);
            emit(self.remapped_mask(target));
            self.state = state;
        }
    }

    fn flush_deferred(&mut self, time: u32, next: Option<Event>, emit: &mut impl FnMut(Event)) {
        if !matches!(self.state, State::Pending | State::Remapped { .. }) {
            return;
        }
        let next_key = match next {
            Some(Event::Keyboard(KeyboardEvent::Key { key, .. })) => Some(key),
            _ => None,
        };
        self.reconcile_modifiers(0, true, next_key, time, emit);
        let from_mask = matches!(next, Some(Event::Keyboard(KeyboardEvent::Modifiers { .. })));
        if !from_mask
            && (matches!(self.state, State::Remapped { .. }) || self.modifiers.depressed != 0)
        {
            let mut depressed = self.modifiers.depressed;
            for press in &self.physical_modifiers {
                if Some(press.key) != next_key {
                    depressed |= press.mask;
                }
            }
            emit(self.modifiers.with_depressed(depressed));
        }
        self.state = State::Passthrough;
    }

    fn forward_modifier(&mut self, event: Event, emit: &mut impl FnMut(Event)) {
        match event {
            Event::Keyboard(KeyboardEvent::Key { key, state: 0, .. }) => {
                self.emitted_modifiers.retain(|item| item.key != key);
            }
            Event::Keyboard(KeyboardEvent::Key { key, state: 1, .. }) => {
                let item = EmittedModifier {
                    key,
                    synthetic: false,
                };
                if !self.emitted_modifiers.contains(&item) {
                    self.emitted_modifiers.push(item);
                }
            }
            Event::Keyboard(KeyboardEvent::Modifiers { .. }) => {
                self.reconcile_modifiers(0, true, None, 0, emit);
            }
            _ => {}
        }
        emit(event);
    }

    // Release before pressing, including when the same scancode changes owners.
    // InputEmulation counts a press only once per handle and scancode.
    fn reconcile_modifiers(
        &mut self,
        target: u32,
        passthrough: bool,
        next_key: Option<u32>,
        time: u32,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        let mut desired = self
            .physical_modifiers
            .iter()
            .filter(|press| {
                (passthrough || press.mask & target != 0) && Some(press.key) != next_key
            })
            .map(|press| {
                (
                    EmittedModifier {
                        key: press.key,
                        synthetic: false,
                    },
                    press.time,
                )
            })
            .collect::<Vec<_>>();
        for (mask, [left, _]) in MODIFIER_KEYS {
            if target & mask != 0 && self.physical_mask() & mask == 0 {
                desired.push((
                    EmittedModifier {
                        key: left,
                        synthetic: true,
                    },
                    time,
                ));
            }
        }
        let mut changed = false;
        self.emitted_modifiers.retain(|item| {
            let keep = desired.iter().any(|(desired, _)| desired == item);
            if !keep {
                // The forwarded key-up can release a real key itself.
                if item.synthetic || Some(item.key) != next_key {
                    emit(key_event(time, item.key, 0));
                }
                changed = true;
            }
            keep
        });
        for (item, press_time) in desired {
            if !self.emitted_modifiers.contains(&item) {
                emit(key_event(press_time, item.key, 1));
                self.emitted_modifiers.push(item);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests;
