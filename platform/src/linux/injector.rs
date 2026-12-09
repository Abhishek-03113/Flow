//! [`LinuxInputInjector`]: replays `InputEvent`s into virtual evdev
//! devices created via uinput: keys, buttons and scrolling through one,
//! pointer motion through an absolute pointer (see [`super::pointer`]).

use std::io;

use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, KeyCode, RelativeAxisCode, UinputAbsSetup,
};
use flow_core::input::InputInjector;
use flow_core::protocol::{InputEvent, KeyboardEvent, MouseEvent};

use super::inject_translate::to_uinput_events;
use super::pointer::{PointerPosition, ABS_MAX};
use super::screen::screen_size_or_fallback;

/// `input-event-codes.h`'s `KEY_MAX`: the highest code the `EV_KEY` event
/// type carries, spanning both standard keyboard keys and the `BTN_*`
/// mouse-button codes that share it. Declared broadly on purpose —
/// injected events can carry any evdev key name
/// (`translate::key_name`'s output), not just letters, so the virtual
/// device needs to support the full range up front (uinput requires
/// declaring supported keys before the device is created).
const MAX_KEY_CODE: u16 = 0x2ff;

/// Injects input by replaying it through a Flow-owned virtual device
/// (`Device::name()` reports "Flow Virtual Input"), rather than a real
/// keyboard/mouse.
pub struct LinuxInputInjector {
    device: VirtualDevice,
    /// Absolute pointer ("Flow Virtual Pointer") for input from another
    /// computer: places the cursor exactly, with no pointer acceleration
    /// applied on this side. `None` for local pass-through, which replays
    /// this machine's own mouse and must stay relative.
    pointer: Option<AbsolutePointer>,
}

struct AbsolutePointer {
    device: VirtualDevice,
    position: PointerPosition,
}

impl LinuxInputInjector {
    /// For input from another computer: pointer motion is absolute.
    pub fn new() -> io::Result<Self> {
        let (width, height) = screen_size_or_fallback();
        Ok(Self {
            pointer: Some(AbsolutePointer {
                device: build_pointer_device()?,
                position: PointerPosition::centred(width, height),
            }),
            ..Self::relative()?
        })
    }

    /// For replaying this machine's own input (capture pass-through):
    /// motion stays relative, so local pointer acceleration still applies.
    pub(super) fn relative() -> io::Result<Self> {
        let keys: AttributeSet<KeyCode> = (0..=MAX_KEY_CODE).map(KeyCode).collect();
        let mut relative_axes = AttributeSet::<RelativeAxisCode>::new();
        relative_axes.insert(RelativeAxisCode::REL_X);
        relative_axes.insert(RelativeAxisCode::REL_Y);
        relative_axes.insert(RelativeAxisCode::REL_WHEEL);
        relative_axes.insert(RelativeAxisCode::REL_HWHEEL);

        let device = VirtualDevice::builder()?
            .name(super::discovery::VIRTUAL_DEVICE_NAME)
            .with_keys(&keys)?
            .with_relative_axes(&relative_axes)?
            .build()?;
        Ok(Self {
            device,
            pointer: None,
        })
    }
}

impl AbsolutePointer {
    /// Moves the pointer to `position`.
    fn place(&mut self, position: PointerPosition) -> io::Result<()> {
        self.position = position;
        let (x, y) = position.abs_value();
        self.device.emit(&[
            evdev::InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, x),
            evdev::InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, y),
        ])
    }
}

/// An absolute pointer in the shape udev and libinput recognise as a mouse
/// with absolute axes (as a virtual machine's tablet is): `ABS_X`/`ABS_Y`
/// plus mouse buttons, no touch or pen.
fn build_pointer_device() -> io::Result<VirtualDevice> {
    let buttons: AttributeSet<KeyCode> =
        [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]
            .into_iter()
            .collect();
    let axis = |code| UinputAbsSetup::new(code, AbsInfo::new(0, 0, ABS_MAX, 0, 0, 0));
    VirtualDevice::builder()?
        .name(super::discovery::VIRTUAL_POINTER_NAME)
        .with_keys(&buttons)?
        .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
        .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
        .build()
}

impl InputInjector for LinuxInputInjector {
    type Error = io::Error;

    fn inject(&mut self, event: &InputEvent) -> Result<(), Self::Error> {
        if let (InputEvent::Mouse(MouseEvent::Move { dx, dy, .. }), Some(pointer)) =
            (event, self.pointer.as_mut())
        {
            return pointer.place(pointer.position.moved(*dx, *dy));
        }
        match to_uinput_events(event) {
            Some(events) => self.device.emit(&events),
            // A key from a peer that sent something outside the shared
            // vocabulary (`flow_core::protocol::key_names`) and evdev's
            // own name — surfaced as an error rather than silently doing
            // nothing, per `InputCapture::set_suppress_local`'s stated
            // philosophy in `core/src/input/mod.rs`: a caller that
            // believes a key was injected when it wasn't is worse than a
            // loud failure. A mouse event's `to_uinput_events` only
            // returns `None` for an all-zero `Move`/`Scroll`, which is
            // correctly a no-op, not a failure.
            None => match event {
                InputEvent::Keyboard(
                    KeyboardEvent::KeyDown { key, .. } | KeyboardEvent::KeyUp { key, .. },
                ) => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("no evdev key code for {key:?}"),
                )),
                InputEvent::Mouse(_) => Ok(()),
            },
        }
    }

    /// Re-reads the screen size first, so a resolution change made while
    /// no one was controlling this machine is picked up on the next entry.
    /// A relative-only (pass-through) injector can't, and keeps the pointer
    /// where it is.
    fn warp_cursor(&mut self, x: i32, y: i32) -> Result<(), Self::Error> {
        let Some(pointer) = self.pointer.as_mut() else {
            return Ok(());
        };
        let (width, height) = screen_size_or_fallback();
        pointer.place(pointer.position.resized(width, height).warped(x, y))
    }
}
