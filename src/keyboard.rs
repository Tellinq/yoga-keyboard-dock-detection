//! On-screen keyboard: US layout definitions, key geometry, drawing, and a virtual keyboard
//! device that types through uinput, so niri's own keyboard layout and key repeat apply.
//!
//! Modifiers work like on phone keyboards: tap one to latch it for the next key (tap again to
//! release it), or hold it while tapping other keys to chord.

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
};

use evdev::{AttributeSet, BusType, InputId, KeyCode, KeyEvent, uinput::VirtualDevice};

use crate::{
    layout::Rect,
    render::{Fonts, Painter, Rgba},
};

/// Every row is this many key widths wide.
const ROW_UNITS: f64 = 15.0;
/// Key height relative to a 1u key's width, used to size floating keyboards.
pub const KEY_ASPECT: f64 = 0.85;

const ACCENT: Rgba = Rgba(0x2f, 0x6f, 0xd6, 0xff);
const LIGHT_LABEL: Rgba = Rgba(0xe8, 0xe8, 0xea, 0xff);
const DARK_LABEL: Rgba = Rgba(0x12, 0x12, 0x14, 0xff);

/// Colors of keys (and the on-screen trackpad, which matches them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStyle {
    /// What's behind the keys; a key is cleared to this before it's repainted.
    pub background: Rgba,
    pub key: Rgba,
    pub pressed: Rgba,
    /// Latched modifiers and Caps Lock.
    active: Rgba,
    label: Rgba,
    active_label: Rgba,
}

impl KeyStyle {
    /// Opaque dark keys on black, for the covers; easy on an OLED panel.
    pub const SOLID: Self = Self {
        background: Rgba(0, 0, 0, 0xff),
        key: Rgba(0x2c, 0x2c, 0x2e, 0xff),
        pressed: Rgba(0x55, 0x55, 0x5a, 0xff),
        active: ACCENT,
        label: LIGHT_LABEL,
        active_label: LIGHT_LABEL,
    };

    /// Translucent white keys for floating panels over a blurred background. Labels are dark:
    /// white ones would barely stand out against white keys.
    pub fn glass(opacity: f64, background: Rgba) -> Self {
        let alpha = |opacity: f64| (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        Self {
            background,
            key: Rgba(0xff, 0xff, 0xff, alpha(opacity)),
            pressed: Rgba(0xff, 0xff, 0xff, alpha(opacity + (1.0 - opacity) / 2.0)),
            active: ACCENT,
            label: DARK_LABEL,
            active_label: LIGHT_LABEL,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Key {
    label: &'static str,
    shifted: Option<&'static str>,
    pub code: KeyCode,
    width: f64,
}

const fn key(label: &'static str, code: KeyCode) -> Key {
    Key {
        label,
        shifted: None,
        code,
        width: 1.0,
    }
}

const fn shift(label: &'static str, shifted: &'static str, code: KeyCode) -> Key {
    Key {
        label,
        shifted: Some(shifted),
        code,
        width: 1.0,
    }
}

const fn wide(label: &'static str, code: KeyCode, width: f64) -> Key {
    Key {
        label,
        shifted: None,
        code,
        width,
    }
}

use KeyCode as K;

const FUNCTION_ROW: &[Key] = &[
    key("Esc", K::KEY_ESC),
    key("F1", K::KEY_F1),
    key("F2", K::KEY_F2),
    key("F3", K::KEY_F3),
    key("F4", K::KEY_F4),
    key("F5", K::KEY_F5),
    key("F6", K::KEY_F6),
    key("F7", K::KEY_F7),
    key("F8", K::KEY_F8),
    key("F9", K::KEY_F9),
    key("F10", K::KEY_F10),
    key("F11", K::KEY_F11),
    key("F12", K::KEY_F12),
    wide("Del", K::KEY_DELETE, 2.0),
];

const MAIN_ROWS: [&[Key]; 5] = [
    &[
        shift("`", "~", K::KEY_GRAVE),
        shift("1", "!", K::KEY_1),
        shift("2", "@", K::KEY_2),
        shift("3", "#", K::KEY_3),
        shift("4", "$", K::KEY_4),
        shift("5", "%", K::KEY_5),
        shift("6", "^", K::KEY_6),
        shift("7", "&", K::KEY_7),
        shift("8", "*", K::KEY_8),
        shift("9", "(", K::KEY_9),
        shift("0", ")", K::KEY_0),
        shift("-", "_", K::KEY_MINUS),
        shift("=", "+", K::KEY_EQUAL),
        wide("⌫", K::KEY_BACKSPACE, 2.0),
    ],
    &[
        wide("Tab", K::KEY_TAB, 1.5),
        key("q", K::KEY_Q),
        key("w", K::KEY_W),
        key("e", K::KEY_E),
        key("r", K::KEY_R),
        key("t", K::KEY_T),
        key("y", K::KEY_Y),
        key("u", K::KEY_U),
        key("i", K::KEY_I),
        key("o", K::KEY_O),
        key("p", K::KEY_P),
        shift("[", "{", K::KEY_LEFTBRACE),
        shift("]", "}", K::KEY_RIGHTBRACE),
        Key {
            label: "\\",
            shifted: Some("|"),
            code: K::KEY_BACKSLASH,
            width: 1.5,
        },
    ],
    &[
        wide("Caps", K::KEY_CAPSLOCK, 1.75),
        key("a", K::KEY_A),
        key("s", K::KEY_S),
        key("d", K::KEY_D),
        key("f", K::KEY_F),
        key("g", K::KEY_G),
        key("h", K::KEY_H),
        key("j", K::KEY_J),
        key("k", K::KEY_K),
        key("l", K::KEY_L),
        shift(";", ":", K::KEY_SEMICOLON),
        shift("'", "\"", K::KEY_APOSTROPHE),
        wide("↵", K::KEY_ENTER, 2.25),
    ],
    &[
        wide("⇧", K::KEY_LEFTSHIFT, 2.25),
        key("z", K::KEY_Z),
        key("x", K::KEY_X),
        key("c", K::KEY_C),
        key("v", K::KEY_V),
        key("b", K::KEY_B),
        key("n", K::KEY_N),
        key("m", K::KEY_M),
        shift(",", "<", K::KEY_COMMA),
        shift(".", ">", K::KEY_DOT),
        shift("/", "?", K::KEY_SLASH),
        wide("⇧", K::KEY_RIGHTSHIFT, 1.75),
        key("↑", K::KEY_UP),
    ],
    &[
        key("Esc", K::KEY_ESC),
        wide("Ctrl", K::KEY_LEFTCTRL, 1.25),
        wide("Super", K::KEY_LEFTMETA, 1.25),
        wide("Alt", K::KEY_LEFTALT, 1.25),
        wide("", K::KEY_SPACE, 5.25),
        key("Alt", K::KEY_RIGHTALT),
        key("Ctrl", K::KEY_RIGHTCTRL),
        key("←", K::KEY_LEFT),
        key("↓", K::KEY_DOWN),
        key("→", K::KEY_RIGHT),
    ],
];

fn is_modifier(code: KeyCode) -> bool {
    matches!(
        code,
        K::KEY_LEFTSHIFT
            | K::KEY_RIGHTSHIFT
            | K::KEY_LEFTCTRL
            | K::KEY_RIGHTCTRL
            | K::KEY_LEFTALT
            | K::KEY_RIGHTALT
            | K::KEY_LEFTMETA
    )
}

/// Which keys are shown: compact for floating keyboards, with a function row when full screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Compact,
    Full,
}

impl Variant {
    pub fn rows(self) -> Vec<&'static [Key]> {
        match self {
            Self::Compact => MAIN_ROWS.to_vec(),
            Self::Full => std::iter::once(FUNCTION_ROW).chain(MAIN_ROWS).collect(),
        }
    }

    /// Height of keys laid out across `width`, at their natural aspect ratio.
    pub fn natural_height(self, width: f64) -> f64 {
        self.rows().len() as f64 * width / ROW_UNITS * KEY_ASPECT
    }
}

pub struct KeyCell {
    /// Hit area; cells tile the keyboard without gaps.
    pub cell: Rect,
    /// Drawn key cap.
    pub cap: Rect,
    pub key: Key,
}

/// Lays the keys of `variant` out over `area`.
pub fn layout(area: Rect, variant: Variant) -> Vec<KeyCell> {
    let rows = variant.rows();
    let unit = area.w / ROW_UNITS;
    let row_height = area.h / rows.len() as f64;
    let gap = (unit.min(row_height) * 0.08).max(1.0);
    let mut cells = Vec::new();
    for (row, keys) in rows.iter().enumerate() {
        let y = area.y + row as f64 * row_height;
        let mut x = area.x;
        for key in keys.iter() {
            let cell = Rect {
                x,
                y,
                w: key.width * unit,
                h: row_height,
            };
            let cap = Rect {
                x: cell.x + gap / 2.0,
                y: cell.y + gap / 2.0,
                w: cell.w - gap,
                h: cell.h - gap,
            };
            cells.push(KeyCell {
                cell,
                cap,
                key: *key,
            });
            x += cell.w;
        }
    }
    cells
}

pub fn key_at(area: Rect, variant: Variant, position: (f64, f64)) -> Option<Key> {
    layout(area, variant)
        .into_iter()
        .find(|cell| cell.cell.contains(position))
        .map(|cell| cell.key)
}

/// How a key looks; keys are repainted only when this changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyVisual {
    color: Rgba,
    label_color: Rgba,
    label: &'static str,
    uppercase: bool,
}

fn visual(key: &Key, keyboard: Option<&VirtualKeyboard>, style: &KeyStyle) -> KeyVisual {
    let (color, label_color) = match keyboard {
        Some(k) if k.is_latched(key.code) || (key.code == K::KEY_CAPSLOCK && k.caps) => {
            (style.active, style.active_label)
        }
        Some(k) if k.is_down(key.code) => (style.pressed, style.label),
        _ => (style.key, style.label),
    };
    let shifted = keyboard.is_some_and(VirtualKeyboard::shift_active);
    let caps = keyboard.is_some_and(|k| k.caps);
    let letter = key.label.len() == 1 && key.label.chars().all(|c| c.is_ascii_alphabetic());
    let (label, uppercase) = match key.shifted {
        Some(shifted_label) if shifted => (shifted_label, false),
        _ => (key.label, letter && shifted != caps),
    };
    KeyVisual {
        color,
        label_color,
        label,
        uppercase,
    }
}

fn draw_key(painter: &mut Painter, fonts: Option<&Fonts>, cap: Rect, visual: &KeyVisual) {
    painter.round_rect(cap, (cap.h * 0.15).min(8.0), visual.color);
    let Some(fonts) = fonts else { return };
    let size = if visual.label.chars().count() > 1 {
        cap.h * 0.3
    } else {
        cap.h * 0.42
    };
    let size = size.min(cap.w * 0.5);
    if visual.uppercase {
        painter.text(
            fonts,
            &visual.label.to_ascii_uppercase(),
            cap,
            size,
            visual.label_color,
        );
    } else {
        painter.text(fonts, visual.label, cap, size, visual.label_color);
    }
}

/// Draws every key; returns how each was drawn, for [`update`].
pub fn draw(
    painter: &mut Painter,
    fonts: Option<&Fonts>,
    area: Rect,
    variant: Variant,
    keyboard: Option<&VirtualKeyboard>,
    style: &KeyStyle,
) -> Vec<KeyVisual> {
    layout(area, variant)
        .iter()
        .map(|cell| {
            let visual = visual(&cell.key, keyboard, style);
            draw_key(painter, fonts, cell.cap, &visual);
            visual
        })
        .collect()
}

/// Repaints the keys whose look changed since `drawn`, over `background`. Returns the areas
/// repainted.
pub fn update(
    painter: &mut Painter,
    fonts: Option<&Fonts>,
    area: Rect,
    variant: Variant,
    keyboard: Option<&VirtualKeyboard>,
    style: &KeyStyle,
    drawn: &mut [KeyVisual],
) -> Vec<Rect> {
    let mut damage = Vec::new();
    for (cell, drawn) in layout(area, variant).iter().zip(drawn) {
        let visual = visual(&cell.key, keyboard, style);
        if visual == *drawn {
            continue;
        }
        // Clear the cap's antialiased edge too, without touching neighbouring caps.
        let margin = (cell.cap.x - cell.cell.x).min(1.0);
        let clear = Rect {
            x: cell.cap.x - margin,
            y: cell.cap.y - margin,
            w: cell.cap.w + 2.0 * margin,
            h: cell.cap.h + 2.0 * margin,
        };
        painter.clear_rect(clear, style.background);
        draw_key(painter, fonts, cell.cap, &visual);
        damage.push(clear);
        *drawn = visual;
    }
    damage
}

enum Modifier {
    /// Held by a finger; `used` once another key was pressed meanwhile (a chord).
    Held { used: bool },
    /// Tapped: stays down until the next key is released or it's tapped again.
    Latched,
}

pub struct VirtualKeyboard {
    device: VirtualDevice,
    /// Key pressed by each touch.
    touches: HashMap<i32, KeyCode>,
    /// Modifiers currently down on the device.
    modifiers: HashMap<KeyCode, Modifier>,
    /// Our idea of Caps Lock, for labels; toggled by our own Caps key.
    caps: bool,
}

impl VirtualKeyboard {
    pub fn new() -> io::Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for row in Variant::Full.rows() {
            for key in row {
                keys.insert(key.code);
            }
        }
        let device = VirtualDevice::builder()?
            .name("Yoga Book 9 virtual keyboard")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x17ef, 0x0003, 1))
            .with_keys(&keys)?
            .build()?;
        Ok(Self {
            device,
            touches: HashMap::new(),
            modifiers: HashMap::new(),
            caps: false,
        })
    }

    pub fn press(&mut self, touch: i32, code: KeyCode) {
        self.touches.insert(touch, code);
        if is_modifier(code) {
            if matches!(self.modifiers.get(&code), Some(Modifier::Latched)) {
                // Tapping a latched modifier releases it; this touch's release does nothing.
                self.modifiers.remove(&code);
                self.emit(code, 0);
            } else if let Entry::Vacant(entry) = self.modifiers.entry(code) {
                entry.insert(Modifier::Held { used: false });
                self.emit(code, 1);
            }
            return;
        }
        for modifier in self.modifiers.values_mut() {
            if let Modifier::Held { used } = modifier {
                *used = true;
            }
        }
        self.emit(code, 1);
    }

    pub fn release(&mut self, touch: i32) {
        let Some(code) = self.touches.remove(&touch) else {
            return;
        };
        if is_modifier(code) {
            match self.modifiers.get(&code) {
                Some(Modifier::Held { used: false }) => {
                    self.modifiers.insert(code, Modifier::Latched);
                }
                Some(Modifier::Held { used: true }) => {
                    self.modifiers.remove(&code);
                    self.emit(code, 0);
                }
                _ => {}
            }
            return;
        }
        self.emit(code, 0);
        if code == K::KEY_CAPSLOCK {
            self.caps = !self.caps;
        }
        // Latched modifiers apply to one key.
        let latched: Vec<_> = self
            .modifiers
            .iter()
            .filter(|(_, m)| matches!(m, Modifier::Latched))
            .map(|(&code, _)| code)
            .collect();
        for code in latched {
            self.modifiers.remove(&code);
            self.emit(code, 0);
        }
    }

    /// Releases everything that's down.
    pub fn reset(&mut self) {
        let codes: Vec<_> = self
            .touches
            .drain()
            .map(|(_, code)| code)
            .chain(self.modifiers.drain().map(|(code, _)| code))
            .collect();
        for code in codes {
            self.emit(code, 0);
        }
    }

    fn is_down(&self, code: KeyCode) -> bool {
        self.touches.values().any(|&c| c == code) || self.modifiers.contains_key(&code)
    }

    fn is_latched(&self, code: KeyCode) -> bool {
        matches!(self.modifiers.get(&code), Some(Modifier::Latched))
    }

    fn shift_active(&self) -> bool {
        self.modifiers.contains_key(&K::KEY_LEFTSHIFT)
            || self.modifiers.contains_key(&K::KEY_RIGHTSHIFT)
    }

    fn emit(&mut self, code: KeyCode, value: i32) {
        if let Err(err) = self.device.emit(&[*KeyEvent::new(code, value)]) {
            eprintln!("virtual keyboard: failed to emit events: {err}");
        }
    }
}
