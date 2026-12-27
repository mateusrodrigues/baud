//! Turning glyphs and line decorations into bitmaps.

use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Format, Transform};

use crate::font::{CellMetrics, Font};

/// A rasterized glyph or decoration.
pub(crate) struct Bitmap {
    pub width: u32,
    pub height: u32,
    /// From the pen position to the bitmap's left edge.
    pub left: i32,
    /// From the baseline up to the bitmap's top edge.
    pub top: i32,
    /// RGBA when `color`, otherwise one coverage byte per pixel.
    pub data: Vec<u8>,
    pub color: bool,
}

/// Line decorations drawn as bitmaps one cell wide, so they join up from
/// cell to cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Sprite {
    Curly,
    Dotted,
    Dashed,
}

pub(crate) struct Rasterizer {
    ctx: ScaleContext,
}

impl Rasterizer {
    pub fn new() -> Self {
        Self {
            ctx: ScaleContext::new(),
        }
    }

    /// Rasterizes glyph `id` of `font` at `px` pixels per em: color layers
    /// or bitmaps if it has them (emoji), otherwise its outline.
    pub fn glyph(&mut self, font: &Font, id: u16, px: f32) -> Option<Bitmap> {
        let mut scaler = self
            .ctx
            .builder(font.as_ref())
            .size(px)
            .hint(true)
            .variations(font.variations.iter().copied())
            .build();
        let mut render = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ]);
        render.format(Format::Alpha);
        if font.embolden {
            render.embolden(px / 24.0);
        }
        if let Some(deg) = font.skew {
            render.transform(Some(Transform::skew(
                Angle::from_degrees(deg),
                Angle::from_degrees(0.0),
            )));
        }
        let image = render.render(&mut scaler, id)?;
        let color = match image.content {
            Content::Mask => false,
            Content::Color => true,
            // Not asked for (the format is alpha); treat it as coverage.
            Content::SubpixelMask => false,
        };
        let data = if image.content == Content::SubpixelMask {
            image.data.as_chunks::<4>().0.iter().map(|p| p[1]).collect()
        } else {
            image.data
        };
        Some(Bitmap {
            width: image.placement.width,
            height: image.placement.height,
            left: image.placement.left,
            top: image.placement.top,
            data,
            color,
        })
    }
}

/// Draws a decoration sprite for cells of `m`. Its `top` is measured from
/// the cell's top, down.
pub(crate) fn sprite(sprite: Sprite, m: &CellMetrics) -> Bitmap {
    let w = m.width;
    let stroke = m.stroke.max(1);
    match sprite {
        Sprite::Curly => {
            // One period of a sine wave per cell, centred on the underline.
            let amp = (m.height as f32 / 14.0).max(stroke as f32 * 0.75).max(1.0);
            let h = (2.0 * amp + stroke as f32 + 2.0).ceil() as u32;
            let mid = h as f32 / 2.0;
            let half = stroke as f32 / 2.0;
            let mut data = vec![0u8; (w * h) as usize];
            let tau = std::f32::consts::TAU;
            for x in 0..w {
                let fx = x as f32 + 0.5;
                let yc = mid - amp * (tau * fx / w as f32).sin();
                // The curve's slope thickens it where it's steep.
                let slope = amp * tau / w as f32 * (tau * fx / w as f32).cos();
                let reach = half * (1.0 + slope * slope).sqrt();
                for y in 0..h {
                    let d = (y as f32 + 0.5 - yc).abs();
                    let a = (reach + 0.5 - d).clamp(0.0, 1.0);
                    data[(y * w + x) as usize] = (a * 255.0).round() as u8;
                }
            }
            let line_mid = m.underline_top as f32 + half;
            Bitmap {
                width: w,
                height: h,
                left: 0,
                top: (line_mid - mid).round() as i32,
                data,
                color: false,
            }
        }
        Sprite::Dotted | Sprite::Dashed => {
            let on = |x: u32| match sprite {
                Sprite::Dotted => {
                    // Dots as wide as the line is thick, as far apart.
                    let period = (2 * stroke).max(2);
                    let n = (w / period).max(1);
                    let period = w as f32 / n as f32;
                    (x as f32 % period) < period / 2.0
                }
                _ => {
                    // Two dashes per cell.
                    let half = w as f32 / 2.0;
                    (x as f32 % half) < half * 0.6
                }
            };
            let mut data = vec![0u8; (w * stroke) as usize];
            for y in 0..stroke {
                for x in 0..w {
                    if on(x) {
                        data[(y * w + x) as usize] = 255;
                    }
                }
            }
            Bitmap {
                width: w,
                height: stroke,
                left: 0,
                top: m.underline_top as i32,
                data,
                color: false,
            }
        }
    }
}
