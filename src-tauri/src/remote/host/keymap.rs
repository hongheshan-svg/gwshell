//! W3C `KeyboardEvent.code` to native key codes.
//!
//! Codes name physical keys, so shortcuts land on the same key whatever layout
//! either machine uses.

/// Code, macOS virtual keycode, Windows set-1 scancode (`0xE0xx` marks an
/// extended key), Linux evdev code.
#[rustfmt::skip]
const KEYS: &[(&str, u16, u16, u16)] = &[
    ("KeyA", 0x00, 0x1E, 30),
    ("KeyB", 0x0B, 0x30, 48),
    ("KeyC", 0x08, 0x2E, 46),
    ("KeyD", 0x02, 0x20, 32),
    ("KeyE", 0x0E, 0x12, 18),
    ("KeyF", 0x03, 0x21, 33),
    ("KeyG", 0x05, 0x22, 34),
    ("KeyH", 0x04, 0x23, 35),
    ("KeyI", 0x22, 0x17, 23),
    ("KeyJ", 0x26, 0x24, 36),
    ("KeyK", 0x28, 0x25, 37),
    ("KeyL", 0x25, 0x26, 38),
    ("KeyM", 0x2E, 0x32, 50),
    ("KeyN", 0x2D, 0x31, 49),
    ("KeyO", 0x1F, 0x18, 24),
    ("KeyP", 0x23, 0x19, 25),
    ("KeyQ", 0x0C, 0x10, 16),
    ("KeyR", 0x0F, 0x13, 19),
    ("KeyS", 0x01, 0x1F, 31),
    ("KeyT", 0x11, 0x14, 20),
    ("KeyU", 0x20, 0x16, 22),
    ("KeyV", 0x09, 0x2F, 47),
    ("KeyW", 0x0D, 0x11, 17),
    ("KeyX", 0x07, 0x2D, 45),
    ("KeyY", 0x10, 0x15, 21),
    ("KeyZ", 0x06, 0x2C, 44),
    ("Digit1", 0x12, 0x02, 2),
    ("Digit2", 0x13, 0x03, 3),
    ("Digit3", 0x14, 0x04, 4),
    ("Digit4", 0x15, 0x05, 5),
    ("Digit5", 0x17, 0x06, 6),
    ("Digit6", 0x16, 0x07, 7),
    ("Digit7", 0x1A, 0x08, 8),
    ("Digit8", 0x1C, 0x09, 9),
    ("Digit9", 0x19, 0x0A, 10),
    ("Digit0", 0x1D, 0x0B, 11),
    ("Enter", 0x24, 0x1C, 28),
    ("Escape", 0x35, 0x01, 1),
    ("Backspace", 0x33, 0x0E, 14),
    ("Tab", 0x30, 0x0F, 15),
    ("Space", 0x31, 0x39, 57),
    ("Minus", 0x1B, 0x0C, 12),
    ("Equal", 0x18, 0x0D, 13),
    ("BracketLeft", 0x21, 0x1A, 26),
    ("BracketRight", 0x1E, 0x1B, 27),
    ("Backslash", 0x2A, 0x2B, 43),
    ("Semicolon", 0x29, 0x27, 39),
    ("Quote", 0x27, 0x28, 40),
    ("Backquote", 0x32, 0x29, 41),
    ("Comma", 0x2B, 0x33, 51),
    ("Period", 0x2F, 0x34, 52),
    ("Slash", 0x2C, 0x35, 53),
    ("IntlBackslash", 0x0A, 0x56, 86),
    ("CapsLock", 0x39, 0x3A, 58),
    ("ShiftLeft", 0x38, 0x2A, 42),
    ("ShiftRight", 0x3C, 0x36, 54),
    ("ControlLeft", 0x3B, 0x1D, 29),
    ("ControlRight", 0x3E, 0xE01D, 97),
    ("AltLeft", 0x3A, 0x38, 56),
    ("AltRight", 0x3D, 0xE038, 100),
    ("MetaLeft", 0x37, 0xE05B, 125),
    ("MetaRight", 0x36, 0xE05C, 126),
    ("F1", 0x7A, 0x3B, 59),
    ("F2", 0x78, 0x3C, 60),
    ("F3", 0x63, 0x3D, 61),
    ("F4", 0x76, 0x3E, 62),
    ("F5", 0x60, 0x3F, 63),
    ("F6", 0x61, 0x40, 64),
    ("F7", 0x62, 0x41, 65),
    ("F8", 0x64, 0x42, 66),
    ("F9", 0x65, 0x43, 67),
    ("F10", 0x6D, 0x44, 68),
    ("F11", 0x67, 0x57, 87),
    ("F12", 0x6F, 0x58, 88),
    ("Insert", 0x72, 0xE052, 110),
    ("Delete", 0x75, 0xE053, 111),
    ("Home", 0x73, 0xE047, 102),
    ("End", 0x77, 0xE04F, 107),
    ("PageUp", 0x74, 0xE049, 104),
    ("PageDown", 0x79, 0xE051, 109),
    ("ArrowUp", 0x7E, 0xE048, 103),
    ("ArrowDown", 0x7D, 0xE050, 108),
    ("ArrowLeft", 0x7B, 0xE04B, 105),
    ("ArrowRight", 0x7C, 0xE04D, 106),
    ("NumLock", 0x47, 0x45, 69),
    ("NumpadDivide", 0x4B, 0xE035, 98),
    ("NumpadMultiply", 0x43, 0x37, 55),
    ("NumpadSubtract", 0x4E, 0x4A, 74),
    ("NumpadAdd", 0x45, 0x4E, 78),
    ("NumpadEnter", 0x4C, 0xE01C, 96),
    ("NumpadDecimal", 0x41, 0x53, 83),
    ("Numpad0", 0x52, 0x52, 82),
    ("Numpad1", 0x53, 0x4F, 79),
    ("Numpad2", 0x54, 0x50, 80),
    ("Numpad3", 0x55, 0x51, 81),
    ("Numpad4", 0x56, 0x4B, 75),
    ("Numpad5", 0x57, 0x4C, 76),
    ("Numpad6", 0x58, 0x4D, 77),
    ("Numpad7", 0x59, 0x47, 71),
    ("Numpad8", 0x5B, 0x48, 72),
    ("Numpad9", 0x5C, 0x49, 73),
];

/// Native code for this platform, in the form `enigo::Keyboard::raw` expects.
pub fn native_code(code: &str) -> Option<u16> {
    let (_, mac, windows, evdev) = KEYS.iter().find(|(name, ..)| *name == code)?;
    Some(if cfg!(target_os = "macos") {
        *mac
    } else if cfg!(windows) {
        *windows
    } else {
        // X11 keycodes are evdev codes shifted by 8.
        *evdev + 8
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn no_two_keys_share_a_code_on_any_platform() {
        let unique = |pick: fn(&(&str, u16, u16, u16)) -> u16| {
            KEYS.iter().map(pick).collect::<HashSet<_>>().len() == KEYS.len()
        };
        assert!(unique(|k| k.1), "macOS");
        assert!(unique(|k| k.2), "Windows");
        assert!(unique(|k| k.3), "Linux");
        let names: HashSet<_> = KEYS.iter().map(|k| k.0).collect();
        assert_eq!(names.len(), KEYS.len());
    }

    #[test]
    fn unknown_keys_are_ignored() {
        assert_eq!(native_code("LaunchMissiles"), None);
        assert!(native_code("KeyC").is_some());
    }
}
