//! Exclusive access to the lower display's touchscreen while something interactive is shown.
//!
//! niri focuses whichever output is touched, even when the touch lands on a layer surface
//! that takes no keyboard focus. Grabbing the device (EVIOCGRAB) hides its touches from niri;
//! touches that don't start on one of our surfaces are handed back to niri through a virtual
//! touchscreen ([`Passthrough`]), so windows and touch gestures keep working.

use std::io;

use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, Device, EventSummary, InputId, KeyCode,
    PropType, SynchronizationCode, uinput::VirtualDevice,
};

use crate::mt::{MtState, mt_axes};

/// Name of the virtual touchscreen; niri's config maps it to the lower display, and so does
/// kcminputrc on Plasma (plasma/install.sh).
pub const PASSTHROUGH_NAME: &str = "Yoga Book 9 touchscreen passthrough";

#[derive(Debug, Clone, Copy)]
pub enum TouchEvent {
    /// Positions are raw device coordinates; see [`Touchscreen::normalize`].
    Down(i32, (i32, i32)),
    Motion(i32, (i32, i32)),
    Up(i32),
    /// End of a group of simultaneous changes.
    Frame,
}

#[derive(Default, Clone, Copy)]
struct Slot {
    active: bool,
    position: (i32, i32),
    /// Changes since the last SYN_REPORT.
    began: bool,
    ended: bool,
    moved: bool,
}

pub struct Touchscreen {
    device: Device,
    x: AbsInfo,
    y: AbsInfo,
    slots: Vec<Slot>,
    current: usize,
}

impl Touchscreen {
    /// Opens and grabs the touchscreen with the given input device name.
    pub fn open(name: &str) -> io::Result<Self> {
        let (_, mut device) = evdev::enumerate()
            .find(|(_, device)| device.name() == Some(name))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such input device"))?;

        let mut x = None;
        let mut y = None;
        let mut slot_info = None;
        for (axis, info) in device.get_absinfo()? {
            match axis {
                AbsoluteAxisCode::ABS_MT_POSITION_X => x = Some(info),
                AbsoluteAxisCode::ABS_MT_POSITION_Y => y = Some(info),
                AbsoluteAxisCode::ABS_MT_SLOT => slot_info = Some(info),
                _ => {}
            }
        }
        let (Some(x), Some(y), Some(slot_info)) = (x, y, slot_info) else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "not a multitouch (type B) device",
            ));
        };

        device.set_nonblocking(true)?;
        device.grab()?;
        Ok(Self {
            device,
            x,
            y,
            // Touches already down when we grab are ignored until they're lifted.
            slots: vec![Slot::default(); slot_info.maximum().max(0) as usize + 1],
            current: slot_info.value().max(0) as usize,
        })
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Maps a raw position to 0..=1 on each axis, in the panel's native orientation.
    pub fn normalize(&self, (x, y): (i32, i32)) -> (f64, f64) {
        let norm = |value: i32, info: &AbsInfo| {
            (value - info.minimum()) as f64 / (info.maximum() - info.minimum()).max(1) as f64
        };
        (norm(x, &self.x), norm(y, &self.y))
    }

    /// Creates a virtual touchscreen with the same axes as this one.
    pub fn create_passthrough(&self) -> io::Result<Passthrough> {
        Passthrough::new(self.x, self.y, self.slots.len())
    }

    /// Reads all pending events. Touch ids are the device's slot numbers.
    pub fn read(&mut self, out: &mut Vec<TouchEvent>) -> io::Result<()> {
        let events: Vec<_> = match self.device.fetch_events() {
            Ok(events) => events.collect(),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(err) => return Err(err),
        };
        for event in events {
            match event.destructure() {
                EventSummary::AbsoluteAxis(_, axis, value) => {
                    if axis == AbsoluteAxisCode::ABS_MT_SLOT {
                        self.current = value.max(0) as usize;
                        continue;
                    }
                    let Some(slot) = self.slots.get_mut(self.current) else {
                        continue;
                    };
                    match axis {
                        AbsoluteAxisCode::ABS_MT_TRACKING_ID if value < 0 => slot.ended = true,
                        AbsoluteAxisCode::ABS_MT_TRACKING_ID => {
                            // A new id on an active slot replaces that touch.
                            slot.ended |= slot.active;
                            slot.began = true;
                        }
                        AbsoluteAxisCode::ABS_MT_POSITION_X => {
                            slot.position.0 = value;
                            slot.moved = true;
                        }
                        AbsoluteAxisCode::ABS_MT_POSITION_Y => {
                            slot.position.1 = value;
                            slot.moved = true;
                        }
                        _ => {}
                    }
                }
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                    self.flush(out);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<TouchEvent>) {
        let before = out.len();
        for (id, slot) in self.slots.iter_mut().enumerate() {
            let id = id as i32;
            if slot.ended && slot.active {
                slot.active = false;
                out.push(TouchEvent::Up(id));
            }
            if slot.began {
                slot.active = true;
                out.push(TouchEvent::Down(id, slot.position));
            } else if slot.moved && slot.active {
                out.push(TouchEvent::Motion(id, slot.position));
            }
            slot.began = false;
            slot.ended = false;
            slot.moved = false;
        }
        if out.len() > before {
            out.push(TouchEvent::Frame);
        }
    }
}

/// Virtual touchscreen that replays the touches we don't handle, in raw device coordinates.
pub struct Passthrough {
    device: VirtualDevice,
    mt: MtState,
}

impl Passthrough {
    fn new(x: AbsInfo, y: AbsInfo, slots: usize) -> io::Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        keys.insert(KeyCode::BTN_TOUCH);
        let mut props = AttributeSet::<PropType>::new();
        props.insert(PropType::DIRECT);

        let mut builder = VirtualDevice::builder()?
            .name(PASSTHROUGH_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x17ef, 0x0002, 1))
            .with_properties(&props)?
            .with_keys(&keys)?;
        for setup in mt_axes(x, y, slots) {
            builder = builder.with_absolute_axis(&setup)?;
        }
        Ok(Self {
            device: builder.build()?,
            mt: MtState::new(slots),
        })
    }

    pub fn down(&mut self, id: i32, position: (i32, i32)) {
        self.mt.down(id, position);
    }

    pub fn motion(&mut self, id: i32, position: (i32, i32)) {
        self.mt.motion(id, Some(position));
    }

    /// Returns false if the touch wasn't being passed through.
    pub fn up(&mut self, id: i32) -> bool {
        self.mt.up(id)
    }

    pub fn sync(&mut self) {
        let mut events = Vec::new();
        self.mt.frame(&mut events);
        if !events.is_empty()
            && let Err(err) = self.device.emit(&events)
        {
            eprintln!("touchscreen passthrough: failed to emit events: {err}");
        }
    }

    pub fn reset(&mut self) {
        self.mt.lift_all();
        self.sync();
    }
}
