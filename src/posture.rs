//! Hinge angle and Yoga posture (laptop, tent, book...) from the IIO hinge sensor and the two
//! displays' accelerometers, classified by the `yoga-book-modes` crate.

use std::{fs, path::PathBuf};

use iio_hinge_rs::HingeSensor;
use iio_rotation_rs::{AccelSensor, Orientation, Tilt};

/// Accelerometers in device order, as `yoga-book-modes` uses them: the top display's, then the
/// bottom display's.
const TOP_ACCEL: usize = 0;
const BOTTOM_ACCEL: usize = 1;

pub struct Posture {
    hinge: Option<HingeSensor>,
    accels: Option<(AccelSensor, AccelSensor)>,
    /// Last orientation and tilt of each display; the classifier uses them for hysteresis.
    top: (Orientation, Tilt),
    bottom: (Orientation, Tilt),
    mode: Option<String>,
    /// Hinge angle at or below which the lid counts as closing.
    closing_lid_angle: f64,
    /// Testing overrides: files holding the hinge angle in degrees and the mode name.
    hinge_file: Option<PathBuf>,
    mode_file: Option<PathBuf>,
}

impl Posture {
    pub fn new(
        closing_lid_angle: f64,
        hinge_file: Option<PathBuf>,
        mode_file: Option<PathBuf>,
    ) -> Self {
        let hinge = HingeSensor::detect().into_iter().next();
        let mut accels: Vec<Option<AccelSensor>> =
            AccelSensor::detect().into_iter().map(Some).collect();
        let mut take = |index: usize| accels.get_mut(index).and_then(Option::take);
        let (top, bottom) = (take(TOP_ACCEL), take(BOTTOM_ACCEL));
        Self {
            hinge,
            accels: top.zip(bottom),
            top: (Orientation::Normal, Tilt::Undefined),
            bottom: (Orientation::Normal, Tilt::Undefined),
            mode: None,
            closing_lid_angle,
            hinge_file,
            mode_file,
        }
    }

    /// Hinge angle in degrees: 0 closed, 180 flat, 360 folded back.
    fn hinge_angle(&self) -> Option<f64> {
        if let Some(path) = &self.hinge_file {
            return fs::read_to_string(path).ok()?.trim().parse().ok();
        }
        self.hinge.as_ref()?.compute_degree().ok()
    }

    /// Re-reads the sensors and returns the current mode, e.g. `Laptop:Clamshell`, `Tent` or
    /// `Laptop:ClosingLid`. `None` if the sensors aren't available. An `Unknown` reading keeps
    /// the previous mode, since it shows up briefly while moving between postures.
    pub fn update(&mut self) -> Option<&str> {
        if let Some(path) = &self.mode_file {
            self.mode = fs::read_to_string(path).ok().map(|s| s.trim().to_string());
            return self.mode.as_deref();
        }
        let angle = self.hinge_angle()?;
        let prev = self.mode.as_deref().unwrap_or("");
        let Some((top_sensor, bottom_sensor)) = &self.accels else {
            // Without accelerometers, the hinge alone still tells a closing or closed lid apart;
            // any other posture is unknown.
            let mode = yoga_book_modes::classify_mode_with(
                angle,
                Orientation::Normal,
                Tilt::Undefined,
                Orientation::Normal,
                Tilt::Undefined,
                prev,
                self.closing_lid_angle,
            );
            self.mode =
                matches!(mode.as_str(), "Laptop:ClosingLid" | "Laptop:Closed").then_some(mode);
            return self.mode.as_deref();
        };
        let top = top_sensor.compute(self.top.0, self.top.1).ok()?;
        let bottom = bottom_sensor.compute(self.bottom.0, self.bottom.1).ok()?;
        self.top = top;
        self.bottom = bottom;
        let mode = yoga_book_modes::classify_mode_with(
            angle,
            top.0,
            top.1,
            bottom.0,
            bottom.1,
            prev,
            self.closing_lid_angle,
        );
        if mode != "Unknown" || self.mode.is_none() {
            self.mode = Some(mode);
        }
        self.mode.as_deref()
    }
}
