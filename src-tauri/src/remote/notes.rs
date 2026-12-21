//! What a controller draws on this computer's screens.
//!
//! Each display gets a transparent window that lets every click through. It
//! only exists while there is something to show, and the capture picks it up,
//! so both sides see the same.

use super::host::input::DisplayArea;
use super::host::{Note, Notes};
use super::protocol::StrokePart;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};
#[cfg(desktop)]
use tauri::{WebviewUrl, WebviewWindowBuilder};

/// Enough for a very busy screen, and a limit for a hostile controller.
const MAX_POINTS: usize = 50_000;
const MAX_STROKES: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stroke {
    pub id: u32,
    /// 0xRRGGBB.
    pub color: u32,
    /// As a fraction of the display's width, like the points.
    pub width: f32,
    pub points: Vec<[f32; 2]>,
}

/// A piece added to a stroke that had `from` points before.
#[derive(Clone, Serialize)]
struct Addition {
    from: usize,
    stroke: Stroke,
}

#[derive(Default)]
pub struct Board {
    displays: Mutex<BTreeMap<u32, Vec<Stroke>>>,
}

impl Board {
    pub fn strokes(&self, display: u32) -> Vec<Stroke> {
        self.displays
            .lock()
            .get(&display)
            .cloned()
            .unwrap_or_default()
    }

    fn add(&self, display: u32, part: StrokePart) -> Option<Addition> {
        let mut displays = self.displays.lock();
        let all = || displays.values().flatten();
        let points: usize = all().map(|s| s.points.len()).sum();
        if points + part.points.len() > MAX_POINTS || all().count() >= MAX_STROKES {
            return None;
        }
        let fraction = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let points: Vec<_> = part.points.iter().map(|p| p.map(fraction)).collect();
        let strokes = displays.entry(display).or_default();
        let mut addition = Addition {
            from: 0,
            stroke: Stroke {
                id: part.id,
                color: part.color & 0xff_ffff,
                width: fraction(part.width).clamp(0.0005, 0.05),
                points,
            },
        };
        if let Some(known) = strokes.iter_mut().find(|s| s.id == part.id) {
            addition.from = known.points.len();
            known.points.extend_from_slice(&addition.stroke.points);
        } else {
            strokes.push(addition.stroke.clone());
        }
        Some(addition)
    }

    /// Returns the displays that had something on them.
    fn clear(&self) -> Vec<u32> {
        std::mem::take(&mut *self.displays.lock())
            .into_keys()
            .collect()
    }
}

fn label(display: u32) -> String {
    // Not an event name, which is what the smoke check takes `format!` for.
    ["remote-notes-", &display.to_string()].concat()
}

/// Nobody controls a phone, so nobody draws on it.
#[cfg(mobile)]
fn open(_app: &AppHandle, _display: u32, _area: DisplayArea) -> tauri::Result<()> {
    Ok(())
}

#[cfg(desktop)]
fn open(app: &AppHandle, display: u32, area: DisplayArea) -> tauri::Result<()> {
    let builder =
        WebviewWindowBuilder::new(app, label(display), WebviewUrl::App("index.html".into()))
            .title("GWShell")
            .initialization_script(format!("window.__GWSHELL_NOTES__={display};"))
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .skip_taskbar(true)
            .always_on_top(true)
            .visible_on_all_workspaces(true)
            .focused(false)
            .focusable(false);
    // Too small to be in the way until it lets clicks through.
    let window = builder.inner_size(1.0, 1.0).build()?;
    window.set_ignore_cursor_events(true)?;
    // Points on a Mac, pixels elsewhere: whatever the mouse uses, too.
    if cfg!(target_os = "macos") {
        window.set_position(tauri::LogicalPosition::new(area.x, area.y))?;
        window.set_size(tauri::LogicalSize::new(area.width, area.height))
    } else {
        window.set_position(tauri::PhysicalPosition::new(area.x, area.y))?;
        window.set_size(tauri::PhysicalSize::new(area.width, area.height))
    }
}

/// Shows notes through the app's own windows.
pub fn show_in(app: AppHandle, board: Arc<Board>) -> Notes {
    Arc::new(move |note| match note {
        Note::Stroke(display, area, part) => {
            let Some(addition) = board.add(display, part) else {
                return Err("notes_full".into());
            };
            if app.get_webview_window(&label(display)).is_none() {
                // It asks for the strokes so far once it has loaded.
                return open(&app, display, area).map_err(|e| e.to_string());
            }
            let _ = app.emit(&format!("remote-note-{display}"), addition);
            Ok(())
        }
        Note::Clear => {
            for display in board.clear() {
                if let Some(window) = app.get_webview_window(&label(display)) {
                    let _ = window.destroy();
                }
            }
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(id: u32, points: Vec<[f32; 2]>) -> StrokePart {
        StrokePart {
            id,
            color: 0xffff_0000,
            width: 9.0,
            points,
        }
    }

    #[test]
    fn strokes_grow_and_stay_within_bounds() {
        let board = Board::default();
        board.add(1, part(5, vec![[0.1, 0.2]])).unwrap();
        let more = board.add(1, part(5, vec![[f32::NAN, 7.0]])).unwrap();
        assert_eq!(more.from, 1);
        board.add(1, part(6, vec![[0.5, 0.5]])).unwrap();
        board.add(2, part(6, vec![[0.5, 0.5]])).unwrap();
        let strokes = board.strokes(1);
        assert_eq!(strokes[0].points, [[0.1, 0.2], [0.0, 1.0]]);
        assert_eq!((strokes[0].color, strokes[0].width), (0xff_0000, 0.05));
        assert_eq!((strokes.len(), board.strokes(2).len()), (2, 1));
        assert_eq!(board.clear(), [1, 2]);
        assert!(board.strokes(1).is_empty());
    }

    #[test]
    fn a_flood_of_strokes_is_stopped() {
        let board = Board::default();
        let big = vec![[0.5, 0.5]; MAX_POINTS];
        assert!(board.add(1, part(1, big)).is_some());
        assert!(board.add(2, part(2, vec![[0.5, 0.5]])).is_none());
        board.clear();
        for id in 0..MAX_STROKES as u32 {
            assert!(board.add(1, part(id, vec![])).is_some());
        }
        assert!(board.add(1, part(u32::MAX, vec![])).is_none());
    }
}
