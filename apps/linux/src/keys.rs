//! Keyboard events from GDK, as the client core takes them.
//!
//! The key is the physical one, from the scan code, so programs that read
//! keys rather than text (the kitty keyboard protocol) see the same key on
//! every layout. The text is what the layout makes of it, from the keyval.
//! So is what the key does, for one that types nothing: Caps Lock turned
//! into Escape is Escape.

use baud_client_core::vt::{Key, Mods};
use gtk::gdk;

/// The key a program is told of: the physical one, unless the person or a
/// virtual keyboard put something else there that its position says nothing
/// about.
pub fn key(keycode: u32, keyval: gdk::Key) -> Key {
    let physical = physical_key(keycode);
    if let Some(named) = named_key(keyval) {
        return named;
    }
    let types_here = physical.us_char().is_some()
        || matches!(physical, Key::IntlBackslash | Key::IntlRo | Key::IntlYen);
    match keyval.to_unicode().filter(|c| !c.is_control()) {
        // Virtual keyboards (on-screen ones, remote desktops) number their
        // keys as they like: a letter may be where F5 is.
        Some(c) if !types_here => Key::ALL
            .iter()
            .copied()
            .filter(|k| !format!("{k:?}").starts_with("Numpad"))
            .find(|k| k.us_char() == Some(c.to_ascii_lowercase()))
            .unwrap_or(Key::Unidentified),
        _ => keypad_navigation(physical, keyval),
    }
}

/// The key a keyval that types nothing names: what the layout has the key
/// do, wherever it is.
fn named_key(keyval: gdk::Key) -> Option<Key> {
    Some(match keyval {
        gdk::Key::Escape => Key::Escape,
        gdk::Key::Return => Key::Enter,
        gdk::Key::KP_Enter => Key::NumpadEnter,
        gdk::Key::BackSpace => Key::Backspace,
        gdk::Key::Tab | gdk::Key::ISO_Left_Tab => Key::Tab,
        gdk::Key::Insert => Key::Insert,
        gdk::Key::Delete => Key::Delete,
        gdk::Key::Home => Key::Home,
        gdk::Key::End => Key::End,
        gdk::Key::Page_Up => Key::PageUp,
        gdk::Key::Page_Down => Key::PageDown,
        gdk::Key::Up => Key::ArrowUp,
        gdk::Key::Down => Key::ArrowDown,
        gdk::Key::Left => Key::ArrowLeft,
        gdk::Key::Right => Key::ArrowRight,
        gdk::Key::Menu => Key::ContextMenu,
        gdk::Key::Caps_Lock => Key::CapsLock,
        gdk::Key::Num_Lock => Key::NumLock,
        gdk::Key::Scroll_Lock => Key::ScrollLock,
        gdk::Key::Pause => Key::Pause,
        gdk::Key::Print => Key::PrintScreen,
        // Not Meta: on many layouts it is what Shift makes of Alt.
        gdk::Key::Shift_L => Key::ShiftLeft,
        gdk::Key::Shift_R => Key::ShiftRight,
        gdk::Key::Control_L => Key::ControlLeft,
        gdk::Key::Control_R => Key::ControlRight,
        gdk::Key::Alt_L => Key::AltLeft,
        gdk::Key::Alt_R => Key::AltRight,
        gdk::Key::Super_L => Key::MetaLeft,
        gdk::Key::Super_R => Key::MetaRight,
        gdk::Key::F1 => Key::F1,
        gdk::Key::F2 => Key::F2,
        gdk::Key::F3 => Key::F3,
        gdk::Key::F4 => Key::F4,
        gdk::Key::F5 => Key::F5,
        gdk::Key::F6 => Key::F6,
        gdk::Key::F7 => Key::F7,
        gdk::Key::F8 => Key::F8,
        gdk::Key::F9 => Key::F9,
        gdk::Key::F10 => Key::F10,
        gdk::Key::F11 => Key::F11,
        gdk::Key::F12 => Key::F12,
        _ => return None,
    })
}

/// The physical key behind an evdev scan code. GDK's hardware keycode is
/// the evdev code plus 8, on Wayland and X11 alike.
fn physical_key(keycode: u32) -> Key {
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
fn keypad_navigation(key: Key, keyval: gdk::Key) -> Key {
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
    fn remapped_keys_are_what_they_were_made() {
        // Caps Lock as Escape or as Ctrl.
        assert_eq!(key(66, gdk::Key::Caps_Lock), Key::CapsLock);
        assert_eq!(key(66, gdk::Key::Escape), Key::Escape);
        assert_eq!(key(66, gdk::Key::Control_L), Key::ControlLeft);
        // Shift+Alt on many layouts.
        assert_eq!(key(64, gdk::Key::Meta_L), Key::AltLeft);
        // A layout's letters stay where they are.
        assert_eq!(key(24, gdk::Key::a), Key::Q);
        assert_eq!(key(38, gdk::Key::Cyrillic_ef), Key::A);
        assert_eq!(key(94, gdk::Key::less), Key::IntlBackslash);
        assert_eq!(key(34, gdk::Key::dead_acute), Key::BracketLeft);
        assert_eq!(key(79, gdk::Key::KP_Home), Key::NumpadHome);
        assert_eq!(key(79, gdk::Key::KP_7), Key::Numpad7);
    }

    #[test]
    fn virtual_keyboards_put_keys_anywhere() {
        // Return where 1 is, a letter where F5 is.
        assert_eq!(key(10, gdk::Key::Return), Key::Enter);
        assert_eq!(key(71, gdk::Key::c), Key::C);
        assert_eq!(key(71, gdk::Key::C), Key::C);
        assert_eq!(key(9, gdk::Key::_1), Key::Digit1);
        assert_eq!(key(71, gdk::Key::eacute), Key::Unidentified);
        assert_eq!(key(9999, gdk::Key::space), Key::Space);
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
