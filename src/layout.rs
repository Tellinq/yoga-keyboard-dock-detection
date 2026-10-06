//! Geometry of the on-screen trackpads, in display-local logical pixels. Shared by drawing and
//! touch hit-testing so the two always agree.

/// Gap (logical px) between the trackpad elements and the edges of the exposed area.
const MARGIN: f64 = 12.0;
/// Side length (logical px) of the layout toggle button.
const TOGGLE_SIZE: f64 = 48.0;
/// Height (logical px) of the left/right click buttons.
const BUTTON_HEIGHT: f64 = 56.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

pub struct PadLayout {
    /// Switches between the full width and centered trackpad (docked trackpad only).
    pub toggle: Option<Rect>,
    /// Where touches move the pointer and scroll.
    pub pad: Rect,
    /// Left and right click buttons along the bottom of the trackpad.
    pub buttons: Option<(Rect, Rect)>,
}

impl PadLayout {
    /// The trackpad below a docked keyboard, laid out within `area` (the uncovered part of the
    /// display). `centered` is the width of a centered trackpad as a fraction of the area's
    /// width, or `None` for full width.
    pub fn docked(area: Rect, centered: Option<f64>, with_buttons: bool) -> Self {
        let top = area.y + MARGIN;
        let area_height = (area.h - 2.0 * MARGIN).max(0.0);

        let toggle_size = TOGGLE_SIZE.min(area_height);
        let toggle = Rect {
            x: area.x + MARGIN,
            y: top + (area_height - toggle_size) / 2.0,
            w: toggle_size,
            h: toggle_size,
        };

        // The trackpad never overlaps the toggle column.
        let min_left = toggle.x + toggle.w + MARGIN;
        let max_right = area.x + area.w - MARGIN;
        let center = area.x + area.w / 2.0;
        let (left, right) = match centered {
            Some(fraction) => {
                let half = area.w * fraction / 2.0;
                (
                    (center - half).max(min_left),
                    (center + half).min(max_right),
                )
            }
            None => (min_left, max_right),
        };
        let region = Rect {
            x: left,
            y: top,
            w: (right - left).max(0.0),
            h: area_height,
        };
        let (pad, buttons) = split_buttons(region, with_buttons);
        Self {
            toggle: Some(toggle),
            pad,
            buttons,
        }
    }

    /// A trackpad filling `area`, as in a floating panel.
    pub fn floating(area: Rect, with_buttons: bool) -> Self {
        let (pad, buttons) = split_buttons(area, with_buttons);
        Self {
            toggle: None,
            pad,
            buttons,
        }
    }
}

fn split_buttons(region: Rect, with_buttons: bool) -> (Rect, Option<(Rect, Rect)>) {
    if !with_buttons {
        return (region, None);
    }
    let button_height = BUTTON_HEIGHT.min(region.h / 3.0);
    let pad = Rect {
        h: region.h - button_height,
        ..region
    };
    let y = pad.y + pad.h;
    let half = region.w / 2.0;
    let buttons = (
        Rect {
            x: region.x,
            y,
            w: half,
            h: button_height,
        },
        Rect {
            x: region.x + half,
            y,
            w: region.w - half,
            h: button_height,
        },
    );
    (pad, Some(buttons))
}
