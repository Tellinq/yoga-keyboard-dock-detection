//! Wayland client: the surfaces on the lower display and the touch input they receive.
//!
//! Covers follow the keyboard (the physical one, or a full-screen virtual one):
//! - Bottom: a black strip over the bottom of the display, covering any taskbar there. An
//!   invisible spacer reserves an exclusive zone (like a bar does) for whatever height a
//!   taskbar doesn't already reserve, so niri resizes windows to fit above the keyboard.
//! - Top: a black surface over the whole display. The part not under the keyboard acts as a
//!   virtual trackpad, optionally with click buttons and a toggle between a full width and a
//!   centered trackpad.
//!
//! Floating panels (a trackpad, a keyboard) are shown on request through the control socket.
//!
//! Covers and full-screen virtual keyboards only appear in a laptop posture; floating panels
//! appear in any.
//!
//! If the lid starts closing onto a docked keyboard, a warning covers the other displays and a
//! sound plays.
//!
//! While anything interactive is shown, the touchscreen is grabbed so touching it doesn't move
//! niri's focus to this display. Touches that don't start on our surfaces are handed back to
//! niri through a virtual touchscreen.

mod canvas;
mod cover;
mod handlers;
mod lid_alert;
mod panels;
mod touch;

use std::{
    collections::HashMap,
    process::Command,
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    background_effect::BackgroundEffectState,
    compositor::CompositorState,
    output::{OutputInfo, OutputState},
    reexports::{
        calloop::LoopHandle,
        client::{
            QueueHandle,
            globals::GlobalList,
            protocol::{wl_output, wl_surface, wl_touch},
        },
        protocols::ext::background_effect::v1::client::{
            ext_background_effect_manager_v1::Capability as EffectCapability,
            ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
        },
    },
    registry::RegistryState,
    seat::SeatState,
    shell::wlr_layer::LayerShell,
    shm::{Shm, slot::SlotPool},
};

use yoga_book_modes::dock::DockPosition;

use self::{
    cover::{Cover, CoverMode},
    lid_alert::AlertSurface,
    panels::{Panel, PanelSlot},
    touch::{GrabbedTouchscreen, Target},
};
use crate::{
    Options, TrackpadLayout,
    ipc::{self, Action, KeyboardMode, Request},
    keyboard::VirtualKeyboard,
    panel::{PanelGeometry, PanelKind},
    render::Fonts,
    sensors::SensorEvent,
    touchscreen::Passthrough,
    trackpad::{Geometry, Trackpad},
};

/// Fallback pixel density (logical px per mm, ~96 dpi) if the output has no physical size.
const DEFAULT_PX_PER_MM: f64 = 3.78;
/// If the posture thread hasn't reported for this long, its sensors are stuck (as can happen
/// after a resume) and the last posture is no longer trusted.
const POSTURE_STALE_AFTER: Duration = Duration::from_secs(5);
/// How long to wait before recreating surfaces the compositor closed (e.g. when the display
/// briefly disconnects) while they're still wanted.
pub(super) const SURFACE_RETRY: Duration = Duration::from_secs(1);

pub struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    background_effect: BackgroundEffectState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    loop_handle: LoopHandle<'static, App>,
    qh: QueueHandle<App>,

    opts: Options,
    /// Running under KWin, which needs other layer namespaces; see [`App::namespace`].
    kwin: bool,
    position: Option<DockPosition>,
    /// Yoga posture from the sensors, e.g. `Laptop:Clamshell`; `None` if unavailable.
    mode: Option<String>,
    /// When the posture thread last reported.
    posture_seen: Option<Instant>,
    alert_active: bool,
    alerts: Vec<AlertSurface>,
    alert_sounded: Option<Instant>,
    /// Logical size of the lower display, while it's present and upright.
    display: Option<(f64, f64)>,
    /// Whether the reason for not showing the display's surfaces was already logged.
    skip_logged: bool,
    fonts: Option<Fonts>,

    cover: Option<Cover>,
    /// The virtual keyboard requested over the control socket.
    keyboard_mode: Option<KeyboardMode>,
    trackpad_shown: bool,
    panels: Vec<Panel>,
    placements: HashMap<PanelSlot, PanelGeometry>,
    /// Current docked trackpad layout; starts from `--trackpad-layout` and flips with the
    /// toggle.
    centered: bool,

    targets: HashMap<i32, Target>,
    /// Fallback touch input through niri, used if the touchscreen can't be grabbed.
    touch: Option<wl_touch::WlTouch>,
    /// Surface each fallback touch started on, to map later positions to the display.
    touch_surfaces: HashMap<i32, wl_surface::WlSurface>,
    touchscreen: Option<GrabbedTouchscreen>,
    passthrough: Option<Passthrough>,
    touchscreen_retry: Option<Instant>,
    /// When to rebuild surfaces after the compositor closed some.
    rebuild_at: Option<Instant>,
    touchscreen_warned: bool,

    trackpad: Option<Trackpad>,
    trackpad_failed: bool,
    keyboard: Option<VirtualKeyboard>,
    keyboard_failed: bool,
}

impl App {
    pub fn new(
        globals: &GlobalList,
        qh: &QueueHandle<App>,
        loop_handle: LoopHandle<'static, App>,
        opts: Options,
    ) -> anyhow::Result<Self> {
        let shm = Shm::bind(globals, qh)?;
        let pool = SlotPool::new(4096, &shm)?;
        let fonts = Fonts::load();
        if fonts.is_none() {
            eprintln!("no font found through fc-match; key labels won't be drawn");
        }
        Ok(Self {
            registry_state: RegistryState::new(globals),
            seat_state: SeatState::new(globals, qh),
            output_state: OutputState::new(globals, qh),
            compositor: CompositorState::bind(globals, qh)?,
            background_effect: BackgroundEffectState::new(globals, qh),
            layer_shell: LayerShell::bind(globals, qh)?,
            shm,
            pool,
            loop_handle,
            qh: qh.clone(),
            // kde_output_device_registry_v2 is KWin's own.
            kwin: globals.contents().with_list(|list| {
                list.iter()
                    .any(|global| global.interface == "kde_output_device_registry_v2")
            }),
            mode: None,
            posture_seen: None,
            alert_active: false,
            alerts: Vec::new(),
            alert_sounded: None,
            centered: opts.trackpad_layout == TrackpadLayout::Centered,
            opts,
            position: None,
            display: None,
            skip_logged: false,
            fonts,
            cover: None,
            keyboard_mode: None,
            trackpad_shown: false,
            panels: Vec::new(),
            placements: HashMap::new(),
            targets: HashMap::new(),
            touch: None,
            touch_surfaces: HashMap::new(),
            touchscreen: None,
            passthrough: None,
            touchscreen_retry: None,
            rebuild_at: None,
            touchscreen_warned: false,
            trackpad: None,
            trackpad_failed: false,
            keyboard: None,
            keyboard_failed: false,
        })
    }

    /// Periodic housekeeping on the main loop: retries grabbing the touchscreen, notices stuck
    /// posture sensors, and repeats the lid alert's sound.
    pub fn tick(&mut self) {
        if self
            .touchscreen_retry
            .is_some_and(|at| at <= Instant::now())
        {
            self.grab_touchscreen();
        }
        if self.rebuild_at.is_some_and(|at| at <= Instant::now()) {
            self.rebuild_at = None;
            self.refresh();
        }
        let stale = self
            .posture_seen
            .is_some_and(|seen| seen.elapsed() > POSTURE_STALE_AFTER);
        if stale && self.mode.is_some() {
            eprintln!("posture sensors aren't responding; posture unknown until they do");
            self.mode = None;
            self.refresh();
        }
        self.update_alert();
    }

    /// Applies a reading from the sensor threads.
    pub fn on_sensor(&mut self, event: SensorEvent) {
        match event {
            SensorEvent::Posture(mode) => {
                self.posture_seen = Some(Instant::now());
                if mode == self.mode {
                    return;
                }
                eprintln!("posture: {}", mode.as_deref().unwrap_or("unknown"));
                self.mode = mode;
            }
            SensorEvent::Position(position) => {
                if self.position == Some(position) {
                    return;
                }
                eprintln!("keyboard: {}", position.as_str());
                self.position = Some(position);
                // The physical keyboard replaces a full-screen virtual one.
                if position != DockPosition::Detached
                    && self.keyboard_mode.is_some_and(KeyboardMode::is_full)
                {
                    self.keyboard_mode = None;
                }
                self.run_hook(position);
            }
        }
        self.refresh();
        self.update_alert();
    }

    /// Whether covers may be shown: the laptop is in one of `--cover-modes`, or the posture
    /// can't be determined.
    fn laptop_posture(&self) -> bool {
        self.mode
            .as_deref()
            .is_none_or(|mode| self.opts.cover_modes.iter().any(|m| m == mode))
    }

    /// Layer namespace for a visible surface. KWin gives layer surfaces a window type from
    /// their namespace, and unknown ones become normal windows that effects like Overview sweep
    /// away; "dock" (what Plasma's panels use) keeps them in place. niri's layer rules match the
    /// descriptive names.
    fn namespace(&self, name: &'static str) -> &'static str {
        if self.kwin { "dock" } else { name }
    }

    /// A background-effect object for blurring behind `surface`, if the compositor can.
    fn blur_for(&self, surface: &wl_surface::WlSurface) -> Option<ExtBackgroundEffectSurfaceV1> {
        let supported = self
            .background_effect
            .capabilities()
            .is_some_and(|caps| caps.contains(EffectCapability::Blur));
        if !supported {
            return None;
        }
        self.background_effect
            .get_background_effect(surface, &self.qh)
            .ok()
    }

    /// Handles a control socket command.
    pub fn handle_request(&mut self, words: &[&str]) -> Result<String, String> {
        let request = ipc::parse(words)?;
        match request {
            Request::Status => {
                return Ok(format!(
                    "dock={} posture={} keyboard={} trackpad={}",
                    self.position.map_or("unknown", DockPosition::as_str),
                    self.mode.as_deref().unwrap_or("unknown"),
                    self.keyboard_mode.map_or("hidden", KeyboardMode::as_str),
                    if self.trackpad_shown {
                        "shown"
                    } else {
                        "hidden"
                    },
                ));
            }
            Request::Trackpad(action) => {
                self.trackpad_shown = match action {
                    Action::Show => true,
                    Action::Hide => false,
                    Action::Toggle => !self.trackpad_shown,
                };
            }
            Request::Keyboard(action, mode) => {
                let wanted = match action {
                    Action::Show => Some(mode),
                    Action::Hide => None,
                    Action::Toggle if self.keyboard_mode == Some(mode) => None,
                    Action::Toggle => Some(mode),
                };
                if wanted.is_some_and(KeyboardMode::is_full) {
                    if self.position.is_some_and(|p| p != DockPosition::Detached) {
                        return Err("the physical keyboard is docked".to_string());
                    }
                    if !self.laptop_posture() {
                        return Err(format!(
                            "full-screen keyboards need a laptop posture (now {})",
                            self.mode.as_deref().unwrap_or("unknown")
                        ));
                    }
                }
                self.keyboard_mode = wanted;
            }
        }
        self.refresh();
        let covered = self
            .cover
            .as_ref()
            .is_some_and(|c| c.mode == CoverMode::Full);
        let floating_wanted =
            self.trackpad_shown || self.keyboard_mode.is_some_and(|mode| !mode.is_full());
        Ok(if covered && floating_wanted {
            "(floating panels stay hidden while the display is covered)".to_string()
        } else {
            String::new()
        })
    }

    fn run_hook(&self, position: DockPosition) {
        let Some(cmd) = &self.opts.on_change else {
            return;
        };
        match Command::new("sh")
            .args(["-c", cmd])
            .env("KBDOCK_POSITION", position.as_str())
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(err) => eprintln!("failed to run --on-change hook: {err}"),
        }
    }

    /// Brings every surface and the touchscreen grab in line with the current state.
    fn refresh(&mut self) {
        if self.sync_cover() {
            // Recreate panels so they stack above the new cover.
            self.remove_panels();
        }
        self.sync_panels();
        self.sync_grab();
        self.flush_draws();
    }

    /// The lower display, if present and in its normal orientation.
    fn find_display(&mut self) -> Option<(wl_output::WlOutput, OutputInfo)> {
        let found = self.output_state.outputs().find_map(|output| {
            let info = self.output_state.info(&output)?;
            (info.name.as_deref() == Some(&self.opts.output)).then_some((output, info))
        });
        let Some((output, info)) = found else {
            log_once(
                &mut self.skip_logged,
                format_args!("output {} not found; waiting for it", self.opts.output),
            );
            self.display = None;
            return None;
        };
        // The layouts only make sense in the normal laptop orientation; rotating the display
        // triggers update_output, which brings everything back once it's upright again.
        if info.transform != wl_output::Transform::Normal {
            log_once(
                &mut self.skip_logged,
                format_args!("output {} is rotated; not covering it", self.opts.output),
            );
            self.display = None;
            return None;
        }
        self.skip_logged = false;
        let (w, h) = logical_size(&info);
        self.display = Some((w as f64, h as f64));
        Some((output, info))
    }

    fn ensure_trackpad(&mut self, geometry: Geometry) {
        if self.opts.no_trackpad || self.trackpad_failed {
            return;
        }
        if self.trackpad.as_ref().map(Trackpad::geometry) == Some(geometry) {
            return;
        }
        // Drop the old device first so niri never sees two of them.
        self.trackpad = None;
        match Trackpad::new(geometry) {
            Ok(trackpad) => self.trackpad = Some(trackpad),
            Err(err) => {
                eprintln!("virtual trackpad unavailable (is /dev/uinput writable?): {err}");
                self.trackpad_failed = true;
            }
        }
    }

    fn ensure_keyboard(&mut self) {
        if self.keyboard.is_some() || self.keyboard_failed {
            return;
        }
        match VirtualKeyboard::new() {
            Ok(keyboard) => self.keyboard = Some(keyboard),
            Err(err) => {
                eprintln!("virtual keyboard unavailable (is /dev/uinput writable?): {err}");
                self.keyboard_failed = true;
            }
        }
    }

    /// Keys changed state; keyboards repaint the keys that look different.
    fn invalidate_keyboards(&mut self) {
        if let Some(cover) = &mut self.cover
            && cover.keys
        {
            cover.canvas.keys_dirty = true;
        }
        for panel in &mut self.panels {
            if panel.slot.kind() == PanelKind::Keyboard {
                panel.canvas.keys_dirty = true;
            }
        }
    }

    fn invalidate_trackpads(&mut self) {
        if self.docked_pad_layout().is_some() {
            self.invalidate_cover();
        }
        if let Some(index) = self.panel_index(PanelSlot::Trackpad) {
            self.panels[index].canvas.full = true;
        }
    }

    /// Draws the surfaces that changed. A surface still waiting for its previous frame to be
    /// shown is drawn on its frame callback instead, so bursts of input cost one redraw per
    /// display refresh rather than one per event.
    fn flush_draws(&mut self) {
        if self
            .cover
            .as_ref()
            .is_some_and(|cover| cover.size.0 > 0 && cover.size.1 > 0 && cover.canvas.ready())
        {
            self.draw_cover();
        }
        for index in 0..self.panels.len() {
            if self.panels[index].configured && self.panels[index].canvas.ready() {
                self.draw_panel(index);
            }
        }
        for index in 0..self.alerts.len() {
            let alert = &self.alerts[index];
            if alert.size.0 > 0 && alert.size.1 > 0 && alert.canvas.ready() {
                self.draw_alert(index);
            }
        }
    }

    fn output_changed(&mut self, output: &wl_output::WlOutput) {
        let ours = self
            .output_state
            .info(output)
            .is_some_and(|info| info.name.as_deref() == Some(&self.opts.output));
        if ours {
            // Size, scale or orientation may have changed; rebuild against the new geometry.
            self.remove_cover();
            self.remove_panels();
            self.refresh();
        }
    }
}

/// The virtual touchpad spans the whole display.
fn trackpad_geometry(info: &OutputInfo) -> Geometry {
    let (width, height) = logical_size(info);
    let px_per_mm = if info.physical_size.0 > 0 {
        width as f64 / info.physical_size.0 as f64
    } else {
        DEFAULT_PX_PER_MM
    };
    Geometry {
        size: (width as f64, height as f64),
        px_per_mm,
    }
}

/// Logs why there's no cover, once until a cover is shown again.
fn log_once(logged: &mut bool, reason: std::fmt::Arguments) {
    if !*logged {
        eprintln!("{reason}");
        *logged = true;
    }
}

fn logical_size(info: &OutputInfo) -> (u32, u32) {
    if let Some((w, h)) = info.logical_size {
        return (w as u32, h as u32);
    }
    let scale = info.scale_factor.max(1);
    info.modes
        .iter()
        .find(|mode| mode.current)
        .map(|mode| {
            (
                (mode.dimensions.0 / scale) as u32,
                (mode.dimensions.1 / scale) as u32,
            )
        })
        .unwrap_or((0, 0))
}

smithay_client_toolkit::delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);
