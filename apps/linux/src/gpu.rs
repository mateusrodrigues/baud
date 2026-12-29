//! Drawing a pane with the shared renderer, for GTK to show.
//!
//! GTK 4.14 gives a widget no surface of its own to draw into with wgpu, so
//! a pane is drawn into an offscreen texture, read back, and handed to GTK
//! as a memory texture, which GTK composites with the rest of the window.
//! The texture and the readback buffer are kept until the pane's size
//! changes. Sharing the GPU texture with GTK as a dmabuf, which GTK 4.14
//! takes, would save the copy: a follow-up.

use baud_render::headless::{self, Headless};
use baud_render::{Renderer, View};
use gtk::{gdk, glib};

/// The format panes are drawn in, and how GTK reads it.
pub const FORMAT: wgpu::TextureFormat = headless::FORMAT;
const GDK_FORMAT: gdk::MemoryFormat = gdk::MemoryFormat::R8g8b8a8;

/// The GPU device panes are drawn with: any adapter wgpu finds, a software
/// one (lavapipe, llvmpipe) included.
pub type Gpu = Headless;

/// A pane's offscreen target and the buffer it is read back through.
pub struct Target {
    width: u32,
    height: u32,
    /// Bytes a row in the buffer: rows of a copy are padded to 256.
    stride: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    buffer: wgpu::Buffer,
}

impl Target {
    /// The largest side a target may have on `gpu`.
    pub fn max_side(gpu: &Gpu) -> u32 {
        gpu.device.limits().max_texture_dimension_2d
    }

    fn new(gpu: &Gpu, width: u32, height: u32) -> Self {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("baud pane"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("baud pane readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            width,
            height,
            stride,
            texture,
            view,
            buffer,
        }
    }

    /// Draws `view` into `target` (made again if the size changed) and
    /// returns it as a texture GTK can show. Blocks until the GPU is done.
    pub fn draw(
        target: &mut Option<Target>,
        gpu: &Gpu,
        renderer: &mut Renderer,
        view: &View<'_>,
    ) -> Result<gdk::MemoryTexture, String> {
        let max = Self::max_side(gpu);
        let (width, height) = (
            view.target_size.0.clamp(1, max),
            view.target_size.1.clamp(1, max),
        );
        let t = match target {
            Some(t) if (t.width, t.height) == (width, height) => t,
            _ => target.insert(Self::new(gpu, width, height)),
        };
        let view = View {
            target_size: (width, height),
            ..*view
        };
        let read = t.read(gpu, renderer, &view);
        let stride = t.stride;
        match read {
            Ok(bytes) => Ok(gdk::MemoryTexture::new(
                width as i32,
                height as i32,
                GDK_FORMAT,
                &bytes,
                stride as usize,
            )),
            Err(e) => {
                // Its buffer may be left mapped, or waiting to be: the next
                // frame starts with a new one.
                *target = None;
                Err(e)
            }
        }
    }

    /// Draws `view` and reads the pixels back, rows `stride` bytes apart.
    fn read(
        &self,
        gpu: &Gpu,
        renderer: &mut Renderer,
        view: &View<'_>,
    ) -> Result<glib::Bytes, String> {
        let (width, height) = (self.width, self.height);
        renderer.draw(&gpu.device, &gpu.queue, &self.view, view);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            self.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        let slice = self.buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| format!("waiting for the GPU: {e}"))?;
        rx.recv()
            .map_err(|_| "the GPU dropped the readback".to_owned())?
            .map_err(|e| format!("reading the pane back from the GPU: {e}"))?;
        let bytes = {
            let data = slice
                .get_mapped_range()
                .map_err(|e| format!("reading the pane back from the GPU: {e}"))?;
            glib::Bytes::from(&data[..])
        };
        self.buffer.unmap();
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use baud_client_core::vt::{Config, DefaultTerminal, Size, StyledScreen, Terminal};
    use baud_render::{FontConfig, Theme};

    use super::*;
    use gtk::prelude::*;

    /// A GPU, or `None` to skip: none is required unless `BAUD_REQUIRE_GPU`
    /// is set, as CI sets it.
    fn gpu() -> Option<Gpu> {
        match Gpu::new() {
            Ok(g) => Some(g),
            Err(e) if std::env::var_os("BAUD_REQUIRE_GPU").is_some() => panic!("{e}"),
            Err(e) => {
                eprintln!("skipped: {e}");
                None
            }
        }
    }

    /// The texture's pixels as GTK downloads them: BGRA, premultiplied.
    fn pixels(t: &gdk::MemoryTexture) -> Vec<[u8; 4]> {
        let (w, h) = (t.width() as usize, t.height() as usize);
        let mut bytes = vec![0; w * h * 4];
        t.download(&mut bytes, w * 4);
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| [p[2], p[1], p[0], p[3]])
            .collect()
    }

    #[test]
    fn a_pane_comes_back_as_a_texture_of_its_size() {
        let Some(gpu) = gpu() else { return };
        let theme = Theme::baud_night();
        let bg = theme.background;
        let mut renderer = Renderer::new(
            &gpu.device,
            FORMAT,
            FontConfig {
                size: 20.0,
                ..FontConfig::default()
            },
            theme,
        )
        .unwrap();
        let mut term = DefaultTerminal::new(Config {
            size: Size::new(10, 2),
            ..Config::default()
        });
        term.feed(b"\x1b[?25l##########");
        let mut screen = StyledScreen::default();
        term.styled_screen(0, &mut screen);
        let mut target = None;
        // A width whose rows need padding in the readback buffer.
        for size in [(301, 77), (301, 77), (64, 40)] {
            let view = View {
                screen: &screen,
                target_size: size,
                origin: (0, 0),
                focused: true,
                cursor_blink_on: true,
                selection: None,
            };
            let t = Target::draw(&mut target, &gpu, &mut renderer, &view).unwrap();
            assert_eq!((t.width() as u32, t.height() as u32), size);
            let px = pixels(&t);
            // The bottom right corner is past the grid: background.
            assert_eq!(*px.last().unwrap(), [bg.r, bg.g, bg.b, 255]);
            // The first row is full of glyphs.
            let row = t.width() as usize * (renderer.metrics().height as usize / 2);
            assert!(
                px[row..row + 64]
                    .iter()
                    .any(|p| *p != [bg.r, bg.g, bg.b, 255]),
                "nothing drawn at {size:?}"
            );
        }
    }
}
