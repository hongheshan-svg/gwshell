//! Stands in for `enigo` where nothing can be controlled: on phones, which
//! only control others. `Enigo::new` fails, so nothing else is ever called.

#![allow(dead_code)]

type Done = Result<(), String>;

pub enum Axis {
    Horizontal,
    Vertical,
}

pub enum Button {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

pub enum Coordinate {
    Abs,
    Rel,
}

#[derive(Clone, Copy)]
pub enum Direction {
    Press,
    Release,
}

#[derive(Default)]
pub struct Settings {
    pub open_prompt_to_get_permissions: bool,
}

pub struct Enigo;

impl Enigo {
    pub fn new(_settings: &Settings) -> Result<Self, String> {
        Err("this device cannot be controlled".into())
    }
}

pub trait Mouse {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Done;
    fn button(&mut self, button: Button, direction: Direction) -> Done;
    fn scroll(&mut self, length: i32, axis: Axis) -> Done;
}

pub trait Keyboard {
    fn raw(&mut self, key: u16, direction: Direction) -> Done;
    fn text(&mut self, text: &str) -> Done;
}

impl Mouse for Enigo {
    fn move_mouse(&mut self, _: i32, _: i32, _: Coordinate) -> Done {
        Err("no input".into())
    }
    fn button(&mut self, _: Button, _: Direction) -> Done {
        Err("no input".into())
    }
    fn scroll(&mut self, _: i32, _: Axis) -> Done {
        Err("no input".into())
    }
}

impl Keyboard for Enigo {
    fn raw(&mut self, _: u16, _: Direction) -> Done {
        Err("no input".into())
    }
    fn text(&mut self, _: &str) -> Done {
        Err("no input".into())
    }
}
