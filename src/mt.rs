//! Multitouch (protocol B) reporting for uinput devices: assigns fingers to slots and reports
//! only what changed since the previous frame.

use evdev::{
    AbsInfo, AbsoluteAxisCode, AbsoluteAxisEvent, InputEvent, KeyCode, KeyEvent, UinputAbsSetup,
};

/// A finger as last told to the kernel, or as it should be reported next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Contact {
    tracking_id: i32,
    position: (i32, i32),
}

#[derive(Default)]
struct Slot {
    /// Touch id of the finger occupying this slot.
    touch: Option<i32>,
    /// `None` while lifted, including while suspended.
    wanted: Option<Contact>,
    reported: Option<Contact>,
}

pub struct MtState {
    slots: Vec<Slot>,
    next_tracking_id: i32,
    reported_fingers: usize,
}

impl MtState {
    pub fn new(slots: usize) -> Self {
        Self {
            slots: (0..slots).map(|_| Slot::default()).collect(),
            next_tracking_id: 0,
            reported_fingers: 0,
        }
    }

    pub fn down(&mut self, id: i32, position: (i32, i32)) {
        // Prefer a slot that's fully released so the kernel sees the old contact end first.
        let free = self
            .slots
            .iter()
            .position(|s| s.touch.is_none() && s.reported.is_none())
            .or_else(|| self.slots.iter().position(|s| s.touch.is_none()));
        let Some(index) = free else { return };
        let contact = self.new_contact(position);
        let slot = &mut self.slots[index];
        slot.touch = Some(id);
        slot.wanted = Some(contact);
    }

    /// `None` suspends the finger: it's reported as lifted, and as a new contact when it moves
    /// with a position again.
    pub fn motion(&mut self, id: i32, position: Option<(i32, i32)>) {
        let Some(index) = self.slot_of(id) else {
            return;
        };
        let contact = match (position, self.slots[index].wanted) {
            (None, _) => None,
            (Some(position), Some(contact)) => Some(Contact {
                position,
                ..contact
            }),
            (Some(position), None) => Some(self.new_contact(position)),
        };
        self.slots[index].wanted = contact;
    }

    /// Returns false if the touch wasn't tracked here.
    pub fn up(&mut self, id: i32) -> bool {
        let Some(index) = self.slot_of(id) else {
            return false;
        };
        let reported = self.slots[index].reported;
        self.slots[index] = Slot {
            reported,
            ..Slot::default()
        };
        true
    }

    pub fn lift_all(&mut self) {
        for slot in &mut self.slots {
            slot.touch = None;
            slot.wanted = None;
        }
    }

    /// Appends the events describing changes since the last frame, including `BTN_TOUCH`.
    /// Returns the new finger count if it changed.
    pub fn frame(&mut self, events: &mut Vec<InputEvent>) -> Option<usize> {
        let before = events.len();
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.wanted == slot.reported {
                continue;
            }
            events.push(abs(AbsoluteAxisCode::ABS_MT_SLOT, index as i32));
            match (slot.reported, slot.wanted) {
                (_, None) => events.push(abs(AbsoluteAxisCode::ABS_MT_TRACKING_ID, -1)),
                (reported, Some(wanted)) => {
                    if reported.map(|r| r.tracking_id) != Some(wanted.tracking_id) {
                        events.push(abs(
                            AbsoluteAxisCode::ABS_MT_TRACKING_ID,
                            wanted.tracking_id,
                        ));
                    }
                    events.push(abs(AbsoluteAxisCode::ABS_MT_POSITION_X, wanted.position.0));
                    events.push(abs(AbsoluteAxisCode::ABS_MT_POSITION_Y, wanted.position.1));
                }
            }
            slot.reported = slot.wanted;
        }
        if events.len() == before {
            return None;
        }

        let mut active = self.slots.iter().filter_map(|slot| slot.reported);
        if let Some(first) = active.clone().next() {
            events.push(abs(AbsoluteAxisCode::ABS_X, first.position.0));
            events.push(abs(AbsoluteAxisCode::ABS_Y, first.position.1));
        }
        let fingers = active.by_ref().count();
        if fingers == self.reported_fingers {
            return None;
        }
        self.reported_fingers = fingers;
        events.push(*KeyEvent::new(KeyCode::BTN_TOUCH, (fingers > 0) as i32));
        Some(fingers)
    }

    fn slot_of(&self, id: i32) -> Option<usize> {
        self.slots.iter().position(|slot| slot.touch == Some(id))
    }

    fn new_contact(&mut self, position: (i32, i32)) -> Contact {
        let tracking_id = self.next_tracking_id;
        self.next_tracking_id = (self.next_tracking_id + 1) % (u16::MAX as i32 + 1);
        Contact {
            tracking_id,
            position,
        }
    }
}

/// The absolute axes of a multitouch device with the given X/Y axis info and slot count.
pub fn mt_axes(x: AbsInfo, y: AbsInfo, slots: usize) -> [UinputAbsSetup; 6] {
    [
        UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, x),
        UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, y),
        UinputAbsSetup::new(AbsoluteAxisCode::ABS_MT_POSITION_X, x),
        UinputAbsSetup::new(AbsoluteAxisCode::ABS_MT_POSITION_Y, y),
        UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_MT_SLOT,
            AbsInfo::new(0, 0, slots as i32 - 1, 0, 0, 0),
        ),
        UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_MT_TRACKING_ID,
            AbsInfo::new(0, 0, u16::MAX as i32, 0, 0, 0),
        ),
    ]
}

fn abs(axis: AbsoluteAxisCode, value: i32) -> InputEvent {
    *AbsoluteAxisEvent::new(axis, value)
}
