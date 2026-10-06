//! The warning shown on the other displays when the lid is closing onto a docked keyboard.

use crate::{
    layout::Rect,
    render::{Fonts, Painter, Rgba},
};

const ICON: Rgba = Rgba(0xc2, 0x4e, 0x00, 0xff);
const TEXT: Rgba = Rgba(0x12, 0x12, 0x14, 0xff);
const CARD_WIDTH: f64 = 560.0;
const CARD_HEIGHT: f64 = 230.0;

/// Draws the whole-screen alert: `background` over everything (blurred by the compositor), with
/// a centered `card` holding the message.
pub fn draw(
    painter: &mut Painter,
    fonts: Option<&Fonts>,
    size: (u32, u32),
    background: Rgba,
    card: Rgba,
) {
    painter.fill(background);
    let (width, height) = (size.0 as f64, size.1 as f64);
    let card_width = CARD_WIDTH.min(width - 48.0);
    let card_rect = Rect {
        x: (width - card_width) / 2.0,
        y: (height - CARD_HEIGHT) / 2.0,
        w: card_width,
        h: CARD_HEIGHT,
    };
    painter.round_rect(card_rect, 22.0, card);

    let Some(fonts) = fonts else { return };
    let line = |y: f64, h: f64| Rect {
        y: card_rect.y + y,
        h,
        ..card_rect
    };
    painter.text(fonts, "⚠", line(22.0, 70.0), 56.0, ICON);
    painter.text(
        fonts,
        "Keyboard still attached",
        line(100.0, 48.0),
        30.0,
        TEXT,
    );
    painter.text(
        fonts,
        "Remove it before closing the lid",
        line(150.0, 40.0),
        19.0,
        TEXT,
    );
}
