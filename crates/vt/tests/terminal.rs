//! Behaviour every backend must share. Each enabled backend runs the same
//! suite; `cargo test -p baud-vt --features ghostty` adds libghostty-vt.

#![cfg(any(feature = "alacritty", feature = "ghostty"))]

use std::cell::RefCell;
use std::rc::Rc;

use baud_vt::{Config, OscTerminator, Size, Terminal};

fn term<T: Terminal>(cols: u16, rows: u16) -> T {
    T::new(Config {
        size: Size::new(cols, rows),
        scrollback_lines: 100,
    })
}

/// (OSC number, payload, terminator)
type Seen = Rc<RefCell<Vec<(Option<u32>, Vec<u8>, OscTerminator)>>>;

fn record_oscs<T: Terminal>(t: &mut T) -> Seen {
    let seen: Seen = Rc::default();
    let s = Rc::clone(&seen);
    t.set_osc_handler(Box::new(move |osc| {
        s.borrow_mut()
            .push((osc.number(), osc.payload().to_vec(), osc.terminator));
    }));
    seen
}

fn osc_7501_reaches_handler<T: Terminal>() {
    let mut t: T = term(80, 24);
    let seen = record_oscs(&mut t);
    // Program status, ST-terminated, split mid-sequence across two reads.
    t.feed(b"hi\x1b]7501;state=work");
    t.feed(b"ing:kind=agent\x1b\\there");
    let seen = seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, Some(7501));
    assert_eq!(seen[0].1, b"state=working:kind=agent");
    assert_eq!(seen[0].2, OscTerminator::St);
    // The OSC itself leaves no trace on screen.
    assert_eq!(t.snapshot().rows[0].text(), "hithere");
}

fn osc_7577_and_known_oscs_reach_handler<T: Terminal>() {
    let mut t: T = term(80, 24);
    let seen = record_oscs(&mut t);
    t.feed(b"\x1b]7577;pid=1:time=2:argv=dmlt:mac=00\x07");
    // OSC 2 (title) and OSC 133 are applied by the engine and still reported.
    t.feed(b"\x1b]2;title\x07\x1b]133;A\x1b\\");
    let numbers: Vec<_> = seen.borrow().iter().map(|s| s.0).collect();
    assert_eq!(numbers, [Some(7577), Some(2), Some(133)]);
    assert_eq!(seen.borrow()[0].2, OscTerminator::Bel);
}

fn handler_runs_in_stream_order<T: Terminal>() {
    let mut t: T = term(80, 24);
    // Engine replies and OSC handler calls land in one log, so the order
    // shows the engine had processed everything before the OSC (and nothing
    // after it) when the handler ran.
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let l = Rc::clone(&log);
    t.set_pty_writer(Box::new(move |b| {
        l.borrow_mut().push(String::from_utf8_lossy(b).into_owned())
    }));
    let l = Rc::clone(&log);
    t.set_osc_handler(Box::new(move |osc| {
        l.borrow_mut().push(format!("osc {:?}", osc.number()))
    }));
    t.feed(b"ab\x1b[6n\x1b]7501;state=done\x07cd\x1b[6n");
    assert_eq!(*log.borrow(), ["\x1b[1;3R", "osc Some(7501)", "\x1b[1;5R"]);
}

fn screen_text_cursor_and_resize<T: Terminal>() {
    let mut t: T = term(10, 3);
    t.feed(b"hello\r\nworld\x1b[1;3H");
    let snap = t.snapshot();
    assert_eq!(snap.size, Size::new(10, 3));
    assert_eq!(snap.rows.len(), 3);
    assert_eq!(snap.rows[0].text(), "hello");
    assert_eq!(snap.rows[1].text(), "world");
    assert_eq!((snap.cursor.row, snap.cursor.col), (0, 2));

    t.resize(Size::new(20, 5));
    assert_eq!(t.size(), Size::new(20, 5));
    let snap = t.snapshot();
    assert_eq!(snap.rows.len(), 5);
    assert_eq!(snap.rows[0].cells.len(), 20);
}

fn wide_chars_and_wrapping<T: Terminal>() {
    let mut t: T = term(4, 3);
    t.feed("漢x".as_bytes());
    let row = &t.snapshot().rows[0];
    assert_eq!(row.cells[0].text, "漢");
    assert_eq!(row.cells[0].width, 2);
    assert_eq!(row.cells[1].width, 0);
    assert_eq!(row.text(), "漢x");

    let mut t: T = term(4, 3);
    t.feed(b"abcdef");
    let snap = t.snapshot();
    assert!(snap.rows[0].wrapped);
    assert_eq!(snap.rows[1].text(), "ef");
}

fn replies_go_to_pty_writer<T: Terminal>() {
    let mut t: T = term(80, 24);
    let out = Rc::new(RefCell::new(Vec::new()));
    let o = Rc::clone(&out);
    t.set_pty_writer(Box::new(move |b| o.borrow_mut().extend_from_slice(b)));
    t.feed(b"ab\x1b[6n"); // cursor position report
    assert_eq!(&*out.borrow(), b"\x1b[1;3R");
}

macro_rules! suite {
    ($module:ident, $backend:ty) => {
        mod $module {
            #[test]
            fn osc_7501_reaches_handler() {
                super::osc_7501_reaches_handler::<$backend>();
            }
            #[test]
            fn osc_7577_and_known_oscs_reach_handler() {
                super::osc_7577_and_known_oscs_reach_handler::<$backend>();
            }
            #[test]
            fn handler_runs_in_stream_order() {
                super::handler_runs_in_stream_order::<$backend>();
            }
            #[test]
            fn screen_text_cursor_and_resize() {
                super::screen_text_cursor_and_resize::<$backend>();
            }
            #[test]
            fn wide_chars_and_wrapping() {
                super::wide_chars_and_wrapping::<$backend>();
            }
            #[test]
            fn replies_go_to_pty_writer() {
                super::replies_go_to_pty_writer::<$backend>();
            }
        }
    };
}

#[cfg(feature = "alacritty")]
suite!(alacritty, baud_vt::AlacrittyTerminal);
#[cfg(feature = "ghostty")]
suite!(ghostty, baud_vt::GhosttyTerminal);
