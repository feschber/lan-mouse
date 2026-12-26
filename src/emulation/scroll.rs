use super::normalize_peer_name;
use crate::config::IncomingScrollConfigs;
use input_event::{Event, PointerEvent};
use std::{collections::HashMap, ffi::OsStr, net::SocketAddr};

const INVERT_INCOMING_VERTICAL_SCROLL_ENV: &str = "LAN_MOUSE_INVERT_INCOMING_VERTICAL_SCROLL";

pub(super) struct IncomingScrollPeers {
    labels: HashMap<String, String>,
    fingerprints: HashMap<SocketAddr, String>,
    settings: ScrollSettings,
}

impl IncomingScrollPeers {
    pub(super) fn new(
        authorized_fingerprints: &HashMap<String, String>,
        settings: ScrollSettings,
    ) -> Self {
        Self {
            labels: normalize_labels(authorized_fingerprints),
            fingerprints: HashMap::new(),
            settings,
        }
    }

    pub(super) fn set_settings(
        &mut self,
        scroll: &IncomingScrollConfigs,
        authorized_fingerprints: &HashMap<String, String>,
    ) {
        self.labels = normalize_labels(authorized_fingerprints);
        self.settings.update(scroll);
    }

    pub(super) fn cache_peer(&mut self, addr: SocketAddr, fingerprint: &str) -> bool {
        let fingerprint = normalize_peer_name(fingerprint);
        let changed = self
            .fingerprints
            .insert(addr, fingerprint.clone())
            .is_some_and(|old| old != fingerprint);
        if self.settings.resolve(&fingerprint, &self.labels) {
            log::info!("inverting incoming vertical scroll for {addr} ({fingerprint})");
        }
        changed
    }

    pub(super) fn remove_peer(&mut self, addr: SocketAddr) -> bool {
        self.fingerprints.remove(&addr).is_some()
    }

    pub(super) fn transform(&self, addr: SocketAddr, event: Event) -> Event {
        let invert = self
            .fingerprints
            .get(&addr)
            .is_some_and(|fingerprint| self.settings.resolve(fingerprint, &self.labels));
        if invert {
            invert_incoming_vertical_scroll(event)
        } else {
            event
        }
    }
}

fn normalize_labels(authorized_fingerprints: &HashMap<String, String>) -> HashMap<String, String> {
    authorized_fingerprints
        .iter()
        .map(|(fp, label)| (normalize_peer_name(fp), normalize_peer_name(label)))
        .collect()
}

#[derive(Default)]
pub(super) struct ScrollSettings {
    overrides: HashMap<String, bool>,
    pub(super) fallback: bool,
}

impl ScrollSettings {
    pub(super) fn from_env(config: &IncomingScrollConfigs) -> Self {
        let value = std::env::var_os(INVERT_INCOMING_VERTICAL_SCROLL_ENV);
        let mut settings = Self {
            fallback: incoming_vertical_scroll_inversion_enabled(value.as_deref()),
            ..Self::default()
        };
        if settings.fallback {
            log::info!(
                "incoming vertical scroll inversion enabled by default ({INVERT_INCOMING_VERTICAL_SCROLL_ENV}=1)"
            );
        }
        settings.update(config);
        settings
    }

    pub(super) fn update(&mut self, config: &IncomingScrollConfigs) {
        self.overrides = config
            .iter()
            .map(|(peer, config)| (normalize_peer_name(peer), config.invert_vertical))
            .collect();
    }

    pub(super) fn resolve(&self, fingerprint: &str, labels: &HashMap<String, String>) -> bool {
        self.overrides
            .get(fingerprint)
            .or_else(|| {
                let label = labels.get(fingerprint)?;
                // A table named for another authorized fingerprint belongs to that peer.
                if labels.contains_key(label) {
                    return None;
                }
                self.overrides.get(label)
            })
            .copied()
            .unwrap_or(self.fallback)
    }
}

fn incoming_vertical_scroll_inversion_enabled(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

pub(super) fn invert_incoming_vertical_scroll(event: Event) -> Event {
    // Pointer axis 0 is vertical for both continuous and discrete events.
    match event {
        Event::Pointer(PointerEvent::Axis {
            time,
            axis: 0,
            value,
        }) => Event::Pointer(PointerEvent::Axis {
            time,
            axis: 0,
            value: -value,
        }),
        Event::Pointer(PointerEvent::AxisDiscrete120 { axis: 0, value }) => {
            Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: value.saturating_neg(),
            })
        }
        _ => event,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::{BTN_LEFT, KeyboardEvent};

    fn axis(axis: u8, value: f64) -> Event {
        Event::Pointer(PointerEvent::Axis {
            time: 5,
            axis,
            value,
        })
    }

    fn tick(axis: u8, value: i32) -> Event {
        Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value })
    }

    #[test]
    fn prefers_fingerprint_then_label_then_legacy_fallback() {
        let config = toml::from_str(
            r#"
            [" Aa:Bb "]
            invert_vertical = false
            [" mAc "]
            invert_vertical = true
            [Windows]
            "#,
        )
        .unwrap();
        let labels = HashMap::from([
            ("aa:bb".into(), "mac".into()),
            ("cc:dd".into(), "mac".into()),
            ("ee:ff".into(), "windows".into()),
            ("11:22".into(), "aa:bb".into()),
        ]);
        let mut settings = ScrollSettings::default();
        settings.update(&config);

        assert!(!settings.resolve("aa:bb", &labels));
        assert!(settings.resolve("cc:dd", &labels));
        assert!(!settings.resolve("ee:ff", &labels));
        assert!(!settings.resolve("11:22", &labels));
        assert!(!settings.resolve("33:44", &labels));

        settings.fallback = incoming_vertical_scroll_inversion_enabled(Some(OsStr::new("1")));
        assert!(!settings.resolve("aa:bb", &labels));
        assert!(settings.resolve("cc:dd", &labels));
        assert!(!settings.resolve("ee:ff", &labels));
        assert!(settings.resolve("11:22", &labels));
        assert!(settings.resolve("33:44", &labels));
    }

    #[test]
    fn applies_scroll_settings_per_cached_peer() {
        let config = toml::from_str("[Mac]\ninvert_vertical = true").unwrap();
        let authorized = HashMap::from([
            (" aa:BB ".into(), " MAC ".into()),
            ("cc:dd".into(), "Windows".into()),
        ]);
        let mut settings = ScrollSettings::default();
        settings.update(&config);
        let mut peers = IncomingScrollPeers::new(&authorized, settings);
        let mac = "127.0.0.1:1001".parse().unwrap();
        let windows = "127.0.0.1:1002".parse().unwrap();
        peers.cache_peer(mac, "AA:BB");
        peers.cache_peer(windows, "cc:dd");
        assert_eq!(peers.transform(mac, axis(0, 0.5)), axis(0, -0.5));
        assert_eq!(peers.transform(windows, axis(0, 0.5)), axis(0, 0.5));
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, -120));
        assert_eq!(peers.transform(windows, tick(0, 120)), tick(0, 120));

        assert!(peers.remove_peer(mac));
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, 120));
        peers.cache_peer(mac, "aa:bb");
        assert!(peers.cache_peer(mac, "cc:dd"));
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, 120));
    }

    #[test]
    fn reloads_scroll_settings_and_label_changes_for_connected_peers() {
        let mut authorized = HashMap::from([("aa:bb".into(), "Mac".into())]);
        let mut peers = IncomingScrollPeers::new(&authorized, ScrollSettings::default());
        let mac = "127.0.0.1:1001".parse().unwrap();
        peers.cache_peer(mac, "aa:bb");
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, 120));

        let config = toml::from_str("[Mac]\ninvert_vertical = true").unwrap();
        peers.set_settings(&config, &authorized);
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, -120));

        authorized.insert("aa:bb".into(), "Renamed".into());
        peers.set_settings(&config, &authorized);
        assert_eq!(peers.transform(mac, tick(0, 120)), tick(0, 120));
    }

    #[test]
    fn enables_inversion_only_for_literal_one() {
        assert!(!incoming_vertical_scroll_inversion_enabled(None));
        assert!(incoming_vertical_scroll_inversion_enabled(Some(
            OsStr::new("1")
        )));
        for value in ["", "0", "true", "01", " 1", "1 "] {
            assert!(!incoming_vertical_scroll_inversion_enabled(Some(
                OsStr::new(value)
            )));
        }
    }

    #[test]
    fn reverses_continuous_and_discrete_vertical_scroll() {
        assert_eq!(invert_incoming_vertical_scroll(axis(0, 0.5)), axis(0, -0.5));
        assert_eq!(invert_incoming_vertical_scroll(axis(0, -3.5)), axis(0, 3.5));
        assert_eq!(invert_incoming_vertical_scroll(tick(0, 40)), tick(0, -40));
        assert_eq!(invert_incoming_vertical_scroll(tick(0, -120)), tick(0, 120));
    }

    #[test]
    fn reverses_signed_zero_and_saturates_the_minimum_discrete_value() {
        for value in [-0.0_f64, 0.0] {
            let Event::Pointer(PointerEvent::Axis {
                value: inverted, ..
            }) = invert_incoming_vertical_scroll(axis(0, value))
            else {
                panic!("expected a continuous axis event");
            };
            assert_eq!(inverted.to_bits(), (-value).to_bits());
        }
        assert_eq!(invert_incoming_vertical_scroll(tick(0, 0)), tick(0, 0));
        assert_eq!(
            invert_incoming_vertical_scroll(tick(0, i32::MIN)),
            tick(0, i32::MAX)
        );
    }

    #[test]
    fn passes_through_horizontal_and_non_scroll_events() {
        let events = [
            axis(1, 0.5),
            tick(1, -120),
            Event::Pointer(PointerEvent::Motion {
                time: 7,
                dx: 2.0,
                dy: -9.0,
            }),
            Event::Pointer(PointerEvent::Button {
                time: 8,
                button: BTN_LEFT,
                state: 1,
            }),
            Event::Keyboard(KeyboardEvent::Key {
                time: 9,
                key: 30,
                state: 1,
            }),
            Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 1,
                latched: 0,
                locked: 0,
                group: 0,
            }),
        ];
        for event in events {
            assert_eq!(invert_incoming_vertical_scroll(event), event);
        }
    }
}
