//! Modifier ownership for the single macOS input queue. A viewer can release
//! its own hold, but only the last owner sends a physical key-up.
use hbb_common::{
    keyboard::{
        KEYBOARD_MODIFIER_ALT as ALT, KEYBOARD_MODIFIER_CONTROL as CTRL,
        KEYBOARD_MODIFIER_META as META, KEYBOARD_MODIFIER_SHIFT as SHIFT,
    },
    message_proto::{key_event, ControlKey, KeyEvent, KeyboardMode},
    protobuf::EnumOrUnknown,
};
use rdev::Key;
use std::{collections::BTreeMap, time::Instant};

const KEYS: [(Key, u32); 8] = [
    (Key::ControlLeft, CTRL),
    (Key::ControlRight, CTRL),
    (Key::ShiftLeft, SHIFT),
    (Key::ShiftRight, SHIFT),
    (Key::Alt, ALT),
    (Key::AltGr, ALT),
    (Key::MetaLeft, META),
    (Key::MetaRight, META),
];

fn control_modifier(key: ControlKey) -> Option<Key> {
    Some(match key {
        ControlKey::Control => Key::ControlLeft,
        ControlKey::RControl => Key::ControlRight,
        ControlKey::Shift => Key::ShiftLeft,
        ControlKey::RShift => Key::ShiftRight,
        ControlKey::Alt | ControlKey::Menu => Key::Alt,
        ControlKey::RAlt => Key::AltGr,
        ControlKey::Meta => Key::MetaLeft,
        ControlKey::RWin => Key::MetaRight,
        _ => return None,
    })
}

pub(super) fn snapshot(keys: &[EnumOrUnknown<ControlKey>]) -> u32 {
    keys.iter()
        .filter_map(|key| control_modifier(key.enum_value().ok()?))
        .filter_map(|key| KEYS.iter().find(|(k, _)| *k == key))
        .fold(0, |mask, (_, group)| mask | group)
}

pub(super) fn is_modifier(event: &KeyEvent) -> bool {
    modifier_index(event).is_some()
}

fn modifier_index(event: &KeyEvent) -> Option<usize> {
    let key = match (&event.union, event.mode.enum_value_or_default()) {
        (Some(key_event::Union::Chr(code)), KeyboardMode::Map | KeyboardMode::Translate) => {
            let code = u16::try_from(*code).ok()?;
            rdev::macos_key_from_code(code.into())
        }
        (Some(key_event::Union::ControlKey(ck)), KeyboardMode::Legacy | KeyboardMode::Auto) => {
            control_modifier(ck.enum_value().ok()?)?
        }
        _ => return None,
    };
    KEYS.iter().position(|(k, _)| *k == key)
}

#[derive(Default)]
pub(super) struct Modifiers {
    owners: BTreeMap<i32, [Option<Instant>; KEYS.len()]>,
}

impl Modifiers {
    fn held(&self, index: usize) -> bool {
        self.owners.values().any(|keys| keys[index].is_some())
    }

    pub(super) fn mask(&self, conn: i32) -> u32 {
        let Some(keys) = self.owners.get(&conn) else {
            return 0;
        };
        keys.iter().zip(KEYS).fold(
            0,
            |mask, (since, (_, group))| {
                if since.is_some() {
                    mask | group
                } else {
                    mask
                }
            },
        )
    }

    // Called after permission checks, on the same queue that posts the events.
    // A one-shot press is already a complete tap, unlike a held native down.
    pub(super) fn handle(
        &mut self,
        conn: i32,
        event: &KeyEvent,
        now: Instant,
        mut emit: impl FnMut(Key, bool),
    ) -> bool {
        let Some(index) = modifier_index(event) else {
            return false;
        };
        let key = KEYS[index].0;
        let held = self.held(index);
        if event.press {
            if !held {
                emit(key, true);
                emit(key, false);
            }
        } else if event.down {
            self.owners.entry(conn).or_default()[index] = Some(now);
            if !held {
                emit(key, true);
            }
        } else if let Some(keys) = self.owners.get_mut(&conn) {
            if keys[index].take().is_some() {
                if keys.iter().all(Option::is_none) {
                    self.owners.remove(&conn);
                }
                if !self.held(index) {
                    emit(key, false);
                }
            }
        }
        true
    }

    pub(super) fn reconcile(&mut self, conn: i32, mask: u32, emit: impl FnMut(Key, bool)) {
        self.release_where(|id, group, _| id == conn && mask & group == 0, emit);
    }

    pub(super) fn expire(&mut self, cutoff: Instant, emit: impl FnMut(Key, bool)) {
        self.release_where(|_, _, since| since <= cutoff, emit);
    }

    fn release_where(
        &mut self,
        remove: impl Fn(i32, u32, Instant) -> bool,
        mut emit: impl FnMut(Key, bool),
    ) {
        let mut removed = [false; KEYS.len()];
        self.owners.retain(|&conn, keys| {
            for (index, since) in keys.iter_mut().enumerate() {
                if since.is_some_and(|t| remove(conn, KEYS[index].1, t)) {
                    *since = None;
                    removed[index] = true;
                }
            }
            keys.iter().any(Option::is_some)
        });
        for (index, was_removed) in removed.into_iter().enumerate() {
            if was_removed && !self.held(index) {
                emit(KEYS[index].0, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn physical(mode: KeyboardMode, key: Key, down: bool) -> KeyEvent {
        let mut event = KeyEvent::new();
        event.mode = mode.into();
        event.set_chr(u32::from(rdev::macos_keycode_from_key(key).unwrap()));
        event.down = down;
        event
    }

    #[test]
    fn native_and_v2_down_are_released_if_the_viewer_disappears() {
        for mode in [KeyboardMode::Translate, KeyboardMode::Map] {
            for (key, mask) in KEYS {
                let mut state = Modifiers::default();
                let mut transitions = Vec::new();
                let mut emit = |k, down| transitions.push((k, down));
                let down = physical(mode, key, true);
                assert!(!down.press);
                assert!(state.handle(1, &down, Instant::now(), &mut emit));
                assert_eq!(state.mask(1), mask);
                state.handle(1, &down, Instant::now(), &mut emit);
                state.reconcile(1, 0, &mut emit);
                state.reconcile(1, 0, &mut emit);
                assert_eq!(transitions, [(key, true), (key, false)]);
                assert_eq!(state.mask(1), 0);
            }
        }
    }

    #[test]
    fn disconnect_and_late_key_up_do_not_release_another_viewers_hold() {
        let mut state = Modifiers::default();
        let mut transitions = Vec::new();
        let mut emit = |k, down| transitions.push((k, down));
        let mut event = physical(KeyboardMode::Map, Key::MetaLeft, true);
        let now = Instant::now();
        state.handle(1, &event, now, &mut emit);
        event.mode = KeyboardMode::Translate.into();
        state.handle(2, &event, now, &mut emit);
        state.reconcile(1, 0, &mut emit);
        event.down = false;
        state.handle(1, &event, now, &mut emit);
        assert_eq!(state.mask(1), 0);
        assert_eq!(state.mask(2), META);
        assert_eq!(transitions, [(Key::MetaLeft, true)]);
        state.handle(2, &event, now, |k, down| transitions.push((k, down)));
        assert_eq!(transitions, [(Key::MetaLeft, true), (Key::MetaLeft, false)]);
    }

    #[test]
    fn mouse_snapshot_only_repairs_its_own_missing_modifiers() {
        let mut state = Modifiers::default();
        let now = Instant::now();
        for (conn, key) in [(1, Key::AltGr), (1, Key::ShiftRight), (2, Key::ControlLeft)] {
            state.handle(
                conn,
                &physical(KeyboardMode::Map, key, true),
                now,
                |_, _| {},
            );
        }
        let mut released = Vec::new();
        state.reconcile(1, snapshot(&[ControlKey::Shift.into()]), |key, down| {
            assert!(!down);
            released.push(key);
        });
        assert_eq!(released, [Key::AltGr]);
        assert_eq!(state.mask(1), SHIFT);
        assert_eq!(state.mask(2), CTRL);
    }

    #[test]
    fn legacy_tap_and_text_do_not_leave_modifiers_held() {
        let mut state = Modifiers::default();
        let mut transitions = Vec::new();
        let mut emit = |k, down| transitions.push((k, down));
        let mut event = KeyEvent::new();
        event.set_control_key(ControlKey::RControl);
        event.press = true;
        assert!(state.handle(1, &event, Instant::now(), &mut emit));
        assert_eq!(state.mask(1), 0);
        event.set_seq("text".into());
        event.mode = KeyboardMode::Translate.into();
        assert!(!state.handle(1, &event, Instant::now(), &mut emit));
        assert_eq!(
            transitions,
            [(Key::ControlRight, true), (Key::ControlRight, false)]
        );
    }

    #[test]
    fn shortcuts_are_scoped_to_the_viewer_and_switching_modes_keeps_the_release() {
        let mut state = Modifiers::default();
        let now = Instant::now();
        let mut legacy = KeyEvent::new();
        legacy.set_control_key(ControlKey::Meta);
        legacy.down = true;
        assert!(is_modifier(&legacy));
        state.handle(1, &legacy, now, |k, d| {
            assert_eq!((k, d), (Key::MetaLeft, true))
        });
        let letter = physical(KeyboardMode::Map, Key::KeyJ, true);
        assert!(!is_modifier(&letter));
        assert!(!state.handle(2, &letter, now, |_, _| panic!("unexpected modifier")));
        assert_eq!(state.mask(2), 0);
        assert_eq!(state.mask(1), META);
        let up = physical(KeyboardMode::Translate, Key::MetaLeft, false);
        state.handle(1, &up, now, |k, d| {
            assert_eq!((k, d), (Key::MetaLeft, false))
        });
        assert_eq!(state.mask(1), 0);
    }

    #[test]
    fn expiry_does_not_release_a_more_recent_hold() {
        let mut state = Modifiers::default();
        let t = Instant::now();
        let down = physical(KeyboardMode::Map, Key::ShiftLeft, true);
        state.handle(1, &down, t, |_, _| {});
        state.handle(2, &down, t + Duration::from_secs(1), |_, _| {});
        state.expire(t, |_, _| panic!("second viewer still holds Shift"));
        assert_eq!(state.mask(1), 0);
        assert_eq!(state.mask(2), SHIFT);
        let mut released = Vec::new();
        state.expire(t + Duration::from_secs(1), |k, d| released.push((k, d)));
        assert_eq!(released, [(Key::ShiftLeft, false)]);
    }
}
