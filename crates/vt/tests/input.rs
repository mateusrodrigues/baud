//! What input events become as bytes. Each enabled backend runs the same
//! suite, and with both enabled the fallback's own encoder is compared with
//! libghostty-vt's over every key and modifier.

#![cfg(any(feature = "alacritty", feature = "ghostty"))]

use baud_vt::{
    Config, InputModes, Key, KeyAction, KeyEvent, Mods, MouseAction, MouseButton, MouseEvent, Size,
    Terminal,
};

const CELL: (u32, u32) = (10, 20);

fn term<T: Terminal>() -> T {
    T::new(Config {
        size: Size::new(80, 24),
        scrollback_lines: 100,
    })
}

/// A press of `key`, which types `text` on its layout and `unshifted`
/// without modifiers.
fn typed(key: Key, mods: Mods, text: &str, unshifted: char) -> KeyEvent {
    KeyEvent {
        text: text.into(),
        unshifted: Some(unshifted),
        consumed: Mods {
            // Shift picked the character, as toolkits report it.
            shift: mods.shift && text != unshifted.to_string(),
            ..Mods::NONE
        },
        ..KeyEvent::press(key, mods)
    }
}

fn mouse(action: MouseAction, button: Option<MouseButton>, col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        action,
        button,
        mods: Mods::NONE,
        x: f32::from(col) * CELL.0 as f32 + 1.0,
        y: f32::from(row) * CELL.1 as f32 + 1.0,
        cell: CELL,
    }
}

#[track_caller]
fn sends<T: Terminal>(t: &mut T, event: &KeyEvent, want: &str) {
    let got = t.encode_key(event);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        want.escape_debug().to_string(),
        "{event:?}"
    );
}

fn text_and_control_keys<T: Terminal>() {
    let t = &mut term::<T>();
    const CTRL_SHIFT: Mods = Mods {
        ctrl: true,
        shift: true,
        ..Mods::NONE
    };
    sends(t, &typed(Key::A, Mods::NONE, "a", 'a'), "a");
    sends(t, &typed(Key::A, Mods::SHIFT, "A", 'a'), "A");
    sends(t, &typed(Key::E, Mods::NONE, "é", 'é'), "é");
    sends(t, &KeyEvent::text("日本語"), "日本語");
    sends(t, &typed(Key::C, Mods::CTRL, "c", 'c'), "\x03");
    sends(t, &typed(Key::D, Mods::CTRL, "d", 'd'), "\x04");
    // The same key on a Cyrillic layout is still Ctrl+C.
    sends(t, &typed(Key::C, Mods::CTRL, "с", 'с'), "\x03");
    sends(t, &typed(Key::Space, Mods::CTRL, " ", ' '), "\0");
    sends(t, &typed(Key::Minus, CTRL_SHIFT, "_", '-'), "\x1f");
    // Told apart from Tab, Enter and Escape.
    sends(t, &typed(Key::I, Mods::CTRL, "i", 'i'), "\x1b[105;5u");
    sends(t, &typed(Key::B, Mods::ALT, "b", 'b'), "\x1bb");
    sends(t, &KeyEvent::press(Key::ShiftLeft, Mods::SHIFT), "");
    let released = KeyEvent {
        action: KeyAction::Release,
        ..typed(Key::A, Mods::NONE, "a", 'a')
    };
    sends(t, &released, "");
    let repeated = KeyEvent {
        action: KeyAction::Repeat,
        ..typed(Key::A, Mods::NONE, "a", 'a')
    };
    sends(t, &repeated, "a");
    let composing = KeyEvent {
        composing: true,
        ..typed(Key::A, Mods::NONE, "a", 'a')
    };
    sends(t, &composing, "");
}

fn editing_and_function_keys<T: Terminal>() {
    let t = &mut term::<T>();
    for (key, mods, want) in [
        (Key::Enter, Mods::NONE, "\r"),
        (Key::NumpadEnter, Mods::NONE, "\r"),
        (Key::Tab, Mods::NONE, "\t"),
        (Key::Tab, Mods::SHIFT, "\x1b[Z"),
        (Key::Escape, Mods::NONE, "\x1b"),
        (Key::Backspace, Mods::NONE, "\x7f"),
        (Key::Backspace, Mods::CTRL, "\x08"),
        (Key::Backspace, Mods::ALT, "\x1b\x7f"),
        (Key::ArrowUp, Mods::NONE, "\x1b[A"),
        (Key::ArrowLeft, Mods::CTRL, "\x1b[1;5D"),
        (Key::Home, Mods::NONE, "\x1b[H"),
        (Key::Delete, Mods::NONE, "\x1b[3~"),
        (Key::PageUp, Mods::SHIFT, "\x1b[5;2~"),
        (Key::F1, Mods::NONE, "\x1bOP"),
        (Key::F3, Mods::SHIFT, "\x1b[13;2~"),
        (Key::F5, Mods::NONE, "\x1b[15~"),
        (Key::F12, Mods::CTRL, "\x1b[24;5~"),
    ] {
        sends(t, &KeyEvent::press(key, mods), want);
    }
    // Application cursor keys, until the program turns them off.
    t.feed(b"\x1b[?1h");
    sends(t, &KeyEvent::press(Key::ArrowUp, Mods::NONE), "\x1bOA");
    sends(t, &KeyEvent::press(Key::ArrowUp, Mods::ALT), "\x1b[1;3A");
    t.feed(b"\x1b[?1l");
    sends(t, &KeyEvent::press(Key::ArrowUp, Mods::NONE), "\x1b[A");
}

fn mouse_reports<T: Terminal>() {
    use MouseAction::{Motion, Press, Release};
    let t = &mut term::<T>();
    let left = Some(MouseButton::Left);
    // Nobody asked.
    assert_eq!(t.encode_mouse(&mouse(Press, left, 4, 2)), b"");
    t.feed(b"\x1b[?1000h");
    assert_eq!(t.encode_mouse(&mouse(Press, left, 4, 2)), b"\x1b[M %#");
    assert_eq!(t.encode_mouse(&mouse(Release, left, 4, 2)), b"\x1b[M#%#");
    // Clicks only: no motion.
    assert_eq!(t.encode_mouse(&mouse(Motion, left, 5, 2)), b"");
    t.feed(b"\x1b[?1002h\x1b[?1006h");
    assert_eq!(t.encode_mouse(&mouse(Press, left, 4, 2)), b"\x1b[<0;5;3M");
    // Motion within a cell is one report at most.
    assert_eq!(t.encode_mouse(&mouse(Motion, left, 4, 2)), b"");
    assert_eq!(t.encode_mouse(&mouse(Motion, left, 6, 2)), b"\x1b[<32;7;3M");
    assert_eq!(t.encode_mouse(&mouse(Motion, left, 6, 2)), b"");
    assert_eq!(t.encode_mouse(&mouse(Motion, None, 7, 2)), b"");
    assert_eq!(t.encode_mouse(&mouse(Release, left, 6, 2)), b"\x1b[<0;7;3m");
    // A drag out of the pane reports its last cell that way.
    let mut out = mouse(Motion, left, 0, 0);
    (out.x, out.y) = (-40.0, 10_000.0);
    assert_eq!(t.encode_mouse(&out), b"\x1b[<32;1;24M");
    let wheel = MouseEvent {
        mods: Mods::CTRL,
        ..mouse(Press, Some(MouseButton::WheelDown), 0, 0)
    };
    assert_eq!(t.encode_mouse(&wheel), b"\x1b[<81;1;1M");
    // A cell with no size can't be reported, and is no reason to panic.
    let bad = MouseEvent {
        cell: (0, 0),
        ..wheel
    };
    assert_eq!(t.encode_mouse(&bad), b"");
}

fn paste_and_focus<T: Terminal>() {
    let t = &mut term::<T>();
    let paste = "ls\r\nrm\x1b[201~\x03é\tx";
    assert_eq!(t.encode_paste(paste), "ls\rrm [201~ é\tx".as_bytes());
    assert_eq!(t.encode_focus(true), b"");
    t.feed(b"\x1b[?2004h\x1b[?1004h");
    assert_eq!(
        t.encode_paste(paste),
        "\x1b[200~ls\nrm [201~ é\tx\x1b[201~".as_bytes()
    );
    assert_eq!(t.encode_focus(true), b"\x1b[I");
    assert_eq!(t.encode_focus(false), b"\x1b[O");
}

fn modes<T: Terminal>() {
    let t = &mut term::<T>();
    assert_eq!(t.input_modes(), InputModes::default());
    t.feed(b"\x1b[?2004h\x1b[?1049h");
    let mut want = InputModes {
        bracketed_paste: true,
        alternate_scroll: true,
        mouse: false,
    };
    assert_eq!(t.input_modes(), want);
    t.feed(b"\x1b[?1003h");
    (want.mouse, want.alternate_scroll) = (true, false);
    assert_eq!(t.input_modes(), want);
    t.feed(b"\x1b[?1003l\x1b[?1007l");
    want.mouse = false;
    assert_eq!(t.input_modes(), want);
}

/// A client's terminal is rebuilt from a snapshot: input must come out as
/// it would from the server's.
fn modes_survive_a_replay<T: Terminal>() {
    let mut server: T = term();
    server.feed(b"\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1004h");
    let mut t: T = term();
    t.feed(&server.replay(0).bytes);
    assert_eq!(t.input_modes(), server.input_modes());
    sends(&mut t, &KeyEvent::press(Key::ArrowUp, Mods::NONE), "\x1bOA");
    let click = mouse(MouseAction::Press, Some(MouseButton::Left), 0, 0);
    assert_eq!(t.encode_mouse(&click), b"\x1b[<0;1;1M");
    assert_eq!(t.encode_focus(true), b"\x1b[I");
}

macro_rules! suite {
    ($module:ident, $backend:ty: $($test:ident),* $(,)?) => {
        mod $module {
            $(#[test] fn $test() { super::$test::<$backend>(); })*
        }
    };
}

macro_rules! backend {
    ($module:ident, $backend:ty) => {
        suite!($module, $backend:
            text_and_control_keys, editing_and_function_keys, mouse_reports,
            paste_and_focus, modes, modes_survive_a_replay,
        );
    };
}

#[cfg(feature = "alacritty")]
backend!(alacritty, baud_vt::AlacrittyTerminal);
#[cfg(feature = "ghostty")]
backend!(ghostty, baud_vt::GhosttyTerminal);

#[cfg(feature = "ghostty")]
#[test]
fn ghostty_speaks_the_kitty_protocol() {
    let t = &mut term::<baud_vt::GhosttyTerminal>();
    t.feed(b"\x1b[>3u"); // disambiguate, and report releases
    let ctrl_i = typed(Key::I, Mods::CTRL, "i", 'i');
    sends(t, &ctrl_i, "\x1b[105;5u");
    let released = KeyEvent {
        action: KeyAction::Release,
        ..ctrl_i
    };
    sends(t, &released, "\x1b[105;5:3u");
    sends(t, &KeyEvent::press(Key::Escape, Mods::NONE), "\x1b[27u");
    t.feed(b"\x1b[<u");
    sends(t, &KeyEvent::press(Key::Escape, Mods::NONE), "\x1b");
}

#[cfg(all(feature = "alacritty", feature = "ghostty"))]
mod backends_agree {
    use super::*;
    use baud_vt::{AlacrittyTerminal, GhosttyTerminal};

    fn all_mods() -> impl Iterator<Item = Mods> {
        (0..64u8).map(|n| Mods {
            shift: n & 1 != 0,
            alt: n & 2 != 0,
            ctrl: n & 4 != 0,
            logo: n & 8 != 0,
            caps_lock: n & 16 != 0,
            num_lock: n & 32 != 0,
        })
    }

    #[test]
    fn on_keys() {
        let mut a: AlacrittyTerminal = term();
        let mut g: GhosttyTerminal = term();
        let mut differ = Vec::new();
        for modes in ["", "\x1b[?1h", "\x1b[?1l\x1b="] {
            a.feed(modes.as_bytes());
            g.feed(modes.as_bytes());
            for &key in Key::ALL {
                let us = key.us_char();
                for mods in all_mods() {
                    let mut texts = vec![String::new(), "\r".into(), "é".into(), "ab".into()];
                    texts.extend(us.map(String::from));
                    texts.extend(us.map(|c| c.to_ascii_uppercase().to_string()));
                    texts.extend(["_", "@", "[", "~"].map(String::from));
                    for text in texts {
                        for unshifted in [us, None] {
                            for consumed in [
                                Mods::NONE,
                                Mods {
                                    shift: mods.shift,
                                    ..Mods::NONE
                                },
                                Mods {
                                    alt: mods.alt,
                                    ctrl: mods.ctrl,
                                    ..Mods::NONE
                                },
                            ] {
                                let e = KeyEvent {
                                    text: text.clone(),
                                    unshifted,
                                    consumed,
                                    ..KeyEvent::press(key, mods)
                                };
                                let (x, y) = (a.encode_key(&e), g.encode_key(&e));
                                if x != y {
                                    differ.push(format!(
                                        "{modes:?} {e:?}: ours {:?}, libghostty-vt {:?}",
                                        String::from_utf8_lossy(&x),
                                        String::from_utf8_lossy(&y)
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        let shown = differ.iter().step_by(1 + differ.len() / 30);
        assert!(
            differ.is_empty(),
            "{} differ:\n{}",
            differ.len(),
            shown.cloned().collect::<Vec<_>>().join("\n")
        );
    }

    #[test]
    fn on_the_mouse() {
        use MouseButton::*;
        let buttons = [
            None,
            Some(Left),
            Some(Middle),
            Some(Right),
            Some(WheelUp),
            Some(WheelDown),
            Some(WheelLeft),
            Some(WheelRight),
            Some(Back),
            Some(Forward),
        ];
        for tracking in ["1000", "1002", "1003"] {
            for format in ["", "\x1b[?1005h", "\x1b[?1006h"] {
                let size = Size::new(300, 260);
                let config = Config {
                    size,
                    scrollback_lines: 0,
                };
                let mut a = AlacrittyTerminal::new(config);
                let mut g = GhosttyTerminal::new(config);
                let modes = format!("\x1b[?{tracking}h{format}");
                a.feed(modes.as_bytes());
                g.feed(modes.as_bytes());
                for action in [
                    MouseAction::Press,
                    MouseAction::Motion,
                    MouseAction::Release,
                ] {
                    for button in buttons {
                        for mods in all_mods() {
                            for (x, y) in [
                                (0.0, 0.0),
                                (9.9, 19.9),
                                (10.0, 20.0),
                                (2215.0, 4435.0),
                                (2235.0, 21.0),
                                (2999.0, 5199.0),
                                (3000.0, 5200.0),
                                (3001.0, 5.0),
                                (-1.0, 5.0),
                                (5.0, 1e9),
                                (f32::NAN, f32::NEG_INFINITY),
                            ] {
                                let e = MouseEvent {
                                    action,
                                    button,
                                    mods,
                                    x,
                                    y,
                                    cell: CELL,
                                };
                                let (ours, theirs) = (a.encode_mouse(&e), g.encode_mouse(&e));
                                assert_eq!(
                                    ours.escape_ascii().to_string(),
                                    theirs.escape_ascii().to_string(),
                                    "{modes:?} {e:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
