//! Sensor polling on background threads.
//!
//! Reading the HID sensor hub (hinge, accelerometers) through sysfs is synchronous: each value
//! takes several to tens of milliseconds, and after a resume a read can block for seconds until
//! the hub responds or the kernel gives up. Done on the main loop, that stalled touch handling and
//! drawing (the virtual trackpad paused every few seconds) and could freeze the app outright.
//!
//! The dock position is a quick WMI query and gets its own thread, so docking stays responsive
//! even while the motion sensors are stuck.

use std::{
    io, thread,
    time::{Duration, Instant},
};

use smithay_client_toolkit::reexports::calloop::channel::Sender;
use yoga_book_modes::dock::{DockPosition, DockSensor};

use crate::{Options, posture::Posture};

/// After this many failed (or unplaceable) posture readings in a row, the sensors are looked up
/// again: resuming can re-create the IIO devices under different numbers, leaving the old paths
/// dead. Starting over also drops any stale orientation the readings carried.
const REDETECT_AFTER_FAILURES: u32 = 10;

pub enum SensorEvent {
    Position(DockPosition),
    /// The posture after a reading, `None` if unknown. Sent after every reading, so a long
    /// silence means the sensors are stuck.
    Posture(Option<String>),
}

pub fn spawn(opts: &Options, events: Sender<SensorEvent>) -> io::Result<()> {
    let dock_interval = Duration::from_millis(opts.poll_ms.max(10));
    let position_file = opts.position_file.clone();
    let dock_events = events.clone();
    thread::Builder::new()
        .name("dock sensor".into())
        .spawn(move || {
            let mut sensor = DockSensor::new(position_file);
            let mut last = None;
            loop {
                let position = sensor.read().unwrap_or(DockPosition::Detached);
                if last != Some(position) {
                    last = Some(position);
                    if dock_events.send(SensorEvent::Position(position)).is_err() {
                        return;
                    }
                }
                thread::sleep(dock_interval);
            }
        })?;

    let posture_interval = Duration::from_millis(opts.posture_poll_ms.max(10));
    let closing_lid_angle = opts.closing_lid_angle;
    let (hinge_file, mode_file) = (opts.hinge_file.clone(), opts.mode_file.clone());
    thread::Builder::new()
        .name("posture sensors".into())
        .spawn(move || {
            let detect = || Posture::new(closing_lid_angle, hinge_file.clone(), mode_file.clone());
            let mut posture = detect();
            let mut failures = 0;
            loop {
                let started = Instant::now();
                let mode = posture.update();
                if mode.is_some() {
                    failures = 0;
                } else {
                    failures += 1;
                    if failures >= REDETECT_AFTER_FAILURES {
                        failures = 0;
                        posture = detect();
                    }
                }
                if events.send(SensorEvent::Posture(mode)).is_err() {
                    return;
                }
                // Slow reads count towards the interval.
                thread::sleep(posture_interval.saturating_sub(started.elapsed()));
            }
        })?;
    Ok(())
}
