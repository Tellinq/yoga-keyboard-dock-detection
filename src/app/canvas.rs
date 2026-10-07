//! Software-drawn surface contents and the shared-memory buffers they're sent in.

use smithay_client_toolkit::{
    compositor::FrameCallbackData,
    reexports::client::{QueueHandle, protocol::wl_shm},
    shell::{WaylandSurface, wlr_layer::LayerSurface},
    shm::slot::{Buffer, SlotPool},
};

use super::App;
use crate::{keyboard::KeyVisual, layout::Rect, render::Painter};

/// A surface's drawing, kept between frames so key presses only repaint the keys involved.
#[derive(Default)]
pub(super) struct Canvas {
    pub(super) painter: Option<Painter>,
    /// How each key was last drawn.
    pub(super) keys: Vec<KeyVisual>,
    /// Everything must be redrawn (new size, or something other than keys changed).
    pub(super) full: bool,
    pub(super) keys_dirty: bool,
    /// The last frame hasn't been shown yet; drawing again before then would be wasted.
    pub(super) frame_pending: bool,
    /// Buffers reused across frames, so a small change only copies the pixels it touched.
    buffers: Vec<ShmBuffer>,
}

struct ShmBuffer {
    buffer: Buffer,
    /// Areas where the buffer is behind the painter; `None` if all of it is.
    stale: Option<Vec<Rect>>,
}

/// Buffers per surface: one shown, one being drawn, one spare in case the compositor holds on.
const MAX_BUFFERS: usize = 3;
/// Past this many stale areas, a buffer is simply copied in full.
const MAX_STALE_RECTS: usize = 64;

impl Canvas {
    pub(super) fn ready(&self) -> bool {
        (self.full || self.keys_dirty) && !self.frame_pending
    }

    /// Recreates the painter (and marks a full redraw) if the size changed. Returns false if
    /// there's nothing to draw on.
    pub(super) fn prepare(&mut self, size: (u32, u32), scale: i32) -> bool {
        let pixels = (size.0 * scale.max(1) as u32, size.1 * scale.max(1) as u32);
        if self
            .painter
            .as_ref()
            .is_none_or(|p| p.pixel_size() != pixels)
        {
            self.painter = Painter::new(size, scale);
            self.full = true;
        }
        self.painter.is_some()
    }

    /// Sends the painter's contents; `damage` limits what the compositor redraws (`None` for
    /// everything). Nothing is sent if the damage is empty.
    pub(super) fn present(
        &mut self,
        pool: &mut SlotPool,
        layer: &LayerSurface,
        damage: Option<Vec<Rect>>,
        qh: &QueueHandle<App>,
    ) {
        self.full = false;
        self.keys_dirty = false;
        let Some(painter) = &self.painter else { return };
        if damage.as_ref().is_some_and(Vec::is_empty) {
            return;
        }
        let (width, height) = painter.pixel_size();
        let stride = width as i32 * 4;
        self.buffers
            .retain(|b| b.buffer.height() == height as i32 && b.buffer.stride() == stride);
        let free = self
            .buffers
            .iter()
            .position(|b| b.buffer.canvas(pool).is_some());
        let index = match free {
            Some(index) => index,
            None => {
                if self.buffers.len() >= MAX_BUFFERS {
                    // The compositor holds every buffer; drop the oldest, it's freed once
                    // released.
                    self.buffers.remove(0);
                }
                match pool.create_buffer(
                    width as i32,
                    height as i32,
                    stride,
                    wl_shm::Format::Argb8888,
                ) {
                    Ok((buffer, _)) => self.buffers.push(ShmBuffer {
                        buffer,
                        stale: None,
                    }),
                    Err(err) => {
                        eprintln!("failed to allocate buffer: {err}");
                        return;
                    }
                }
                self.buffers.len() - 1
            }
        };

        // Bring the chosen buffer up to date; the others fall behind by this frame's damage.
        let chosen = &mut self.buffers[index];
        let Some(pixels) = chosen.buffer.canvas(pool) else {
            return;
        };
        match (&chosen.stale, &damage) {
            (Some(stale), Some(rects)) => {
                for rect in stale.iter().chain(rects) {
                    painter.write_argb_region(pixels, *rect);
                }
            }
            _ => painter.write_argb(pixels),
        }
        chosen.stale = Some(Vec::new());
        for (i, other) in self.buffers.iter_mut().enumerate() {
            if i == index {
                continue;
            }
            other.stale = match (other.stale.take(), &damage) {
                (Some(mut stale), Some(rects)) if stale.len() + rects.len() <= MAX_STALE_RECTS => {
                    stale.extend(rects);
                    Some(stale)
                }
                _ => None,
            };
        }
        let buffer = &self.buffers[index].buffer;

        let surface = layer.wl_surface();
        match damage {
            Some(rects) => {
                for rect in rects {
                    let (x, y, w, h) = painter.pixel_rect(rect);
                    surface.damage_buffer(x, y, w, h);
                }
            }
            None => surface.damage_buffer(0, 0, width as i32, height as i32),
        }
        if let Err(err) = buffer.attach_to(surface) {
            eprintln!("failed to attach buffer: {err}");
            return;
        }
        surface.frame(qh, FrameCallbackData(surface.clone()));
        layer.commit();
        self.frame_pending = true;
    }
}
