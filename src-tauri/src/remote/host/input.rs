//! Mouse and keyboard injection on the controlled host.

use super::keymap::native_code;
#[cfg(mobile)]
use super::no_input as enigo;
use crate::remote::protocol::{Control, MouseButton};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Keyboard, Mouse, Settings};

/// Where the shared display sits in the OS's input coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayArea {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl DisplayArea {
    /// Map a fraction of the display to a point that is always inside it.
    fn locate(&self, x: f64, y: f64) -> (i32, i32) {
        let place = |origin: f64, size: f64, at: f64| {
            let at = if at.is_finite() {
                at.clamp(0.0, 1.0)
            } else {
                0.0
            };
            (origin + (at * size).min(size - 1.0)).round() as i32
        };
        (place(self.x, self.width, x), place(self.y, self.height, y))
    }
}

/// What the controller is holding down, so it can all be let go.
#[derive(Default)]
struct Held {
    keys: Vec<u16>,
    buttons: Vec<MouseButton>,
}

impl Held {
    fn track<T: PartialEq>(list: &mut Vec<T>, item: T, down: bool) {
        list.retain(|held| *held != item);
        if down {
            list.push(item);
        }
    }
}

pub struct Injector {
    enigo: Enigo,
    area: DisplayArea,
    held: Held,
    scroll_remainder: (f64, f64),
    move_remainder: (f64, f64),
}

fn button(button: MouseButton) -> Button {
    match button {
        MouseButton::Left => Button::Left,
        MouseButton::Middle => Button::Middle,
        MouseButton::Right => Button::Right,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
    }
}

fn direction(down: bool) -> Direction {
    if down {
        Direction::Press
    } else {
        Direction::Release
    }
}

/// Whole steps to send now; the fraction waits for the next event.
pub(super) fn take_whole(remainder: &mut f64, delta: f64, limit: f64) -> i32 {
    if !delta.is_finite() {
        return 0;
    }
    let total = *remainder + delta.clamp(-limit, limit);
    *remainder = total.fract();
    total.trunc() as i32
}

impl Injector {
    pub fn new(area: DisplayArea) -> Result<Self, String> {
        let settings = Settings {
            // The settings page explains the permission; don't pop it up here.
            open_prompt_to_get_permissions: false,
            ..Settings::default()
        };
        Ok(Self {
            enigo: Enigo::new(&settings).map_err(|e| e.to_string())?,
            area,
            held: Held::default(),
            scroll_remainder: (0.0, 0.0),
            move_remainder: (0.0, 0.0),
        })
    }

    /// Apply an input message; anything else is ignored.
    pub fn apply(&mut self, message: &Control) -> Result<(), String> {
        let result = match message {
            Control::MouseMove { x, y, .. } => {
                let (x, y) = self.area.locate(*x, *y);
                self.enigo.move_mouse(x, y, Coordinate::Abs)
            }
            Control::MouseDelta { dx, dy } => {
                let x = take_whole(&mut self.move_remainder.0, *dx, 10_000.0);
                let y = take_whole(&mut self.move_remainder.1, *dy, 10_000.0);
                if (x, y) == (0, 0) {
                    return Ok(());
                }
                self.enigo.move_mouse(x, y, Coordinate::Rel)
            }
            Control::MouseButton { button: b, down } => {
                Held::track(&mut self.held.buttons, *b, *down);
                self.enigo.button(button(*b), direction(*down))
            }
            Control::Scroll { dx, dy } => {
                let x = take_whole(&mut self.scroll_remainder.0, *dx, 100.0);
                let y = take_whole(&mut self.scroll_remainder.1, *dy, 100.0);
                let mut result = Ok(());
                if x != 0 {
                    result = self.enigo.scroll(x, Axis::Horizontal);
                }
                if y != 0 {
                    result = result.and(self.enigo.scroll(y, Axis::Vertical));
                }
                result
            }
            Control::Key { code, down } => {
                let Some(key) = native_code(code) else {
                    return Ok(());
                };
                Held::track(&mut self.held.keys, key, *down);
                self.enigo.raw(key, direction(*down))
            }
            Control::Text { text } => self.enigo.text(text),
            Control::ReleaseAll => {
                self.release_all();
                Ok(())
            }
            _ => Ok(()),
        };
        result.map_err(|e| e.to_string())
    }

    /// For Ctrl+Alt+Del, which is nothing that can be typed on Windows.
    #[cfg(windows)]
    pub fn holds_ctrl_alt(&self) -> bool {
        let held = |codes: [&str; 2]| {
            let mut keys = codes.iter().filter_map(|c| native_code(c));
            keys.any(|key| self.held.keys.contains(&key))
        };
        held(["ControlLeft", "ControlRight"]) && held(["AltLeft", "AltRight"])
    }

    fn release_all(&mut self) {
        for key in std::mem::take(&mut self.held.keys) {
            let _ = self.enigo.raw(key, Direction::Release);
        }
        for held in std::mem::take(&mut self.held.buttons) {
            let _ = self.enigo.button(button(held), Direction::Release);
        }
    }
}

/// A dropped connection must not leave Ctrl or a mouse button stuck down.
impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND_SCREEN: DisplayArea = DisplayArea {
        x: -1920.0,
        y: 100.0,
        width: 1920.0,
        height: 1080.0,
    };

    #[test]
    fn positions_stay_on_the_shared_display() {
        assert_eq!(SECOND_SCREEN.locate(0.0, 0.0), (-1920, 100));
        assert_eq!(SECOND_SCREEN.locate(1.0, 1.0), (-1, 1179));
        assert_eq!(SECOND_SCREEN.locate(9.0, -9.0), (-1, 100));
        assert_eq!(SECOND_SCREEN.locate(f64::NAN, 0.5), (-1920, 640));
    }

    #[test]
    fn slow_scrolling_adds_up() {
        let mut remainder = 0.0;
        let steps: i32 = (0..8)
            .map(|_| take_whole(&mut remainder, 0.25, 100.0))
            .sum();
        assert_eq!(steps, 2);
        assert_eq!(take_whole(&mut remainder, f64::INFINITY, 100.0), 0);
    }

    #[test]
    fn held_items_are_tracked_once() {
        let mut keys = Vec::new();
        Held::track(&mut keys, 1, true);
        Held::track(&mut keys, 1, true);
        Held::track(&mut keys, 2, true);
        Held::track(&mut keys, 1, false);
        assert_eq!(keys, [2]);
    }
}
