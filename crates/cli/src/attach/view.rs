//! What `baud attach` draws: the block's terminal, in the terminal it runs
//! in.
//!
//! When the block's pane is the terminal's size, the pane's bytes go
//! straight through (after [`QueryFilter`]): colors, the alternate screen,
//! mouse modes and the terminal's own scrollback all work as they would
//! with the program run directly. When the sizes differ (another client
//! set the window's size, or the window is split), bytes written for one
//! size can't be shown at another, so it draws the pane's text from a
//! local copy of its terminal instead: plain text, the part that fits
//! (following the cursor), with a frame around a smaller pane and a status
//! line that says why. Every byte goes to the local copy either way, so
//! switching back repaints the screen as it is.

use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use baud_proto::methods::session::CellSize;
use baud_vt::{Config, DefaultTerminal, Size, Snapshot, Terminal};

use super::filter::QueryFilter;

/// What the render thread is told.
pub enum Event {
    /// A snapshot of the pane: its size and the VT bytes that rebuild it.
    Snapshot { size: CellSize, vt: Vec<u8> },
    /// The pane's output.
    Output(Vec<u8>),
    /// The pane's size changed, between the output before and after.
    Resized(CellSize),
    /// The pane's stream ended; another may follow.
    Closed,
    /// The terminal `baud attach` runs in changed size: the new size is in
    /// the [`TerminalSize`] slot. (The slot, not the event, carries it: the
    /// event may not fit in a full queue, and the input thread never waits
    /// on this one.)
    Terminal,
    /// Bytes for the terminal itself, as they are (an OSC 52 clipboard
    /// write).
    Raw(Vec<u8>),
}

/// Puts the terminal back as a program would expect to find it: the main
/// screen, no mouse, paste, focus or keyboard reporting, normal cursor and
/// keypad keys, then a soft reset (styles, margins, autowrap, the cursor
/// shown).
const RESET_MODES: &[u8] = b"\x1b[?1049l\
\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\
\x1b[?2004l\x1b[?1004l\x1b[?1l\x1b>\x1b[=0u\x1b[!p\x1b[?25h";

/// How long a terminal that changed size waits for the pane to follow
/// before it switches to the text view: the new viewport goes to the server
/// and the pane's resize comes back, usually well within this.
const SETTLE: Duration = Duration::from_millis(200);

/// The terminal's latest size, set by the input thread on SIGWINCH and
/// taken by the render thread.
pub type TerminalSize = Arc<Mutex<Option<CellSize>>>;

/// Draws one pane, on its own thread, until `events` closes; then leaves the
/// terminal as [`RESET_MODES`] does, with the cursor on its last line.
pub fn run(
    events: Receiver<Event>,
    tty: CellSize,
    resized: TerminalSize,
    hint: String,
    mut out: impl Write,
) {
    let mut screen = Screen::new(tty, hint);
    let mut buf = Vec::new();
    loop {
        let event = match screen.settle {
            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(at) => events.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match event {
            Ok(event) => screen.handle(event, &mut buf),
            Err(RecvTimeoutError::Timeout) => screen.refit(&mut buf),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Draw once for everything that is waiting.
        while let Ok(event) = events.try_recv() {
            screen.handle(event, &mut buf);
        }
        let size = resized.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(size) = size {
            screen.terminal(size, &mut buf);
        }
        // Output that keeps coming doesn't hold off the deadline.
        if screen.settle.is_some_and(|at| Instant::now() >= at) {
            screen.refit(&mut buf);
        }
        screen.paint(&mut buf);
        if out.write_all(&buf).and_then(|()| out.flush()).is_err() {
            // The terminal is gone; nothing left to draw on.
            return;
        }
        buf.clear();
    }
    screen.leave(&mut buf);
    let _ = out.write_all(&buf).and_then(|()| out.flush());
}

struct Screen {
    /// The local copy of the pane's terminal, once a snapshot came.
    term: Option<DefaultTerminal>,
    tty: CellSize,
    /// Whether the pane's bytes go straight through.
    passthrough: bool,
    /// Whether the text view needs drawing.
    dirty: bool,
    filter: QueryFilter,
    /// How to detach, for the status line.
    hint: String,
    /// While the terminal's new size waits for the pane's: when to give up
    /// and refit anyway.
    settle: Option<Instant>,
}

impl Screen {
    fn new(tty: CellSize, hint: String) -> Self {
        Self {
            term: None,
            tty,
            passthrough: false,
            dirty: false,
            filter: QueryFilter::default(),
            hint,
            settle: None,
        }
    }

    fn handle(&mut self, event: Event, out: &mut Vec<u8>) {
        match event {
            Event::Snapshot { size, vt } => {
                let mut term = DefaultTerminal::new(Config {
                    size: Size::new(size.cols, size.rows),
                    scrollback_lines: 0,
                });
                term.feed(&vt);
                self.term = Some(term);
                // Starts over, from the snapshot's bytes.
                self.passthrough = false;
                self.refit(out);
            }
            Event::Output(data) => {
                let Some(term) = &mut self.term else { return };
                term.feed(&data);
                if self.passthrough {
                    self.filter.filter(&data, out);
                } else {
                    self.dirty = true;
                }
            }
            Event::Resized(size) => {
                let Some(term) = &mut self.term else { return };
                term.resize(Size::new(size.cols, size.rows));
                self.refit(out);
            }
            Event::Closed => {
                self.term = None;
                self.dirty = false;
            }
            // The run loop reads the size after this.
            Event::Terminal => {}
            Event::Raw(bytes) => out.extend_from_slice(&bytes),
        }
    }

    /// The terminal changed size.
    fn terminal(&mut self, size: CellSize, out: &mut Vec<u8>) {
        if size == self.tty {
            return;
        }
        self.tty = size;
        if self.passthrough && self.term.is_some() {
            // The pane will most likely follow (this client set its size):
            // wait for it rather than flash the text view.
            self.settle = Some(Instant::now() + SETTLE);
        } else {
            self.refit(out);
        }
    }

    /// Picks how to draw after a size changed, and redraws: the pane's
    /// state as bytes when the sizes match, else the text view.
    fn refit(&mut self, out: &mut Vec<u8>) {
        self.settle = None;
        let Some(term) = &self.term else { return };
        let size = term.size();
        let fits = size.cols == self.tty.cols && size.rows == self.tty.rows;
        out.extend_from_slice(RESET_MODES);
        if fits {
            out.extend_from_slice(b"\x1b[H\x1b[2J");
            self.filter.reset();
            self.filter.filter(&term.replay(0).bytes, out);
            self.dirty = false;
        } else {
            self.dirty = true;
        }
        self.passthrough = fits;
    }

    fn paint(&mut self, out: &mut Vec<u8>) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        if let Some(term) = &self.term {
            paint_text(&term.snapshot(), self.tty, &self.hint, out);
        }
    }

    /// Leaves the terminal for the shell: modes reset, the cursor below
    /// what was drawn.
    fn leave(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(RESET_MODES);
        let _ = write!(out, "\x1b[{};1H", self.tty.rows);
        if !self.passthrough {
            // The status line.
            out.extend_from_slice(b"\x1b[2K");
        }
        out.extend_from_slice(b"\r\n");
    }
}

/// Draws a pane's screen as plain text in a terminal of size `tty`: the
/// part that fits, scrolled to keep the cursor in view, a frame on the
/// sides where the pane ends, and a status line on the last row.
fn paint_text(snap: &Snapshot, tty: CellSize, hint: &str, out: &mut Vec<u8>) {
    let cols = usize::from(tty.cols);
    // The last row is the status line, when there is room for one.
    let status = tty.rows >= 2;
    let rows = usize::from(tty.rows) - usize::from(status);
    let pane_cols = usize::from(snap.size.cols);
    let pane_rows = snap.rows.len();
    let cursor_row = usize::from(snap.cursor.row);
    let cursor_col = usize::from(snap.cursor.col);
    let top = (cursor_row + 1).saturating_sub(rows);
    let left = (cursor_col + 1).saturating_sub(cols);

    // Synchronized output, so the terminal shows the whole frame at once.
    out.extend_from_slice(b"\x1b[?2026h\x1b[?25l\x1b[0m");
    for y in 0..rows {
        let _ = write!(out, "\x1b[{};1H\x1b[2K", y + 1);
        let mut used = 0;
        if let Some(row) = snap.rows.get(top + y) {
            for cell in row.cells.iter().skip(left) {
                let w = usize::from(cell.width);
                if w == 0 {
                    // The trailing half of a wide character whose leading
                    // half is left of the view: a blank keeps the columns.
                    if used == 0 {
                        out.push(b' ');
                        used = 1;
                    }
                    continue;
                }
                if used + w > cols {
                    break;
                }
                if cell.text.is_empty() {
                    out.push(b' ');
                } else {
                    out.extend_from_slice(cell.text.as_bytes());
                }
                used += w;
            }
            // The pane's right edge, if it falls inside the terminal.
            let edge = pane_cols - left.min(pane_cols);
            if edge < cols {
                out.extend(std::iter::repeat_n(b' ', edge.saturating_sub(used)));
                out.extend_from_slice("│".as_bytes());
            }
        } else if top + y == pane_rows {
            // The pane's bottom edge.
            let edge = (pane_cols - left.min(pane_cols)).min(cols);
            for _ in 0..edge {
                out.extend_from_slice("─".as_bytes());
            }
            if edge < cols {
                out.extend_from_slice("┘".as_bytes());
            }
        }
    }
    if status {
        let text = format!(
            " pane {}x{}, terminal {}x{}: text only · {hint} ",
            snap.size.cols, snap.size.rows, tty.cols, tty.rows
        );
        let _ = write!(out, "\x1b[{};1H\x1b[2K\x1b[7m", tty.rows);
        out.extend(text.chars().take(cols).collect::<String>().bytes());
        out.extend_from_slice(b"\x1b[0m");
    }
    if snap.cursor.visible
        && (top..top + rows).contains(&cursor_row)
        && (left..left + cols).contains(&cursor_col)
    {
        let _ = write!(
            out,
            "\x1b[{};{}H\x1b[?25h",
            cursor_row - top + 1,
            cursor_col - left + 1
        );
    }
    out.extend_from_slice(b"\x1b[?2026l");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(size: CellSize, bytes: &[u8]) -> Snapshot {
        let mut t = DefaultTerminal::new(Config {
            size: Size::new(size.cols, size.rows),
            scrollback_lines: 0,
        });
        t.feed(bytes);
        t.snapshot()
    }

    /// What `paint_text` leaves on a terminal of size `tty`.
    fn painted(snap: &Snapshot, tty: CellSize) -> Vec<String> {
        let mut out = Vec::new();
        paint_text(snap, tty, "^\\ detaches", &mut out);
        let s = snapshot(tty, &out);
        s.rows.iter().map(|r| r.text()).collect()
    }

    const fn size(cols: u16, rows: u16) -> CellSize {
        CellSize { cols, rows }
    }

    #[test]
    fn a_smaller_pane_is_framed() {
        let snap = snapshot(size(5, 2), b"hello\r\nab");
        let rows = painted(&snap, size(10, 5));
        assert_eq!(rows[0], "hello│");
        assert_eq!(rows[1], "ab   │");
        assert_eq!(rows[2], "─────┘");
        assert_eq!(rows[3], "");
        assert_eq!(rows[4], " pane 5x2,");
    }

    #[test]
    fn a_larger_pane_follows_the_cursor() {
        let snap = snapshot(size(20, 6), b"1\r\n2\r\n3\r\n4\r\n5\r\n0123456789abcdef");
        let rows = painted(&snap, size(8, 4));
        // Three rows of text and a status line; the cursor is on the last
        // row, past column 8.
        assert_eq!(rows[..3], ["", "", "9abcdef"]);
        assert!(rows[3].starts_with(" pane 20"), "{rows:?}");
    }

    #[test]
    fn a_wide_character_cut_at_the_left_edge_keeps_the_columns() {
        let snap = snapshot(size(12, 1), "中abcdefgh".as_bytes());
        // The cursor is at column 10: the view starts at column 1, the
        // trailing half of 中.
        let rows = painted(&snap, size(10, 2));
        assert_eq!(rows[0], " abcdefgh");
    }

    #[test]
    fn the_status_line_is_clipped() {
        let snap = snapshot(size(4, 1), b"x");
        let rows = painted(&snap, size(6, 2));
        assert_eq!(rows[0], "x   │");
        assert_eq!(rows[1], " pane");
    }

    #[test]
    fn matching_sizes_pass_bytes_through() {
        let mut s = Screen::new(size(10, 3), String::new());
        let mut out = Vec::new();
        s.handle(
            Event::Snapshot {
                size: size(10, 3),
                vt: b"hi".to_vec(),
            },
            &mut out,
        );
        assert!(s.passthrough);
        out.clear();
        s.handle(Event::Output(b"\x1b[31mred\x1b[6n".to_vec()), &mut out);
        assert_eq!(out, b"\x1b[31mred");
        // Another size: the text view.
        s.handle(Event::Resized(size(8, 3)), &mut out);
        assert!(!s.passthrough && s.dirty);
        out.clear();
        s.handle(Event::Output(b"!".to_vec()), &mut out);
        assert!(out.is_empty());
        // The terminal follows: bytes again, starting with the screen.
        s.terminal(size(8, 3), &mut out);
        assert!(s.passthrough);
        assert!(s.settle.is_none());
        let shown = snapshot(size(8, 3), &out);
        assert_eq!(shown.rows[0].text(), "hired!");

        // The terminal changes size while the bytes go through: it waits
        // for the pane to follow, and the pane's resize refits.
        out.clear();
        s.terminal(size(9, 3), &mut out);
        assert!(s.passthrough && s.settle.is_some() && out.is_empty());
        s.handle(Event::Resized(size(9, 3)), &mut out);
        assert!(s.passthrough && s.settle.is_none());
        assert!(!out.is_empty());
    }
}
