//! The cover over the docked keyboard (or a full-screen virtual one), and the docked trackpad
//! below a top-docked keyboard.

use smithay_client_toolkit::{
    reexports::client::protocol::{wl_output, wl_shm},
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurface},
    },
};

use yoga_book_modes::dock::DockPosition;

use super::{App, canvas::Canvas, logical_size, trackpad_geometry};
use crate::{
    ipc::KeyboardMode,
    keyboard::{self, KeyStyle, Variant},
    layout::{PadLayout, Rect},
    render::Rgba,
    trackpad::PadButton,
};

const BLACK: Rgba = Rgba(0, 0, 0, 0xff);
/// Faint outlines marking the trackpad; dim enough to be easy on an OLED panel.
const OUTLINE: Rgba = Rgba(0x26, 0x26, 0x26, 0xff);
/// Icon inside the layout toggle button.
const TOGGLE_ICON: Rgba = Rgba(0x3a, 0x3a, 0x3a, 0xff);
/// Fill of a click button while it's held.
const BUTTON_PRESSED: Rgba = Rgba(0x30, 0x30, 0x30, 0xff);
/// Inset of a full-screen keyboard's keys from the edges of its area.
const KEYS_MARGIN: f64 = 10.0;
/// Fallback pixel density (logical px per mm, ~96 dpi) if the output has no physical size.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CoverMode {
    /// Black strip under a bottom-docked keyboard, with space reserved from windows.
    Strip,
    /// Whole display covered; the area below a top-docked keyboard is a trackpad.
    Full,
}

pub(super) struct Cover {
    pub(super) layer: LayerSurface,
    pub(super) mode: CoverMode,
    /// Draws a full-screen virtual keyboard where the physical one would be.
    pub(super) keys: bool,
    pub(super) output: wl_output::WlOutput,
    pub(super) scale: i32,
    /// Logical size from the last configure.
    pub(super) size: (u32, u32),
    /// Logical height of the display covered by the keyboard.
    pub(super) keyboard_height: u32,
    pub(super) display: (f64, f64),
    /// Strip mode: measures the space other surfaces (a taskbar) already reserve; replaced by
    /// `spacer` after its first configure.
    pub(super) probe: Option<LayerSurface>,
    /// Strip mode: reserves the part of the keyboard's height others don't already reserve.
    pub(super) spacer: Option<LayerSurface>,
    pub(super) canvas: Canvas,
}

impl Cover {
    /// Top-left corner of the cover surface in display coordinates.
    pub(super) fn origin(&self) -> (f64, f64) {
        match self.mode {
            CoverMode::Full => (0.0, 0.0),
            CoverMode::Strip => (0.0, self.display.1 - self.keyboard_height as f64),
        }
    }

    /// The part of the display the keyboard occupies, in display coordinates.
    pub(super) fn keyboard_area(&self) -> Rect {
        let (x, y) = self.origin();
        Rect {
            x,
            y,
            w: self.display.0,
            h: self.keyboard_height as f64,
        }
    }

    /// Where a full-screen virtual keyboard's keys go.
    pub(super) fn keys_area(&self) -> Option<Rect> {
        self.keys.then(|| inset(self.keyboard_area(), KEYS_MARGIN))
    }

    /// The uncovered part below a top-docked keyboard.
    pub(super) fn trackpad_area(&self) -> Rect {
        let top = self.keyboard_height as f64;
        Rect {
            x: 0.0,
            y: top,
            w: self.display.0,
            h: self.display.1 - top,
        }
    }
}

impl App {
    pub(super) fn wanted_cover(&self) -> Option<(CoverMode, bool)> {
        if !self.laptop_posture() {
            return None;
        }
        match self.position? {
            DockPosition::Top => Some((CoverMode::Full, false)),
            DockPosition::Bottom => Some((CoverMode::Strip, false)),
            DockPosition::Detached => match self.keyboard_mode? {
                KeyboardMode::FullTop => Some((CoverMode::Full, true)),
                KeyboardMode::FullBottom => Some((CoverMode::Strip, true)),
                KeyboardMode::Small | KeyboardMode::Normal => None,
            },
        }
    }

    /// Creates, replaces or removes the cover surface. Returns true if one was created.
    pub(super) fn sync_cover(&mut self) -> bool {
        let wanted = self.wanted_cover();
        if self.cover.as_ref().map(|c| (c.mode, c.keys)) == wanted {
            return false;
        }
        self.remove_cover();
        let Some((mode, keys)) = wanted else {
            return false;
        };
        let Some((output, info)) = self.find_display() else {
            return false;
        };

        let (width, height) = logical_size(&info);
        let fraction = match mode {
            CoverMode::Strip => self.opts.bottom_fraction,
            CoverMode::Full => self.opts.top_fraction,
        };
        let keyboard_height = (height as f64 * fraction).round() as u32;
        let scale = info.scale_factor.max(1);
        if mode == CoverMode::Full {
            self.ensure_trackpad(trackpad_geometry(&info));
        }
        if keys {
            self.ensure_keyboard();
        }

        let surface = self.compositor.create_surface(&self.qh);
        surface.set_buffer_scale(scale);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(self.namespace("keyboard-dock-cover")),
            Some(&output),
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        match mode {
            CoverMode::Strip => {
                layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
                layer.set_size(0, keyboard_height);
                // Sit on the very edge, over any taskbar there. Reserving space from this
                // surface would stack it above taskbars that reserved theirs first.
                layer.set_exclusive_zone(-1);
            }
            CoverMode::Full => {
                layer.set_anchor(Anchor::all());
                layer.set_size(0, 0);
                // Ignore other surfaces' exclusive zones (bars) and cover them too.
                layer.set_exclusive_zone(-1);
            }
        }
        layer.commit();

        let probe = (mode == CoverMode::Strip).then(|| {
            // Anchored to every edge and respecting exclusive zones, its configured size is
            // the area left after other surfaces' reservations. It never gets a buffer, so it's
            // never shown.
            let probe = self.layer_shell.create_layer_surface(
                &self.qh,
                self.compositor.create_surface(&self.qh),
                Layer::Background,
                Some("keyboard-dock-probe"),
                Some(&output),
            );
            probe.set_anchor(Anchor::all());
            probe.set_keyboard_interactivity(KeyboardInteractivity::None);
            probe.commit();
            probe
        });

        self.cover = Some(Cover {
            layer,
            mode,
            keys,
            output,
            scale,
            size: (0, 0),
            keyboard_height,
            display: (width as f64, height as f64),
            probe,
            spacer: None,
            canvas: Canvas::default(),
        });
        true
    }

    /// Reserves the keyboard's height minus what other surfaces already reserve, so the space
    /// left to windows ends at the keyboard's edge.
    pub(super) fn reserve_rest(&mut self, available_height: u32) {
        let Some(cover) = &mut self.cover else { return };
        // Assumes the others' reservations are at the bottom, as with a bottom taskbar.
        let reserved = (cover.display.1 as u32).saturating_sub(available_height);
        let rest = cover.keyboard_height.saturating_sub(reserved);
        if rest == 0 {
            return;
        }
        let spacer = self.layer_shell.create_layer_surface(
            &self.qh,
            self.compositor.create_surface(&self.qh),
            Layer::Background,
            Some("keyboard-dock-spacer"),
            Some(&cover.output),
        );
        spacer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        spacer.set_size(0, rest);
        spacer.set_exclusive_zone(rest as i32);
        spacer.set_keyboard_interactivity(KeyboardInteractivity::None);
        spacer.commit();
        cover.spacer = Some(spacer);
    }

    /// Maps a surface with a transparent 1x1 buffer; the spacer only needs to exist, and it
    /// lies under the black strip anyway.
    pub(super) fn attach_placeholder(&mut self, layer: &LayerSurface) {
        match self.pool.create_buffer(1, 1, 4, wl_shm::Format::Argb8888) {
            Ok((buffer, pixels)) => {
                pixels.fill(0);
                let surface = layer.wl_surface();
                surface.damage_buffer(0, 0, 1, 1);
                if let Err(err) = buffer.attach_to(surface) {
                    eprintln!("failed to attach buffer: {err}");
                    return;
                }
                layer.commit();
            }
            Err(err) => eprintln!("failed to allocate buffer: {err}"),
        }
    }

    pub(super) fn remove_cover(&mut self) {
        if self.cover.take().is_some() {
            self.reset_touches();
        }
    }

    /// Geometry of the docked trackpad, if the cover currently shows one.
    pub(super) fn docked_pad_layout(&self) -> Option<PadLayout> {
        let cover = self.cover.as_ref()?;
        if cover.mode != CoverMode::Full || self.trackpad.is_none() {
            return None;
        }
        Some(PadLayout::docked(
            cover.trackpad_area(),
            self.centered.then_some(self.opts.centered_width),
            self.opts.trackpad_buttons,
        ))
    }

    pub(super) fn invalidate_cover(&mut self) {
        if let Some(cover) = &mut self.cover {
            cover.canvas.full = true;
        }
    }

    pub(super) fn draw_cover(&mut self) {
        let pad_layout = self.docked_pad_layout();
        let Some(cover) = &mut self.cover else { return };
        let origin = cover.origin();
        let local = |r: Rect| Rect {
            x: r.x - origin.0,
            y: r.y - origin.1,
            ..r
        };
        let keys_area = cover.keys_area().map(local);
        let canvas = &mut cover.canvas;
        if !canvas.prepare(cover.size, cover.scale) {
            return;
        }
        let full = canvas.full;
        let Canvas {
            painter: Some(painter),
            keys,
            ..
        } = canvas
        else {
            return;
        };

        let damage = if full {
            painter.fill(BLACK);
            if let Some(layout) = pad_layout {
                painter.outline(local(layout.pad), OUTLINE);
                if let Some(toggle) = layout.toggle {
                    painter.outline(local(toggle), OUTLINE);
                    // The icon is a miniature of the current layout: a wide or a narrow
                    // trackpad.
                    let icon_width = toggle.w * if self.centered { 0.3 } else { 0.6 };
                    painter.rect(
                        local(Rect {
                            x: toggle.x + (toggle.w - icon_width) / 2.0,
                            y: toggle.y + toggle.h * 0.35,
                            w: icon_width,
                            h: toggle.h * 0.3,
                        }),
                        TOGGLE_ICON,
                    );
                }
                if let Some((left, right)) = layout.buttons {
                    for (rect, button) in [(left, PadButton::Left), (right, PadButton::Right)] {
                        if self.trackpad.as_ref().is_some_and(|t| t.is_held(button)) {
                            painter.rect(local(rect), BUTTON_PRESSED);
                        }
                        painter.outline(local(rect), OUTLINE);
                    }
                }
            }
            *keys = match keys_area {
                Some(area) => keyboard::draw(
                    painter,
                    self.fonts.as_ref(),
                    area,
                    Variant::Full,
                    self.keyboard.as_ref(),
                    &KeyStyle::SOLID,
                ),
                None => Vec::new(),
            };
            None
        } else {
            let Some(area) = keys_area else {
                canvas.keys_dirty = false;
                return;
            };
            Some(keyboard::update(
                painter,
                self.fonts.as_ref(),
                area,
                Variant::Full,
                self.keyboard.as_ref(),
                &KeyStyle::SOLID,
                keys,
            ))
        };
        canvas.present(&mut self.pool, &cover.layer, damage, &self.qh);
    }
}

fn inset(rect: Rect, by: f64) -> Rect {
    Rect {
        x: rect.x + by,
        y: rect.y + by,
        w: (rect.w - 2.0 * by).max(0.0),
        h: (rect.h - 2.0 * by).max(0.0),
    }
}
