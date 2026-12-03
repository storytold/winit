use cursor_icon::CursorIcon;

use sctk::reexports::client::protocol::wl_shm::Format;
use sctk::shm::slot::{Buffer, SlotPool};

use crate::cursor::CursorImage;

#[derive(Debug)]
pub enum SelectedCursor {
    Named(CursorIcon),
    Custom(CustomCursor),
}

impl Default for SelectedCursor {
    fn default() -> Self {
        Self::Named(Default::default())
    }
}

#[derive(Debug)]
pub struct CustomCursor {
    pub buffer: Buffer,
    pub w: i32,
    pub h: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

impl CustomCursor {
    pub(crate) fn new(pool: &mut SlotPool, image: &CursorImage) -> Self {
        Self::from_rgba(
            pool,
            &image.rgba,
            image.width,
            image.height,
            image.hotspot_x,
            image.hotspot_y,
        )
        .unwrap()
    }

    pub(crate) fn from_rgba(
        pool: &mut SlotPool,
        rgba: &[u8],
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
    ) -> Option<Self> {
        let (buffer, canvas) = pool
            .create_buffer(width as i32, height as i32, 4 * (width as i32), Format::Argb8888)
            .ok()?;

        for (canvas_chunk, pixel) in canvas.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            // Alpha in buffer is premultiplied.
            let alpha = pixel[3] as f32 / 255.;
            let r = (pixel[0] as f32 * alpha) as u32;
            let g = (pixel[1] as f32 * alpha) as u32;
            let b = (pixel[2] as f32 * alpha) as u32;
            let color = ((pixel[3] as u32) << 24) + (r << 16) + (g << 8) + b;
            let array: &mut [u8; 4] = canvas_chunk.try_into().unwrap();
            *array = color.to_le_bytes();
        }

        Some(CustomCursor {
            buffer,
            w: width as i32,
            h: height as i32,
            hotspot_x: hotspot_x as i32,
            hotspot_y: hotspot_y as i32,
        })
    }
}
