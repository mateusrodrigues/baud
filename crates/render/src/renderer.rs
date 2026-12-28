//! The renderer: a pane's styled screen in, quads on the GPU out.

use std::borrow::Cow;

use baud_vt::{Attrs, Color, CursorShape, Rgb, Size, Style, StyledScreen, Underline};
use bytemuck::{Pod, Zeroable};

use crate::atlas::{Atlas, Full, Key, Slot};
use crate::font::{CellMetrics, Error, FontConfig, Fonts};
use crate::raster::{self, Rasterizer, Sprite};
use crate::shape::Shaper;
use crate::theme::Theme;

/// A cell of the view: column and row, from the top left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CellPoint {
    pub row: u16,
    pub col: u16,
}

impl CellPoint {
    pub const fn new(col: u16, row: u16) -> Self {
        Self { row, col }
    }
}

/// Selected cells, in the view's coordinates: from `start` to `end`, both
/// included, in either order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: CellPoint,
    pub end: CellPoint,
    /// A rectangle of cells, rather than running from line to line.
    pub rectangular: bool,
}

impl Selection {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        let (a, b) = if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        };
        if row < a.row || row > b.row {
            return false;
        }
        if self.rectangular {
            let (l, r) = (a.col.min(b.col), a.col.max(b.col));
            return (l..=r).contains(&col);
        }
        (row > a.row || col >= a.col) && (row < b.row || col <= b.col)
    }
}

/// What to draw, and where.
#[derive(Clone, Copy, Debug)]
pub struct View<'a> {
    pub screen: &'a StyledScreen,
    /// The target's size in device pixels.
    pub target_size: (u32, u32),
    /// Where the grid's top-left corner goes in the target, in device
    /// pixels: padding, centring a letterboxed grid, or panning one larger
    /// than the target (negative).
    pub origin: (i32, i32),
    /// The pane has keyboard focus: the cursor is solid and may blink.
    /// Without focus it is a hollow block that doesn't blink.
    pub focused: bool,
    /// For a blinking cursor, whether it's in the on half of its blink.
    /// The shell flips it on a timer while [`CursorView::blinking`] is set,
    /// and keeps it on while the person types.
    ///
    /// [`CursorView::blinking`]: baud_vt::CursorView::blinking
    pub cursor_blink_on: bool,
    pub selection: Option<Selection>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct Quad {
    /// x, y, width, height in target pixels.
    rect: [f32; 4],
    /// x, y, width, height in atlas texels.
    uv: [f32; 4],
    /// sRGB-encoded, straight alpha.
    color: [f32; 4],
    /// 0 solid, 1 mask glyph, 2 color glyph.
    kind: u32,
    _pad: [u32; 3],
}

const SOLID: u32 = 0;
const MASK: u32 = 1;
const COLOR: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct Uniforms {
    target_size: [f32; 2],
    mask_size: [f32; 2],
    color_size: [f32; 2],
    srgb: u32,
    _pad: u32,
}

/// How opaque faint (SGR 2) text is.
const FAINT_ALPHA: f32 = 0.5;

fn rgba(c: Rgb, a: f32) -> [f32; 4] {
    [
        f32::from(c.r) / 255.0,
        f32::from(c.g) / 255.0,
        f32::from(c.b) / 255.0,
        a,
    ]
}

/// Draws panes with wgpu: one [`StyledScreen`] at a time, into any texture
/// view of the format it was made for (a window surface, a texture the
/// shell composites, an offscreen target).
///
/// Each frame is [`prepare`](Self::prepare) then [`render`](Self::render)
/// into a render pass, or [`draw`](Self::draw) for both and a pass of its
/// own.
pub struct Renderer {
    fonts: Fonts,
    theme: Theme,
    shaper: Shaper,
    raster: Rasterizer,
    atlas: Atlas,
    quads: Vec<Quad>,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    instances: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    bind_generation: u64,
    srgb: bool,
    format: wgpu::TextureFormat,
}

impl Renderer {
    /// Makes a renderer that draws into views of `format`, finding the
    /// fonts `fonts` names.
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        fonts: FontConfig,
        theme: Theme,
    ) -> Result<Self, Error> {
        Ok(Self::with_fonts(device, format, Fonts::new(fonts)?, theme))
    }

    /// Makes a renderer with fonts already found.
    pub fn with_fonts(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        fonts: Fonts,
        theme: Theme,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("baud terminal"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("shader.wgsl"))),
        });
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("baud terminal"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture(1),
                texture(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("baud terminal"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let attributes = wgpu::vertex_attr_array![
            0 => Float32x4,
            1 => Float32x4,
            2 => Float32x4,
            3 => Uint32,
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("baud terminal"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Quad>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attributes,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("baud glyph atlas"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("baud terminal uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let instances = Self::instance_buffer(device, 4096);
        let atlas = Atlas::new(device);
        let bind_group = Self::bind_group(device, &layout, &uniforms, &atlas, &sampler);
        Self {
            fonts,
            theme,
            shaper: Shaper::new(),
            raster: Rasterizer::new(),
            bind_generation: atlas.generation,
            atlas,
            quads: Vec::new(),
            pipeline,
            layout,
            sampler,
            uniforms,
            instances,
            bind_group,
            srgb: format.remove_srgb_suffix() != format,
            format,
        }
    }

    fn instance_buffer(device: &wgpu::Device, quads: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("baud terminal quads"),
            size: (quads * std::mem::size_of::<Quad>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniforms: &wgpu::Buffer,
        atlas: &Atlas,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("baud terminal"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas.mask.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&atlas.color.view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    /// The format of the views it draws into.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// The cell grid's metrics, in device pixels.
    pub fn metrics(&self) -> CellMetrics {
        self.fonts.metrics()
    }

    /// How many whole cells fit in `width` by `height` device pixels, at
    /// least 1x1: the size to report for a pane of that size.
    pub fn grid_size(&self, width: u32, height: u32) -> Size {
        let m = self.metrics();
        let fit = |px: u32, cell: u32| u16::try_from(px / cell).unwrap_or(u16::MAX).max(1);
        Size::new(fit(width, m.width), fit(height, m.height))
    }

    /// The glyph atlas's two textures' sizes (coverage, color), in texels
    /// a side. For tests.
    #[doc(hidden)]
    pub fn atlas_sizes(&self) -> (u32, u32) {
        (self.atlas.mask.size, self.atlas.color.size)
    }

    pub fn fonts(&self) -> &Fonts {
        &self.fonts
    }

    /// Switches fonts (a new family, size or scale factor). The cell size
    /// changes with it: the shell reports the pane's new grid size.
    pub fn set_font(&mut self, config: FontConfig) -> Result<(), Error> {
        self.fonts.set_config(config)?;
        self.atlas.clear();
        self.shaper.clear();
        Ok(())
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Builds the frame for `view` and uploads it: glyphs it hasn't drawn
    /// before are rasterized into the atlas.
    pub fn prepare(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, view: &View<'_>) {
        self.shaper.next_frame();
        // A frame that fills the atlas starts it over, bigger, and is built
        // again; one that doesn't fit even then draws what fitted.
        // The last attempt keeps what it built: its quads point into the
        // atlas as it is.
        const ATTEMPTS: usize = 5;
        for attempt in 1..=ATTEMPTS {
            match self.build(queue, view) {
                Ok(()) => break,
                Err(full) if attempt < ATTEMPTS => self.atlas.grow(device, full),
                Err(_) => {}
            }
        }
        if self.bind_generation != self.atlas.generation {
            self.bind_group = Self::bind_group(
                device,
                &self.layout,
                &self.uniforms,
                &self.atlas,
                &self.sampler,
            );
            self.bind_generation = self.atlas.generation;
        }
        let (w, h) = view.target_size;
        let uniforms = Uniforms {
            target_size: [w.max(1) as f32, h.max(1) as f32],
            mask_size: [self.atlas.mask.size as f32; 2],
            color_size: [self.atlas.color.size as f32; 2],
            srgb: u32::from(self.srgb),
            _pad: 0,
        };
        queue.write_buffer(&self.uniforms, 0, bytemuck::bytes_of(&uniforms));
        let need = (self.quads.len() * std::mem::size_of::<Quad>()) as u64;
        if need > self.instances.size() {
            self.instances = Self::instance_buffer(device, self.quads.len().next_power_of_two());
        }
        queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(&self.quads));
    }

    /// Draws the frame [`prepare`](Self::prepare) built. It covers the
    /// whole target, the background included.
    pub fn render(&self, pass: &mut wgpu::RenderPass<'_>) {
        if self.quads.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        let bytes = (self.quads.len() * std::mem::size_of::<Quad>()) as u64;
        pass.set_vertex_buffer(0, self.instances.slice(..bytes));
        pass.draw(0..4, 0..self.quads.len() as u32);
    }

    /// Prepares and draws `view` into `target` in a pass of its own, and
    /// submits it.
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::TextureView,
        view: &View<'_>,
    ) {
        self.prepare(device, queue, view);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("baud terminal"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("baud terminal"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.render(&mut pass);
        }
        queue.submit([encoder.finish()]);
    }

    fn build(&mut self, queue: &wgpu::Queue, view: &View<'_>) -> Result<(), Full> {
        self.quads.clear();
        let theme = &self.theme;
        let screen = view.screen;
        let m = self.fonts.metrics();
        let (cw, ch) = (m.width as f32, m.height as f32);
        let (ox, oy) = (view.origin.0 as f32, view.origin.1 as f32);
        let (fg0, bg0) = if screen.reverse_video {
            (theme.background, theme.foreground)
        } else {
            (theme.foreground, theme.background)
        };
        let (tw, th) = view.target_size;
        push_solid(&mut self.quads, 0.0, 0.0, tw as f32, th as f32, bg0, 1.0);

        let cursor = screen.cursor;
        let cursor_shown = cursor.visible
            && usize::from(cursor.row) < screen.rows.len()
            && (!view.focused || !cursor.blinking || view.cursor_blink_on);
        let block = cursor_shown && view.focused && cursor.shape == CursorShape::Block;
        let cursor_cells = screen
            .rows
            .get(usize::from(cursor.row))
            .and_then(|r| r.cells.get(usize::from(cursor.col)))
            .map_or(1, |c| u16::from(c.width.max(1)));
        let under_cursor = |col: u16, row: u16| {
            block && row == cursor.row && (cursor.col..cursor.col + cursor_cells).contains(&col)
        };
        let colors = |style: &Style, col: u16, row: u16| -> (Rgb, Option<Rgb>) {
            let selected = view.selection.is_some_and(|s| s.contains(col, row));
            cell_colors(theme, style, fg0, bg0, selected, under_cursor(col, row))
        };

        // Backgrounds, runs of one color merged.
        for (r, row) in screen.rows.iter().enumerate() {
            let y = oy + r as f32 * ch;
            let mut run: Option<(usize, Rgb)> = None;
            for (c, cell) in row.cells.iter().enumerate() {
                let (_, bg) = colors(&cell.style, c as u16, r as u16);
                if run.map(|(_, b)| Some(b)) != Some(bg) {
                    if let Some((start, b)) = run.take() {
                        push_solid(
                            &mut self.quads,
                            ox + start as f32 * cw,
                            y,
                            (c - start) as f32 * cw,
                            ch,
                            b,
                            1.0,
                        );
                    }
                    run = bg.map(|b| (c, b));
                }
            }
            if let Some((start, b)) = run {
                let end = row.cells.len();
                push_solid(
                    &mut self.quads,
                    ox + start as f32 * cw,
                    y,
                    (end - start) as f32 * cw,
                    ch,
                    b,
                    1.0,
                );
            }
        }

        // Text.
        let px = self.fonts.config().px();
        for (r, row) in screen.rows.iter().enumerate() {
            let at_cursor = (cursor_shown && usize::from(cursor.row) == r).then_some(cursor.col);
            let glyphs = self.shaper.shape(&mut self.fonts, row, at_cursor);
            let y = oy + r as f32 * ch;
            for g in glyphs.iter() {
                let Some(cell) = row.cells.get(usize::from(g.col)) else {
                    continue;
                };
                let attrs = cell.style.attrs;
                if attrs.contains(Attrs::INVISIBLE) {
                    continue;
                }
                let (fg, _) = colors(&cell.style, g.col, r as u16);
                let alpha = if attrs.contains(Attrs::FAINT) {
                    FAINT_ALPHA
                } else {
                    1.0
                };
                let fonts = &self.fonts;
                let raster = &mut self.raster;
                let Some(slot) = self.atlas.get(
                    queue,
                    Key::Glyph {
                        font: g.font,
                        id: g.id,
                    },
                    || raster.glyph(&fonts.fonts[g.font as usize], g.id, px),
                )?
                else {
                    continue;
                };
                let x = ox + f32::from(g.col) * cw;
                if slot.color {
                    // Fit emoji to their cells, centred.
                    let bw = f32::from(cell.width.max(1)) * cw;
                    let scale = (bw / slot.width as f32)
                        .min(ch / slot.height as f32)
                        .min(1.0);
                    let (dw, dh) = (slot.width as f32 * scale, slot.height as f32 * scale);
                    let gx = (x + (bw - dw) / 2.0).round();
                    let gy = (y + (ch - dh) / 2.0).round();
                    push_glyph(
                        &mut self.quads,
                        gx,
                        gy,
                        dw,
                        dh,
                        &slot,
                        COLOR,
                        [1.0, 1.0, 1.0, alpha],
                    );
                } else {
                    let gx = (x + g.x).round() + slot.left as f32;
                    let gy = y + m.baseline as f32 - g.y.round() - slot.top as f32;
                    push_glyph(
                        &mut self.quads,
                        gx,
                        gy,
                        slot.width as f32,
                        slot.height as f32,
                        &slot,
                        MASK,
                        rgba(fg, alpha),
                    );
                }
            }
        }

        // Underlines, strikethrough and overline.
        let stroke = m.stroke as f32;
        for (r, row) in screen.rows.iter().enumerate() {
            let y = oy + r as f32 * ch;
            for (c, cell) in row.cells.iter().enumerate() {
                let style = &cell.style;
                let attrs = style.attrs;
                if style.underline == Underline::None
                    && !attrs.contains(Attrs::STRIKETHROUGH)
                    && !attrs.contains(Attrs::OVERLINE)
                {
                    continue;
                }
                if attrs.contains(Attrs::INVISIBLE) {
                    continue;
                }
                let (fg, _) = colors(style, c as u16, r as u16);
                let alpha = if attrs.contains(Attrs::FAINT) {
                    FAINT_ALPHA
                } else {
                    1.0
                };
                let x = ox + c as f32 * cw;
                let line = theme.resolve(style.underline_color, fg);
                let ul = y + m.underline_top as f32;
                match style.underline {
                    Underline::None => {}
                    Underline::Single => {
                        push_solid(&mut self.quads, x, ul, cw, stroke, line, alpha)
                    }
                    Underline::Double => {
                        // The second line one gap below, or above if the
                        // cell has no room below.
                        let gap = 2.0 * stroke;
                        let second = if ul + gap + stroke <= y + ch {
                            ul + gap
                        } else {
                            ul - gap
                        };
                        push_solid(&mut self.quads, x, ul, cw, stroke, line, alpha);
                        push_solid(&mut self.quads, x, second, cw, stroke, line, alpha);
                    }
                    Underline::Curly | Underline::Dotted | Underline::Dashed => {
                        let sprite = match style.underline {
                            Underline::Curly => Sprite::Curly,
                            Underline::Dotted => Sprite::Dotted,
                            _ => Sprite::Dashed,
                        };
                        let Some(slot) = self.atlas.get(queue, Key::Sprite(sprite), || {
                            Some(raster::sprite(sprite, &m))
                        })?
                        else {
                            continue;
                        };
                        push_glyph(
                            &mut self.quads,
                            x,
                            y + slot.top as f32,
                            slot.width as f32,
                            slot.height as f32,
                            &slot,
                            MASK,
                            rgba(line, alpha),
                        );
                    }
                }
                if attrs.contains(Attrs::STRIKETHROUGH) {
                    let st = y + m.strikethrough_top as f32;
                    push_solid(&mut self.quads, x, st, cw, stroke, fg, alpha);
                }
                if attrs.contains(Attrs::OVERLINE) {
                    push_solid(&mut self.quads, x, y, cw, stroke, fg, alpha);
                }
            }
        }

        // The cursor, but for a focused block (drawn as a background).
        if cursor_shown && !block {
            let x = ox + f32::from(cursor.col) * cw;
            let y = oy + f32::from(cursor.row) * ch;
            let w = f32::from(cursor_cells) * cw;
            let c = theme.cursor;
            let thick = stroke.max((cw / 8.0).round()).max(1.0);
            if !view.focused {
                push_solid(&mut self.quads, x, y, w, thick, c, 1.0);
                push_solid(&mut self.quads, x, y + ch - thick, w, thick, c, 1.0);
                push_solid(&mut self.quads, x, y, thick, ch, c, 1.0);
                push_solid(&mut self.quads, x + w - thick, y, thick, ch, c, 1.0);
            } else if cursor.shape == CursorShape::Bar {
                push_solid(&mut self.quads, x, y, thick, ch, c, 1.0);
            } else {
                push_solid(&mut self.quads, x, y + ch - thick, w, thick, c, 1.0);
            }
        }
        Ok(())
    }
}

/// A cell's text color, and its background unless it's the default.
fn cell_colors(
    theme: &Theme,
    style: &Style,
    fg0: Rgb,
    bg0: Rgb,
    selected: bool,
    under_block_cursor: bool,
) -> (Rgb, Option<Rgb>) {
    let fg_color = match style.fg {
        Color::Indexed(i) if i < 8 && theme.bold_is_bright && style.attrs.contains(Attrs::BOLD) => {
            Color::Indexed(i + 8)
        }
        c => c,
    };
    let mut fg = theme.resolve(fg_color, fg0);
    let mut bg = (style.bg != Color::Default).then(|| theme.resolve(style.bg, bg0));
    if style.attrs.contains(Attrs::INVERSE) {
        let back = bg.unwrap_or(bg0);
        bg = Some(fg);
        fg = back;
    }
    if selected {
        bg = Some(theme.selection_background);
        if let Some(f) = theme.selection_foreground {
            fg = f;
        }
    }
    if under_block_cursor {
        bg = Some(theme.cursor);
        fg = theme.cursor_text.unwrap_or(bg0);
    }
    (fg, bg)
}

fn push_solid(quads: &mut Vec<Quad>, x: f32, y: f32, w: f32, h: f32, color: Rgb, alpha: f32) {
    quads.push(Quad {
        rect: [x, y, w, h],
        uv: [0.0; 4],
        color: rgba(color, alpha),
        kind: SOLID,
        _pad: [0; 3],
    });
}

#[allow(clippy::too_many_arguments)]
fn push_glyph(
    quads: &mut Vec<Quad>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    slot: &Slot,
    kind: u32,
    color: [f32; 4],
) {
    quads.push(Quad {
        rect: [x, y, w, h],
        uv: [
            slot.x as f32,
            slot.y as f32,
            slot.width as f32,
            slot.height as f32,
        ],
        color,
        kind,
        _pad: [0; 3],
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_runs_line_to_line() {
        let s = Selection {
            start: CellPoint::new(5, 1),
            end: CellPoint::new(2, 3),
            rectangular: false,
        };
        assert!(!s.contains(4, 1));
        assert!(s.contains(5, 1) && s.contains(79, 1));
        assert!(s.contains(0, 2));
        assert!(s.contains(2, 3) && !s.contains(3, 3));
        assert!(!s.contains(0, 0) && !s.contains(0, 4));
        // Either order.
        let r = Selection {
            start: s.end,
            end: s.start,
            ..s
        };
        assert!(r.contains(5, 1) && !r.contains(3, 3));
    }

    #[test]
    fn rectangular_selection() {
        let s = Selection {
            start: CellPoint::new(5, 1),
            end: CellPoint::new(2, 3),
            rectangular: true,
        };
        assert!(s.contains(2, 1) && s.contains(5, 3) && s.contains(3, 2));
        assert!(!s.contains(6, 2) && !s.contains(1, 2));
    }

    #[test]
    fn cell_colors_follow_attributes() {
        let t = Theme::baud_night();
        let (fg0, bg0) = (t.foreground, t.background);
        let plain = Style::default();
        assert_eq!(cell_colors(&t, &plain, fg0, bg0, false, false), (fg0, None));
        let red_on_blue = Style {
            fg: Color::Indexed(1),
            bg: Color::Indexed(4),
            ..Style::default()
        };
        assert_eq!(
            cell_colors(&t, &red_on_blue, fg0, bg0, false, false),
            (t.ansi[1], Some(t.ansi[4]))
        );
        let mut inverse = plain;
        inverse.attrs.set(Attrs::INVERSE, true);
        assert_eq!(
            cell_colors(&t, &inverse, fg0, bg0, false, false),
            (bg0, Some(fg0))
        );
        assert_eq!(
            cell_colors(&t, &plain, fg0, bg0, true, false),
            (fg0, Some(t.selection_background))
        );
        assert_eq!(
            cell_colors(&t, &red_on_blue, fg0, bg0, true, true),
            (bg0, Some(t.cursor))
        );
        let mut bright = Theme::baud_night();
        bright.bold_is_bright = true;
        let mut bold_red = red_on_blue;
        bold_red.attrs.set(Attrs::BOLD, true);
        assert_eq!(
            cell_colors(&bright, &bold_red, fg0, bg0, false, false).0,
            t.ansi[9]
        );
        assert_eq!(
            cell_colors(&t, &bold_red, fg0, bg0, false, false).0,
            t.ansi[1]
        );
    }
}
