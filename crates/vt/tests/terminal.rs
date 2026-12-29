//! Behaviour every backend must share. Each enabled backend runs the same
//! suite; `cargo test -p baud-vt --features ghostty` adds libghostty-vt.

#![cfg(any(feature = "alacritty", feature = "ghostty"))]

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use baud_vt::{
    Attrs, CellPoint, Color, Config, CursorShape, OscTerminator, Rgb, Row, SelectBy, Size,
    StyledRow, StyledScreen, Terminal, Underline, ViewPoint,
};

fn term<T: Terminal>(cols: u16, rows: u16) -> T {
    term_with(cols, rows, 100)
}

fn term_with<T: Terminal>(cols: u16, rows: u16, scrollback_lines: usize) -> T {
    T::new(Config {
        size: Size::new(cols, rows),
        scrollback_lines,
    })
}

/// Lines `l<i>` for each `i` in `range`, each ended by CR LF.
fn numbered(range: Range<usize>) -> Vec<u8> {
    range
        .map(|i| format!("l{i}\r\n"))
        .collect::<String>()
        .into()
}

/// The texts [`numbered`] prints, without line ends.
fn names(range: Range<usize>) -> Vec<String> {
    range.map(|i| format!("l{i}")).collect()
}

fn wraps(rows: &[Row]) -> Vec<bool> {
    rows.iter().map(|r| r.wrapped).collect()
}

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter().map(Row::text).collect()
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

/// Neither engine answers the OSC 7501 support query: the server does, from
/// the OSC handler, so a pane answers it once on either backend.
fn engine_leaves_the_osc_7501_query_unanswered<T: Terminal>() {
    let mut t: T = term(80, 24);
    let out = Rc::new(RefCell::new(Vec::new()));
    let o = Rc::clone(&out);
    t.set_pty_writer(Box::new(move |b| o.borrow_mut().extend_from_slice(b)));
    let seen = Rc::new(RefCell::new(Vec::new()));
    let s = Rc::clone(&seen);
    t.set_osc_handler(Box::new(move |osc| s.borrow_mut().push(osc.data.to_vec())));
    t.feed(b"\x1b]7501;?\x1b\\\x1b]7501;?\x07\x1b[6n");
    assert_eq!(*seen.borrow(), [b"7501;?".to_vec(), b"7501;?".to_vec()]);
    // Only the cursor position report.
    assert_eq!(&*out.borrow(), b"\x1b[1;1R");
}

fn scrollback_ranges<T: Terminal>() {
    let mut t: T = term(10, 3);
    assert_eq!(t.scrollback_len(), 0);
    assert!(t.scrollback(0..10).is_empty());

    // 12 lines and the empty one the cursor ends on: the top 10 scroll off.
    t.feed(&numbered(0..12));
    let snap = t.snapshot();
    assert_eq!(texts(&snap.rows), ["l10", "l11", ""]);
    assert_eq!(snap.scrollback_len, 10);
    assert_eq!(t.scrollback_len(), 10);

    let all = t.scrollback(0..10);
    assert_eq!(texts(&all), names(0..10));
    assert!(all.iter().all(|r| r.cells.len() == 10 && !r.wrapped));
    assert_eq!(texts(&t.scrollback(3..5)), names(3..5));
    assert_eq!(texts(&t.scrollback(9..10)), ["l9"]);

    // Ranges reaching past the end are cut short, or come back empty.
    assert_eq!(texts(&t.scrollback(8..20)), names(8..10));
    assert!(t.scrollback(10..11).is_empty());
    assert!(t.scrollback(50..60).is_empty());
    assert!(t.scrollback(4..4).is_empty());
    let (start, end) = (6, 2);
    assert!(t.scrollback(start..end).is_empty());

    // The alternate screen has no scrollback; the primary's comes back.
    t.feed(b"\x1b[?1049h");
    assert_eq!(t.scrollback_len(), 0);
    assert!(t.scrollback(0..10).is_empty());
    t.feed(b"\x1b[?1049l");
    assert_eq!(texts(&t.scrollback(0..10)), names(0..10));
}

fn scrollback_keeps_cells_and_wrapping<T: Terminal>() {
    let mut t: T = term(4, 2);
    // Rows "漢xa" and "bcde" soft-wrap, then "f" and two empty rows; the
    // screen keeps the last two.
    t.feed("漢xabcdef\r\n\r\n".as_bytes());
    let rows = t.scrollback(0..10);
    assert_eq!(texts(&rows), ["漢xa", "bcde", "f"]);
    assert_eq!(
        rows.iter().map(|r| r.wrapped).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(rows[0].cells[0].text, "漢");
    assert_eq!(rows[0].cells[0].width, 2);
    assert_eq!(rows[0].cells[1].width, 0);
}

fn scrollback_limit_trims_the_oldest_lines<T: Terminal>() {
    let mut t: T = term_with(10, 3, 5);
    // l0..l17 scroll off; the limit keeps the newest five.
    t.feed(&numbered(0..20));
    assert_eq!(t.scrollback_len(), 5);
    assert_eq!(t.snapshot().scrollback_len, 5);
    assert_eq!(texts(&t.scrollback(0..100)), names(13..18));

    // Two more lines trim two more, and the rest move down by two.
    t.feed(&numbered(20..22));
    assert_eq!(texts(&t.scrollback(0..5)), names(15..20));
    assert_eq!(texts(&t.scrollback(4..5)), ["l19"]);
    assert!(t.scrollback(5..6).is_empty());

    // No scrollback at all: nothing is kept, so growing the screen can't
    // pull old lines back into view either.
    let mut t: T = term_with(10, 3, 0);
    t.feed(&numbered(0..20));
    assert_eq!(t.scrollback_len(), 0);
    assert!(t.scrollback(0..10).is_empty());
    t.resize(Size::new(10, 6));
    assert_eq!(texts(&t.snapshot().rows)[..2], ["l18", "l19"]);

    // Many pages' worth. libghostty-vt stores scrollback in pages of a few
    // hundred lines and trims whole pages, so it can keep up to a page fewer
    // than the limit (the fallback keeps exactly the limit). It also caps
    // scrollback by memory, one page by default; the line limit must be the
    // one that counts.
    let mut t: T = term_with(80, 3, 2000);
    t.feed(&numbered(0..5000));
    // l0..l4997 scrolled off; whatever is kept is the newest of them.
    let len = t.scrollback_len();
    assert!((1000..=2000).contains(&len), "kept {len} lines");
    assert_eq!(texts(&t.scrollback(0..len)), names(4998 - len..4998));
}

/// Output that exercises what a replay carries: styles (SGR, underline
/// styles and colors), a hyperlink, wide characters, a soft wrap, a
/// background-colored line, modes, a C0 control inside a CSI, and a pen
/// left set.
fn sample() -> Vec<u8> {
    let s = "plain \x1b[1;31mbold red\x1b[0m \x1b[4:3;58;5;9;38;2;1;2;3munder\x1b[0m\r\n\
             \x1b]8;id=a;https://example.com/\x1b\\link\x1b]8;;\x1b\\ 漢字 wide\r\n\
             0123456789abcdefghijklmnopqrstuvwxyz wraps\r\n\
             \x1b]2;title\x07\x1b[?2004h\x1b[?1h\x1b[44m\x1b[2K blue\x1b[0m\r\n\
             \x1b[3;5H\x1b[7mmid\x1b[1\r;3m é";
    s.as_bytes().to_vec()
}

/// Asserts that `a` and `b` show the same screen and cursor, and write
/// their state the same way (styles and modes included).
fn assert_same<T: Terminal>(a: &T, b: &T, scrollback: usize) {
    let (sa, sb) = (a.snapshot(), b.snapshot());
    assert_eq!(texts(&sa.rows), texts(&sb.rows));
    assert_eq!(sa.rows, sb.rows);
    assert_eq!(sa.cursor, sb.cursor);
    let (ra, rb) = (a.replay(scrollback), b.replay(scrollback));
    assert_eq!(
        String::from_utf8_lossy(&ra.bytes),
        String::from_utf8_lossy(&rb.bytes)
    );
}

fn replay_rebuilds_screen_and_scrollback<T: Terminal>() {
    let mut t: T = term(20, 5);
    t.feed(&numbered(0..10));
    t.feed(&sample());
    let len = t.scrollback_len();
    let r = t.replay(3);
    assert_eq!(
        (r.size, r.scrollback_lines, r.scrollback_len),
        (t.size(), 3, len)
    );

    let mut u: T = term(20, 5);
    u.feed(&r.bytes);
    assert_same(&t, &u, 3);
    assert_eq!(u.scrollback_len(), 3);
    assert_eq!(u.scrollback(0..3), t.scrollback(len - 3..len));

    // Without scrollback, and with more asked for than there is.
    let r = t.replay(0);
    assert_eq!(r.scrollback_lines, 0);
    let mut u: T = term(20, 5);
    u.feed(&r.bytes);
    assert_eq!(u.scrollback_len(), 0);
    assert_eq!(u.snapshot().rows, t.snapshot().rows);
    assert_eq!(t.replay(1000).scrollback_lines, len);

    // Both carry on the same way.
    let more = b"\x1b[Bnext\r\nline\x1b[?2004l";
    t.feed(more);
    let mut u: T = term(20, 5);
    u.feed(&t.replay(3).bytes);
    let mut v: T = term(20, 5);
    v.feed(&r.bytes);
    v.feed(more);
    assert_eq!(v.snapshot().rows, t.snapshot().rows);
    assert_same(&t, &u, 3);
}

/// A replay taken anywhere in the stream, even inside an escape sequence
/// or a UTF-8 character, then followed by the rest of the stream, ends
/// where the stream itself ends.
fn replay_mid_sequence<T: Terminal>() {
    let s = sample();
    for k in 0..=s.len() {
        let mut a: T = term(20, 5);
        a.feed(&s[..k]);
        let mut b: T = term(20, 5);
        b.feed(&a.replay(100).bytes);
        a.feed(&s[k..]);
        b.feed(&s[k..]);
        assert_same(&a, &b, 100);
    }
}

fn replay_of_the_alternate_screen<T: Terminal>() {
    let mut t: T = term(10, 3);
    t.feed(b"primary\r\n\x1b[?1049h\x1b[2;3Halt");
    let r = t.replay(100);
    assert_eq!(r.scrollback_lines, 0);
    let mut u: T = term(10, 3);
    u.feed(&r.bytes);
    assert_same(&t, &u, 100);
    // It is the alternate screen: leaving it shows the primary screen, which
    // the replay leaves blank.
    u.feed(b"\x1b[?1049l");
    assert_eq!(texts(&u.snapshot().rows), ["", "", ""]);
}

fn replay_keeps_a_pending_wrap<T: Terminal>() {
    let mut t: T = term(5, 3);
    t.feed(b"abcde");
    let mut u: T = term(5, 3);
    u.feed(&t.replay(0).bytes);
    t.feed(b"f");
    u.feed(b"f");
    assert_eq!(texts(&u.snapshot().rows), ["abcde", "f", ""]);
    assert_same(&t, &u, 0);
}

fn replay_keeps_a_wide_character_at_the_margin<T: Terminal>() {
    // The wide character fills the last two columns, with a pending wrap.
    let mut t: T = term(6, 3);
    t.feed("abcd漢".as_bytes());
    let mut u: T = term(6, 3);
    u.feed(&t.replay(0).bytes);
    assert_eq!(texts(&u.snapshot().rows), ["abcd漢", "", ""]);
    assert_same(&t, &u, 0);
    t.feed(b"f");
    u.feed(b"f");
    assert_eq!(texts(&u.snapshot().rows), ["abcd漢", "f", ""]);
    assert_same(&t, &u, 0);
}

fn replay_keeps_a_wrapped_line_before_a_blank_one<T: Terminal>() {
    // "abcdefg" wraps onto row 1, which is then erased: row 0 still wraps.
    let mut t: T = term(5, 4);
    t.feed(b"abcdefg\r\x1b[2K\r\n\r\nxy");
    let want = texts(&t.snapshot().rows);
    assert_eq!(want, ["abcde", "", "", "xy"]);
    let mut u: T = term(5, 4);
    u.feed(&t.replay(0).bytes);
    assert_eq!(texts(&u.snapshot().rows), want);
    assert_same(&t, &u, 0);
    // The same in scrollback.
    t.feed(b"\r\n1\r\n2\r\n3\r\n4");
    let len = t.scrollback_len();
    let mut v: T = term(5, 10);
    v.feed(&t.scrollback_vt(0..len));
    assert_eq!(v.snapshot().rows[..len].to_vec(), t.scrollback(0..len));
}

fn replay_keeps_a_wide_wrap_before_a_blank_line<T: Terminal>() {
    // "中" doesn't fit after "abcd": row 0 ends in a spacer and wraps, and
    // "中" goes to row 1, which is then erased or written over. Written over,
    // libghostty-vt turns the spacer into an erased cell, which its replay
    // can only write as a space: there only text and wraps must match.
    for (input, row1) in [("abcd中\r\x1b[2K", ""), ("abcd中\rxyz", "xyz")] {
        let mut t: T = term(5, 4);
        t.feed(format!("{input}\r\n\r\nxy").as_bytes());
        let want = texts(&t.snapshot().rows);
        assert_eq!(want, ["abcd", row1, "", "xy"], "{input:?}");
        let mut u: T = term(5, 4);
        u.feed(&t.replay(0).bytes);
        let (st, su) = (t.snapshot(), u.snapshot());
        assert_eq!(texts(&su.rows), want, "{input:?}");
        assert_eq!(wraps(&su.rows), wraps(&st.rows), "{input:?}");
        assert_eq!(su.cursor, st.cursor, "{input:?}");
        let exact = row1.is_empty() || !std::any::type_name::<T>().contains("Ghostty");
        if exact {
            assert_same(&t, &u, 0);
        }
        // The same in scrollback.
        t.feed(b"\r\n1\r\n2\r\n3\r\n4");
        let len = t.scrollback_len();
        let mut v: T = term(5, 10);
        v.feed(&t.scrollback_vt(0..len));
        let (got, want) = (&v.snapshot().rows[..len], t.scrollback(0..len));
        assert_eq!(texts(got), texts(&want), "{input:?}");
        assert_eq!(wraps(got), wraps(&want), "{input:?}");
        if exact {
            assert_eq!(got, want, "{input:?}");
        }
    }
}

fn scrollback_vt_rebuilds_lines<T: Terminal>() {
    let mut t: T = term(10, 2);
    t.feed(b"\x1b[1mbold\x1b[0m\r\n\x1b[41mred bg    \x1b[0m\r\n");
    t.feed(b"a line long enough to wrap twice\r\n");
    t.feed(&numbered(0..4));
    let len = t.scrollback_len();
    assert!(len >= 8, "{len}");
    let lines = |range: Range<usize>| {
        let mut u: T = term(10, 20);
        u.feed(&t.scrollback_vt(range.clone()));
        u.snapshot().rows[..range.len()].to_vec()
    };
    assert_eq!(lines(0..len), t.scrollback(0..len));
    // Ranges that split the wrapped line join up again.
    for k in 0..len {
        let mut u: T = term(10, 20);
        u.feed(&t.scrollback_vt(0..k));
        u.feed(&t.scrollback_vt(k..len));
        assert_eq!(
            u.snapshot().rows[..len],
            t.scrollback(0..len)[..],
            "split at {k}"
        );
    }
    // Styles come through: lines scrolled into another terminal's
    // scrollback write the same bytes.
    // Every line ends in CR LF, so on a one-line screen each one scrolls
    // off as the next starts.
    let mut u: T = term(10, 1);
    u.feed(&t.scrollback_vt(0..len));
    assert_eq!(u.scrollback_len(), len);
    assert_eq!(u.scrollback_vt(0..len), t.scrollback_vt(0..len));
    assert!(t.scrollback_vt(len..len + 5).is_empty());
}

/// Each row's cells as (text, width), trailing blanks dropped.
fn styled_texts(screen: &StyledScreen) -> Vec<String> {
    screen.rows.iter().map(styled_text).collect()
}

fn styled_text(row: &StyledRow) -> String {
    let mut s = String::new();
    for (i, cell) in row.cells.iter().enumerate() {
        match (cell.width, row.cell_text(i)) {
            (0, _) => {}
            (_, "") => s.push(' '),
            (_, t) => s.push_str(t),
        }
    }
    s.truncate(s.trim_end_matches(' ').len());
    s
}

/// Colors, attributes, underline styles and grapheme clusters, as a
/// renderer reads them.
fn styled_screen_has_styles<T: Terminal>() {
    let mut t: T = term(20, 4);
    t.feed(b"\x1b[1;31mA\x1b[0;3;38;5;200;48;2;1;2;3mB\x1b[0m");
    t.feed(b"\x1b[2;7;8;9;53mC\x1b[0;4:3;58;5;12mD\x1b[0;4:2mE\x1b[0;4:4mF\x1b[0;4:5mG\x1b[0m");
    t.feed("\r\n\u{4e2d}e\u{301}\x1b[44m\x1b[K\x1b[0m".as_bytes());
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    assert_eq!(s.size, Size::new(20, 4));
    assert_eq!(s.rows.len(), 4);
    assert_eq!(styled_texts(&s)[..2], ["ABCDEFG", "\u{4e2d}e\u{301}"]);
    let row = &s.rows[0];
    let a = row.cells[0].style;
    assert_eq!(a.fg, Color::Indexed(1));
    assert!(a.attrs.contains(Attrs::BOLD));
    let b = row.cells[1].style;
    assert_eq!(b.fg, Color::Indexed(200));
    assert_eq!(b.bg, Color::Rgb(Rgb::new(1, 2, 3)));
    assert!(b.attrs.contains(Attrs::ITALIC) && !b.attrs.contains(Attrs::BOLD));
    let c = row.cells[2].style.attrs;
    for attr in [
        Attrs::FAINT,
        Attrs::INVERSE,
        Attrs::INVISIBLE,
        Attrs::STRIKETHROUGH,
    ] {
        assert!(c.contains(attr), "{attr:?}");
    }
    let d = row.cells[3].style;
    assert_eq!(d.underline, Underline::Curly);
    assert_eq!(d.underline_color, Color::Indexed(12));
    assert_eq!(row.cells[4].style.underline, Underline::Double);
    assert_eq!(row.cells[5].style.underline, Underline::Dotted);
    assert_eq!(row.cells[6].style.underline, Underline::Dashed);
    assert_eq!(row.cells[7].style, Default::default());
    // A wide character, its trailing half, and a cluster of two code
    // points; then cells erased with a background color.
    let row = &s.rows[1];
    assert_eq!((row.cells[0].width, row.cells[1].width), (2, 0));
    assert_eq!(row.cell_text(1), "");
    assert_eq!(row.cell_text(2), "e\u{301}");
    assert_eq!(row.cells[2].width, 1);
    assert_eq!(row.cells[3].style.bg, Color::Indexed(4));
    assert_eq!(row.cells[19].style.bg, Color::Indexed(4));
    assert_eq!(row.cells.len(), 20);
}

fn styled_screen_has_the_cursor<T: Terminal>() {
    let mut t: T = term(10, 3);
    let mut s = StyledScreen::default();
    t.feed(b"ab");
    t.styled_screen(0, &mut s);
    assert_eq!((s.cursor.col, s.cursor.row, s.cursor.visible), (2, 0, true));
    assert_eq!(s.cursor.shape, CursorShape::Block);
    t.feed(b"\x1b[6 q");
    t.styled_screen(0, &mut s);
    assert_eq!(
        (s.cursor.shape, s.cursor.blinking),
        (CursorShape::Bar, false)
    );
    t.feed(b"\x1b[3 q");
    t.styled_screen(0, &mut s);
    assert_eq!(
        (s.cursor.shape, s.cursor.blinking),
        (CursorShape::Underline, true)
    );
    t.feed(b"\x1b[?25l");
    t.styled_screen(0, &mut s);
    assert!(!s.cursor.visible);
    // On a wide character's trailing half, the cursor is on its leading
    // half.
    t.feed("\x1b[?25h\x1b[2;1H\u{4e2d}\x1b[D".as_bytes());
    t.styled_screen(0, &mut s);
    assert_eq!((s.cursor.col, s.cursor.row), (0, 1));
}

/// Scrolled back, the view shows scrollback over the top of the screen.
fn styled_screen_scrolled_back<T: Terminal>() {
    let mut t: T = term(10, 3);
    t.feed(&numbered(0..6));
    t.feed(b"\x1b[32mx");
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    assert_eq!(styled_texts(&s), ["l4", "l5", "x"]);
    assert_eq!(s.scroll, 0);
    t.styled_screen(2, &mut s);
    assert_eq!(styled_texts(&s), ["l2", "l3", "l4"]);
    assert_eq!(s.scroll, 2);
    assert!(!s.cursor.visible);
    t.styled_screen(1, &mut s);
    assert_eq!(styled_texts(&s), ["l3", "l4", "l5"]);
    assert!(!s.cursor.visible);
    // Past the oldest line, the view stops at it.
    t.styled_screen(100, &mut s);
    assert_eq!(s.scroll, 4);
    assert_eq!(styled_texts(&s), ["l0", "l1", "l2"]);
    // The cursor scrolls down with the screen while it's in view.
    t.feed(b"\x1b[H");
    t.styled_screen(2, &mut s);
    assert_eq!((s.cursor.row, s.cursor.visible), (2, true));
    t.feed(b"\x1b[3;1H");
    t.styled_screen(0, &mut s);
    assert_eq!(s.rows[2].cells[0].style.fg, Color::Indexed(2));
    // The buffers are reused: a smaller terminal leaves no extra rows.
    t.resize(Size::new(5, 2));
    t.styled_screen(0, &mut s);
    assert_eq!(s.rows.len(), 2);
    assert!(s.rows.iter().all(|r| r.cells.len() == 5));
}

/// A long grapheme cluster comes through whole, on the screen and
/// scrolled back.
fn styled_screen_keeps_long_clusters<T: Terminal>() {
    let mut t: T = term(10, 3);
    let cluster: String = std::iter::once('e')
        .chain(std::iter::repeat_n('\u{301}', 24))
        .collect();
    t.feed(cluster.as_bytes());
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    assert_eq!(s.rows[0].cell_text(0), cluster);
    t.feed(b"\r\n\r\n\r\n");
    t.styled_screen(1, &mut s);
    assert_eq!(s.rows[0].cell_text(0), cluster);
}

/// The styled screen has the snapshot's text and soft wraps.
fn styled_screen_matches_the_snapshot<T: Terminal>() {
    let mut t: T = term(20, 5);
    t.feed(&sample());
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    let snap = t.snapshot();
    assert_eq!(styled_texts(&s), texts(&snap.rows));
    assert_eq!(
        s.rows.iter().map(|r| r.wrapped).collect::<Vec<_>>(),
        wraps(&snap.rows)
    );
}

/// A terminal keeps at least two columns, so a wide character fits, and
/// one row, whatever size it is given.
fn the_smallest_terminal_fits_a_wide_character<T: Terminal>() {
    let mut t: T = term(1, 1);
    assert_eq!(t.size(), Size::new(2, 1));
    t.feed("\u{3000}\u{3000}x\u{4e00}".as_bytes());
    for size in [Size::new(1, 2), Size::new(0, 0), Size::new(2, 0)] {
        t.resize(size);
        assert_eq!(t.size(), Size::new(2, size.rows.max(1)));
        t.feed("\u{4e00}a\u{4e00}\r\n\u{3000}".as_bytes());
        let snap = t.snapshot();
        assert!(snap.rows.iter().all(|r| r.cells.len() == 2));
    }
}

fn at(col: u16, row: u16) -> ViewPoint {
    ViewPoint {
        col,
        row,
        right: false,
        scroll: 0,
    }
}

/// The far edge of a cell.
fn past(col: u16, row: u16) -> ViewPoint {
    ViewPoint {
        right: true,
        ..at(col, row)
    }
}

fn drag<T: Terminal>(t: &mut T, by: SelectBy, from: ViewPoint, to: ViewPoint) -> Option<String> {
    t.select(from, by, false);
    t.extend_selection(to);
    t.selection_text()
}

fn highlighted<T: Terminal>(t: &mut T, scroll: usize) -> Option<(CellPoint, CellPoint)> {
    let mut s = StyledScreen::default();
    t.styled_screen(scroll, &mut s);
    s.selection.map(|s| (s.start, s.end))
}

fn selects_between_cell_edges<T: Terminal>() {
    let mut t: T = term(20, 4);
    t.feed(b"hello world\r\nsecond   \r\n\r\nlast");
    t.select(at(6, 0), SelectBy::Cell, false);
    assert_eq!(t.selection_text(), None);
    assert_eq!(highlighted(&mut t, 0), None);
    // Less than half a cell isn't one.
    t.extend_selection(at(6, 0));
    assert_eq!(t.selection_text(), None);
    t.extend_selection(past(6, 0));
    assert_eq!(t.selection_text().as_deref(), Some("w"));
    t.extend_selection(at(11, 0));
    assert_eq!(t.selection_text().as_deref(), Some("world"));
    // Back past where it started.
    t.extend_selection(at(3, 0));
    assert_eq!(t.selection_text().as_deref(), Some("lo "));
    assert_eq!(
        highlighted(&mut t, 0),
        Some((CellPoint::new(3, 0), CellPoint::new(5, 0)))
    );
    // Across lines, without the blanks that end them.
    t.extend_selection(past(3, 3));
    assert_eq!(t.selection_text().as_deref(), Some("world\nsecond\n\nlast"));
    // Backwards, and from the far edge of a line.
    assert_eq!(
        drag(&mut t, SelectBy::Cell, past(1, 1), past(19, 0)).as_deref(),
        Some("se")
    );
    // Off the screen is its nearest cell.
    assert_eq!(
        drag(&mut t, SelectBy::Cell, at(0, 3), past(99, 99)).as_deref(),
        Some("last")
    );
    t.clear_selection();
    assert_eq!(t.selection_text(), None);
    assert!(!t.extend_selection(at(3, 0)));
    assert_eq!(t.selection_text(), None);
    // One that has only been started can be grown.
    t.select(at(0, 0), SelectBy::Cell, false);
    assert!(t.extend_selection(at(5, 0)));
    assert_eq!(t.selection_text().as_deref(), Some("hello"));
    // Printed spaces after a line's text are left out like blanks, also
    // when some of them aren't selected.
    assert_eq!(
        drag(&mut t, SelectBy::Cell, at(0, 1), at(8, 1)).as_deref(),
        Some("second")
    );
    assert_eq!(drag(&mut t, SelectBy::Cell, at(6, 1), at(8, 1)), None);
    assert_eq!(
        drag(&mut t, SelectBy::Cell, at(0, 0), at(6, 0)).as_deref(),
        Some("hello "),
        "text follows"
    );
}

fn selects_words_and_lines<T: Terminal>() {
    let mut t: T = term(12, 5);
    // The path wraps after 12 columns.
    t.feed(b"see (/usr/share/doc/x.md:7) ok\r\nnext");
    let path = Some("/usr/share/doc/x.md:7");
    for p in [at(6, 0), at(0, 1), at(1, 2)] {
        t.select(p, SelectBy::Word, false);
        assert_eq!(t.selection_text().as_deref(), path, "{p:?}");
    }
    t.select(at(4, 0), SelectBy::Word, false);
    assert_eq!(t.selection_text().as_deref(), Some("("));
    // Dragging takes whole words, both ways.
    assert_eq!(
        drag(&mut t, SelectBy::Word, at(1, 0), at(7, 0)).as_deref(),
        Some("see (/usr/share/doc/x.md:7")
    );
    assert_eq!(
        drag(&mut t, SelectBy::Word, at(1, 3), at(4, 2)).as_deref(),
        Some("ok\nnext")
    );
    t.extend_selection(at(2, 3));
    assert_eq!(t.selection_text().as_deref(), Some("next"));

    t.select(at(1, 1), SelectBy::Line, false);
    let line = "see (/usr/share/doc/x.md:7) ok";
    assert_eq!(t.selection_text().as_deref(), Some(line));
    assert_eq!(
        highlighted(&mut t, 0),
        Some((CellPoint::new(0, 0), CellPoint::new(11, 2)))
    );
    t.extend_selection(at(0, 3));
    assert_eq!(t.selection_text(), Some(format!("{line}\nnext")));
    // An empty line can be selected, but there is nothing to copy.
    t.select(at(3, 4), SelectBy::Line, false);
    assert!(highlighted(&mut t, 0).is_some());
    assert_eq!(t.selection_text(), None);
}

fn selects_a_block_of_cells<T: Terminal>() {
    let mut t: T = term(10, 4);
    t.feed(b"abcdef\r\nab\r\nABCDEFGHIJ1");
    t.select(at(4, 0), SelectBy::Cell, true);
    t.extend_selection(at(1, 2));
    assert_eq!(t.selection_text().as_deref(), Some("bcd\nb\nBCD"));
    let mut s = StyledScreen::default();
    t.styled_screen(0, &mut s);
    let sel = s.selection.unwrap();
    assert!(sel.rectangular);
    assert!(sel.contains(1, 1) && sel.contains(3, 2) && !sel.contains(4, 1));
    // Growing the other way still starts from the same corner.
    t.extend_selection(at(6, 2));
    assert_eq!(t.selection_text().as_deref(), Some("ef\n\nEF"));
    t.extend_selection(at(4, 2));
    assert_eq!(t.selection_text(), None);
}

fn selects_whole_wide_characters<T: Terminal>() {
    let mut t: T = term(5, 4);
    // The third doesn't fit on the first line, and wraps.
    t.feed("\u{4e2d}\u{6587}\u{5b57}x".as_bytes());
    assert_eq!(
        drag(&mut t, SelectBy::Cell, at(1, 0), at(3, 0)).as_deref(),
        Some("\u{4e2d}\u{6587}")
    );
    assert_eq!(
        highlighted(&mut t, 0),
        Some((CellPoint::new(0, 0), CellPoint::new(3, 0)))
    );
    for p in [at(1, 0), at(1, 1), at(2, 1)] {
        t.select(p, SelectBy::Word, false);
        assert_eq!(
            t.selection_text().as_deref(),
            Some("\u{4e2d}\u{6587}\u{5b57}x"),
            "{p:?}"
        );
    }
}

fn a_selection_follows_its_text<T: Terminal>() {
    let mut t: T = term_with(10, 3, 1000);
    t.feed(&numbered(0..6));
    let first = t.scrollback_len();
    let want = drag(&mut t, SelectBy::Cell, at(0, 0), past(9, 1));
    assert!(want.is_some());
    t.feed(&numbered(6..10));
    assert_eq!(t.scrollback_len(), first + 4);
    assert_eq!(t.selection_text(), want);
    assert_eq!(highlighted(&mut t, 0), None);
    // Partly in view, then all of it.
    assert_eq!(
        highlighted(&mut t, 3),
        Some((CellPoint::new(0, 0), CellPoint::new(9, 0)))
    );
    assert_eq!(
        highlighted(&mut t, 4),
        Some((CellPoint::new(0, 0), CellPoint::new(9, 1)))
    );
    // It can be made and grown while scrolled back.
    let back = |p: ViewPoint, scroll| ViewPoint { scroll, ..p };
    t.select(back(at(0, 0), 4), SelectBy::Line, false);
    let line = t.selection_text().unwrap();
    assert!(want.unwrap().starts_with(&line));
    t.extend_selection(back(at(0, 0), 3));
    assert!(
        t.selection_text()
            .unwrap()
            .starts_with(&format!("{line}\n"))
    );
    // Its text goes with the scrollback.
    t.feed(b"\x1b[3J\x1b[2J\x1b[H");
    assert_eq!(t.selection_text(), None);
}

fn a_selection_ends_when_its_text_changes<T: Terminal>() {
    let select = |t: &mut T| {
        t.feed(b"\x1b[H\x1b[2Jone two\r\nthree");
        assert_eq!(
            drag(t, SelectBy::Cell, at(4, 0), at(7, 0)).as_deref(),
            Some("two")
        );
    };
    let mut t: T = term(20, 4);
    // Elsewhere on the screen is fine, and so is another height.
    select(&mut t);
    t.feed(b" four");
    assert_eq!(t.selection_text().as_deref(), Some("two"));
    t.resize(Size::new(20, 6));
    assert_eq!(t.selection_text().as_deref(), Some("two"));
    select(&mut t);
    t.feed(b"\x1b[1;5Hsix");
    assert_eq!(highlighted(&mut t, 0), None);
    assert_eq!(t.selection_text(), None);

    for change in [&b"\x1b[?1049h"[..], b"\x1bc"] {
        select(&mut t);
        t.feed(change);
        assert_eq!(t.selection_text(), None, "{change:?}");
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.selection_text(), None, "{change:?}");
    }
    select(&mut t);
    t.resize(Size::new(21, 6));
    assert_eq!(t.selection_text(), None);

    // Scrollback doesn't change, but a taller screen takes lines back.
    let mut t: T = term_with(10, 3, 1000);
    t.feed(b"one\r\ntwo\r\nthree");
    t.select(at(0, 0), SelectBy::Line, false);
    t.feed(b"\r\nfour\r\nfive");
    assert_eq!(t.selection_text().as_deref(), Some("one"));
    t.resize(Size::new(10, 5));
    assert_eq!(t.selection_text().as_deref(), Some("one"));
    assert_eq!(
        highlighted(&mut t, 0),
        Some((CellPoint::new(0, 0), CellPoint::new(9, 0)))
    );
    t.feed(b"\x1b[Hsix");
    assert_eq!(t.selection_text(), None);
}

fn a_selection_outlives_trimmed_scrollback<T: Terminal>() {
    let mut t: T = term_with(10, 3, 50);
    t.feed(&numbered(0..20));
    t.select(at(0, 1), SelectBy::Line, false);
    let want = t.selection_text();
    assert!(want.is_some());
    // The oldest lines go, but not these.
    t.feed(&numbered(20..60));
    assert_eq!(t.selection_text(), want);
    // Until they do.
    t.feed(&numbered(60..5000));
    assert_eq!(t.selection_text(), None);

    // One whose first line went keeps the rest, from the oldest line left,
    // also when a backend drops many lines at once (see above).
    let mut t: T = term_with(10, 3, 50);
    t.feed(b"top\r\n");
    t.select(at(1, 0), SelectBy::Cell, false);
    for n in 0..5000 {
        t.feed(&numbered(n..n + 1));
        assert!(t.extend_selection(past(9, 1)), "{n}");
    }
    let mut left = texts(&t.scrollback(0..50));
    left.extend(["l4998".into(), "l4999".into()]);
    assert_eq!(t.selection_text(), Some(left.join("\n")));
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
            #[test]
            fn engine_leaves_the_osc_7501_query_unanswered() {
                super::engine_leaves_the_osc_7501_query_unanswered::<$backend>();
            }
            #[test]
            fn scrollback_ranges() {
                super::scrollback_ranges::<$backend>();
            }
            #[test]
            fn scrollback_keeps_cells_and_wrapping() {
                super::scrollback_keeps_cells_and_wrapping::<$backend>();
            }
            #[test]
            fn scrollback_limit_trims_the_oldest_lines() {
                super::scrollback_limit_trims_the_oldest_lines::<$backend>();
            }
            #[test]
            fn replay_rebuilds_screen_and_scrollback() {
                super::replay_rebuilds_screen_and_scrollback::<$backend>();
            }
            #[test]
            fn replay_mid_sequence() {
                super::replay_mid_sequence::<$backend>();
            }
            #[test]
            fn replay_of_the_alternate_screen() {
                super::replay_of_the_alternate_screen::<$backend>();
            }
            #[test]
            fn replay_keeps_a_pending_wrap() {
                super::replay_keeps_a_pending_wrap::<$backend>();
            }
            #[test]
            fn replay_keeps_a_wide_character_at_the_margin() {
                super::replay_keeps_a_wide_character_at_the_margin::<$backend>();
            }
            #[test]
            fn replay_keeps_a_wrapped_line_before_a_blank_one() {
                super::replay_keeps_a_wrapped_line_before_a_blank_one::<$backend>();
            }
            #[test]
            fn replay_keeps_a_wide_wrap_before_a_blank_line() {
                super::replay_keeps_a_wide_wrap_before_a_blank_line::<$backend>();
            }
            #[test]
            fn scrollback_vt_rebuilds_lines() {
                super::scrollback_vt_rebuilds_lines::<$backend>();
            }
            #[test]
            fn styled_screen_has_styles() {
                super::styled_screen_has_styles::<$backend>();
            }
            #[test]
            fn styled_screen_has_the_cursor() {
                super::styled_screen_has_the_cursor::<$backend>();
            }
            #[test]
            fn styled_screen_scrolled_back() {
                super::styled_screen_scrolled_back::<$backend>();
            }
            #[test]
            fn styled_screen_keeps_long_clusters() {
                super::styled_screen_keeps_long_clusters::<$backend>();
            }
            #[test]
            fn styled_screen_matches_the_snapshot() {
                super::styled_screen_matches_the_snapshot::<$backend>();
            }
            #[test]
            fn the_smallest_terminal_fits_a_wide_character() {
                super::the_smallest_terminal_fits_a_wide_character::<$backend>();
            }
            #[test]
            fn selects_between_cell_edges() {
                super::selects_between_cell_edges::<$backend>();
            }
            #[test]
            fn selects_words_and_lines() {
                super::selects_words_and_lines::<$backend>();
            }
            #[test]
            fn selects_a_block_of_cells() {
                super::selects_a_block_of_cells::<$backend>();
            }
            #[test]
            fn selects_whole_wide_characters() {
                super::selects_whole_wide_characters::<$backend>();
            }
            #[test]
            fn a_selection_follows_its_text() {
                super::a_selection_follows_its_text::<$backend>();
            }
            #[test]
            fn a_selection_ends_when_its_text_changes() {
                super::a_selection_ends_when_its_text_changes::<$backend>();
            }
            #[test]
            fn a_selection_outlives_trimmed_scrollback() {
                super::a_selection_outlives_trimmed_scrollback::<$backend>();
            }
        }
    };
}

#[cfg(feature = "alacritty")]
suite!(alacritty, baud_vt::AlacrittyTerminal);
#[cfg(feature = "ghostty")]
suite!(ghostty, baud_vt::GhosttyTerminal);

/// The server and a client may run different backends: each one's replay
/// must load into the other.
#[cfg(all(feature = "alacritty", feature = "ghostty"))]
#[test]
fn replays_load_across_backends() {
    use baud_vt::{AlacrittyTerminal, GhosttyTerminal};

    fn check<A: Terminal, B: Terminal>() {
        let mut a: A = term(20, 5);
        a.feed(&numbered(0..10));
        a.feed(&sample());
        let mut b: B = term(20, 5);
        b.feed(&a.replay(3).bytes);
        let (sa, sb) = (a.snapshot(), b.snapshot());
        assert_eq!(texts(&sa.rows), texts(&sb.rows));
        assert_eq!(sa.cursor, sb.cursor);
        let wrapped = |rows: &[Row]| rows.iter().map(|r| r.wrapped).collect::<Vec<_>>();
        assert_eq!(wrapped(&sa.rows), wrapped(&sb.rows));
        let len = a.scrollback_len();
        assert_eq!(
            texts(&b.scrollback(0..3)),
            texts(&a.scrollback(len - 3..len))
        );
    }
    check::<AlacrittyTerminal, GhosttyTerminal>();
    check::<GhosttyTerminal, AlacrittyTerminal>();
}

/// Both backends read the same styled screen from the same output, apart
/// from what only one of them has (reverse video).
#[cfg(all(feature = "alacritty", feature = "ghostty"))]
#[test]
fn styled_screens_agree_across_backends() {
    use baud_vt::{AlacrittyTerminal, GhosttyTerminal};

    let mut a: AlacrittyTerminal = term(20, 5);
    let mut g: GhosttyTerminal = term(20, 5);
    for t in [&mut a as &mut dyn Terminal, &mut g] {
        t.feed(&numbered(0..8));
        t.feed(&sample());
        t.feed(b"\x1b[1;4:3;58:2::9:8:7;38;5;99mstyled\x1b[0m \x1b[41m\x1b[K\x1b[5 q");
    }
    for scroll in [0, 3] {
        let (mut sa, mut sg) = (StyledScreen::default(), StyledScreen::default());
        a.styled_screen(scroll, &mut sa);
        g.styled_screen(scroll, &mut sg);
        assert_eq!(sa, sg, "scrolled back {scroll}");
    }
}
