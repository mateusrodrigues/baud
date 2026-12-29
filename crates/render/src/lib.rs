//! Baud's terminal renderer: draws a pane's screen with wgpu, the part of
//! the shared client core that every native shell embeds.
//!
//! The shell owns the window and the GPU surface; the renderer draws into a
//! texture view it's given, so it works with a window surface, a texture
//! the toolkit composites, or an offscreen target ([`headless`]).
//!
//! - Input: a [`baud_vt::StyledScreen`], which the client core's terminal
//!   for the pane fills ([`baud_vt::Terminal::styled_screen`]), plus where
//!   to draw it, the cursor's blink and focus, and the selection
//!   ([`View`]).
//! - Fonts ([`font`]): found through the platform's font system (fontconfig,
//!   CoreText, DirectWrite, Android) with fontique, with fallback per script
//!   and for emoji; the cell size comes from the primary font.
//! - Text: shaped with swash in runs of cells, so ligatures work, and
//!   rasterized with swash into a glyph atlas (coverage masks, and color for
//!   emoji).
//! - Colors: a [`Theme`]; Baud Night and Baud Day are built in.
//!
//! ```no_run
//! # fn frame(device: &wgpu::Device, queue: &wgpu::Queue, target: &wgpu::TextureView,
//! #          term: &mut impl baud_vt::Terminal) -> Result<(), baud_render::Error> {
//! use baud_render::{FontConfig, Renderer, Theme, View};
//!
//! let mut renderer = Renderer::new(
//!     device,
//!     wgpu::TextureFormat::Bgra8Unorm,
//!     FontConfig { size: 13.0, scale: 2.0, ..FontConfig::default() },
//!     Theme::baud_night(),
//! )?;
//! // The grid size to report for an 800x600 pane.
//! let size = renderer.grid_size(800, 600);
//! let mut screen = baud_vt::StyledScreen::default();
//! term.styled_screen(0, &mut screen);
//! renderer.draw(device, queue, target, &View {
//!     screen: &screen,
//!     target_size: (800, 600),
//!     origin: (0, 0),
//!     focused: true,
//!     cursor_blink_on: true,
//!     selection: None,
//! });
//! # Ok(()) }
//! ```

mod atlas;
pub mod font;
pub mod headless;
mod raster;
mod renderer;
mod shape;
pub mod theme;

pub use baud_vt::{CellPoint, Selection};
pub use font::{CellMetrics, Error, FontConfig, Fonts};
pub use renderer::{Renderer, View};
pub use theme::Theme;
