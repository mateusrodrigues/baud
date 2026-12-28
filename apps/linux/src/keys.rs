//! Keyboard events from GDK, as the client core takes them.
//!
//! The key is the physical one, from the scan code, so programs that read
//! keys rather than text (the kitty keyboard protocol) see the same key on
//! every layout. The text is what the layout makes of it, from the keyval.

use baud_client_core::vt::{Key, Mods};
use gtk::gdk;

/// The physical key behind an evdev scan code. GDK's hardware keycode is
/// the evdev code plus 8, on Wayland and X11 alike.
pub fn physical_key(keycode: u32) -> Key {
    let Some(evdev) = keycode.checked_sub(8) else {
        return Key::Unidentified;
    };
    match evdev {
        1 => Key::Escape,
        2 => Key::Digit1,
        3 => Key::Digit2,
        4 => Key::Digit3,
        5 => Key::Digit4,
        6 => Key::Digit5,
        7 => Key::Digit6,
        8 => Key::Digit7,
        9 => Key::Digit8,
        10 => Key::Digit9,
        11 => Key::Digit0,
        12 => Key::Minus,
        13 => Key::Equal,
        14 => Key::Backspace,
        15 => Key::Tab,
        16 => Key::Q,
        17 => Key::W,
        18 => Key::E,
        19 => Key::R,
        20 => Key::T,
        21 => Key::Y,
        22 => Key::U,
        23 => Key::I,
        24 => Key::O,
        25 => Key::P,
        26 => Key::BracketLeft,
        27 => Key::BracketRight,
        28 => Key::Enter,
        29 => Key::ControlLeft,
        30 => Key::A,
        31 => Key::S,
        32 => Key::D,
        33 => Key::F,
        34 => Key::G,
        35 => Key::H,
        36 => Key::J,
        37 => Key::K,
        38 => Key::L,
        39 => Key::Semicolon,
        40 => Key::Quote,
        41 => Key::Backquote,
        42 => Key::ShiftLeft,
        43 => Key::Backslash,
        44 => Key::Z,
        45 => Key::X,
        46 => Key::C,
        47 => Key::V,
        48 => Key::B,
        49 => Key::N,
        50 => Key::M,
        51 => Key::Comma,
        52 => Key::Period,
        53 => Key::Slash,
        54 => Key::ShiftRight,
        55 => Key::NumpadMultiply,
        56 => Key::AltLeft,
        57 => Key::Space,
        58 => Key::CapsLock,
        59 => Key::F1,
        60 => Key::F2,
        61 => Key::F3,
        62 => Key::F4,
        63 => Key::F5,
        64 => Key::F6,
        65 => Key::F7,
        66 => Key::F8,
        67 => Key::F9,
        68 => Key::F10,
        69 => Key::NumLock,
        70 => Key::ScrollLock,
        71 => Key::Numpad7,
        72 => Key::Numpad8,
        73 => Key::Numpad9,
        74 => Key::NumpadSubtract,
        75 => Key::Numpad4,
        76 => Key::Numpad5,
        77 => Key::Numpad6,
        78 => Key::NumpadAdd,
        79 => Key::Numpad1,
        80 => Key::Numpad2,
        81 => Key::Numpad3,
        82 => Key::Numpad0,
        83 => Key::NumpadDecimal,
        86 => Key::IntlBackslash,
        87 => Key::F11,
        88 => Key::F12,
        89 => Key::IntlRo,
        92 => Key::Convert,
        93 => Key::KanaMode,
        94 => Key::NonConvert,
        95 => Key::NumpadComma,
        96 => Key::NumpadEnter,
        97 => Key::ControlRight,
        98 => Key::NumpadDivide,
        99 => Key::PrintScreen,
        100 => Key::AltRight,
        102 => Key::Home,
        103 => Key::ArrowUp,
        104 => Key::PageUp,
        105 => Key::ArrowLeft,
        106 => Key::ArrowRight,
        107 => Key::End,
        108 => Key::ArrowDown,
        109 => Key::PageDown,
        110 => Key::Insert,
        111 => Key::Delete,
        113 => Key::AudioVolumeMute,
        114 => Key::AudioVolumeDown,
        115 => Key::AudioVolumeUp,
        117 => Key::NumpadEqual,
        119 => Key::Pause,
        121 => Key::NumpadComma,
        124 => Key::IntlYen,
        125 => Key::MetaLeft,
        126 => Key::MetaRight,
        127 => Key::ContextMenu,
        138 => Key::Help,
        163 => Key::MediaTrackNext,
        164 => Key::MediaPlayPause,
        165 => Key::MediaTrackPrevious,
        166 => Key::MediaStop,
        183 => Key::F13,
        184 => Key::F14,
        185 => Key::F15,
        186 => Key::F16,
        187 => Key::F17,
        188 => Key::F18,
        189 => Key::F19,
        190 => Key::F20,
        191 => Key::F21,
        192 => Key::F22,
        193 => Key::F23,
        194 => Key::F24,
        _ => Key::Unidentified,
    }
}

/// A keypad key with Num Lock off is its navigation key: the keyval says
/// which the layout made of it.
pub fn keypad_navigation(key: Key, keyval: gdk::Key) -> Key {
    let nav = match keyval {
        gdk::Key::KP_Home => Key::NumpadHome,
        gdk::Key::KP_Up => Key::NumpadUp,
        gdk::Key::KP_Page_Up => Key::NumpadPageUp,
        gdk::Key::KP_Left => Key::NumpadLeft,
        gdk::Key::KP_Begin => Key::NumpadBegin,
        gdk::Key::KP_Right => Key::NumpadRight,
        gdk::Key::KP_End => Key::NumpadEnd,
        gdk::Key::KP_Down => Key::NumpadDown,
        gdk::Key::KP_Page_Down => Key::NumpadPageDown,
        gdk::Key::KP_Insert => Key::NumpadInsert,
        gdk::Key::KP_Delete => Key::NumpadDelete,
        _ => return key,
    };
    match key {
        Key::Numpad0
        | Key::Numpad1
        | Key::Numpad2
        | Key::Numpad3
        | Key::Numpad4
        | Key::Numpad5
        | Key::Numpad6
        | Key::Numpad7
        | Key::Numpad8
        | Key::Numpad9
        | Key::NumpadDecimal => nav,
        other => other,
    }
}

/// GDK's modifier state as the client core's. GDK has no Num Lock bit: the
/// keyboard device says.
pub fn mods(state: gdk::ModifierType, num_lock: bool) -> Mods {
    Mods {
        shift: state.contains(gdk::ModifierType::SHIFT_MASK),
        alt: state.contains(gdk::ModifierType::ALT_MASK),
        ctrl: state.contains(gdk::ModifierType::CONTROL_MASK),
        logo: state.intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK),
        caps_lock: state.contains(gdk::ModifierType::LOCK_MASK),
        num_lock,
    }
}

/// The text a keyval types, or nothing for a key that types no character
/// (Enter, arrows, function keys): the terminal encodes those itself.
pub fn text(keyval: gdk::Key) -> String {
    match keyval.to_unicode() {
        Some(c) if !c.is_control() => c.to_string(),
        _ => String::new(),
    }
}

/// Whether the key is a modifier by itself (Shift, Ctrl, ...): typing it
/// shows no change worth resetting the scrollback or the cursor blink for.
pub fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::MetaLeft
            | Key::MetaRight
            | Key::CapsLock
            | Key::NumLock
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes_are_evdev_plus_eight() {
        assert_eq!(physical_key(9), Key::Escape);
        assert_eq!(physical_key(38), Key::A);
        assert_eq!(physical_key(36), Key::Enter);
        assert_eq!(physical_key(111), Key::ArrowUp);
        assert_eq!(physical_key(104), Key::NumpadEnter);
        assert_eq!(physical_key(0), Key::Unidentified);
        assert_eq!(physical_key(7), Key::Unidentified);
        assert_eq!(physical_key(9999), Key::Unidentified);
    }

    #[test]
    fn every_letter_and_digit_has_its_key() {
        // The US layout's character for each key the table names is the
        // key's own: a typo in the table shows up as a mismatch here.
        for keycode in 0..300 {
            let key = physical_key(keycode);
            if let Some(c) = key.us_char()
                && c.is_ascii_alphanumeric()
                && !format!("{key:?}").starts_with("Numpad")
            {
                let name = format!("{key:?}");
                assert!(
                    name.ends_with(c.to_ascii_uppercase()),
                    "{keycode} maps to {name}, which types {c}"
                );
            }
        }
        let letters = (0..300)
            .map(physical_key)
            .filter(|k| k.us_char().is_some_and(|c| c.is_ascii_lowercase()))
            .count();
        assert_eq!(letters, 26);
    }

    #[test]
    fn keypad_without_num_lock_navigates() {
        assert_eq!(
            keypad_navigation(Key::Numpad1, gdk::Key::KP_End),
            Key::NumpadEnd
        );
        assert_eq!(
            keypad_navigation(Key::Numpad1, gdk::Key::KP_1),
            Key::Numpad1
        );
        // Only keypad keys turn into keypad navigation.
        assert_eq!(keypad_navigation(Key::End, gdk::Key::KP_End), Key::End);
    }

    #[test]
    fn control_characters_type_nothing() {
        assert_eq!(text(gdk::Key::a), "a");
        assert_eq!(text(gdk::Key::A), "A");
        assert_eq!(text(gdk::Key::eacute), "é");
        assert_eq!(text(gdk::Key::Return), "");
        assert_eq!(text(gdk::Key::BackSpace), "");
        assert_eq!(text(gdk::Key::Up), "");
        assert_eq!(text(gdk::Key::space), " ");
    }

    #[test]
    fn modifier_bits() {
        let m = mods(
            gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK,
            true,
        );
        assert!(m.ctrl && m.shift && m.num_lock);
        assert!(!m.alt && !m.logo && !m.caps_lock);
        assert!(mods(gdk::ModifierType::SUPER_MASK, false).logo);
    }
}
