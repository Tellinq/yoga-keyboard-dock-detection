//! Yoga posture (laptop, tent, book...) from `yoga-book-modes`, with files that can stand in
//! for the sensors when testing.

use std::{fs, path::PathBuf, time::Duration};

use yoga_book_modes::PostureTracker;

/// Accelerometers in device order, as `yoga-book-modes` uses them: the top display's, then the
/// bottom display's.
const TOP_ACCEL: usize = 0;
const BOTTOM_ACCEL: usize = 1;
/// How long `Unknown` readings keep the previous posture: long enough to ride out moving
/// between postures, short enough that a posture the sensors can't place doesn't stick.
const UNKNOWN_GRACE: Duration = Duration::from_secs(3);

pub struct Posture {
    tracker: PostureTracker,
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
        Self {
            tracker: PostureTracker::new(TOP_ACCEL, BOTTOM_ACCEL)
                .closing_lid_angle(closing_lid_angle)
                .keep_unknown_for(UNKNOWN_GRACE),
            hinge_file,
            mode_file,
        }
    }

    /// Re-reads the sensors and returns the current mode, e.g. `Laptop:Clamshell`, `Tent` or
    /// `Laptop:ClosingLid`. `None` if the sensors aren't available or can't place the posture.
    /// `Unknown` readings show up briefly while moving between postures, so they keep the
    /// previous mode for [`UNKNOWN_GRACE`].
    pub fn update(&mut self) -> Option<String> {
        self.read().filter(|mode| mode != "Unknown")
    }

    fn read(&mut self) -> Option<String> {
        if let Some(path) = &self.mode_file {
            return fs::read_to_string(path).ok().map(|s| s.trim().to_string());
        }
        let mode = match &self.hinge_file {
            Some(path) => {
                let angle = fs::read_to_string(path).ok()?.trim().parse().ok()?;
                self.tracker.update_with_hinge(angle)
            }
            None => self.tracker.update(),
        };
        mode.map(str::to_string)
    }
}
