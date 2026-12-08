//! Fallback backend on `alacritty_terminal` (pure Rust).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;

use crate::{
    Cell, Config, Cursor, OscHandler, OscTap, PtyWriter, Row, Size, Snapshot, Terminal,
    clamp_range, clamp_size,
};

/// Collects engine events; replies are drained after each chunk so they keep
/// their place in the stream relative to OSC handler calls.
#[derive(Clone, Default)]
struct Listener {
    replies: Rc<RefCell<Vec<u8>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(s) = event {
            self.replies.borrow_mut().extend_from_slice(s.as_bytes());
        }
    }
}

struct Dims(Size);

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        self.0.rows.into()
    }
    fn columns(&self) -> usize {
        self.0.cols.into()
    }
}

/// [`Terminal`] on `alacritty_terminal`.
pub struct AlacrittyTerminal {
    term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    tap: OscTap,
    osc_handler: Option<OscHandler>,
    pty_writer: Option<PtyWriter>,
    size: Size,
}

impl AlacrittyTerminal {
    /// Copies one line of the grid: a screen line (0 and up) or a scrollback
    /// line (negative).
    fn row(&self, y: Line) -> Row {
        let line = &self.term.grid()[y];
        let cols = self.term.grid().columns();
        let cells = (0..cols)
            .map(|x| {
                let c = &line[Column(x)];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    return Cell {
                        text: String::new(),
                        width: 0,
                    };
                }
                let mut text = String::new();
                if c.c != ' ' || c.zerowidth().is_some() {
                    text.push(c.c);
                    if let Some(zw) = c.zerowidth() {
                        text.extend(zw);
                    }
                }
                Cell {
                    text,
                    width: if c.flags.contains(Flags::WIDE_CHAR) {
                        2
                    } else {
                        1
                    },
                }
            })
            .collect();
        Row {
            cells,
            wrapped: line[Column(cols - 1)].flags.contains(Flags::WRAPLINE),
        }
    }

    fn flush_replies(listener: &Listener, pty_writer: &mut Option<PtyWriter>) {
        let mut replies = listener.replies.borrow_mut();
        if replies.is_empty() {
            return;
        }
        if let Some(w) = pty_writer {
            w(&replies);
        }
        replies.clear();
    }
}

impl Terminal for AlacrittyTerminal {
    fn new(config: Config) -> Self {
        let size = clamp_size(config.size);
        let listener = Listener::default();
        let term_config = TermConfig {
            scrolling_history: config.scrollback_lines,
            ..TermConfig::default()
        };
        Self {
            term: Term::new(term_config, &Dims(size), listener.clone()),
            parser: Processor::new(),
            listener,
            tap: OscTap::default(),
            osc_handler: None,
            pty_writer: None,
            size,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let Self {
            term,
            parser,
            listener,
            tap,
            osc_handler,
            pty_writer,
            ..
        } = self;
        tap.feed(
            bytes,
            |chunk| {
                parser.advance(term, chunk);
                Self::flush_replies(listener, pty_writer);
            },
            |osc| {
                if let Some(h) = osc_handler {
                    h(osc);
                }
            },
        );
    }

    fn resize(&mut self, size: Size) {
        let size = clamp_size(size);
        self.term.resize(Dims(size));
        self.size = size;
    }

    fn size(&self) -> Size {
        self.size
    }

    fn cursor(&self) -> Cursor {
        let point = self.term.grid().cursor.point;
        Cursor {
            col: u16::try_from(point.column.0).unwrap_or(u16::MAX),
            row: u16::try_from(point.line.0.max(0)).unwrap_or(u16::MAX),
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR),
        }
    }

    fn snapshot(&self) -> Snapshot {
        let lines = self.term.grid().screen_lines();
        Snapshot {
            size: self.size,
            cursor: self.cursor(),
            rows: (0..lines).map(|y| self.row(Line(y as i32))).collect(),
            scrollback_len: self.scrollback_len(),
        }
    }

    fn scrollback_len(&self) -> usize {
        self.term.grid().history_size()
    }

    fn scrollback(&self, range: Range<usize>) -> Vec<Row> {
        let len = self.scrollback_len();
        // Line -1 is the one just above the screen, -len the oldest.
        clamp_range(range, len)
            .map(|i| self.row(Line(i as i32 - len as i32)))
            .collect()
    }

    fn set_osc_handler(&mut self, handler: OscHandler) {
        self.osc_handler = Some(handler);
    }

    fn set_pty_writer(&mut self, writer: PtyWriter) {
        self.pty_writer = Some(writer);
    }
}
