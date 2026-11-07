//! Floating panels (trackpad, keyboard) shown on request through the control socket.

use smithay_client_toolkit::{
    compositor::Region,
    reexports::protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurface},
    },
};

use super::{App, canvas::Canvas, cover::CoverMode, logical_size, trackpad_geometry};
use crate::{
    ipc::KeyboardMode,
    keyboard::KeyStyle,
    panel::{self, PanelGeometry, PanelKind},
};

/// A floating panel and which keyboard size it shows; placements are remembered per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PanelSlot {
    Trackpad,
    Keyboard(KeyboardMode),
}

impl PanelSlot {
    pub(super) fn kind(self) -> PanelKind {
        match self {
            Self::Trackpad => PanelKind::Trackpad,
            Self::Keyboard(_) => PanelKind::Keyboard,
        }
    }
}

pub(super) struct Panel {
    pub(super) slot: PanelSlot,
    pub(super) geometry: PanelGeometry,
    pub(super) layer: LayerSurface,
    pub(super) scale: i32,
    pub(super) configured: bool,
    pub(super) canvas: Canvas,
    /// Asks the compositor to blur what's behind the panel, where supported.
    pub(super) blur: Option<ExtBackgroundEffectSurfaceV1>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(blur) = &self.blur {
            blur.destroy();
        }
    }
}

impl App {
    /// Creates and removes floating panels to match what's been requested.
    pub(super) fn sync_panels(&mut self) {
        let covered = self
            .cover
            .as_ref()
            .is_some_and(|c| c.mode == CoverMode::Full);
        let mut wanted = Vec::new();
        if !covered {
            if self.trackpad_shown && !self.opts.no_trackpad {
                wanted.push(PanelSlot::Trackpad);
            }
            if let Some(mode) = self.keyboard_mode.filter(|mode| !mode.is_full()) {
                wanted.push(PanelSlot::Keyboard(mode));
            }
        }

        let mut removed = false;
        let placements = &mut self.placements;
        self.panels.retain(|panel| {
            let keep = wanted.contains(&panel.slot);
            if !keep {
                placements.insert(panel.slot, panel.geometry);
                removed = true;
            }
            keep
        });
        if removed {
            self.reset_touches();
        }
        for slot in wanted {
            if !self.panels.iter().any(|panel| panel.slot == slot) {
                self.create_panel(slot);
            }
        }
    }

    pub(super) fn create_panel(&mut self, slot: PanelSlot) {
        let Some((output, info)) = self.find_display() else {
            return;
        };
        let screen = {
            let (w, h) = logical_size(&info);
            (w as f64, h as f64)
        };
        match slot {
            PanelSlot::Trackpad => {
                self.ensure_trackpad(trackpad_geometry(&info));
                if self.trackpad.is_none() {
                    return;
                }
            }
            PanelSlot::Keyboard(_) => {
                self.ensure_keyboard();
                if self.keyboard.is_none() {
                    return;
                }
            }
        }
        let geometry = match self.placements.get(&slot) {
            // Clamp in case the display changed size since.
            Some(saved) => saved.moved_to((saved.rect.x, saved.rect.y), screen),
            None => {
                let width = match slot {
                    PanelSlot::Keyboard(KeyboardMode::Small) => self.opts.small_keyboard_width,
                    _ => self.opts.keyboard_width,
                };
                PanelGeometry::initial(slot.kind(), screen, width)
            }
        };

        let scale = info.scale_factor.max(1);
        let surface = self.compositor.create_surface(&self.qh);
        surface.set_buffer_scale(scale);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(self.namespace("keyboard-dock-panel")),
            Some(&output),
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_exclusive_zone(-1);
        place(&layer, &geometry);
        let blur = self.blur_for(layer.wl_surface());
        layer.commit();
        self.panels.push(Panel {
            slot,
            geometry,
            layer,
            scale,
            configured: false,
            canvas: Canvas::default(),
            blur,
        });
    }

    pub(super) fn remove_panels(&mut self) {
        for panel in self.panels.drain(..) {
            self.placements.insert(panel.slot, panel.geometry);
        }
        self.reset_touches();
    }

    pub(super) fn panel_index(&self, slot: PanelSlot) -> Option<usize> {
        self.panels.iter().position(|panel| panel.slot == slot)
    }

    pub(super) fn close_panel(&mut self, slot: PanelSlot) {
        match slot {
            PanelSlot::Trackpad => self.trackpad_shown = false,
            PanelSlot::Keyboard(_) => self.keyboard_mode = None,
        }
        self.refresh();
    }

    pub(super) fn set_panel_geometry(&mut self, slot: PanelSlot, geometry: PanelGeometry) {
        let Some(index) = self.panel_index(slot) else {
            return;
        };
        let panel = &mut self.panels[index];
        if panel.geometry == geometry {
            return;
        }
        let resized =
            (panel.geometry.rect.w, panel.geometry.rect.h) != (geometry.rect.w, geometry.rect.h);
        panel.geometry = geometry;
        place(&panel.layer, &geometry);
        panel.layer.commit();
        // A resize is redrawn when the compositor configures the new size.
        if !resized {
            return;
        }
        panel.configured = false;
    }

    pub(super) fn draw_panel(&mut self, index: usize) {
        let Panel {
            geometry,
            layer,
            scale,
            canvas,
            blur,
            ..
        } = &mut self.panels[index];
        let style = KeyStyle::glass(
            self.opts.key_opacity,
            panel::background(self.opts.panel_opacity),
        );
        let rect = geometry.rect;
        let size = (rect.w.round() as u32, rect.h.round() as u32);
        if !canvas.prepare(size, *scale) {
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
            // The size may have changed; the region applies with this frame's commit.
            if let Some(blur) = blur
                && let Ok(region) = Region::new(&self.compositor)
            {
                for (x, y, w, h) in geometry.blur_rects() {
                    region.add(x, y, w, h);
                }
                blur.set_blur_region(Some(region.wl_region()));
            }
            *keys = geometry.draw(
                painter,
                self.fonts.as_ref(),
                &style,
                self.trackpad.as_ref(),
                self.opts.trackpad_buttons,
                self.keyboard.as_ref(),
            );
            None
        } else {
            Some(geometry.update_keys(
                painter,
                self.fonts.as_ref(),
                &style,
                self.keyboard.as_ref(),
                keys,
            ))
        };
        canvas.present(&mut self.pool, layer, damage, &self.qh);
    }
}

/// Positions a panel's surface; anchored top-left, so margins are its coordinates.
fn place(layer: &LayerSurface, geometry: &PanelGeometry) {
    let rect = geometry.rect;
    layer.set_margin(rect.y.round() as i32, 0, 0, rect.x.round() as i32);
    layer.set_size(rect.w.round() as u32, rect.h.round() as u32);
}
