//! Wayland protocol handlers that aren't about touch.

use smithay_client_toolkit::{
    background_effect::{BackgroundEffectHandler, BackgroundEffectState},
    compositor::CompositorHandler,
    output::{OutputHandler, OutputState},
    reexports::client::{
        Connection, QueueHandle,
        protocol::{wl_output, wl_surface},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::SeatState,
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};

use std::time::Instant;

use super::{App, SURFACE_RETRY};

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(cover) = &mut self.cover
            && cover.layer.wl_surface() == surface
        {
            cover.canvas.frame_pending = false;
        }
        for panel in &mut self.panels {
            if panel.layer.wl_surface() == surface {
                panel.canvas.frame_pending = false;
            }
        }
        for alert in &mut self.alerts {
            if alert.layer.wl_surface() == surface {
                alert.canvas.frame_pending = false;
            }
        }
        self.flush_draws();
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.output_changed(&output);
    }

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.output_changed(&output);
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.alerts.retain(|alert| alert.output != output);
        if self.cover.as_ref().is_some_and(|c| c.output == output) {
            self.remove_cover();
            self.remove_panels();
            self.sync_grab();
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        // The compositor closes layer surfaces when their output goes away; new ones are
        // created when the output comes back. It can also close one created while the output
        // was still being set up, with no further output event to prompt a rebuild, so rebuild
        // shortly anyway.
        if self.cover.as_ref().is_some_and(|c| &c.layer == layer) {
            self.remove_cover();
            self.rebuild_at = Some(Instant::now() + SURFACE_RETRY);
        } else if let Some(index) = self.panels.iter().position(|p| &p.layer == layer) {
            let panel = self.panels.remove(index);
            self.placements.insert(panel.slot, panel.geometry);
            self.reset_touches();
            self.rebuild_at = Some(Instant::now() + SURFACE_RETRY);
        } else {
            self.alerts.retain(|alert| &alert.layer != layer);
        }
        self.sync_grab();
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(index) = self.panels.iter().position(|p| &p.layer == layer) {
            self.panels[index].configured = true;
            self.panels[index].canvas.full = true;
            self.flush_draws();
            return;
        }
        if let Some(alert) = self.alerts.iter_mut().find(|a| &a.layer == layer) {
            alert.size = configure.new_size;
            alert.canvas.full = true;
            self.flush_draws();
            return;
        }
        let Some(cover) = &mut self.cover else { return };
        if cover.probe.as_ref() == Some(layer) {
            cover.probe = None;
            self.reserve_rest(configure.new_size.1);
        } else if cover.spacer.as_ref() == Some(layer) {
            self.attach_placeholder(layer);
        } else if &cover.layer == layer {
            cover.size = configure.new_size;
            cover.canvas.full = true;
            self.flush_draws();
        }
    }
}

impl BackgroundEffectHandler for App {
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState {
        &mut self.background_effect
    }

    fn update_capabilities(&mut self) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
