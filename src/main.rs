mod alert;
mod app;
mod ipc;
mod keyboard;
mod layout;
mod mt;
mod panel;
mod posture;
mod render;
mod sensors;
mod touchscreen;
mod trackpad;

use std::{io, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use smithay_client_toolkit::reexports::{
    calloop::{
        EventLoop, Interest, Mode, PostAction, channel,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    calloop_wayland_source::WaylandSource,
    client::{Connection, globals::registry_queue_init},
};

use yoga_book_modes::dock::DockSensor;

use crate::app::App;

/// Blacks out the Yoga Book 9's lower display under its docked keyboard on niri or KDE Plasma
/// (see plasma/install.sh).
///
/// Keyboard on the bottom half: a black strip reserves that half, so the compositor fits windows
/// into the rest. Keyboard on the top half: the whole display is covered and the area below the
/// keyboard becomes a virtual trackpad. Keyboard detached: nothing is shown, unless an
/// on-screen trackpad or keyboard is requested with `msg`.
#[derive(Parser, Debug)]
#[command(version)]
pub struct Options {
    #[command(subcommand)]
    command: Option<Cmd>,

    /// Connector name of the lower display.
    #[arg(long, default_value = "eDP-2")]
    output: String,

    /// Fraction of the lower display's height the keyboard covers when docked on the bottom
    /// half.
    #[arg(long, default_value_t = 0.57)]
    bottom_fraction: f64,

    /// Fraction of the lower display's height the keyboard covers when docked on the top half.
    #[arg(long, default_value_t = 0.6)]
    top_fraction: f64,

    /// How often to check the dock position, in milliseconds, besides when the driver signals a
    /// change.
    #[arg(long, default_value_t = 250)]
    poll_ms: u64,

    /// How often to read the hinge and accelerometers for the posture, in milliseconds.
    #[arg(long, default_value_t = 500)]
    posture_poll_ms: u64,

    /// Don't turn the uncovered area into a trackpad when the keyboard is on the top half.
    #[arg(long)]
    no_trackpad: bool,

    /// Show left and right click buttons along the bottom of the trackpad.
    #[arg(long, default_value_t = true)]
    trackpad_buttons: bool,

    /// Trackpad layout at startup; the button left of the trackpad switches it.
    #[arg(long, value_enum, default_value_t = TrackpadLayout::Centered)]
    trackpad_layout: TrackpadLayout,

    /// Width of the centered trackpad as a fraction of the display width.
    #[arg(long, default_value_t = 0.4)]
    centered_width: f64,

    /// Stop tracking a finger while it's outside the trackpad, instead of following it until
    /// it's lifted.
    #[arg(long)]
    ignore_out_of_bounds: bool,

    /// Opacity of floating panels' black backgrounds, from 0 to 1. Compositors supporting
    /// ext-background-effect-v1 blur what's behind them.
    #[arg(long, default_value_t = 0.75)]
    panel_opacity: f64,

    /// Opacity of the white keys, trackpad and buttons on floating panels, from 0 to 1.
    #[arg(long, default_value_t = 0.5)]
    key_opacity: f64,

    /// Width of the normal floating keyboard as a fraction of the display width.
    #[arg(long, default_value_t = 0.75)]
    keyboard_width: f64,

    /// Width of the small (one-handed) floating keyboard as a fraction of the display width.
    #[arg(long, default_value_t = 0.4)]
    small_keyboard_width: f64,

    /// Input device name of the lower display's touchscreen, grabbed while anything
    /// interactive is shown so touches don't move niri's focus to that display.
    #[arg(
        long,
        default_value = "INGENIC Gadget Serial and keyboard Touchscreen Bottom"
    )]
    touchscreen: String,

    /// Yoga postures (as named by yoga-book-modes) in which covers and full-screen keyboards are
    /// shown. Floating panels show in any posture.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "Laptop,Laptop:Clamshell,Laptop:Propped,Laptop:ClosingLid"
    )]
    cover_modes: Vec<String>,

    /// Hinge angle (degrees; 0 is closed) at or below which the posture is
    /// `Laptop:ClosingLid`. A docked keyboard then triggers the lid alert on the other displays.
    #[arg(long, default_value_t = 75.0)]
    closing_lid_angle: f64,

    /// Sound played (with pw-play or paplay) when the lid alert shows.
    #[arg(
        long,
        value_name = "PATH",
        default_value = "/usr/share/sounds/freedesktop/stereo/dialog-warning.oga"
    )]
    alert_sound: Option<PathBuf>,

    /// Don't play a sound with the lid alert.
    #[arg(long)]
    no_alert_sound: bool,

    /// Repeat the lid alert's sound this often (seconds) while it's shown; 0 plays it once.
    #[arg(long, default_value_t = 3)]
    alert_repeat_secs: u64,

    /// Shell command run whenever the position changes; $KBDOCK_POSITION is set to
    /// detached, top or bottom.
    #[arg(long, value_name = "COMMAND")]
    on_change: Option<String>,

    /// Read the position (0/1/2) from this file instead of the driver's sysfs attribute.
    #[arg(long, value_name = "PATH")]
    position_file: Option<PathBuf>,

    /// Read the hinge angle (degrees) from this file instead of the sensor (for testing).
    #[arg(long, value_name = "PATH", hide = true)]
    hinge_file: Option<PathBuf>,

    /// Read the posture name from this file instead of the sensors (for testing).
    #[arg(long, value_name = "PATH", hide = true)]
    mode_file: Option<PathBuf>,

    /// Print the current position and exit.
    #[arg(long)]
    status: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Send a command to the running instance, e.g. `msg keyboard toggle normal`.
    ///
    /// Commands: trackpad show|hide|toggle; keyboard show|hide|toggle
    /// [small|normal|full-top|full-bottom]; status.
    Msg {
        #[arg(required = true, num_args = 1..)]
        words: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TrackpadLayout {
    Full,
    Centered,
}

fn main() -> anyhow::Result<ExitCode> {
    let opts = Options::parse();
    if let Some(Cmd::Msg { words }) = &opts.command {
        let reply = ipc::send(words)?;
        println!("{reply}");
        return Ok(if reply.starts_with("error") {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    for (name, value) in [
        ("--bottom-fraction", opts.bottom_fraction),
        ("--top-fraction", opts.top_fraction),
        ("--centered-width", opts.centered_width),
        ("--keyboard-width", opts.keyboard_width),
        ("--small-keyboard-width", opts.small_keyboard_width),
    ] {
        if !(value > 0.0 && value <= 1.0) {
            bail!("{name} must be between 0 and 1");
        }
    }
    for (name, value) in [
        ("--panel-opacity", opts.panel_opacity),
        ("--key-opacity", opts.key_opacity),
    ] {
        if !(0.0..=1.0).contains(&value) {
            bail!("{name} must be between 0 and 1");
        }
    }

    if opts.status {
        let position = DockSensor::new(opts.position_file.clone())
            .read()
            .context("keyboard_position unavailable (is lenovo-yb9-kbdock loaded?)")?;
        println!("{}", position.as_str());
        return Ok(ExitCode::SUCCESS);
    }
    let listener = ipc::listen().context("failed to open the control socket")?;

    let conn = Connection::connect_to_env().context("failed to connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let mut event_loop = EventLoop::<App>::try_new()?;
    let poll_interval = Duration::from_millis(opts.poll_ms.max(10));
    // Readings queue up in the channel until the event loop runs.
    let (sensor_events, sensor_channel) = channel::channel();
    sensors::spawn(&opts, sensor_events).context("failed to start sensor threads")?;
    let mut app = App::new(&globals, &qh, event_loop.handle(), opts)?;
    // Receive the outputs and their names before the first dock check looks for one.
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;
    WaylandSource::new(conn, queue)
        .insert(event_loop.handle())
        .map_err(|err| anyhow!("failed to add Wayland source: {}", err.error))?;
    event_loop
        .handle()
        .insert_source(Timer::immediate(), move |_, _, app| {
            app.tick();
            TimeoutAction::ToDuration(poll_interval)
        })
        .map_err(|err| anyhow!("failed to add housekeeping timer: {}", err.error))?;
    event_loop
        .handle()
        .insert_source(sensor_channel, |event, _, app| {
            if let channel::Event::Msg(event) = event {
                app.on_sensor(event);
            }
        })
        .map_err(|err| anyhow!("failed to add sensor channel: {}", err.error))?;
    event_loop
        .handle()
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, app| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => ipc::serve(stream, |words| app.handle_request(words)),
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            eprintln!("control socket: {err}");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| anyhow!("failed to add control socket: {}", err.error))?;

    loop {
        event_loop.dispatch(None, &mut app)?;
    }
}
