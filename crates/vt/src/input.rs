//! Input events and what they become as bytes for the program in a pane.
//!
//! What a key sends depends on the terminal's modes (cursor key mode, the
//! Kitty keyboard protocol, mouse reporting, bracketed paste), which its
//! engine tracks, so encoding is a method of
//! [`Terminal`](crate::Terminal). libghostty-vt has encoders of its own and
//! its backend uses them. `alacritty_terminal` has none: the functions here
//! encode for it, with the bytes libghostty-vt gives in the modes that
//! engine tracks (a test compares the two). It doesn't track the Kitty
//! protocol, `modifyOtherKeys` or DECBKM, so on it keys are always encoded
//! the legacy way.

/// Modifier keys (and locks) held during an event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods {
    pub shift: bool,
    /// Alt. On macOS a shell sets it only when Option is to act as Alt.
    pub alt: bool,
    pub ctrl: bool,
    /// Super: the Windows, Command or Meta key.
    pub logo: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

impl Mods {
    pub const NONE: Mods = Mods {
        shift: false,
        alt: false,
        ctrl: false,
        logo: false,
        caps_lock: false,
        num_lock: false,
    };
    pub const SHIFT: Mods = Mods {
        shift: true,
        ..Self::NONE
    };
    pub const ALT: Mods = Mods {
        alt: true,
        ..Self::NONE
    };
    pub const CTRL: Mods = Mods {
        ctrl: true,
        ..Self::NONE
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyAction {
    #[default]
    Press,
    /// The key is held down and repeats.
    Repeat,
    Release,
}

macro_rules! keys {
    ($($name:ident $($us:literal)?,)*) => {
        /// A physical key, named as the W3C `KeyboardEvent.code` values
        /// are (letters without their `Key` prefix): where the key is, not
        /// what the layout puts on it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Key { $($name,)* }

        impl Key {
            /// Every key.
            pub const ALL: &[Key] = &[$(Key::$name,)*];

            /// What the key types on a US layout without modifiers, for
            /// the keys that type a character.
            pub fn us_char(self) -> Option<char> {
                #[allow(unused_mut, unused_assignments)]
                match self {
                    $(Key::$name => { let mut c = None; $(c = Some($us);)? c })*
                }
            }
        }

        #[cfg(feature = "ghostty")]
        impl From<Key> for libghostty_vt::key::Key {
            fn from(key: Key) -> Self {
                match key { $(Key::$name => Self::$name,)* }
            }
        }
    };
}

impl Key {
    /// Whether the key is a modifier by itself (Shift, Ctrl, ...): pressing
    /// it types nothing.
    pub fn is_modifier(self) -> bool {
        matches!(
            self,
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
}

keys! {
    /* A key the shell can't name: only its text and character count. */
    Unidentified,
    Backquote '`', Backslash '\\', BracketLeft '[', BracketRight ']', Comma ',',
    Digit0 '0', Digit1 '1', Digit2 '2', Digit3 '3', Digit4 '4',
    Digit5 '5', Digit6 '6', Digit7 '7', Digit8 '8', Digit9 '9',
    Equal '=', IntlBackslash, IntlRo, IntlYen,
    A 'a', B 'b', C 'c', D 'd', E 'e', F 'f', G 'g', H 'h', I 'i', J 'j',
    K 'k', L 'l', M 'm', N 'n', O 'o', P 'p', Q 'q', R 'r', S 's', T 't',
    U 'u', V 'v', W 'w', X 'x', Y 'y', Z 'z',
    Minus '-', Period '.', Quote '\'', Semicolon ';', Slash '/',
    AltLeft, AltRight, Backspace, CapsLock, ContextMenu, ControlLeft,
    ControlRight, Enter, MetaLeft, MetaRight, ShiftLeft, ShiftRight,
    Space ' ', Tab, Convert, KanaMode, NonConvert,
    Delete, End, Help, Home, Insert, PageDown, PageUp,
    ArrowDown, ArrowLeft, ArrowRight, ArrowUp, NumLock,
    Numpad0 '0', Numpad1 '1', Numpad2 '2', Numpad3 '3', Numpad4 '4',
    Numpad5 '5', Numpad6 '6', Numpad7 '7', Numpad8 '8', Numpad9 '9',
    NumpadAdd '+', NumpadComma ',', NumpadDecimal '.', NumpadDivide '/',
    NumpadEnter, NumpadEqual '=', NumpadMultiply '*', NumpadSubtract '-',
    NumpadUp, NumpadDown, NumpadRight, NumpadLeft, NumpadBegin, NumpadHome,
    NumpadEnd, NumpadInsert, NumpadDelete, NumpadPageUp, NumpadPageDown,
    Escape,
    F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16,
    F17, F18, F19, F20, F21, F22, F23, F24, F25,
    PrintScreen, ScrollLock, Pause,
    MediaPlayPause, MediaStop, MediaTrackNext, MediaTrackPrevious,
    AudioVolumeDown, AudioVolumeMute, AudioVolumeUp,
}

/// A key event, as a shell gets it from its toolkit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub action: KeyAction,
    /// The physical key. A keypad key with Num Lock off is its navigation
    /// key ([`Key::NumpadEnd`], not [`Key::Numpad1`]).
    pub key: Key,
    pub mods: Mods,
    /// The modifiers the layout used to make `text` (Shift for `A`, AltGr's
    /// for `@` on many layouts): they don't count as held for a program
    /// that reads the text.
    pub consumed: Mods,
    /// The text the key types under the current layout and Shift, before
    /// Ctrl or Alt change it: `c` for Ctrl+C, never a control character.
    /// Empty for a key that types nothing.
    pub text: String,
    /// The character the key types without any modifier.
    pub unshifted: Option<char>,
    /// The key is part of an input method's composition (a dead key, a
    /// preedit): it sends nothing itself. The committed text comes as its
    /// own event, with its text.
    pub composing: bool,
}

impl KeyEvent {
    /// A press of `key` that types nothing.
    pub fn press(key: Key, mods: Mods) -> Self {
        Self {
            action: KeyAction::Press,
            key,
            mods,
            consumed: Mods::NONE,
            text: String::new(),
            unshifted: None,
            composing: false,
        }
    }

    /// Text typed without a key: an input method's commit, dictation, an
    /// on-screen keyboard.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::press(Key::Unidentified, Mods::NONE)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    Back,
    Forward,
}

/// A mouse event over a pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseEvent {
    pub action: MouseAction,
    /// The button pressed or released, or held during a motion. A wheel
    /// step is a press of its button, with no release.
    pub button: Option<MouseButton>,
    pub mods: Mods,
    /// Where the pointer is, in pixels from the top left corner of the
    /// pane's first cell. May be outside the pane during a drag.
    pub x: f32,
    pub y: f32,
    /// A cell's size in pixels. Neither may be 0.
    pub cell: (u32, u32),
}

/// What a program asked for that a shell needs to know before it has an
/// event to encode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputModes {
    /// The program takes mouse events: clicks and the wheel go to it, not
    /// to selection and scrollback.
    pub mouse: bool,
    /// The program takes no mouse events, but wants the wheel as arrow
    /// keys: it is on the alternate screen (which has no scrollback) with
    /// alternate scroll on (mode 1007, the default).
    pub alternate_scroll: bool,
    /// Pastes are bracketed (mode 2004), so a program can tell them from
    /// typing: a line break in one doesn't run a command.
    pub bracketed_paste: bool,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Control characters a paste can't carry, xterm's list: each becomes a
/// space. ESC is the one that matters most: without it a paste can't end
/// its own bracket and have the rest read as typing.
const PASTE_STRIP: &[u8] = &[
    0x00, 0x03, 0x04, 0x05, 0x08, 0x0f, 0x11, 0x12, 0x13, 0x15, 0x16, 0x17, 0x1a, 0x1b, 0x1c, 0x7f,
];

/// `text` as a paste: control characters a program or the kernel's terminal
/// driver would act on become spaces, then either the paste goes between
/// brackets or its line breaks become carriage returns, as Enter sends.
/// A CRLF, as Windows clipboards have, is one line break.
pub(crate) fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\n");
    let body = text.bytes().map(|b| match b {
        b if PASTE_STRIP.contains(&b) => b' ',
        b'\n' if !bracketed => b'\r',
        b => b,
    });
    if bracketed {
        let mut out = Vec::with_capacity(text.len() + PASTE_START.len() + PASTE_END.len());
        out.extend_from_slice(PASTE_START);
        out.extend(body);
        out.extend_from_slice(PASTE_END);
        out
    } else {
        body.collect()
    }
}

/// A focus report (mode 1004).
pub(crate) fn encode_focus(focused: bool) -> Vec<u8> {
    if focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec()
}

#[cfg(feature = "alacritty")]
pub(crate) use legacy::{MouseFormat, MouseTracking, encode_key, encode_mouse};

/// Encoding for the fallback backend, after libghostty-vt's `key_encode.zig`
/// and `mouse_encode.zig` (Ghostty, MIT).
#[cfg(feature = "alacritty")]
mod legacy {
    use super::{Key, KeyAction, KeyEvent, Mods, MouseAction, MouseButton, MouseEvent};
    use crate::Size;

    /// xterm's number for a set of modifiers: 1, plus a bit for each.
    fn mods_code(m: Mods) -> u8 {
        1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl) + 8 * u8::from(m.logo)
    }

    fn is_control(text: &str) -> bool {
        matches!(text.as_bytes(), [b] if b.is_ascii_control())
    }

    /// What a key sends. `app_cursor` is DECCKM (application cursor keys).
    pub(crate) fn encode_key(event: &KeyEvent, app_cursor: bool) -> Vec<u8> {
        if event.action == KeyAction::Release || event.composing {
            return Vec::new();
        }
        if let Some(seq) = function_key(event.key, event.mods, app_cursor) {
            // Text on one of these isn't the key's own: an input method
            // took the key and committed (or, for Backspace, only changed
            // its preedit).
            let committed = !event.text.is_empty() && !is_control(&event.text);
            match event.key {
                Key::Backspace if committed => return Vec::new(),
                Key::Enter | Key::Escape if committed => {}
                _ => return seq,
            }
        }
        if let Some(c0) = control_byte(event) {
            let mut out = Vec::with_capacity(2);
            if held(event).alt {
                out.push(0x1b);
            }
            out.push(c0);
            return out;
        }
        if event.mods.ctrl
            && let Some(seq) = csi_u(event)
        {
            return seq;
        }
        let mut out = Vec::new();
        if held(event).alt {
            // Alt is an ESC before the text (or, with no text, before the
            // key's character). On macOS, Option may have turned the text
            // into another character (Option+E types an accent), so there
            // only a single byte is taken as typed.
            let translated = cfg!(target_os = "macos") && event.text.len() != 1;
            let key_char = event.unshifted.filter(|&c| c != '\0');
            if let Some(c) = key_char.filter(|_| translated || event.text.is_empty()) {
                out.push(0x1b);
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            } else if !event.text.is_empty() {
                out.push(0x1b);
                out.extend_from_slice(event.text.as_bytes());
            }
            return out;
        }
        // On macOS, Command with a key types nothing.
        if !(cfg!(target_os = "macos") && event.mods.logo) {
            out.extend_from_slice(event.text.as_bytes());
        }
        out
    }

    /// The modifiers held beyond those the layout used up for the text.
    fn held(event: &KeyEvent) -> Mods {
        let (m, c) = (event.mods, event.consumed);
        if event.text.is_empty() {
            return m;
        }
        Mods {
            shift: m.shift && !c.shift,
            alt: m.alt && !c.alt,
            ctrl: m.ctrl && !c.ctrl,
            logo: m.logo && !c.logo,
            ..m
        }
    }

    /// The sequence of a key that has one of its own, xterm's PC-style
    /// function keys.
    fn function_key(key: Key, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
        let m = mods_code(mods);
        let cursor = |c: char| match (m, app_cursor) {
            (1, true) => format!("\x1bO{c}"),
            (1, false) => format!("\x1b[{c}"),
            _ => format!("\x1b[1;{m}{c}"),
        };
        let tilde = |n: u8| match m {
            1 => format!("\x1b[{n}~"),
            _ => format!("\x1b[{n};{m}~"),
        };
        let pf = |c: char| match m {
            1 => format!("\x1bO{c}"),
            _ => format!("\x1b[1;{m}{c}"),
        };
        // Alt+`c` is ESC `c`; the other modifiers take xterm's
        // modifyOtherKeys form.
        let other = |c: char| match m {
            1 => c.to_string(),
            3 => format!("\x1b{c}"),
            _ => format!("\x1b[27;{m};{}~", u32::from(c)),
        };
        Some(
            match key {
                Key::ArrowUp | Key::NumpadUp => cursor('A'),
                Key::ArrowDown | Key::NumpadDown => cursor('B'),
                Key::ArrowRight | Key::NumpadRight => cursor('C'),
                Key::ArrowLeft | Key::NumpadLeft => cursor('D'),
                Key::NumpadBegin => cursor('E'),
                Key::End | Key::NumpadEnd => cursor('F'),
                Key::Home | Key::NumpadHome => cursor('H'),
                Key::Insert | Key::NumpadInsert => tilde(2),
                Key::Delete | Key::NumpadDelete => tilde(3),
                Key::PageUp | Key::NumpadPageUp => tilde(5),
                Key::PageDown | Key::NumpadPageDown => tilde(6),
                Key::F1 => pf('P'),
                Key::F2 => pf('Q'),
                // Not CSI 1 ; m R, which is a cursor position report.
                Key::F3 if m == 1 => pf('R'),
                Key::F3 => tilde(13),
                Key::F4 => pf('S'),
                Key::F5 => tilde(15),
                Key::F6 => tilde(17),
                Key::F7 => tilde(18),
                Key::F8 => tilde(19),
                Key::F9 => tilde(20),
                Key::F10 => tilde(21),
                Key::F11 => tilde(23),
                Key::F12 => tilde(24),
                Key::F13 => tilde(25),
                Key::F14 => tilde(26),
                Key::F15 | Key::Help => tilde(28),
                Key::F16 | Key::ContextMenu => tilde(29),
                Key::F17 => tilde(31),
                Key::F18 => tilde(32),
                Key::F19 => tilde(33),
                Key::F20 => tilde(34),
                Key::F21 => tilde(42),
                Key::F22 => tilde(43),
                Key::F23 => tilde(44),
                Key::F24 => tilde(45),
                Key::F25 => tilde(46),
                Key::Enter => other('\r'),
                Key::Escape => other('\x1b'),
                Key::Tab if m == 2 => "\x1b[Z".into(),
                Key::Tab => other('\t'),
                Key::Backspace => {
                    let c = if mods.ctrl { '\x08' } else { '\x7f' };
                    let esc = if mods.alt { "\x1b" } else { "" };
                    format!("{esc}{c}")
                }
                // The keypad's own characters, whatever the keypad mode:
                // like xterm, Num Lock being the way to its other keys
                // (mode 1035, on by default).
                Key::NumpadEnter => "\r".into(),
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
                | Key::NumpadDecimal
                | Key::NumpadDivide
                | Key::NumpadMultiply
                | Key::NumpadSubtract
                | Key::NumpadAdd => key.us_char()?.to_string(),
                _ => return None,
            }
            .into_bytes(),
        )
    }

    /// The control character Ctrl makes of the key, if it makes one. Alt
    /// doesn't matter; any other modifier that counts rules it out.
    fn control_byte(event: &KeyEvent) -> Option<u8> {
        let mods = event.mods;
        if !mods.ctrl || mods.logo {
            return None;
        }
        let mut shift = mods.shift;
        let mut c = match event.text.as_bytes() {
            [b] => *b,
            // Not one ASCII character: what the key is on a US layout, so
            // Ctrl+C works on a Cyrillic one.
            _ => {
                let c = u8::try_from(event.key.us_char()?).ok()?;
                if shift {
                    return None;
                }
                c
            }
        };
        // Shift that only picked the character (Ctrl+Shift+- for Ctrl+_)
        // doesn't count. With a letter it does: Ctrl+Shift+M isn't Enter.
        if !c.is_ascii_uppercase() && c != b'@' {
            shift = false;
        }
        // Caps Lock.
        if c.is_ascii_uppercase()
            && let Some(u) = event.unshifted.and_then(|u| u8::try_from(u).ok())
        {
            c = u;
        }
        if shift {
            return None;
        }
        Some(match c {
            b' ' | b'2' | b'@' => 0,
            b'/' | b'7' | b'_' => 31,
            b'0' | b'1' | b'9' => c,
            b'3' => 27,
            b'4' | b'\\' => 28,
            b'5' | b']' => 29,
            b'6' | b'^' | b'~' => 30,
            b'8' | b'?' => 127,
            // Ctrl+I, Ctrl+M and Ctrl+[ get CSI u, to tell them from Tab,
            // Enter and Escape.
            b'i' | b'm' => return None,
            b'a'..=b'z' => c - b'a' + 1,
            _ => return None,
        })
    }

    /// Ctrl with a character that has no control byte: `CSI code ; mods u`
    /// (fixterms).
    fn csi_u(event: &KeyEvent) -> Option<Vec<u8>> {
        let mut chars = event.text.chars();
        let (Some(mut c), None) = (chars.next(), chars.next()) else {
            return None;
        };
        let mut mods = Mods {
            logo: false,
            ..event.mods
        };
        if mods.shift {
            c = c.to_ascii_lowercase();
        }
        // Shift that picked another character isn't reported with it.
        if event.unshifted != Some(c) {
            mods.shift = false;
        }
        Some(format!("\x1b[{};{}u", u32::from(c), mods_code(mods)).into_bytes())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum MouseTracking {
        /// Presses and releases (mode 1000).
        Buttons,
        /// Those, and motion with a button held (1002).
        Drag,
        /// Those, and all motion (1003).
        Motion,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum MouseFormat {
        X10,
        Utf8,
        Sgr,
    }

    /// What a mouse event sends. `last` is the cell of the last one sent:
    /// motion within it sends nothing.
    pub(crate) fn encode_mouse(
        event: &MouseEvent,
        tracking: MouseTracking,
        format: MouseFormat,
        size: Size,
        last: &mut Option<(u16, u16)>,
    ) -> Vec<u8> {
        let motion = event.action == MouseAction::Motion;
        let reported = match tracking {
            MouseTracking::Buttons => !motion,
            MouseTracking::Drag => event.button.is_some(),
            MouseTracking::Motion => true,
        };
        if !reported || event.cell.0 == 0 || event.cell.1 == 0 {
            return Vec::new();
        }
        let (width, height) = (event.cell.0 as f32, event.cell.1 as f32);
        let outside = event.x < 0.0
            || event.y < 0.0
            || event.x > width * f32::from(size.cols)
            || event.y > height * f32::from(size.rows);
        // Outside the pane only a drag that started in it counts, and
        // every release.
        if outside
            && event.action != MouseAction::Release
            && (tracking == MouseTracking::Buttons || event.button.is_none())
        {
            return Vec::new();
        }
        // `as` saturates, and takes NaN to 0.
        let cell = (
            ((event.x / width) as u16).min(size.cols - 1),
            ((event.y / height) as u16).min(size.rows - 1),
        );
        if motion && *last == Some(cell) {
            return Vec::new();
        }
        *last = Some(cell);
        let mut code = match event.button {
            None => 3,
            // Only SGR says which button was released.
            Some(_) if event.action == MouseAction::Release && format != MouseFormat::Sgr => 3,
            Some(MouseButton::Left) => 0,
            Some(MouseButton::Middle) => 1,
            Some(MouseButton::Right) => 2,
            Some(MouseButton::WheelUp) => 64,
            Some(MouseButton::WheelDown) => 65,
            Some(MouseButton::WheelLeft) => 66,
            Some(MouseButton::WheelRight) => 67,
            Some(MouseButton::Back) => 128,
            Some(MouseButton::Forward) => 129,
        };
        code += 4 * u32::from(event.mods.shift)
            + 8 * u32::from(event.mods.alt)
            + 16 * u32::from(event.mods.ctrl)
            + 32 * u32::from(motion);
        let (x, y) = (u32::from(cell.0) + 1, u32::from(cell.1) + 1);
        match format {
            MouseFormat::Sgr => {
                let end = if event.action == MouseAction::Release {
                    'm'
                } else {
                    'M'
                };
                format!("\x1b[<{code};{x};{y}{end}").into_bytes()
            }
            MouseFormat::Utf8 => {
                let mut out = b"\x1b[M".to_vec();
                for n in [code, x, y] {
                    let c = char::from_u32(n + 32).unwrap_or(' ');
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                out
            }
            MouseFormat::X10 => {
                let mut out = b"\x1b[M".to_vec();
                for n in [code, x, y] {
                    // A cell past 223 doesn't fit in the byte.
                    let Ok(b) = u8::try_from(n + 32) else {
                        return Vec::new();
                    };
                    out.push(b);
                }
                out
            }
        }
    }
}
