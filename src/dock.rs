//! Reads the keyboard dock position exposed by the `lenovo-yb9-kbdock` driver.
//!
//! The driver publishes `keyboard_position` in sysfs: `0` = detached, `1` = docked on the
//! top half of the lower display, `2` = docked on the bottom half. Its input device only
//! reports `SW_TABLET_MODE`, which doesn't change when the keyboard slides between the two
//! docked positions, and the attribute isn't `sysfs_notify`-ed, so we poll it.

use std::{
    fs,
    path::{Path, PathBuf},
};

const DRIVER_DIR: &str = "/sys/bus/wmi/drivers/lenovo-yb9-kbdock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockPosition {
    Detached,
    Top,
    Bottom,
}

impl DockPosition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detached => "detached",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "0" => Some(Self::Detached),
            "1" => Some(Self::Top),
            "2" => Some(Self::Bottom),
            _ => None,
        }
    }
}

pub struct DockSensor {
    /// Fixed path given on the command line (useful for testing without the hardware).
    fixed: Option<PathBuf>,
    /// Cached path to the driver's attribute; re-discovered if the module is reloaded.
    found: Option<PathBuf>,
}

impl DockSensor {
    pub fn new(fixed: Option<PathBuf>) -> Self {
        Self { fixed, found: None }
    }

    /// Returns `None` if the attribute is missing, unreadable or holds an unknown value.
    pub fn read(&mut self) -> Option<DockPosition> {
        if let Some(path) = &self.fixed {
            return read_attr(path);
        }
        if self.found.is_none() {
            self.found = find_attr();
        }
        let position = read_attr(self.found.as_ref()?);
        if position.is_none() {
            self.found = None;
        }
        position
    }
}

fn read_attr(path: &Path) -> Option<DockPosition> {
    DockPosition::parse(&fs::read_to_string(path).ok()?)
}

fn find_attr() -> Option<PathBuf> {
    fs::read_dir(DRIVER_DIR)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("keyboard_position"))
        .find(|path| path.is_file())
}
