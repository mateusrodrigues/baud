//! Finding fonts, and the cell size they make.
//!
//! Discovery goes through fontique, which asks each platform's own font
//! system: fontconfig on Linux and the BSDs (loaded at run time, so builds
//! need no fontconfig headers), CoreText, DirectWrite and Android's system
//! fonts. A character the chosen font lacks falls back to the fonts the
//! platform suggests for its script, and emoji to the platform's emoji font.

use std::collections::HashMap;

use fontique::{
    Attributes, Blob, Collection, CollectionOptions, FallbackKey, FontStyle, FontWeight, FontWidth,
    GenericFamily, QueryFamily, QueryFont, QueryStatus, Script, SourceCache,
};
use swash::text::Codepoint as _;
use swash::{CacheKey, FontRef, Setting};

/// Which fonts to use, and how big.
#[derive(Clone, Debug, PartialEq)]
pub struct FontConfig {
    /// Font families to try, in order. The system's monospace font comes
    /// after them, so an empty list or a family that isn't installed uses
    /// it.
    pub families: Vec<String>,
    /// The size in logical pixels: the font's em at a scale factor of 1.
    pub size: f32,
    /// Device pixels per logical pixel (2 on a typical HiDPI screen). Glyphs
    /// are rasterized at `size * scale`.
    pub scale: f32,
    /// Ligatures and contextual alternates (`liga`, `calt`).
    pub ligatures: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            families: Vec::new(),
            size: 13.0,
            scale: 1.0,
            ligatures: true,
        }
    }
}

impl FontConfig {
    /// The size glyphs are rasterized at, in device pixels.
    pub fn px(&self) -> f32 {
        (self.size * self.scale).clamp(1.0, 512.0)
    }
}

/// The cell grid a font makes, in device pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellMetrics {
    pub width: u32,
    pub height: u32,
    /// From the cell's top to the baseline.
    pub baseline: u32,
    /// From the cell's top to the top of an underline.
    pub underline_top: u32,
    /// From the cell's top to the top of a strikethrough line.
    pub strikethrough_top: u32,
    /// The thickness of underlines, strikethrough and overline.
    pub stroke: u32,
}

/// One of the four faces a cell's text can be in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Face {
    pub bold: bool,
    pub italic: bool,
}

impl Face {
    fn attributes(self) -> Attributes {
        Attributes::new(
            FontWidth::NORMAL,
            if self.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            if self.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
        )
    }

    fn index(self) -> usize {
        usize::from(self.bold) | usize::from(self.italic) << 1
    }
}

/// A font the renderer has loaded, by its index in [`Fonts::fonts`].
pub(crate) type FontId = u32;

/// A loaded font: its data, and what the platform suggests to make it look
/// like the face asked for.
pub(crate) struct Font {
    blob: Blob<u8>,
    offset: u32,
    key: CacheKey,
    /// Variation axis settings (weight, width, slant) for variable fonts.
    pub variations: Vec<Setting<f32>>,
    /// Draw it bolder than it is: there is no bold face.
    pub embolden: bool,
    /// Slant it by this many degrees: there is no italic face.
    pub skew: Option<f32>,
}

impl Font {
    pub fn as_ref(&self) -> FontRef<'_> {
        FontRef {
            data: self.blob.as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }

    fn covers(&self, text: &str) -> bool {
        let charmap = self.as_ref().charmap();
        text.chars()
            .filter(|c| !ignorable(*c))
            .all(|c| charmap.map(c) != 0)
    }
}

/// Code points that need no glyph of their own: joiners, variation
/// selectors and the like. A font is never rejected for lacking them.
fn ignorable(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

/// Whether `text` (a cell's grapheme cluster) asks for an emoji glyph: an
/// emoji with emoji presentation, by default or by its variation selector.
fn wants_emoji(text: &str, wide: bool) -> bool {
    if text.contains('\u{fe0e}') {
        return false;
    }
    if text.contains('\u{fe0f}') || text.contains('\u{200d}') {
        return true;
    }
    let mut chars = text.chars();
    let Some(c) = chars.next() else {
        return false;
    };
    // Regional indicators (flags) and keycaps' bases are emoji only in
    // pairs; a wide cell is how the terminal says so.
    (wide && c.is_emoji()) || ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

/// Every font the renderer uses, and which one draws what.
pub struct Fonts {
    config: FontConfig,
    collection: Collection,
    source_cache: SourceCache,
    pub(crate) fonts: Vec<Font>,
    /// Each face's primary font.
    primary: [FontId; 4],
    /// Which font draws a grapheme cluster that the primary font doesn't,
    /// per face: `None` for one no font has.
    fallback: HashMap<(String, Face, bool), Option<FontId>>,
    /// Loaded fonts by blob and index, so a font found twice loads once.
    loaded: HashMap<(u64, u32, Face), FontId>,
    metrics: CellMetrics,
    family: String,
}

/// Why the renderer can't start.
#[derive(Debug)]
pub enum Error {
    /// No font at all: neither the families asked for nor a monospace
    /// font the system knows.
    NoFont,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoFont => f.write_str("no monospace font found"),
        }
    }
}

impl std::error::Error for Error {}

impl Fonts {
    /// Loads the system's font list and finds the fonts `config` names.
    pub fn new(config: FontConfig) -> Result<Self, Error> {
        let collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: true,
        });
        Self::with_collection(collection, config).map_err(|e| e.0)
    }

    /// Finds the fonts `config` names in `collection`; on failure, hands
    /// the collection back.
    fn with_collection(
        collection: Collection,
        config: FontConfig,
    ) -> Result<Self, Box<(Error, Collection)>> {
        let mut fonts = Self {
            config,
            collection,
            source_cache: SourceCache::default(),
            fonts: Vec::new(),
            primary: [0; 4],
            fallback: HashMap::new(),
            loaded: HashMap::new(),
            metrics: CellMetrics {
                width: 1,
                height: 1,
                baseline: 1,
                underline_top: 1,
                strikethrough_top: 1,
                stroke: 1,
            },
            family: String::new(),
        };
        for bold in [false, true] {
            for italic in [false, true] {
                let face = Face { bold, italic };
                let Some(id) = fonts.find_primary(face) else {
                    return Err(Box::new((Error::NoFont, fonts.collection)));
                };
                fonts.primary[face.index()] = id;
            }
        }
        fonts.metrics = fonts.measure();
        Ok(fonts)
    }

    /// Uses `config` from now on, keeping the system's font list. Fonts
    /// are found again; ids handed out before mean nothing after. On
    /// failure nothing changes.
    pub fn set_config(&mut self, config: FontConfig) -> Result<(), Error> {
        let collection = std::mem::replace(
            &mut self.collection,
            Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
        );
        match Self::with_collection(collection, config) {
            Ok(fonts) => {
                *self = fonts;
                Ok(())
            }
            Err(e) => {
                let (e, collection) = *e;
                self.collection = collection;
                Err(e)
            }
        }
    }

    pub fn config(&self) -> &FontConfig {
        &self.config
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// The family of the regular face's font: the one in use, which may
    /// be the system's monospace font rather than one asked for.
    pub fn family(&self) -> &str {
        &self.family
    }

    fn find_primary(&mut self, face: Face) -> Option<FontId> {
        let families: Vec<String> = self.config.families.clone();
        let mut query = self.collection.query(&mut self.source_cache);
        query.set_families(
            families
                .iter()
                .map(|f| QueryFamily::Named(f.as_str()))
                .chain([QueryFamily::Generic(GenericFamily::Monospace)]),
        );
        query.set_attributes(face.attributes());
        let font = query.first_available_font()?;
        drop(query);
        if face
            == (Face {
                bold: false,
                italic: false,
            })
        {
            self.family = self
                .collection
                .family_name(font.family.0)
                .unwrap_or_default()
                .to_owned();
        }
        self.load(&font, face)
    }

    fn load(&mut self, font: &QueryFont, face: Face) -> Option<FontId> {
        let key = (font.blob.id(), font.index, face);
        if let Some(&id) = self.loaded.get(&key) {
            return Some(id);
        }
        let r = FontRef::from_index(font.blob.as_ref(), font.index as usize)?;
        let id = self.fonts.len() as FontId;
        self.fonts.push(Font {
            blob: font.blob.clone(),
            offset: r.offset,
            key: r.key,
            variations: font
                .synthesis
                .variation_settings()
                .map(|(tag, v)| Setting {
                    tag: u32::from_be_bytes(tag.to_bytes()),
                    value: v,
                })
                .collect(),
            embolden: font.synthesis.embolden(),
            skew: font.synthesis.skew(),
        });
        self.loaded.insert(key, id);
        Some(id)
    }

    /// The font that draws `text` (one cell's grapheme cluster) in `face`.
    /// `wide` says the cell is two columns wide. `None` when no font has
    /// it: the caller draws the primary font's missing-glyph box.
    pub(crate) fn font_for(&mut self, text: &str, face: Face, wide: bool) -> Option<FontId> {
        let emoji = wants_emoji(text, wide);
        let primary = self.primary[face.index()];
        if !emoji && self.fonts[primary as usize].covers(text) {
            return Some(primary);
        }
        let key = (text.to_owned(), face, emoji);
        if let Some(&found) = self.fallback.get(&key) {
            return found;
        }
        let found = self.find_fallback(text, face, emoji);
        self.fallback.insert(key, found);
        found
    }

    fn find_fallback(&mut self, text: &str, face: Face, emoji: bool) -> Option<FontId> {
        let base = text.chars().next()?;
        let script = script_of(text);
        let mut candidates: Vec<QueryFont> = Vec::new();
        {
            let names = self.config.families.clone();
            let mut query = self.collection.query(&mut self.source_cache);
            let mut list: Vec<QueryFamily<'_>> = Vec::new();
            if emoji {
                list.push(QueryFamily::Generic(GenericFamily::Emoji));
            }
            list.extend(names.iter().map(|f| QueryFamily::Named(f.as_str())));
            list.push(QueryFamily::Generic(GenericFamily::Monospace));
            if !emoji {
                list.push(QueryFamily::Generic(GenericFamily::Emoji));
            }
            query.set_families(list);
            query.set_attributes(face.attributes());
            query.set_fallbacks(FallbackKey::new(script, None));
            query.matches_with(|font| {
                let has = font.charmap().is_some_and(|cmap| {
                    text.chars()
                        .filter(|c| !ignorable(*c))
                        .all(|c| cmap.map(c).is_some_and(|g| g != 0))
                });
                if has {
                    candidates.push(font.clone());
                    QueryStatus::Stop
                } else {
                    QueryStatus::Continue
                }
            });
        }
        if let Some(font) = candidates.first() {
            return self.load(font, face);
        }
        // Not every font of the cluster at once: settle for one that has its
        // first character.
        if text.chars().count() > 1 {
            return self.font_for(&base.to_string(), face, false);
        }
        None
    }

    /// The primary font of `face`.
    pub(crate) fn primary(&self, face: Face) -> FontId {
        self.primary[face.index()]
    }

    fn measure(&self) -> CellMetrics {
        let px = self.config.px();
        let font = &self.fonts[self.primary[0] as usize];
        let r = font.as_ref();
        let coords: Vec<_> = Vec::new();
        let m = r.metrics(&coords).scale(px);
        let glyphs = r.glyph_metrics(&coords).scale(px);
        let charmap = r.charmap();
        // The widest of the printable ASCII characters: a monospace font's
        // advance, and room enough for a proportional one.
        let advance = (0x21u8..0x7f)
            .map(|c| glyphs.advance_width(charmap.map(c as char)))
            .fold(0.0f32, f32::max);
        let advance = if advance > 0.0 {
            advance
        } else {
            m.average_width.max(px / 2.0)
        };
        let width = advance.round().max(1.0) as u32;
        let ascent = m.ascent;
        let descent = m.descent.abs();
        let height = (ascent + descent + m.leading.max(0.0)).ceil().max(1.0) as u32;
        // Any leading goes half above the text, half below.
        let extra = height as f32 - (ascent + descent);
        let baseline = (ascent + extra / 2.0).round().clamp(1.0, height as f32) as u32;
        let stroke = m.stroke_size.round().clamp(1.0, (height / 4).max(1) as f32) as u32;
        // swash's underline offset is the distance of the line's top below
        // the baseline, negative below.
        let underline = if m.underline_offset != 0.0 {
            baseline as f32 - m.underline_offset
        } else {
            baseline as f32 + descent / 2.0
        };
        let underline_top = underline.round().clamp(0.0, (height - stroke) as f32) as u32;
        let strike = if m.strikeout_offset > 0.0 {
            m.strikeout_offset
        } else {
            m.x_height / 2.0
        };
        let strikethrough_top = (baseline as f32 - strike - stroke as f32 / 2.0)
            .round()
            .clamp(0.0, (height - stroke) as f32) as u32;
        CellMetrics {
            width,
            height,
            baseline,
            underline_top,
            strikethrough_top,
            stroke,
        }
    }
}

/// The script of a grapheme cluster, as fontique names scripts (ISO 15924):
/// its first character's that isn't common to many scripts.
fn script_of(text: &str) -> Script {
    use swash::text::Script as S;
    let script = text
        .chars()
        .map(|c| c.script())
        .find(|s| !matches!(s, S::Common | S::Inherited | S::Unknown))
        .unwrap_or(S::Latin);
    let tag = script.to_opentype().to_be_bytes();
    // OpenType tags are mostly ISO 15924 codes in lower case. The rest:
    // swash gives the second-generation Indic tags (`dev2` and so on),
    // Pollard is `miao`, the short tags are padded with spaces, and `kana`
    // (Katakana in ISO) stands for both Japanese syllabaries.
    let iso: [u8; 4] = match &tag {
        b"bng2" => *b"Beng",
        b"dev2" => *b"Deva",
        b"gjr2" => *b"Gujr",
        b"gur2" => *b"Guru",
        b"knd2" => *b"Knda",
        b"miao" => *b"Plrd",
        b"mlm2" => *b"Mlym",
        b"mym2" => *b"Mymr",
        b"ory2" => *b"Orya",
        b"tml2" => *b"Taml",
        b"lao " => *b"Laoo",
        b"yi  " => *b"Yiii",
        b"nko " => *b"Nkoo",
        b"vai " => *b"Vaii",
        [a, b, c, d] => [a.to_ascii_uppercase(), *b, *c, *d],
    };
    Script::from_bytes(iso)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_use_iso_codes() {
        assert_eq!(script_of("a"), Script::from_bytes(*b"Latn"));
        assert_eq!(script_of("中"), Script::from_bytes(*b"Hani"));
        assert_eq!(script_of("ж"), Script::from_bytes(*b"Cyrl"));
        assert_eq!(script_of("ລ"), Script::from_bytes(*b"Laoo"));
        assert_eq!(script_of("-"), Script::from_bytes(*b"Latn"));
        assert_eq!(script_of("\u{905}"), Script::from_bytes(*b"Deva"));
        assert_eq!(script_of("\u{b85}"), Script::from_bytes(*b"Taml"));
        assert_eq!(script_of("\u{1000}"), Script::from_bytes(*b"Mymr"));
        assert_eq!(script_of("\u{a4d0}"), Script::from_bytes(*b"Lisu"));
    }

    #[test]
    fn emoji_presentation() {
        assert!(wants_emoji("\u{1f600}", true));
        assert!(wants_emoji("\u{2764}\u{fe0f}", true));
        assert!(!wants_emoji("\u{2764}\u{fe0e}", false));
        assert!(!wants_emoji("a", false));
        assert!(!wants_emoji("\u{2764}", false));
    }
}
