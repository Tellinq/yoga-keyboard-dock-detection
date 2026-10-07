//! The lid alert: shown on the other displays, with a sound, while the lid closes onto a docked
//! keyboard.

use std::{
    process::Command,
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    compositor::Region,
    reexports::{
        client::protocol::wl_output,
        protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurface},
    },
};

use super::{App, canvas::Canvas};
use yoga_book_modes::dock::DockPosition;

use crate::{alert, keyboard::KeyStyle, panel};

/// The lid alert on one of the other displays.
pub(super) struct AlertSurface {
    pub(super) output: wl_output::WlOutput,
    pub(super) layer: LayerSurface,
    pub(super) scale: i32,
    /// Logical size from the last configure.
    pub(super) size: (u32, u32),
    pub(super) canvas: Canvas,
    pub(super) blur: Option<ExtBackgroundEffectSurfaceV1>,
}

impl Drop for AlertSurface {
    fn drop(&mut self) {
        if let Some(blur) = &self.blur {
            blur.destroy();
        }
    }
}

impl App {
    /// Shows or hides the lid alert, and repeats its sound while it's shown.
    pub(super) fn update_alert(&mut self) {
        let docked = self
            .position
            .is_some_and(|position| position != DockPosition::Detached);
        // yoga-book-modes keeps reporting a closing lid until it's opened a bit past the closing
        // angle, so the alert doesn't flicker around it.
        let closing = self
            .mode
            .as_deref()
            .is_some_and(|mode| mode == "Laptop:ClosingLid" || mode == "Laptop:Closed");
        let wanted = docked && closing;
        if wanted != self.alert_active {
            self.alert_active = wanted;
            eprintln!("lid alert {}", if wanted { "shown" } else { "dismissed" });
            self.alert_sounded = None;
            if !wanted {
                self.alerts.clear();
            }
        }
        if !wanted {
            return;
        }

        self.sync_alert_surfaces();
        let repeat = Duration::from_secs(self.opts.alert_repeat_secs);
        let due = match self.alert_sounded {
            None => true,
            Some(at) => !repeat.is_zero() && at.elapsed() >= repeat,
        };
        if due {
            self.alert_sounded = Some(Instant::now());
            self.play_alert_sound();
        }
        self.flush_draws();
    }

    /// Puts an alert surface on every display other than the lower one.
    pub(super) fn sync_alert_surfaces(&mut self) {
        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            if self.alerts.iter().any(|alert| alert.output == output) {
                continue;
            }
            let Some(info) = self.output_state.info(&output) else {
                continue;
            };
            if info.name.as_deref() == Some(&self.opts.output) {
                continue;
            }
            let scale = info.scale_factor.max(1);
            let surface = self.compositor.create_surface(&self.qh);
            surface.set_buffer_scale(scale);
            // An empty input region: the alert never gets in the way of using the display.
            if let Ok(region) = Region::new(&self.compositor) {
                surface.set_input_region(Some(region.wl_region()));
            }
            let layer = self.layer_shell.create_layer_surface(
                &self.qh,
                surface,
                Layer::Overlay,
                Some("keyboard-dock-alert"),
                Some(&output),
            );
            layer.set_anchor(Anchor::all());
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            let blur = self.blur_for(layer.wl_surface());
            layer.commit();
            self.alerts.push(AlertSurface {
                output,
                layer,
                scale,
                size: (0, 0),
                canvas: Canvas::default(),
                blur,
            });
        }
    }

    pub(super) fn play_alert_sound(&self) {
        let Some(sound) = &self.opts.alert_sound else {
            return;
        };
        if self.opts.no_alert_sound {
            return;
        }
        let sound = sound.clone();
        std::thread::spawn(move || {
            let played = |player: &str| {
                Command::new(player)
                    .arg(&sound)
                    .status()
                    .is_ok_and(|status| status.success())
            };
            if !played("pw-play") && !played("paplay") {
                eprintln!("couldn't play {} with pw-play or paplay", sound.display());
            }
        });
    }

    pub(super) fn draw_alert(&mut self, index: usize) {
        let background = panel::background(self.opts.panel_opacity);
        let card = KeyStyle::glass(self.opts.key_opacity, background).key;
        let AlertSurface {
            layer,
            scale,
            size,
            canvas,
            blur,
            ..
        } = &mut self.alerts[index];
        if !canvas.prepare(*size, *scale) {
            return;
        }
        let Canvas {
            painter: Some(painter),
            ..
        } = canvas
        else {
            return;
        };
        alert::draw(painter, self.fonts.as_ref(), *size, background, card);
        if let Some(blur) = blur
            && let Ok(region) = Region::new(&self.compositor)
        {
            region.add(0, 0, size.0 as i32, size.1 as i32);
            blur.set_blur_region(Some(region.wl_region()));
        }
        canvas.present(&mut self.pool, layer, None, &self.qh);
    }
}
