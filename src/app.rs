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

use std::{
    collections::HashMap,
    os::fd::AsFd,
    process::Command,
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    background_effect::{BackgroundEffectHandler, BackgroundEffectState},
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    output::{OutputHandler, OutputInfo, OutputState},
    reexports::{
        calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic},
        client::{
            Connection, QueueHandle,
            globals::GlobalList,
            protocol::{wl_output, wl_seat, wl_shm, wl_surface, wl_touch},
        },
        protocols::ext::background_effect::v1::client::{
            ext_background_effect_manager_v1::Capability as EffectCapability,
            ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{Capability, SeatHandler, SeatState, touch::TouchHandler},
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};

use crate::{
    Options, TrackpadLayout, alert,
    dock::{DockPosition, DockSensor},
    ipc::{self, Action, KeyboardMode, Request},
    keyboard::{self, KeyStyle, KeyVisual, Variant, VirtualKeyboard},
    layout::{PadLayout, Rect},
    panel::{self, PanelGeometry, PanelKind, PanelPart},
    posture::Posture,
    render::{Fonts, Painter, Rgba},
    touchscreen::{Passthrough, TouchEvent, Touchscreen},
    trackpad::{Geometry, PadButton, Trackpad},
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
const DEFAULT_PX_PER_MM: f64 = 3.78;
/// How often to retry grabbing the touchscreen after it failed or went away.
const TOUCHSCREEN_RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoverMode {
    /// Black strip under a bottom-docked keyboard, with space reserved from windows.
    Strip,
    /// Whole display covered; the area below a top-docked keyboard is a trackpad.
    Full,
}

struct Cover {
    layer: LayerSurface,
    mode: CoverMode,
    /// Draws a full-screen virtual keyboard where the physical one would be.
    keys: bool,
    output: wl_output::WlOutput,
    scale: i32,
    /// Logical size from the last configure.
    size: (u32, u32),
    /// Logical height of the display covered by the keyboard.
    keyboard_height: u32,
    display: (f64, f64),
    /// Strip mode: measures the space other surfaces (a taskbar) already reserve; replaced by
    /// `spacer` after its first configure.
    probe: Option<LayerSurface>,
    /// Strip mode: reserves the part of the keyboard's height others don't already reserve.
    spacer: Option<LayerSurface>,
    canvas: Canvas,
}

impl Cover {
    /// Top-left corner of the cover surface in display coordinates.
    fn origin(&self) -> (f64, f64) {
        match self.mode {
            CoverMode::Full => (0.0, 0.0),
            CoverMode::Strip => (0.0, self.display.1 - self.keyboard_height as f64),
        }
    }

    /// The part of the display the keyboard occupies, in display coordinates.
    fn keyboard_area(&self) -> Rect {
        let (x, y) = self.origin();
        Rect {
            x,
            y,
            w: self.display.0,
            h: self.keyboard_height as f64,
        }
    }

    /// Where a full-screen virtual keyboard's keys go.
    fn keys_area(&self) -> Option<Rect> {
        self.keys.then(|| inset(self.keyboard_area(), KEYS_MARGIN))
    }

    /// The uncovered part below a top-docked keyboard.
    fn trackpad_area(&self) -> Rect {
        let top = self.keyboard_height as f64;
        Rect {
            x: 0.0,
            y: top,
            w: self.display.0,
            h: self.display.1 - top,
        }
    }
}

/// A floating panel and which keyboard size it shows; placements are remembered per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PanelSlot {
    Trackpad,
    Keyboard(KeyboardMode),
}

impl PanelSlot {
    fn kind(self) -> PanelKind {
        match self {
            Self::Trackpad => PanelKind::Trackpad,
            Self::Keyboard(_) => PanelKind::Keyboard,
        }
    }
}

struct Panel {
    slot: PanelSlot,
    geometry: PanelGeometry,
    layer: LayerSurface,
    scale: i32,
    configured: bool,
    canvas: Canvas,
    /// Asks the compositor to blur what's behind the panel, where supported.
    blur: Option<ExtBackgroundEffectSurfaceV1>,
}

/// The lid alert on one of the other displays.
struct AlertSurface {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    scale: i32,
    /// Logical size from the last configure.
    size: (u32, u32),
    canvas: Canvas,
    blur: Option<ExtBackgroundEffectSurfaceV1>,
}

impl Drop for AlertSurface {
    fn drop(&mut self) {
        if let Some(blur) = &self.blur {
            blur.destroy();
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(blur) = &self.blur {
            blur.destroy();
        }
    }
}

/// What a touch that started on one of our surfaces is doing.
#[derive(Debug, Clone, Copy)]
enum Target {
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

struct GrabbedTouchscreen {
    touchscreen: Touchscreen,
    source: RegistrationToken,
}

/// A surface's drawing, kept between frames so key presses only repaint the keys involved.
#[derive(Default)]
struct Canvas {
    painter: Option<Painter>,
    /// How each key was last drawn.
    keys: Vec<KeyVisual>,
    /// Everything must be redrawn (new size, or something other than keys changed).
    full: bool,
    keys_dirty: bool,
    /// The last frame hasn't been shown yet; drawing again before then would be wasted.
    frame_pending: bool,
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
    fn ready(&self) -> bool {
        (self.full || self.keys_dirty) && !self.frame_pending
    }

    /// Recreates the painter (and marks a full redraw) if the size changed. Returns false if
    /// there's nothing to draw on.
    fn prepare(&mut self, size: (u32, u32), scale: i32) -> bool {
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
    fn present(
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
    sensor: DockSensor,
    position: Option<DockPosition>,
    posture: Posture,
    /// Yoga posture from the sensors, e.g. `Laptop:Clamshell`; `None` if unavailable.
    mode: Option<String>,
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
            sensor: DockSensor::new(opts.position_file.clone()),
            posture: Posture::new(
                opts.closing_lid_angle,
                opts.hinge_file.clone(),
                opts.mode_file.clone(),
            ),
            mode: None,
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
            touchscreen_warned: false,
            trackpad: None,
            trackpad_failed: false,
            keyboard: None,
            keyboard_failed: false,
        })
    }

    /// Reads the dock position and updates the surfaces if it changed.
    pub fn poll_dock(&mut self) {
        if self
            .touchscreen_retry
            .is_some_and(|at| at <= Instant::now())
        {
            self.grab_touchscreen();
        }
        let mode = self.posture.update().map(str::to_string);
        let mode_changed = mode != self.mode;
        if mode_changed {
            eprintln!("posture: {}", mode.as_deref().unwrap_or("unknown"));
            self.mode = mode;
        }

        let position = self.sensor.read().unwrap_or(DockPosition::Detached);
        let position_changed = self.position != Some(position);
        if position_changed {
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

        if position_changed || mode_changed {
            self.refresh();
        }
        self.update_alert();
    }

    /// Whether covers may be shown: the laptop is in one of `--cover-modes`, or the posture
    /// can't be determined.
    fn laptop_posture(&self) -> bool {
        self.mode
            .as_deref()
            .is_none_or(|mode| self.opts.cover_modes.iter().any(|m| m == mode))
    }

    /// Shows or hides the lid alert, and repeats its sound while it's shown.
    fn update_alert(&mut self) {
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
    fn sync_alert_surfaces(&mut self) {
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

    fn play_alert_sound(&self) {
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

    fn draw_alert(&mut self, index: usize) {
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

    /// Handles a control socket command.
    pub fn handle_request(&mut self, words: &[&str]) -> Result<String, String> {
        let request = ipc::parse(words)?;
        match request {
            Request::Status => {
                return Ok(format!(
                    "dock={} keyboard={} trackpad={}",
                    self.position.map_or("unknown", DockPosition::as_str),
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

    fn wanted_cover(&self) -> Option<(CoverMode, bool)> {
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

    /// Creates, replaces or removes the cover surface. Returns true if one was created.
    fn sync_cover(&mut self) -> bool {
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
            Some("keyboard-dock-cover"),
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
    fn reserve_rest(&mut self, available_height: u32) {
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
    fn attach_placeholder(&mut self, layer: &LayerSurface) {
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

    fn remove_cover(&mut self) {
        if self.cover.take().is_some() {
            self.reset_touches();
        }
    }

    /// Creates and removes floating panels to match what's been requested.
    fn sync_panels(&mut self) {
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

    fn create_panel(&mut self, slot: PanelSlot) {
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
            Some("keyboard-dock-panel"),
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

    fn remove_panels(&mut self) {
        for panel in self.panels.drain(..) {
            self.placements.insert(panel.slot, panel.geometry);
        }
        self.reset_touches();
    }

    fn panel_index(&self, slot: PanelSlot) -> Option<usize> {
        self.panels.iter().position(|panel| panel.slot == slot)
    }

    fn close_panel(&mut self, slot: PanelSlot) {
        match slot {
            PanelSlot::Trackpad => self.trackpad_shown = false,
            PanelSlot::Keyboard(_) => self.keyboard_mode = None,
        }
        self.refresh();
    }

    fn set_panel_geometry(&mut self, slot: PanelSlot, geometry: PanelGeometry) {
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

    fn wants_grab(&self) -> bool {
        let cover = self.cover.as_ref().is_some_and(|cover| match cover.mode {
            CoverMode::Full => cover.keys || self.trackpad.is_some(),
            CoverMode::Strip => cover.keys,
        });
        cover || !self.panels.is_empty()
    }

    fn sync_grab(&mut self) {
        if !self.wants_grab() {
            self.release_touchscreen();
            self.touchscreen_retry = None;
        } else if self.touchscreen.is_none() && self.touchscreen_retry.is_none() {
            self.grab_touchscreen();
        }
    }

    fn grab_touchscreen(&mut self) {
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

    fn release_touchscreen(&mut self) {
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

    fn read_touchscreen(&mut self) {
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
    fn claim(&mut self, id: i32, position: (f64, f64)) -> Option<Target> {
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

    fn claim_panel(&mut self, index: usize, id: i32, position: (f64, f64)) -> Target {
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

    fn claim_docked_pad(&mut self, id: i32, position: (f64, f64)) -> Target {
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

    fn claim_pad(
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

    fn press_key(&mut self, id: i32, area: Rect, variant: Variant, position: (f64, f64)) -> Target {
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

    fn touch_motion(&mut self, id: i32, position: (f64, f64)) {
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

    fn touch_up(&mut self, id: i32, target: Target) {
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

    fn touch_frame(&mut self) {
        if let Some(trackpad) = &mut self.trackpad {
            trackpad.sync();
        }
        if let Some(passthrough) = &mut self.passthrough {
            passthrough.sync();
        }
    }

    /// Forgets every touch we were handling, releasing anything they held down.
    fn reset_touches(&mut self) {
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
    fn surface_origin(&self, surface: &wl_surface::WlSurface) -> Option<(f64, f64)> {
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

    /// Geometry of the docked trackpad, if the cover currently shows one.
    fn docked_pad_layout(&self) -> Option<PadLayout> {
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

    fn invalidate_cover(&mut self) {
        if let Some(cover) = &mut self.cover {
            cover.canvas.full = true;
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

    fn draw_cover(&mut self) {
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

    fn draw_panel(&mut self, index: usize) {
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

/// Positions a panel's surface; anchored top-left, so margins are its coordinates.
fn place(layer: &LayerSurface, geometry: &PanelGeometry) {
    let rect = geometry.rect;
    layer.set_margin(rect.y.round() as i32, 0, 0, rect.x.round() as i32);
    layer.set_size(rect.w.round() as u32, rect.h.round() as u32);
}

fn inset(rect: Rect, by: f64) -> Rect {
    Rect {
        x: rect.x + by,
        y: rect.y + by,
        w: (rect.w - 2.0 * by).max(0.0),
        h: (rect.h - 2.0 * by).max(0.0),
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
        // created when the output comes back.
        if self.cover.as_ref().is_some_and(|c| &c.layer == layer) {
            self.remove_cover();
        } else if let Some(index) = self.panels.iter().position(|p| &p.layer == layer) {
            let panel = self.panels.remove(index);
            self.placements.insert(panel.slot, panel.geometry);
            self.reset_touches();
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

smithay_client_toolkit::delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);
