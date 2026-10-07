//! Touch input: grabbing the touchscreen (or falling back to niri's touch events) and routing
//! each touch to the trackpads, keyboards or panel chrome it started on.

use std::{
    os::fd::AsFd,
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    reexports::{
        calloop::{Interest, Mode, PostAction, RegistrationToken, generic::Generic},
        client::{
            Connection, QueueHandle,
            protocol::{wl_seat, wl_surface, wl_touch},
        },
    },
    seat::{Capability, SeatHandler, SeatState, touch::TouchHandler},
    shell::WaylandSurface,
};

use super::{
    App,
    cover::CoverMode,
    panels::{Panel, PanelSlot},
};
use crate::{
    keyboard::{self, Variant},
    layout::{PadLayout, Rect},
    panel::{PanelGeometry, PanelPart},
    touchscreen::{TouchEvent, Touchscreen},
    trackpad::PadButton,
};

/// How often to retry grabbing the touchscreen after it failed or went away.
const TOUCHSCREEN_RETRY: Duration = Duration::from_secs(2);

/// What a touch that started on one of our surfaces is doing.
#[derive(Debug, Clone, Copy)]
pub(super) enum Target {
    /// Landed somewhere inert; ignored until lifted.
    Ignore,
    Pad {
        floating: bool,
    },
    /// Holding an on-screen trackpad button.
    Button,
    Key,
    Drag {
        slot: PanelSlot,
        /// Finger position relative to the panel's top-left corner.
        offset: (f64, f64),
    },
    Resize {
        slot: PanelSlot,
        start: PanelGeometry,
        from: (f64, f64),
    },
}

pub(super) struct GrabbedTouchscreen {
    pub(super) touchscreen: Touchscreen,
    pub(super) source: RegistrationToken,
}

impl App {
    pub(super) fn wants_grab(&self) -> bool {
        let cover = self.cover.as_ref().is_some_and(|cover| match cover.mode {
            CoverMode::Full => cover.keys || self.trackpad.is_some(),
            CoverMode::Strip => cover.keys,
        });
        cover || !self.panels.is_empty()
    }

    pub(super) fn sync_grab(&mut self) {
        if !self.wants_grab() {
            self.release_touchscreen();
            self.touchscreen_retry = None;
        } else if self.touchscreen.is_none() && self.touchscreen_retry.is_none() {
            self.grab_touchscreen();
        }
    }

    pub(super) fn grab_touchscreen(&mut self) {
        self.touchscreen_retry = None;
        if self.touchscreen.is_some() || !self.wants_grab() {
            return;
        }
        let result = Touchscreen::open(&self.opts.touchscreen).and_then(|touchscreen| {
            let fd = touchscreen.device().as_fd().try_clone_to_owned()?;
            let source = Generic::new(fd, Interest::READ, Mode::Level);
            let source = self
                .loop_handle
                .insert_source(source, |_, _, app| {
                    app.read_touchscreen();
                    Ok(PostAction::Continue)
                })
                .map_err(|err| err.error)?;
            Ok(GrabbedTouchscreen {
                touchscreen,
                source,
            })
        });
        match result {
            Ok(grabbed) => {
                if self.passthrough.is_none() {
                    match grabbed.touchscreen.create_passthrough() {
                        Ok(passthrough) => self.passthrough = Some(passthrough),
                        Err(err) => eprintln!(
                            "couldn't create the touchscreen passthrough ({err}); touches \
                             outside our surfaces will be ignored"
                        ),
                    }
                }
                self.touchscreen = Some(grabbed);
                self.touchscreen_warned = false;
            }
            Err(err) => {
                if !self.touchscreen_warned {
                    eprintln!(
                        "couldn't grab touchscreen \"{}\" ({err}); touches go through niri, \
                         which focuses this display",
                        self.opts.touchscreen
                    );
                    self.touchscreen_warned = true;
                }
                self.touchscreen_retry = Some(Instant::now() + TOUCHSCREEN_RETRY);
            }
        }
    }

    pub(super) fn release_touchscreen(&mut self) {
        // Dropping the device closes it, which releases the grab.
        let Some(grabbed) = self.touchscreen.take() else {
            return;
        };
        self.loop_handle.remove(grabbed.source);
        if let Some(passthrough) = &mut self.passthrough {
            passthrough.reset();
        }
        self.reset_touches();
    }

    pub(super) fn read_touchscreen(&mut self) {
        let Some(grabbed) = &mut self.touchscreen else {
            return;
        };
        let mut events = Vec::new();
        if let Err(err) = grabbed.touchscreen.read(&mut events) {
            eprintln!("touchscreen read failed ({err}); will retry");
            self.release_touchscreen();
            self.touchscreen_retry = Some(Instant::now() + TOUCHSCREEN_RETRY);
            return;
        }
        let Some(display) = self.display else {
            return;
        };
        for event in events {
            // Surfaces are only shown in the normal orientation, so the panel's axes are the
            // display's.
            let to_display = |touchscreen: &Touchscreen, raw| {
                let (u, v) = touchscreen.normalize(raw);
                (u * display.0, v * display.1)
            };
            match event {
                TouchEvent::Down(id, raw) => {
                    let Some(grabbed) = &self.touchscreen else {
                        return;
                    };
                    let position = to_display(&grabbed.touchscreen, raw);
                    if let Some(target) = self.claim(id, position) {
                        self.targets.insert(id, target);
                    } else if let Some(passthrough) = &mut self.passthrough {
                        passthrough.down(id, raw);
                    }
                }
                TouchEvent::Motion(id, raw) => {
                    let Some(grabbed) = &self.touchscreen else {
                        return;
                    };
                    let position = to_display(&grabbed.touchscreen, raw);
                    if self.targets.contains_key(&id) {
                        self.touch_motion(id, position);
                    } else if let Some(passthrough) = &mut self.passthrough {
                        passthrough.motion(id, raw);
                    }
                }
                TouchEvent::Up(id) => {
                    if let Some(target) = self.targets.remove(&id) {
                        self.touch_up(id, target);
                    } else if let Some(passthrough) = &mut self.passthrough {
                        passthrough.up(id);
                    }
                }
                TouchEvent::Frame => self.touch_frame(),
            }
        }
        self.flush_draws();
    }

    // Touch handling shared by the grabbed touchscreen and niri's touch events. Positions are
    // display-local logical coordinates.

    /// Decides what a new touch does. `None` means it isn't on one of our surfaces.
    pub(super) fn claim(&mut self, id: i32, position: (f64, f64)) -> Option<Target> {
        // Panels, topmost first.
        if let Some(index) = self
            .panels
            .iter()
            .rposition(|panel| panel.geometry.rect.contains(position))
        {
            return Some(self.claim_panel(index, id, position));
        }
        let cover = self.cover.as_ref()?;
        let keys = cover.keys_area();
        let on_keyboard = cover.keyboard_area().contains(position);
        match cover.mode {
            CoverMode::Full => Some(match keys {
                Some(area) if on_keyboard => self.press_key(id, area, Variant::Full, position),
                _ => self.claim_docked_pad(id, position),
            }),
            // Only a virtual keyboard makes the strip interactive; above it are windows.
            CoverMode::Strip => {
                let area = keys.filter(|_| on_keyboard)?;
                Some(self.press_key(id, area, Variant::Full, position))
            }
        }
    }

    pub(super) fn claim_panel(&mut self, index: usize, id: i32, position: (f64, f64)) -> Target {
        let Panel { slot, geometry, .. } = self.panels[index];
        match geometry.part_at(position) {
            Some(PanelPart::Close) => {
                self.close_panel(slot);
                Target::Ignore
            }
            Some(PanelPart::Bar) => Target::Drag {
                slot,
                offset: (position.0 - geometry.rect.x, position.1 - geometry.rect.y),
            },
            Some(PanelPart::Resize) => Target::Resize {
                slot,
                start: geometry,
                from: position,
            },
            Some(PanelPart::Content) => match slot {
                PanelSlot::Keyboard(_) => {
                    self.press_key(id, geometry.content(), Variant::Compact, position)
                }
                PanelSlot::Trackpad => {
                    let layout = geometry.pad_layout(self.opts.trackpad_buttons);
                    self.claim_pad(id, &layout, position, true)
                }
            },
            None => Target::Ignore,
        }
    }

    pub(super) fn claim_docked_pad(&mut self, id: i32, position: (f64, f64)) -> Target {
        let Some(layout) = self.docked_pad_layout() else {
            return Target::Ignore;
        };
        if layout
            .toggle
            .is_some_and(|toggle| toggle.contains(position))
        {
            self.centered = !self.centered;
            self.invalidate_cover();
            return Target::Ignore;
        }
        self.claim_pad(id, &layout, position, false)
    }

    pub(super) fn claim_pad(
        &mut self,
        id: i32,
        layout: &PadLayout,
        position: (f64, f64),
        floating: bool,
    ) -> Target {
        let Some(trackpad) = &mut self.trackpad else {
            return Target::Ignore;
        };
        let button = layout.buttons.and_then(|(left, right)| {
            if left.contains(position) {
                Some(PadButton::Left)
            } else if right.contains(position) {
                Some(PadButton::Right)
            } else {
                None
            }
        });
        if let Some(button) = button {
            trackpad.button_down(id, button);
            self.invalidate_trackpads();
            Target::Button
        } else if layout.pad.contains(position) {
            trackpad.down(id, position);
            Target::Pad { floating }
        } else {
            Target::Ignore
        }
    }

    pub(super) fn press_key(
        &mut self,
        id: i32,
        area: Rect,
        variant: Variant,
        position: (f64, f64),
    ) -> Target {
        let Some(keyboard) = &mut self.keyboard else {
            return Target::Ignore;
        };
        let Some(key) = keyboard::key_at(area, variant, position) else {
            return Target::Ignore;
        };
        keyboard.press(id, key.code);
        self.invalidate_keyboards();
        Target::Key
    }

    pub(super) fn touch_motion(&mut self, id: i32, position: (f64, f64)) {
        match self.targets.get(&id).copied() {
            Some(Target::Pad { floating }) => {
                // Like Lenovo's User Center, a touch that started on the trackpad keeps
                // tracking when it strays outside unless --ignore-out-of-bounds is set.
                let bounds = if floating {
                    self.panel_index(PanelSlot::Trackpad).map(|index| {
                        self.panels[index]
                            .geometry
                            .pad_layout(self.opts.trackpad_buttons)
                            .pad
                    })
                } else {
                    self.docked_pad_layout().map(|layout| layout.pad)
                };
                let counts = !self.opts.ignore_out_of_bounds
                    || bounds.is_some_and(|bounds| bounds.contains(position));
                if let Some(trackpad) = &mut self.trackpad {
                    trackpad.motion(id, position, counts);
                }
            }
            Some(Target::Drag { slot, offset }) => {
                let (Some(index), Some(screen)) = (self.panel_index(slot), self.display) else {
                    return;
                };
                let origin = (position.0 - offset.0, position.1 - offset.1);
                let geometry = self.panels[index].geometry.moved_to(origin, screen);
                self.set_panel_geometry(slot, geometry);
            }
            Some(Target::Resize { slot, start, from }) => {
                let Some(screen) = self.display else { return };
                let delta = (position.0 - from.0, position.1 - from.1);
                self.set_panel_geometry(slot, start.resized(delta, screen));
            }
            _ => {}
        }
    }

    pub(super) fn touch_up(&mut self, id: i32, target: Target) {
        match target {
            Target::Pad { .. } => {
                if let Some(trackpad) = &mut self.trackpad {
                    trackpad.up(id);
                }
            }
            Target::Button => {
                if let Some(trackpad) = &mut self.trackpad {
                    trackpad.up(id);
                }
                self.invalidate_trackpads();
            }
            Target::Key => {
                if let Some(keyboard) = &mut self.keyboard {
                    keyboard.release(id);
                }
                self.invalidate_keyboards();
            }
            Target::Drag { slot, .. } | Target::Resize { slot, .. } => {
                if let Some(index) = self.panel_index(slot) {
                    self.placements.insert(slot, self.panels[index].geometry);
                }
            }
            Target::Ignore => {}
        }
    }

    pub(super) fn touch_frame(&mut self) {
        if let Some(trackpad) = &mut self.trackpad {
            trackpad.sync();
        }
        if let Some(passthrough) = &mut self.passthrough {
            passthrough.sync();
        }
    }

    /// Forgets every touch we were handling, releasing anything they held down.
    pub(super) fn reset_touches(&mut self) {
        self.targets.clear();
        self.touch_surfaces.clear();
        if let Some(trackpad) = &mut self.trackpad {
            trackpad.reset();
        }
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.reset();
        }
        self.invalidate_keyboards();
        self.invalidate_trackpads();
    }

    /// Display coordinates of a surface's top-left corner.
    pub(super) fn surface_origin(&self, surface: &wl_surface::WlSurface) -> Option<(f64, f64)> {
        if let Some(cover) = &self.cover
            && cover.layer.wl_surface() == surface
        {
            return Some(cover.origin());
        }
        self.panels
            .iter()
            .find(|panel| panel.layer.wl_surface() == surface)
            .map(|panel| (panel.geometry.rect.x, panel.geometry.rect.y))
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Touch && self.touch.is_none() {
            match self.seat_state.get_touch(qh, &seat) {
                Ok(touch) => self.touch = Some(touch),
                Err(err) => eprintln!("failed to get touch device: {err}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Touch
            && let Some(touch) = self.touch.take()
        {
            touch.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl TouchHandler for App {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(origin) = self.surface_origin(&surface) else {
            return;
        };
        let position = (position.0 + origin.0, position.1 + origin.1);
        if let Some(target) = self.claim(id, position) {
            self.targets.insert(id, target);
            self.touch_surfaces.insert(id, surface);
        }
        self.touch_frame();
        self.flush_draws();
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        self.touch_surfaces.remove(&id);
        if let Some(target) = self.targets.remove(&id) {
            self.touch_up(id, target);
        }
        self.touch_frame();
        self.flush_draws();
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(origin) = self
            .touch_surfaces
            .get(&id)
            .and_then(|surface| self.surface_origin(surface))
        else {
            return;
        };
        self.touch_motion(id, (position.0 + origin.0, position.1 + origin.1));
        self.touch_frame();
        self.flush_draws();
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }

    fn orientation(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
    ) {
    }

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        self.reset_touches();
        self.flush_draws();
    }
}
