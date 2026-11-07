//! A virtual multitouch touchpad fed with the fingers on an on-screen trackpad.
//!
//! libinput treats it like a laptop touchpad, so pointer motion, tap-to-click, two-finger
//! scrolling (smooth and kinetic, unlike emulated mouse wheels) and niri's touchpad gestures all
//! behave as they would on real hardware, configured through niri's `touchpad {}` section or
//! Plasma's touchpad settings.
//! Optional on-screen left/right buttons are reported as the touchpad's physical buttons.
//!
//! The device spans the whole lower display, so the docked and floating trackpads share it.

use std::{collections::HashMap, io};

use evdev::{
    AbsInfo, AttributeSet, BusType, InputEvent, InputId, KeyCode, KeyEvent, PropType,
    uinput::VirtualDevice,
};

use crate::mt::{MtState, mt_axes};

/// Fingers tracked at once; libinput can report up to five as BTN_TOOL_QUINTTAP.
const SLOTS: usize = 5;
/// Device units per logical pixel, for sub-pixel precision.
const UNITS_PER_PX: f64 = 10.0;

const TOOLS: [KeyCode; SLOTS] = [
    KeyCode::BTN_TOOL_FINGER,
    KeyCode::BTN_TOOL_DOUBLETAP,
    KeyCode::BTN_TOOL_TRIPLETAP,
    KeyCode::BTN_TOOL_QUADTAP,
    KeyCode::BTN_TOOL_QUINTTAP,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadButton {
    Left,
    Right,
}

impl PadButton {
    fn code(self) -> KeyCode {
        match self {
            Self::Left => KeyCode::BTN_LEFT,
            Self::Right => KeyCode::BTN_RIGHT,
        }
    }
}

/// Size of the display (logical px) and its pixel density; the device is rebuilt when these
/// change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub size: (f64, f64),
    pub px_per_mm: f64,
}

pub struct Trackpad {
    device: VirtualDevice,
    geometry: Geometry,
    max: (i32, i32),
    mt: MtState,
    buttons: HashMap<i32, PadButton>,
}

impl Trackpad {
    pub fn new(geometry: Geometry) -> io::Result<Self> {
        let max = (
            (geometry.size.0 * UNITS_PER_PX).round().max(1.0) as i32,
            (geometry.size.1 * UNITS_PER_PX).round().max(1.0) as i32,
        );
        let resolution = (geometry.px_per_mm * UNITS_PER_PX).round().max(1.0) as i32;
        let axis = |max| AbsInfo::new(0, 0, max, 0, 0, resolution);

        let mut keys = AttributeSet::<KeyCode>::new();
        for key in
            TOOLS
                .into_iter()
                .chain([KeyCode::BTN_TOUCH, KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT])
        {
            keys.insert(key);
        }
        let mut props = AttributeSet::<PropType>::new();
        props.insert(PropType::POINTER);

        let mut builder = VirtualDevice::builder()?
            .name("Yoga Book 9 virtual touchpad")
            // libinput treats Bluetooth touchpads as external. Internal ones are paired with the
            // dock's tablet-mode switch (and suspended whenever the keyboard is detached), the lid
            // switch and the built-in keyboard (disable-while-typing), and get edge palm
            // rejection meant for touchpads under a palm rest.
            .input_id(InputId::new(BusType::BUS_BLUETOOTH, 0x17ef, 0x0001, 1))
            .with_properties(&props)?
            .with_keys(&keys)?;
        for setup in mt_axes(axis(max.0), axis(max.1), SLOTS) {
            builder = builder.with_absolute_axis(&setup)?;
        }

        Ok(Self {
            device: builder.build()?,
            geometry,
            max,
            mt: MtState::new(SLOTS),
            buttons: HashMap::new(),
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// A finger landed on the trackpad; positions are display-local logical coordinates.
    pub fn down(&mut self, id: i32, position: (f64, f64)) {
        self.mt.down(id, self.to_units(position));
    }

    /// `counts` is false while the finger is somewhere it should be ignored; the finger is
    /// then reported as lifted, and as a new touch when it comes back.
    pub fn motion(&mut self, id: i32, position: (f64, f64), counts: bool) {
        self.mt.motion(id, counts.then(|| self.to_units(position)));
    }

    /// Returns true if an on-screen button was released.
    pub fn up(&mut self, id: i32) -> bool {
        if let Some(button) = self.buttons.remove(&id) {
            if !self.is_held(button) {
                self.emit(&[*KeyEvent::new(button.code(), 0)]);
            }
            return true;
        }
        self.mt.up(id);
        false
    }

    pub fn button_down(&mut self, id: i32, button: PadButton) {
        let already_held = self.is_held(button);
        self.buttons.insert(id, button);
        if !already_held {
            self.emit(&[*KeyEvent::new(button.code(), 1)]);
        }
    }

    pub fn is_held(&self, button: PadButton) -> bool {
        self.buttons.values().any(|&held| held == button)
    }

    /// Reports finger changes since the last call as one frame.
    pub fn sync(&mut self) {
        let mut events = Vec::new();
        if let Some(fingers) = self.mt.frame(&mut events) {
            for (index, tool) in TOOLS.into_iter().enumerate() {
                events.push(*KeyEvent::new(tool, (fingers == index + 1) as i32));
            }
        }
        if !events.is_empty() {
            self.emit(&events);
        }
    }

    /// Lifts every finger and releases held buttons.
    pub fn reset(&mut self) {
        self.mt.lift_all();
        self.sync();
        for button in [PadButton::Left, PadButton::Right] {
            if self.is_held(button) {
                self.emit(&[*KeyEvent::new(button.code(), 0)]);
            }
        }
        self.buttons.clear();
    }

    fn to_units(&self, (x, y): (f64, f64)) -> (i32, i32) {
        (
            ((x * UNITS_PER_PX).round() as i32).clamp(0, self.max.0),
            ((y * UNITS_PER_PX).round() as i32).clamp(0, self.max.1),
        )
    }

    fn emit(&mut self, events: &[InputEvent]) {
        if let Err(err) = self.device.emit(events) {
            eprintln!("virtual touchpad: failed to emit events: {err}");
        }
    }
}
