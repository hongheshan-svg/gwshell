//! A phone has no tray and no windows to bring back: the system keeps apps.

use crate::state::{shutdown_cleanup, AppState};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

pub use crate::tray_text::english;

pub fn quit(app: &AppHandle) -> ! {
    shutdown_cleanup(app.state::<Arc<AppState>>().inner());
    app.exit(0);
    std::process::exit(0);
}

pub fn show(_app: &AppHandle) {}

#[tauri::command]
pub async fn close_main_window(_app: AppHandle) {}
