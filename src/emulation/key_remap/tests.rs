use super::*;
use input_event::BTN_LEFT;

const LEFT_CTRL: u32 = Linux::KeyLeftCtrl as u32;
const LEFT_SUPER: u32 = Linux::KeyLeftMeta as u32;
const RIGHT_SUPER: u32 = Linux::KeyRightMeta as u32;
const C: u32 = Linux::KeyC as u32;
const V: u32 = Linux::KeyV as u32;
const RIGHT_CTRL: u32 = Linux::KeyRightCtrl as u32;
const SHIFT: u32 = Linux::KeyLeftShift as u32;
const L: u32 = Linux::KeyL as u32;
const X: u32 = Linux::KeyX as u32;
const CAPS: u32 = Linux::KeyCapsLock as u32;
const LOCK: u32 = MOD_LOCK;

fn key(time: u32, key: u32, state: u8) -> Event {
    Event::Keyboard(KeyboardEvent::Key { time, key, state })
}

fn mods(depressed: u32) -> Event {
    Modifiers::default().with_depressed(depressed)
}

fn button(time: u32, state: u32) -> Event {
    Event::Pointer(PointerEvent::Button {
        time,
        button: BTN_LEFT,
        state,
    })
}

fn ctrl_key(time: u32, state: u8) -> Event {
    key(time, LEFT_CTRL, state)
}

fn check_steps(steps: &[(Event, &[Event])]) {
    check_rules(&legacy_rules(), steps);
}

fn check_rules(rules: &Rules, steps: &[(Event, &[Event])]) {
    let mut remapper = Remapper::default();
    for &(input, expected) in steps {
        let mut output = Vec::new();
        remapper.consume(rules, input, |event| output.push(event));
        assert_eq!(output, expected, "on {input:?}");
    }
}

fn peers_with_legacy(value: Option<&str>) -> PeerRemaps {
    PeerRemaps::new(&IncomingKeyRemaps::new(), &HashMap::new(), value)
}

#[test]
fn parses_comma_separated_fingerprints() {
    for value in [None, Some(""), Some("\t, ,\n")] {
        assert!(peers_with_legacy(value).legacy_fingerprints.is_empty());
    }
    assert_eq!(
        peers_with_legacy(Some("AA:bB")).legacy_fingerprints,
        HashSet::from([String::from("aa:bb")])
    );
    assert_eq!(
        peers_with_legacy(Some(" AA:BB,  ,cc:dD \n,aa:bb ")).legacy_fingerprints,
        HashSet::from([String::from("aa:bb"), String::from("cc:dd"),])
    );
}

#[test]
fn repeats_copy_and_paste_during_one_super_hold() {
    check_steps(&[
        (key(1, LEFT_SUPER, 1), &[]),
        (mods(MOD_SUPER), &[]),
        (
            key(2, C, 1),
            &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
        ),
        (key(3, C, 2), &[key(3, C, 2)]),
        (key(4, C, 0), &[key(4, C, 0)]),
        (key(5, C, 1), &[key(5, C, 1)]),
        (key(6, C, 0), &[key(6, C, 0)]),
        (key(7, V, 1), &[key(7, V, 1)]),
        (key(8, V, 0), &[key(8, V, 0)]),
        (key(9, LEFT_SUPER, 0), &[ctrl_key(9, 0), mods(0)]),
        (mods(0), &[mods(0)]),
    ]);
}

#[test]
fn releases_ctrl_with_right_super_before_the_letter_is_released() {
    check_steps(&[
        (key(1, RIGHT_SUPER, 1), &[]),
        (
            key(2, V, 1),
            &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, V, 1)],
        ),
        (key(3, RIGHT_SUPER, 0), &[ctrl_key(3, 0), mods(0)]),
        (key(4, V, 0), &[key(4, V, 0)]),
        (key(5, C, 1), &[key(5, C, 1)]),
    ]);
}

#[test]
fn maps_a_super_hold_reported_only_as_modifiers() {
    check_steps(&[
        (key(1, LEFT_SUPER, 0), &[key(1, LEFT_SUPER, 0)]),
        (mods(MOD_SUPER), &[]),
        (
            key(2, C, 1),
            &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
        ),
        (mods(MOD_SUPER), &[mods(MOD_CTRL)]),
        (key(3, C, 0), &[key(3, C, 0)]),
        (mods(0), &[ctrl_key(0, 0), mods(0)]),
        (key(4, V, 1), &[key(4, V, 1)]),
    ]);
}

#[test]
fn preserves_super_shortcuts_and_clicks() {
    let super_down = key(1, LEFT_SUPER, 1);
    let super_up = key(4, LEFT_SUPER, 0);
    for (down, up) in [
        (key(2, L, 1), key(3, L, 0)),
        (
            key(2, Linux::KeyTab as u32, 1),
            key(3, Linux::KeyTab as u32, 0),
        ),
        (
            key(2, Linux::KeySpace as u32, 1),
            key(3, Linux::KeySpace as u32, 0),
        ),
        (button(2, 1), button(3, 0)),
    ] {
        check_steps(&[
            (super_down, &[]),
            (mods(MOD_SUPER), &[]),
            (down, &[super_down, mods(MOD_SUPER), down]),
            (up, &[up]),
            (super_up, &[super_up]),
            (mods(0), &[mods(0)]),
        ]);
    }
    check_steps(&[
        (super_down, &[]),
        (key(2, SHIFT, 1), &[super_down, key(2, SHIFT, 1)]),
        (mods(MOD_SUPER | MOD_SHIFT), &[mods(MOD_SUPER | MOD_SHIFT)]),
        (key(3, C, 1), &[key(3, C, 1)]),
        (key(4, C, 0), &[key(4, C, 0)]),
        (key(5, SHIFT, 0), &[key(5, SHIFT, 0)]),
        (mods(MOD_SUPER), &[mods(MOD_SUPER)]),
        (key(6, LEFT_SUPER, 0), &[key(6, LEFT_SUPER, 0)]),
        (mods(0), &[mods(0)]),
    ]);
}

#[test]
fn passes_through_when_a_conflict_is_reported_in_the_modifier_mask() {
    for conflict in [MOD_SHIFT, MOD_CTRL, MOD_ALT] {
        let conflicting = mods(MOD_SUPER | conflict);
        let super_down = key(1, LEFT_SUPER, 1);
        let c_down = key(2, C, 1);
        check_steps(&[(conflicting, &[conflicting]), (c_down, &[c_down])]);
        check_steps(&[
            (super_down, &[]),
            (mods(MOD_SUPER), &[]),
            (conflicting, &[super_down, conflicting]),
            (c_down, &[c_down]),
        ]);
    }
}

#[test]
fn physical_ctrl_keys_are_independent_and_never_share_an_injected_press() {
    check_steps(&[
        (key(1, LEFT_CTRL, 1), &[key(1, LEFT_CTRL, 1)]),
        (key(2, RIGHT_CTRL, 1), &[key(2, RIGHT_CTRL, 1)]),
        (key(3, LEFT_CTRL, 0), &[key(3, LEFT_CTRL, 0)]),
        (key(4, LEFT_SUPER, 1), &[key(4, LEFT_SUPER, 1)]),
        (key(5, RIGHT_CTRL, 0), &[key(5, RIGHT_CTRL, 0)]),
        (mods(MOD_SUPER), &[mods(MOD_SUPER)]),
        (key(6, C, 1), &[key(6, C, 1)]),
        (key(7, C, 0), &[key(7, C, 0)]),
        (key(8, LEFT_SUPER, 0), &[key(8, LEFT_SUPER, 0)]),
    ]);
    let super_down = key(1, LEFT_SUPER, 1);
    check_steps(&[
        (super_down, &[]),
        (
            key(2, C, 1),
            &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
        ),
        (
            key(3, LEFT_CTRL, 1),
            &[
                ctrl_key(3, 0),
                super_down,
                mods(MOD_SUPER),
                key(3, LEFT_CTRL, 1),
            ],
        ),
        (key(4, LEFT_SUPER, 0), &[key(4, LEFT_SUPER, 0)]),
        (key(5, C, 0), &[key(5, C, 0)]),
        (key(6, LEFT_CTRL, 0), &[key(6, LEFT_CTRL, 0)]),
    ]);
}

#[test]
fn restores_super_for_other_keys_or_buttons_after_copy() {
    let super_down = key(1, LEFT_SUPER, 1);
    for (down, up) in [(key(4, X, 1), key(5, X, 0)), (button(4, 1), button(5, 0))] {
        check_steps(&[
            (super_down, &[]),
            (
                key(2, C, 1),
                &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
            ),
            (key(3, C, 0), &[key(3, C, 0)]),
            (down, &[ctrl_key(4, 0), super_down, mods(MOD_SUPER), down]),
            (up, &[up]),
            (key(6, LEFT_SUPER, 0), &[key(6, LEFT_SUPER, 0)]),
            (key(7, C, 1), &[key(7, C, 1)]),
        ]);
    }
}

#[test]
fn restores_super_when_a_conflicting_modifier_is_added_after_copy() {
    let super_down = key(1, LEFT_SUPER, 1);
    for conflict in [MOD_SHIFT, MOD_CTRL, MOD_ALT] {
        let conflicting = mods(MOD_SUPER | conflict);
        check_steps(&[
            (super_down, &[]),
            (
                key(2, C, 1),
                &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
            ),
            (conflicting, &[ctrl_key(0, 0), super_down, conflicting]),
            (key(3, C, 0), &[key(3, C, 0)]),
            (mods(conflict), &[key(0, LEFT_SUPER, 0), mods(conflict)]),
            (key(4, LEFT_SUPER, 0), &[key(4, LEFT_SUPER, 0)]),
        ]);
    }
}

#[test]
fn preserves_caps_lock_and_other_modifier_fields() {
    let fields = Modifiers {
        depressed: 0,
        latched: 1 << 4,
        locked: LOCK,
        group: 2,
    };
    check_steps(&[
        (fields.with_depressed(LOCK), &[fields.with_depressed(LOCK)]),
        (key(1, LEFT_SUPER, 1), &[]),
        (fields.with_depressed(MOD_SUPER | LOCK), &[]),
        (
            key(2, C, 1),
            &[
                ctrl_key(2, 1),
                fields.with_depressed(MOD_CTRL | LOCK),
                key(2, C, 1),
            ],
        ),
        (key(3, C, 0), &[key(3, C, 0)]),
        (
            key(4, LEFT_SUPER, 0),
            &[ctrl_key(4, 0), fields.with_depressed(LOCK)],
        ),
    ]);
}

#[test]
fn lock_key_events_do_not_interrupt_the_chord() {
    let super_down = key(1, LEFT_SUPER, 1);
    let super_up = key(6, LEFT_SUPER, 0);
    let caps_down = key(2, CAPS, 1);
    let caps_up = key(5, CAPS, 0);
    // While the chord is pending, a lock key is neither the chord's key nor
    // the end of the hold, whether or not the lock bit is reported as pressed.
    for (reported, remapped, released) in [
        (mods(MOD_SUPER | LOCK), mods(MOD_CTRL | LOCK), mods(LOCK)),
        (mods(MOD_SUPER), mods(MOD_CTRL), mods(0)),
    ] {
        check_steps(&[
            (super_down, &[]),
            (mods(MOD_SUPER), &[]),
            (caps_down, &[caps_down]),
            (reported, &[]),
            (key(3, C, 1), &[ctrl_key(3, 1), remapped, key(3, C, 1)]),
            (key(4, C, 0), &[key(4, C, 0)]),
            (caps_up, &[caps_up]),
            (super_up, &[ctrl_key(6, 0), released]),
        ]);
    }
    // A lock key during an active remap keeps the synthetic modifier held.
    check_steps(&[
        (super_down, &[]),
        (mods(MOD_SUPER), &[]),
        (
            key(3, C, 1),
            &[ctrl_key(3, 1), mods(MOD_CTRL), key(3, C, 1)],
        ),
        (caps_down, &[caps_down]),
        (key(4, C, 0), &[key(4, C, 0)]),
        (key(5, C, 1), &[key(5, C, 1)]),
        (key(7, C, 0), &[key(7, C, 0)]),
        (caps_up, &[caps_up]),
        (key(6, LEFT_SUPER, 0), &[ctrl_key(6, 0), mods(0)]),
    ]);
}

#[test]
fn ignores_bare_super_taps_in_both_release_orders() {
    let super_down = key(1, LEFT_SUPER, 1);
    let super_up = key(2, LEFT_SUPER, 0);
    check_steps(&[
        (super_down, &[]),
        (mods(MOD_SUPER), &[]),
        (super_up, &[]),
        (mods(0), &[mods(0)]),
        (key(3, C, 1), &[key(3, C, 1)]),
    ]);
    check_steps(&[
        (mods(MOD_SUPER), &[]),
        (super_down, &[]),
        (mods(0), &[mods(0)]),
        (super_up, &[super_up]),
        (key(3, C, 1), &[key(3, C, 1)]),
    ]);
}

#[test]
fn motion_preserves_the_active_state() {
    let motion = Event::Pointer(PointerEvent::Motion {
        time: 2,
        dx: 1.0,
        dy: 1.0,
    });
    check_steps(&[
        (key(1, LEFT_SUPER, 1), &[]),
        (motion, &[motion]),
        (
            key(4, C, 1),
            &[ctrl_key(4, 1), mods(MOD_CTRL), key(4, C, 1)],
        ),
        (motion, &[motion]),
        (key(5, C, 0), &[key(5, C, 0)]),
        (key(6, LEFT_SUPER, 0), &[ctrl_key(6, 0), mods(0)]),
    ]);
}

#[test]
fn scroll_restores_super_and_avoids_synthetic_ctrl_zoom() {
    let super_down = key(1, LEFT_SUPER, 1);
    let axis = Event::Pointer(PointerEvent::Axis {
        time: 3,
        axis: 0,
        value: -0.5,
    });
    let step = Event::Pointer(PointerEvent::AxisDiscrete120 {
        axis: 0,
        value: -120,
    });
    for (scroll, release_time) in [(axis, 3), (step, 0)] {
        // Pending + scroll -> flush Super and pass through.
        check_steps(&[
            (super_down, &[]),
            (mods(MOD_SUPER), &[]),
            (scroll, &[super_down, mods(MOD_SUPER), scroll]),
            (key(4, LEFT_SUPER, 0), &[key(4, LEFT_SUPER, 0)]),
            (mods(0), &[mods(0)]),
        ]);
        // RemappedCtrl + scroll -> release synthetic Ctrl first, restore Super.
        check_steps(&[
            (super_down, &[]),
            (mods(MOD_SUPER), &[]),
            (
                key(2, C, 1),
                &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
            ),
            (key(2, C, 0), &[key(2, C, 0)]),
            (
                scroll,
                &[
                    ctrl_key(release_time, 0),
                    super_down,
                    mods(MOD_SUPER),
                    scroll,
                ],
            ),
            (key(4, LEFT_SUPER, 0), &[key(4, LEFT_SUPER, 0)]),
            (mods(0), &[mods(0)]),
        ]);
    }
}

fn consume(remaps: &mut PeerRemaps, addr: SocketAddr, event: Event) -> Vec<Event> {
    let mut output = Vec::new();
    remaps.consume(addr, event, |event| output.push(event));
    output
}

#[test]
fn only_remaps_matching_peers_and_keeps_their_states_separate() {
    let first = "127.0.0.1:1001".parse().unwrap();
    let second = "127.0.0.1:1002".parse().unwrap();
    let other = "127.0.0.1:1003".parse().unwrap();
    let mut remaps = peers_with_legacy(Some("aa:BB, CC:dd"));
    let super_down = key(1, LEFT_SUPER, 1);
    let c_down = key(2, C, 1);
    assert_eq!(consume(&mut remaps, first, super_down), [super_down]);
    remaps.cache_peer(first, "Aa:Bb");
    remaps.cache_peer(second, "cc:dd");
    remaps.cache_peer(other, "aa:bc");
    assert!(consume(&mut remaps, first, super_down).is_empty());
    assert_eq!(consume(&mut remaps, second, c_down), [c_down]);
    assert_eq!(consume(&mut remaps, other, super_down), [super_down]);
    assert_eq!(consume(&mut remaps, other, c_down), [c_down]);
    assert_eq!(
        consume(&mut remaps, first, c_down),
        [ctrl_key(2, 1), mods(MOD_CTRL), c_down]
    );
}

#[test]
fn peer_removal_forgets_identity_and_discards_active_chords() {
    let addr = "127.0.0.1:1001".parse().unwrap();
    let mut remaps = peers_with_legacy(Some("aa:bb"));
    let super_down = key(1, LEFT_SUPER, 1);
    let c_down = key(2, C, 1);
    remaps.cache_peer(addr, "aa:bb");
    assert!(consume(&mut remaps, addr, super_down).is_empty());
    assert_eq!(
        consume(&mut remaps, addr, c_down),
        [ctrl_key(2, 1), mods(MOD_CTRL), c_down]
    );
    // Leave and timeout release the old handle after removing the remapper.
    assert!(remaps.remove_peer(addr));
    assert_eq!(consume(&mut remaps, addr, super_down), [super_down]);
    remaps.cache_peer(addr, "aa:bb");
    assert_eq!(consume(&mut remaps, addr, c_down), [c_down]);
    assert!(consume(&mut remaps, addr, super_down).is_empty());
    assert!(remaps.cache_peer(addr, "cc:dd"));
    assert_eq!(consume(&mut remaps, addr, super_down), [super_down]);
}

#[test]
fn emulation_reset_forgets_all_chords_but_keeps_peer_identities() {
    let first = "127.0.0.1:1001".parse().unwrap();
    let second = "127.0.0.1:1002".parse().unwrap();
    let mut remaps = peers_with_legacy(Some("aa:bb"));
    let super_down = key(1, LEFT_SUPER, 1);
    let c_down = key(2, C, 1);
    remaps.cache_peer(first, "aa:bb");
    remaps.cache_peer(second, "aa:bb");
    assert!(consume(&mut remaps, first, super_down).is_empty());
    assert!(consume(&mut remaps, second, super_down).is_empty());
    assert_eq!(
        consume(&mut remaps, second, c_down),
        [ctrl_key(2, 1), mods(MOD_CTRL), c_down]
    );
    remaps.reset();
    for addr in [first, second] {
        assert_eq!(consume(&mut remaps, addr, c_down), [c_down]);
        let c_up = key(2, C, 0);
        assert_eq!(consume(&mut remaps, addr, c_up), [c_up]);
        assert!(consume(&mut remaps, addr, super_down).is_empty());
        assert_eq!(
            consume(&mut remaps, addr, c_down),
            [ctrl_key(2, 1), mods(MOD_CTRL), c_down]
        );
    }
}

#[test]
fn restores_key_only_modifiers_alongside_the_last_caps_lock_mask() {
    let super_down = key(1, LEFT_SUPER, 1);
    let fields = Modifiers {
        locked: LOCK,
        ..Modifiers::default()
    };
    check_steps(&[
        (fields.with_depressed(LOCK), &[fields.with_depressed(LOCK)]),
        (super_down, &[]),
        (
            key(2, L, 1),
            &[
                super_down,
                fields.with_depressed(LOCK | MOD_SUPER),
                key(2, L, 1),
            ],
        ),
        (key(3, LEFT_SUPER, 0), &[key(3, LEFT_SUPER, 0)]),
    ]);
}

#[test]
fn shared_target_stays_down_until_both_source_keys_are_released() {
    let mut rules = custom_rules();
    rules.insert(
        Combo {
            mods: MOD_SUPER,
            key: V,
        },
        Combo { mods: 0, key: HOME },
    );
    check_rules(
        &rules,
        &[
            (key(1, LEFT_SUPER, 1), &[]),
            (key(2, LEFT, 1), &[mods(0), key(2, HOME, 1)]),
            (key(3, V, 1), &[key(3, HOME, 1)]),
            (key(4, LEFT, 0), &[]),
            (
                key(5, HOME, 1),
                &[key(1, LEFT_SUPER, 1), mods(MOD_SUPER), key(5, HOME, 1)],
            ),
            (key(6, V, 0), &[]),
            (key(7, HOME, 0), &[key(7, HOME, 0)]),
        ],
    );
}

const Z: u32 = Linux::KeyZ as u32;
const LEFT: u32 = Linux::KeyLeft as u32;
const HOME: u32 = Linux::KeyHome as u32;

fn custom_rules() -> Rules {
    [
        ("Super+C", "Ctrl+C"),
        ("Super+Shift+Z", "Ctrl+Shift+Z"),
        ("Super+Left", "Home"),
    ]
    .into_iter()
    .map(|(source, target)| {
        (
            Combo::parse(source, true).unwrap(),
            Combo::parse(target, false).unwrap(),
        )
    })
    .collect()
}

#[test]
fn parses_aliases_and_linux_key_names() {
    for name in ["Super", "Meta", "Cmd", "Command", "Win"] {
        assert_eq!(
            Combo::parse(&format!(" {name} + kEyC "), true).unwrap(),
            Combo {
                mods: MOD_SUPER,
                key: C
            }
        );
    }
    for (name, mods) in [
        ("cTrL", MOD_CTRL),
        ("Control", MOD_CTRL),
        ("Alt", MOD_ALT),
        ("Option", MOD_ALT),
        ("Opt", MOD_ALT),
        ("Shift", MOD_SHIFT),
    ] {
        assert_eq!(
            Combo::parse(&format!("{name}+V"), true).unwrap(),
            Combo { mods, key: V }
        );
    }
    assert_eq!(
        Combo::parse("sHiFt+Cmd+KeyZ", true).unwrap(),
        Combo {
            mods: MOD_SHIFT | MOD_SUPER,
            key: Z
        }
    );
    for (name, key) in [
        ("Home", Linux::KeyHome),
        ("Return", Linux::KeyEnter),
        ("Escape", Linux::KeyEsc),
        ("Del", Linux::KeyDelete),
        ("PgUp", Linux::KeyPageUp),
        ("PgDn", Linux::KeyPageDown),
        ("0", Linux::Key0),
        ("F12", Linux::KeyF12),
        ("Semicolon", Linux::KeySemicolon),
        ("LeftBrace", Linux::KeyLeftBrace),
        ("KeyBackspace", Linux::KeyBackspace),
    ] {
        assert_eq!(
            Combo::parse(name, false).unwrap(),
            Combo {
                mods: 0,
                key: key as u32
            }
        );
    }
}

#[test]
fn skips_invalid_rules_without_losing_valid_rules() {
    let config = IncomingKeyRemaps::from([(
        "Mac".into(),
        [
            ("Super+C", "Ctrl+C"),
            ("Super+V", "Ctrl+Ctrl+V"),
            ("A", "Home"),
            ("Hyper+B", "C"),
            ("Cmd+", "C"),
            ("+D", "C"),
            ("Super+LeftCtrl", "C"),
            ("Super+CapsLock", "C"),
            ("Super+A+B", "C"),
            ("Super+Z", "KeyUnknownName"),
            ("Super+L", "Shift"),
            ("Super+P", "KeyReserved"),
            ("Super+Q", "KeyCount"),
        ]
        .map(|(source, target)| (source.into(), target.into()))
        .into(),
    )]);
    assert_eq!(
        parse_rules(&config)["mac"],
        Rules::from([(
            Combo {
                mods: MOD_SUPER,
                key: C
            },
            Combo {
                mods: MOD_CTRL,
                key: C
            }
        )])
    );
}

#[test]
fn defers_multiple_source_modifiers_and_releases_output_when_the_source_changes() {
    check_rules(
        &custom_rules(),
        &[
            (key(1, SHIFT, 1), &[]),
            (key(2, LEFT_SUPER, 1), &[]),
            (
                key(3, Z, 1),
                &[
                    key(1, SHIFT, 1),
                    ctrl_key(3, 1),
                    mods(MOD_CTRL | MOD_SHIFT),
                    key(3, Z, 1),
                ],
            ),
            (
                key(4, SHIFT, 0),
                &[key(4, SHIFT, 0), ctrl_key(4, 0), mods(0)],
            ),
            (key(5, Z, 0), &[key(5, Z, 0)]),
            (
                key(6, C, 1),
                &[ctrl_key(6, 1), mods(MOD_CTRL), key(6, C, 1)],
            ),
            (key(7, C, 0), &[key(7, C, 0)]),
            (key(8, LEFT_SUPER, 0), &[ctrl_key(8, 0), mods(0)]),
        ],
    );
}

#[test]
fn changes_target_modifiers_and_releases_the_translated_key_after_super_goes_up() {
    check_rules(
        &custom_rules(),
        &[
            (key(1, LEFT_SUPER, 1), &[]),
            (
                key(2, C, 1),
                &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
            ),
            (key(3, C, 0), &[key(3, C, 0)]),
            (key(4, LEFT, 1), &[ctrl_key(4, 0), mods(0), key(4, HOME, 1)]),
            (key(5, LEFT, 2), &[key(5, HOME, 2)]),
            (
                key(6, C, 1),
                &[ctrl_key(6, 1), mods(MOD_CTRL), key(6, C, 1)],
            ),
            (key(7, C, 0), &[key(7, C, 0)]),
            (key(8, LEFT, 2), &[ctrl_key(8, 0), mods(0), key(8, HOME, 2)]),
            (key(9, LEFT_SUPER, 0), &[mods(0)]),
            (key(10, LEFT, 0), &[key(10, HOME, 0)]),
        ],
    );
}

#[test]
fn mask_and_key_releases_keep_left_and_right_source_modifiers_independent() {
    check_steps(&[
        (key(1, LEFT_SUPER, 1), &[]),
        (mods(MOD_SUPER), &[]),
        (key(2, RIGHT_SUPER, 1), &[]),
        (
            key(3, V, 1),
            &[ctrl_key(3, 1), mods(MOD_CTRL), key(3, V, 1)],
        ),
        (key(4, LEFT_SUPER, 0), &[]),
        (mods(MOD_SUPER), &[mods(MOD_CTRL)]),
        (mods(0), &[ctrl_key(0, 0), mods(0)]),
        (key(5, RIGHT_SUPER, 0), &[key(5, RIGHT_SUPER, 0)]),
        (key(6, V, 0), &[key(6, V, 0)]),
    ]);
}

#[test]
fn real_modifier_does_not_share_a_press_with_the_same_synthetic_key() {
    check_rules(
        &custom_rules(),
        &[
            (key(1, LEFT_SUPER, 1), &[]),
            (
                key(2, C, 1),
                &[ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)],
            ),
            (key(3, SHIFT, 1), &[ctrl_key(3, 0), mods(0)]),
            (
                key(4, Z, 1),
                &[
                    key(3, SHIFT, 1),
                    ctrl_key(4, 1),
                    mods(MOD_CTRL | MOD_SHIFT),
                    key(4, Z, 1),
                ],
            ),
            (
                key(5, LEFT_CTRL, 1),
                &[
                    ctrl_key(5, 0),
                    key(1, LEFT_SUPER, 1),
                    mods(MOD_SUPER | MOD_SHIFT),
                    ctrl_key(5, 1),
                ],
            ),
            (key(6, LEFT_CTRL, 0), &[ctrl_key(6, 0)]),
        ],
    );
}

#[test]
fn resolves_legacy_then_label_then_fingerprint_rules() {
    let config = toml::from_str(
        r#"
        [" mAc "]
        "Cmd+KeyC" = "Home"
        "Meta+V" = "End"
        "Super+Backspace" = "Ctrl+Backspace"

        [" Aa:bB "]
        "Super+C" = "Shift+Left"
    "#,
    )
    .unwrap();
    let authorized = HashMap::from([
        (" aa:BB ".into(), " MAC ".into()),
        ("cc:dd".into(), "Mac".into()),
    ]);
    let mut peers = PeerRemaps::new(&config, &authorized, Some(" AA:bb, ee:FF "));
    let addr = "127.0.0.1:1001".parse().unwrap();
    for (fingerprint, c_target, v_target, extra) in [
        ("AA:BB", "Shift+Left", "End", true),
        ("cc:dd", "Home", "End", true),
        ("ee:ff", "Ctrl+C", "Ctrl+V", false),
    ] {
        peers.cache_peer(addr, fingerprint);
        let rules = &peers.peers[&addr].rules;
        assert_eq!(
            rules[&Combo::parse("Super+C", true).unwrap()],
            Combo::parse(c_target, false).unwrap()
        );
        assert_eq!(
            rules[&Combo::parse("Super+V", true).unwrap()],
            Combo::parse(v_target, false).unwrap()
        );
        assert_eq!(
            rules.contains_key(&Combo::parse("Super+Backspace", true).unwrap()),
            extra
        );
    }
}

#[test]
fn label_rules_belong_to_the_peer_with_that_fingerprint() {
    let config = toml::from_str(
        r#"
        [" Mac "]
        "Super+C" = "Home"

        ["aa:bb"]
        "Super+C" = "Ctrl+C"
        "Super+V" = "Ctrl+V"
    "#,
    )
    .unwrap();
    let mut peers = PeerRemaps::new(&config, &HashMap::new(), None);
    let addr = "127.0.0.1:1001".parse().unwrap();
    let other = "127.0.0.1:1002".parse().unwrap();
    peers.cache_peer(addr, "11:22");
    peers.cache_peer(other, "aa:bb");
    let source = Combo::parse("Super+C", true).unwrap();
    let ctrl_c = Combo::parse("Ctrl+C", false).unwrap();
    let home = Combo::parse("Home", false).unwrap();
    let mut released = Vec::new();
    // A label that names another authorized fingerprint belongs to that peer.
    let authorized = HashMap::from([
        ("11:22".into(), " Aa:Bb ".into()),
        ("aa:bb".into(), "Mac".into()),
    ]);
    peers.set_rules(&config, &authorized, |addr| released.push(addr));
    assert!(released.is_empty());
    assert!(peers.peers[&addr].rules.is_empty());
    assert_eq!(peers.peers[&other].rules.len(), 2);
    // The same holds for a peer that connects with that label.
    peers.remove_peer(addr);
    peers.cache_peer(addr, " 11:22 ");
    assert!(peers.peers[&addr].rules.is_empty());
    // It is a plain name once no authorized fingerprint has it.
    let authorized = HashMap::from([("11:22".into(), "Aa:Bb".into())]);
    peers.set_rules(&config, &authorized, |addr| released.push(addr));
    assert_eq!(released, [addr]);
    assert_eq!(peers.peers[&addr].rules.len(), 2);
    assert_eq!(peers.peers[&addr].rules[&source], ctrl_c);
    assert_eq!(peers.peers[&other].rules[&source], ctrl_c);
    // A plain label still selects its table.
    let authorized = HashMap::from([("11:22".into(), " Mac ".into())]);
    peers.set_rules(&config, &authorized, |addr| released.push(addr));
    assert_eq!(released, [addr, addr]);
    assert_eq!(peers.peers[&addr].rules, Rules::from([(source, home)]));
    // Its own fingerprint still takes precedence over the label.
    peers.remove_peer(addr);
    peers.cache_peer(addr, "AA:BB");
    assert_eq!(peers.peers[&addr].rules.len(), 2);
    assert_eq!(peers.peers[&addr].rules[&source], ctrl_c);
}

#[test]
fn reload_releases_only_peers_whose_resolved_rules_change() {
    let addr = "127.0.0.1:1001".parse().unwrap();
    let other = "127.0.0.1:1002".parse().unwrap();
    let config = toml::from_str(
        "[Mac]
'Super+C' = 'Home'",
    )
    .unwrap();
    let mut peers = peers_with_legacy(Some("aa:bb,cc:dd"));
    peers.cache_peer(addr, "aa:bb");
    peers.cache_peer(other, "cc:dd");
    for peer in [addr, other] {
        assert!(consume(&mut peers, peer, key(1, LEFT_SUPER, 1)).is_empty());
        assert_eq!(
            consume(&mut peers, peer, key(2, C, 1)),
            [ctrl_key(2, 1), mods(MOD_CTRL), key(2, C, 1)]
        );
    }
    let mut released = Vec::new();
    peers.set_rules(&config, &HashMap::new(), |addr| released.push(addr));
    assert!(released.is_empty());
    let authorized = HashMap::from([("aa:bb".into(), "Mac".into())]);
    peers.set_rules(&config, &authorized, |addr| released.push(addr));
    assert_eq!(released, [addr]);
    assert_eq!(
        consume(&mut peers, other, key(3, LEFT_SUPER, 0)),
        [ctrl_key(3, 0), mods(0)]
    );
    assert_eq!(
        consume(&mut peers, addr, key(3, LEFT_SUPER, 0)),
        [key(3, LEFT_SUPER, 0)]
    );
    assert!(consume(&mut peers, addr, key(4, LEFT_SUPER, 1)).is_empty());
    assert_eq!(
        consume(&mut peers, addr, key(5, C, 1)),
        [mods(0), key(5, HOME, 1)]
    );
    peers.set_rules(&IncomingKeyRemaps::new(), &authorized, |addr| {
        released.push(addr)
    });
    assert_eq!(released, [addr, addr]);
}
