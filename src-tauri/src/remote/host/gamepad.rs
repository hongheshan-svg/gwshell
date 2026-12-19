//! Virtual Xbox 360 controllers, fed with the controller's real ones.

use crate::remote::protocol::PadState;

/// One virtual controller. Dropping it unplugs it.
pub trait Gamepad: Send {
    fn update(&mut self, state: &PadState) -> Result<(), String>;
}

/// XInput knows four players.
pub const MAX_PADS: usize = 4;

#[cfg(windows)]
pub fn plug_in() -> Result<Box<dyn Gamepad>, String> {
    use vigem_client::{Client, Error, TargetId, XButtons, XGamepad, Xbox360Wired};

    struct Pad(Xbox360Wired<Client>);

    impl Gamepad for Pad {
        fn update(&mut self, state: &PadState) -> Result<(), String> {
            let report = XGamepad {
                buttons: XButtons { raw: state.buttons },
                left_trigger: state.lt,
                right_trigger: state.rt,
                thumb_lx: state.lx,
                thumb_ly: state.ly,
                thumb_rx: state.rx,
                thumb_ry: state.ry,
            };
            self.0.update(&report).map_err(|e| e.to_string())
        }
    }

    // Windows has no virtual controllers of its own: this needs a driver.
    let client = Client::connect().map_err(|e| match e {
        Error::BusNotFound => "no_gamepad_driver".to_string(),
        e => e.to_string(),
    })?;
    let mut pad = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
    pad.plugin().map_err(|e| e.to_string())?;
    pad.wait_ready().map_err(|e| e.to_string())?;
    Ok(Box::new(Pad(pad)))
}

#[cfg(target_os = "linux")]
pub fn plug_in() -> Result<Box<dyn Gamepad>, String> {
    use evdev::uinput::VirtualDevice;
    use evdev::{
        AbsInfo, AbsoluteAxisCode as Axis, AttributeSet, BusType, EventType, InputEvent, InputId,
        KeyCode, UinputAbsSetup,
    };

    /// XInput button bits and what the kernel's own Xbox driver reports.
    const BUTTONS: [(u16, KeyCode); 11] = [
        (0x1000, KeyCode::BTN_SOUTH),
        (0x2000, KeyCode::BTN_EAST),
        (0x4000, KeyCode::BTN_NORTH),
        (0x8000, KeyCode::BTN_WEST),
        (0x0100, KeyCode::BTN_TL),
        (0x0200, KeyCode::BTN_TR),
        (0x0020, KeyCode::BTN_SELECT),
        (0x0010, KeyCode::BTN_START),
        (0x0400, KeyCode::BTN_MODE),
        (0x0040, KeyCode::BTN_THUMBL),
        (0x0080, KeyCode::BTN_THUMBR),
    ];

    struct Pad(VirtualDevice);

    impl Gamepad for Pad {
        fn update(&mut self, state: &PadState) -> Result<(), String> {
            let held = |bit: u16| i32::from(state.buttons & bit != 0);
            // Up is negative here, unlike in XInput.
            let flip = |v: i16| i32::from(v).saturating_neg().min(32767);
            let mut events: Vec<InputEvent> = BUTTONS
                .iter()
                .map(|(bit, key)| InputEvent::new(EventType::KEY.0, key.0, held(*bit)))
                .collect();
            events.extend(
                [
                    (Axis::ABS_X, i32::from(state.lx)),
                    (Axis::ABS_Y, flip(state.ly)),
                    (Axis::ABS_RX, i32::from(state.rx)),
                    (Axis::ABS_RY, flip(state.ry)),
                    (Axis::ABS_Z, i32::from(state.lt)),
                    (Axis::ABS_RZ, i32::from(state.rt)),
                    (Axis::ABS_HAT0X, held(0x8) - held(0x4)),
                    (Axis::ABS_HAT0Y, held(0x2) - held(0x1)),
                ]
                .map(|(axis, value)| InputEvent::new(EventType::ABSOLUTE.0, axis.0, value)),
            );
            self.0.emit(&events).map_err(|e| e.to_string())
        }
    }

    let build = || {
        let keys: AttributeSet<KeyCode> = BUTTONS.iter().map(|(_, key)| *key).collect();
        let mut builder = VirtualDevice::builder()?
            .name("Microsoft X-Box 360 pad")
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0110))
            .with_keys(&keys)?;
        let stick = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
        let trigger = AbsInfo::new(0, 0, 255, 0, 0, 0);
        let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
        for (axis, info) in [
            (Axis::ABS_X, stick),
            (Axis::ABS_Y, stick),
            (Axis::ABS_RX, stick),
            (Axis::ABS_RY, stick),
            (Axis::ABS_Z, trigger),
            (Axis::ABS_RZ, trigger),
            (Axis::ABS_HAT0X, hat),
            (Axis::ABS_HAT0Y, hat),
        ] {
            builder = builder.with_absolute_axis(&UinputAbsSetup::new(axis, info))?;
        }
        builder.build()
    };
    match build() {
        Ok(device) => Ok(Box::new(Pad(device))),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err("no_gamepad_permission".into())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn plug_in() -> Result<Box<dyn Gamepad>, String> {
    Err("no_gamepad_support".into())
}

type PlugIn = fn() -> Result<Box<dyn Gamepad>, String>;

/// The controllers of one session, plugged in when first used.
pub struct Pads {
    plug_in: PlugIn,
    slots: [Option<Box<dyn Gamepad>>; MAX_PADS],
    /// Said once: the state changes many times a second.
    failed: bool,
}

impl Pads {
    pub fn new(plug_in: PlugIn) -> Self {
        Self {
            plug_in,
            slots: Default::default(),
            failed: false,
        }
    }

    pub fn update(&mut self, index: u8, state: &PadState) -> Result<(), String> {
        let Some(slot) = self.slots.get_mut(usize::from(index)) else {
            return Ok(());
        };
        if self.failed {
            return Ok(());
        }
        let result = match slot {
            Some(pad) => pad.update(state),
            None => (self.plug_in)().and_then(|pad| slot.insert(pad).update(state)),
        };
        self.failed = result.is_err();
        result
    }

    pub fn unplug(&mut self, index: u8) {
        if let Some(slot) = self.slots.get_mut(usize::from(index)) {
            *slot = None;
        }
    }

    /// Let go of everything, without unplugging.
    pub fn release(&mut self) {
        for pad in self.slots.iter_mut().flatten() {
            let _ = pad.update(&PadState::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TRIES: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn a_missing_driver_is_reported_once() {
        let mut pads = Pads::new(|| {
            TRIES.fetch_add(1, Ordering::Relaxed);
            Err("no_gamepad_driver".into())
        });
        assert!(pads.update(0, &PadState::default()).is_err());
        assert!(pads.update(0, &PadState::default()).is_ok());
        assert!(pads.update(200, &PadState::default()).is_ok());
        assert_eq!(TRIES.load(Ordering::Relaxed), 1);
    }
}
