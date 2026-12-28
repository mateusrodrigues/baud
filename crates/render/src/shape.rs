//! Shaping a row of cells into glyphs.
//!
//! A row is cut into runs of cells that share a font and a face; each run is
//! shaped as one string, so ligatures and contextual alternates work, and
//! each glyph lands on the cell its cluster starts in. The cursor's cell is
//! a run of its own, so a ligature never hides where the cursor is. Shaped
//! rows are cached by content, colors left out, so a row that didn't change
//! is not shaped again.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use baud_vt::{Attrs, StyledRow};
use swash::shape::ShapeContext;
use swash::text::Codepoint as _;

use crate::font::{Face, FontId, Fonts};

/// A glyph of a shaped row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Glyph {
    /// The cell its cluster starts in.
    pub col: u16,
    pub font: FontId,
    pub id: u16,
    /// From the cell's left edge, in pixels.
    pub x: f32,
    /// Up from the baseline, in pixels.
    pub y: f32,
}

pub(crate) struct Shaper {
    ctx: ShapeContext,
    /// Rows shaped for this frame, and for the one before: a row is kept
    /// as long as consecutive frames show it.
    now: HashMap<u64, Rc<[Glyph]>>,
    before: HashMap<u64, Rc<[Glyph]>>,
}

fn face(attrs: Attrs) -> Face {
    Face {
        bold: attrs.contains(Attrs::BOLD),
        italic: attrs.contains(Attrs::ITALIC),
    }
}

impl Shaper {
    pub fn new() -> Self {
        Self {
            ctx: ShapeContext::new(),
            now: HashMap::new(),
            before: HashMap::new(),
        }
    }

    /// Forgets every shaped row (after a font change).
    pub fn clear(&mut self) {
        self.now.clear();
        self.before.clear();
    }

    /// Starts a frame: rows not shown in the last one are dropped.
    pub fn next_frame(&mut self) {
        self.before = std::mem::take(&mut self.now);
    }

    /// The glyphs of `row`; `cursor` is the cursor's column if it's on this
    /// row.
    pub fn shape(
        &mut self,
        fonts: &mut Fonts,
        row: &StyledRow,
        cursor: Option<u16>,
    ) -> Rc<[Glyph]> {
        let key = row_key(row, cursor);
        if let Some(g) = self.now.get(&key) {
            return Rc::clone(g);
        }
        let glyphs = match self.before.remove(&key) {
            Some(g) => g,
            None => self.shape_row(fonts, row, cursor).into(),
        };
        self.now.insert(key, Rc::clone(&glyphs));
        glyphs
    }

    fn shape_row(&mut self, fonts: &mut Fonts, row: &StyledRow, cursor: Option<u16>) -> Vec<Glyph> {
        let mut out = Vec::new();
        let mut run = Run::default();
        for (col, cell) in row.cells.iter().enumerate() {
            let col = col as u16;
            let text = row.cell_text(usize::from(col));
            if cell.width == 0 || text.is_empty() {
                // A blank cell ends a run; the trailing half of a wide
                // character continues it.
                if cell.width != 0 {
                    self.flush(fonts, &mut run, &mut out);
                }
                continue;
            }
            let face = face(cell.style.attrs);
            let font = fonts
                .font_for(text, face, cell.width == 2)
                .unwrap_or_else(|| fonts.primary(face));
            let at_cursor = cursor == Some(col);
            if run.font != Some(font) || run.at_cursor || at_cursor {
                self.flush(fonts, &mut run, &mut out);
            }
            run.font = Some(font);
            run.at_cursor = at_cursor;
            run.starts.push((run.text.len() as u32, col));
            run.text.push_str(text);
        }
        self.flush(fonts, &mut run, &mut out);
        out
    }

    fn flush(&mut self, fonts: &Fonts, run: &mut Run, out: &mut Vec<Glyph>) {
        let Some(font_id) = run.font.take() else {
            return;
        };
        let font = &fonts.fonts[font_id as usize];
        let script = run
            .text
            .chars()
            .map(|c| c.script())
            .find(|s| {
                !matches!(
                    s,
                    swash::text::Script::Common | swash::text::Script::Inherited
                )
            })
            .unwrap_or(swash::text::Script::Latin);
        let on = u16::from(fonts.config().ligatures);
        let features = [("liga", on), ("calt", on), ("clig", on)];
        let mut shaper = self
            .ctx
            .builder(font.as_ref())
            .script(script)
            .size(fonts.config().px())
            .features(features.iter().copied())
            .variations(font.variations.iter().copied())
            .build();
        shaper.add_str(&run.text);
        let starts = &run.starts;
        shaper.shape_with(|cluster| {
            // The cell whose text the cluster starts in.
            let at = cluster.source.start;
            let i = starts.partition_point(|&(start, _)| start <= at);
            let col = starts[i.saturating_sub(1)].1;
            let mut pen = 0.0;
            for g in cluster.glyphs {
                out.push(Glyph {
                    col,
                    font: font_id,
                    id: g.id,
                    x: pen + g.x,
                    y: g.y,
                });
                pen += g.advance;
            }
        });
        run.text.clear();
        run.starts.clear();
        run.at_cursor = false;
    }
}

/// The cells being gathered into one shaping run.
#[derive(Default)]
struct Run {
    font: Option<FontId>,
    text: String,
    /// Where each cell's text starts in `text`, and its column.
    starts: Vec<(u32, u16)>,
    at_cursor: bool,
}

/// A hash of what shaping a row depends on: its text, widths, faces and
/// where the cursor splits it.
fn row_key(row: &StyledRow, cursor: Option<u16>) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    row.text.hash(&mut h);
    for cell in &row.cells {
        (cell.text.start, cell.text.end, cell.width).hash(&mut h);
        let f = face(cell.style.attrs);
        (f.bold, f.italic).hash(&mut h);
    }
    cursor.hash(&mut h);
    h.finish()
}
