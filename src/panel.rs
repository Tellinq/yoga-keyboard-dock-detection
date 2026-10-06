//! Floating panels (trackpad, keyboard) on the lower display: geometry, chrome (grab bar,
//! close button, resize grip) and drawing. Each panel is its own overlay layer surface,
//! positioned with margins, so moving one doesn't require redrawing it.

use crate::{
    keyboard::{self, KeyStyle, KeyVisual, Variant, VirtualKeyboard},
    layout::{PadLayout, Rect},
    render::{Fonts, Painter, Rgba},
    trackpad::{PadButton, Trackpad},
};

/// Height (logical px) of the grab bar along the top.
pub const BAR: f64 = 28.0;
/// Inset of the content from the panel's edges.
const PADDING: f64 = 8.0;
/// Size of the close button's and resize grip's touch areas.
const HANDLE: f64 = 32.0;
const RADIUS: f64 = 14.0;

/// Black, at `--panel-opacity`; the compositor blurs what's behind it.
const BACKGROUND: Rgba = Rgba(0, 0, 0, 0xff);
/// Grab bar pill, close button and resize grip.
const CHROME: Rgba = Rgba(0xff, 0xff, 0xff, 0x99);

const MIN_TRACKPAD: (f64, f64) = (200.0, 150.0);
const MIN_KEYBOARD_WIDTH: f64 = 360.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelKind {
    Trackpad,
    Keyboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelPart {
    Bar,
    Close,
    Resize,
    Content,
}

/// Where a panel is, in display-local logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelGeometry {
    pub kind: PanelKind,
    pub rect: Rect,
}

impl PanelGeometry {
    /// Default placement for a panel on a display of `screen` size. `width_fraction` sets a
    /// keyboard's width.
    pub fn initial(kind: PanelKind, screen: (f64, f64), width_fraction: f64) -> Self {
        let (w, h) = match kind {
            PanelKind::Trackpad => (screen.0 * 0.35, screen.1 * 0.4),
            PanelKind::Keyboard => {
                let w = screen.0 * width_fraction;
                (w, keyboard_height(w))
            }
        };
        let (x, y) = match kind {
            PanelKind::Trackpad => (screen.0 - w - 24.0, screen.1 - h - 24.0),
            PanelKind::Keyboard => ((screen.0 - w) / 2.0, screen.1 - h - 16.0),
        };
        Self {
            kind,
            rect: Rect { x, y, w, h },
        }
        .clamped(screen)
    }

    pub fn part_at(&self, position: (f64, f64)) -> Option<PanelPart> {
        if !self.rect.contains(position) {
            return None;
        }
        Some(if self.close().contains(position) {
            PanelPart::Close
        } else if self.grip().contains(position) {
            PanelPart::Resize
        } else if position.1 < self.rect.y + BAR {
            PanelPart::Bar
        } else {
            PanelPart::Content
        })
    }

    pub fn content(&self) -> Rect {
        Rect {
            x: self.rect.x + PADDING,
            y: self.rect.y + BAR,
            w: self.rect.w - 2.0 * PADDING,
            h: self.rect.h - BAR - PADDING,
        }
    }

    pub fn pad_layout(&self, with_buttons: bool) -> PadLayout {
        PadLayout::floating(self.content(), with_buttons)
    }

    fn close(&self) -> Rect {
        Rect {
            x: self.rect.x + self.rect.w - HANDLE,
            y: self.rect.y,
            w: HANDLE,
            h: BAR,
        }
    }

    /// The left end of the grab bar; acts as the panel's top-left corner.
    fn grip(&self) -> Rect {
        Rect {
            x: self.rect.x,
            y: self.rect.y,
            w: HANDLE,
            h: BAR,
        }
    }

    pub fn moved_to(self, origin: (f64, f64), screen: (f64, f64)) -> Self {
        Self {
            rect: Rect {
                x: origin.0,
                y: origin.1,
                ..self.rect
            },
            ..self
        }
        .clamped(screen)
    }

    /// Resizes by dragging the top-left corner by `delta`, keeping the bottom-right corner in
    /// place; keyboards keep their aspect ratio.
    pub fn resized(self, delta: (f64, f64), screen: (f64, f64)) -> Self {
        let right = self.rect.x + self.rect.w;
        let bottom = self.rect.y + self.rect.h;
        let (w, h) = match self.kind {
            PanelKind::Trackpad => (
                (self.rect.w - delta.0).max(MIN_TRACKPAD.0),
                (self.rect.h - delta.1).max(MIN_TRACKPAD.1),
            ),
            PanelKind::Keyboard => {
                // Follow whichever direction the finger moved further.
                let by_width = self.rect.w - delta.0;
                let by_height = width_for_height(self.rect.h - delta.1);
                let w = if delta.0.abs() >= delta.1.abs() {
                    by_width
                } else {
                    by_height
                };
                let w = w.max(MIN_KEYBOARD_WIDTH).min(right).min(screen.0);
                (w, keyboard_height(w))
            }
        };
        let (w, h) = (w.min(right), h.min(bottom));
        Self {
            rect: Rect {
                x: right - w,
                y: bottom - h,
                w,
                h,
            },
            ..self
        }
    }

    fn clamped(self, screen: (f64, f64)) -> Self {
        let w = self.rect.w.min(screen.0);
        let h = self.rect.h.min(screen.1);
        Self {
            rect: Rect {
                x: self.rect.x.clamp(0.0, screen.0 - w),
                y: self.rect.y.clamp(0.0, screen.1 - h),
                w,
                h,
            },
            ..self
        }
    }

    /// Draws the panel into a canvas the panel's size.
    pub fn draw(
        &self,
        painter: &mut Painter,
        fonts: Option<&Fonts>,
        style: &KeyStyle,
        trackpad: Option<&Trackpad>,
        with_buttons: bool,
        keyboard: Option<&VirtualKeyboard>,
    ) -> Vec<KeyVisual> {
        // Draw in panel-local coordinates.
        let local = |r: Rect| Rect {
            x: r.x - self.rect.x,
            y: r.y - self.rect.y,
            ..r
        };
        painter.fill_rounded(RADIUS, style.background);

        let pill_width = 44.0_f64.min(self.rect.w / 3.0);
        painter.round_rect(
            Rect {
                x: (self.rect.w - pill_width) / 2.0,
                y: BAR / 2.0 - 2.5,
                w: pill_width,
                h: 5.0,
            },
            2.5,
            CHROME,
        );
        if let Some(fonts) = fonts {
            painter.text(fonts, "✕", local(self.close()), 14.0, CHROME);
        }

        let keys = match self.kind {
            PanelKind::Keyboard => keyboard::draw(
                painter,
                fonts,
                local(self.content()),
                Variant::Compact,
                keyboard,
                style,
            ),
            PanelKind::Trackpad => {
                let layout = self.pad_layout(with_buttons);
                painter.round_rect(local(layout.pad), 10.0, style.key);
                if let Some((left, right)) = layout.buttons {
                    for (rect, button) in [(left, PadButton::Left), (right, PadButton::Right)] {
                        let held = trackpad.is_some_and(|t| t.is_held(button));
                        let color = if held { style.pressed } else { style.key };
                        let inset = Rect {
                            x: rect.x + 2.0,
                            y: rect.y + 4.0,
                            w: rect.w - 4.0,
                            h: rect.h - 4.0,
                        };
                        painter.round_rect(local(inset), 8.0, color);
                    }
                }
                Vec::new()
            }
        };

        // Resize grip: three dots along a diagonal, like a corner handle.
        let grip = local(self.grip());
        for i in 0..3 {
            let offset = i as f64 * 5.0;
            painter.round_rect(
                Rect {
                    x: grip.x + 10.0 + offset,
                    y: grip.y + 7.0 + offset,
                    w: 3.0,
                    h: 3.0,
                },
                1.5,
                CHROME,
            );
        }
        keys
    }

    /// Repaints keyboard keys whose look changed since `drawn`; returns the areas repainted,
    /// in panel-local coordinates.
    pub fn update_keys(
        &self,
        painter: &mut Painter,
        fonts: Option<&Fonts>,
        style: &KeyStyle,
        keyboard: Option<&VirtualKeyboard>,
        drawn: &mut [KeyVisual],
    ) -> Vec<Rect> {
        let content = self.content();
        let local = Rect {
            x: content.x - self.rect.x,
            y: content.y - self.rect.y,
            ..content
        };
        keyboard::update(
            painter,
            fonts,
            local,
            Variant::Compact,
            keyboard,
            style,
            drawn,
        )
    }
}

impl PanelGeometry {
    /// The panel's rounded shape as rectangles in panel-local logical pixels, for the
    /// compositor's blur region. Corners are traced in 1px rows.
    pub fn blur_rects(&self) -> Vec<(i32, i32, i32, i32)> {
        let (w, h) = (self.rect.w.round() as i32, self.rect.h.round() as i32);
        let r = (RADIUS.round() as i32).min(w / 2).min(h / 2);
        let mut rects = vec![(0, r, w, h - 2 * r)];
        for row in 0..r {
            // Distance from the circle's center to this row's middle.
            let dy = r as f64 - row as f64 - 0.5;
            let inset = (r as f64 - (r as f64 * r as f64 - dy * dy).sqrt()).round() as i32;
            rects.push((inset, row, w - 2 * inset, 1));
            rects.push((inset, h - 1 - row, w - 2 * inset, 1));
        }
        rects
    }
}

pub fn background(opacity: f64) -> Rgba {
    BACKGROUND.with_alpha((opacity.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn keyboard_height(width: f64) -> f64 {
    BAR + PADDING + Variant::Compact.natural_height(width - 2.0 * PADDING)
}

fn width_for_height(height: f64) -> f64 {
    let natural = Variant::Compact.natural_height(1.0);
    (height - BAR - PADDING) / natural + 2.0 * PADDING
}
