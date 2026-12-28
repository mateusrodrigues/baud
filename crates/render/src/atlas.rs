//! The glyph atlas: every glyph drawn, rasterized once and kept in one of
//! two GPU textures, coverage masks (text, decorations) and color (emoji).

use std::collections::HashMap;

use etagere::{AtlasAllocator, size2};

use crate::font::FontId;
use crate::raster::{Bitmap, Sprite};

/// What a slot of the atlas holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Glyph { font: FontId, id: u16 },
    Sprite(Sprite),
}

/// Where a glyph is in the atlas, and how it sits on its pen position.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Slot {
    pub color: bool,
    /// In texels.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
}

/// The atlas ran out of room in the middle of a frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Full {
    /// It was the color plane that filled, not the coverage one.
    pub color: bool,
}

/// One texture of the atlas.
pub(crate) struct Plane {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    alloc: AtlasAllocator,
    pub size: u32,
    format: wgpu::TextureFormat,
    /// Bytes per texel.
    texel: u32,
}

/// The atlas starts at this many texels a side, and doubles when a frame
/// needs more, up to the device's limit.
const START: u32 = 1024;
/// Free space kept around each glyph, so linear sampling of a scaled emoji
/// never reads its neighbour.
const PAD: u32 = 1;

impl Plane {
    fn new(device: &wgpu::Device, size: u32, format: wgpu::TextureFormat, texel: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("baud glyph atlas"),
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            view,
            alloc: AtlasAllocator::new(size2(size as i32, size as i32)),
            size,
            format,
            texel,
        }
    }
}

pub(crate) struct Atlas {
    pub mask: Plane,
    pub color: Plane,
    max: u32,
    /// `None` for a glyph with nothing to draw (a space, say).
    slots: HashMap<Key, Option<Slot>>,
    /// Bumped whenever a texture is replaced: bind groups must be made
    /// again.
    pub generation: u64,
}

impl Atlas {
    pub fn new(device: &wgpu::Device) -> Self {
        let max = device.limits().max_texture_dimension_2d.max(START);
        Self {
            mask: Plane::new(device, START, wgpu::TextureFormat::R8Unorm, 1),
            color: Plane::new(device, START, wgpu::TextureFormat::Rgba8Unorm, 4),
            max,
            slots: HashMap::new(),
            generation: 0,
        }
    }

    /// Forgets every glyph (after a font change, say).
    pub fn clear(&mut self) {
        self.slots.clear();
        self.mask.alloc.clear();
        self.color.alloc.clear();
    }

    /// The slot of `key`, rasterizing it with `raster` and uploading it the
    /// first time.
    pub fn get(
        &mut self,
        queue: &wgpu::Queue,
        key: Key,
        raster: impl FnOnce() -> Option<Bitmap>,
    ) -> Result<Option<Slot>, Full> {
        if let Some(slot) = self.slots.get(&key) {
            return Ok(*slot);
        }
        let Some(bitmap) = raster().filter(|b| b.width > 0 && b.height > 0) else {
            self.slots.insert(key, None);
            return Ok(None);
        };
        let plane = if bitmap.color {
            &mut self.color
        } else {
            &mut self.mask
        };
        let need = size2((bitmap.width + PAD) as i32, (bitmap.height + PAD) as i32);
        let Some(alloc) = plane.alloc.allocate(need) else {
            return Err(Full {
                color: bitmap.color,
            });
        };
        let (x, y) = (alloc.rectangle.min.x as u32, alloc.rectangle.min.y as u32);
        // The padding is uploaded too, as zeros: a glyph cleared away may
        // have left texels there, which linear sampling would pick up.
        let (w, h) = (bitmap.width + PAD, bitmap.height + PAD);
        let texel = plane.texel as usize;
        let mut data = vec![0u8; w as usize * h as usize * texel];
        let row = bitmap.width as usize * texel;
        for (y, src) in bitmap.data.chunks_exact(row).enumerate() {
            let start = y * w as usize * texel;
            data[start..start + row].copy_from_slice(src);
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &plane.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * plane.texel),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let slot = Slot {
            color: bitmap.color,
            x,
            y,
            width: bitmap.width,
            height: bitmap.height,
            left: bitmap.left,
            top: bitmap.top,
        };
        self.slots.insert(key, Some(slot));
        Ok(Some(slot))
    }

    /// Makes room after `full`: both planes start over empty, the one that
    /// filled twice as big if the device allows. The frame must be built
    /// again.
    pub fn grow(&mut self, device: &wgpu::Device, full: Full) {
        let plane = if full.color {
            &mut self.color
        } else {
            &mut self.mask
        };
        if plane.size < self.max {
            *plane = Plane::new(
                device,
                (plane.size * 2).min(self.max),
                plane.format,
                plane.texel,
            );
        }
        self.clear();
        self.generation += 1;
    }
}
