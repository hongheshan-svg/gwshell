//! Staying within reach after the window is closed.
//!
//! While others may control this computer, closing the window only hides it;
//! an icon in the tray (the menu bar on a Mac) brings it back or quits.

use crate::state::{shutdown_cleanup, AppState};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

const ICON: &str = "main";

pub fn quit(app: &AppHandle) -> ! {
    shutdown_cleanup(app.state::<Arc<AppState>>().inner());
    app.exit(0);
    std::process::exit(0);
}

/// Bring the window back.
pub fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || drop(handle.remove_tray_by_id(ICON)));
}

fn add_icon(app: &AppHandle, english: bool) -> tauri::Result<()> {
    if app.tray_by_id(ICON).is_some() {
        return Ok(());
    }
    let (open, quit_label) = if english {
        ("Open GWShell", "Quit")
    } else {
        ("打开 GWShell", "退出")
    };
    let open = MenuItem::with_id(app, "open", open, true, None::<&str>)?;
    let leave = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
    let mut icon = TrayIconBuilder::with_id(ICON)
        .tooltip("GWShell")
        .menu(&Menu::with_items(app, &[&open, &leave])?)
        // On Windows a click opens the window and a right click the menu.
        .show_menu_on_left_click(!cfg!(windows))
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|icon, event| {
            let clicked = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            );
            if clicked && cfg!(windows) {
                show(icon.app_handle());
            }
        });
    if let Some(image) = app.default_window_icon() {
        icon = icon.icon(image.clone());
    }
    icon.build(app)?;
    Ok(())
}

/// Whether the app speaks English, for texts shown by the system.
pub fn english(db: &crate::database::Database) -> bool {
    db.load_app_settings()
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|settings| Some(settings.get("language")?.as_str()?.starts_with(['e', 'E'])))
        .unwrap_or(false)
}

/// Hide the window behind an icon in the tray.
pub async fn hide(app: &AppHandle) {
    let state = app.state::<Arc<AppState>>().inner().clone();
    let english = tokio::task::spawn_blocking(move || english(&state.db)).await;
    let english = english.unwrap_or(false);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(window) = handle.get_webview_window("main") else {
            return;
        };
        // Linux may lack the library for this, which makes it panic.
        let added = catch_unwind(AssertUnwindSafe(|| add_icon(&handle, english)));
        let _ = match added {
            Ok(Ok(())) => window.hide(),
            // Without an icon there would be no way back.
            _ => window.show().and_then(|()| window.minimize()),
        };
    });
}

/// The user closes the window: hide it if this computer is to stay within
/// reach, otherwise quit.
#[tauri::command]
pub async fn close_main_window(app: AppHandle) {
    if app.state::<Arc<AppState>>().remote.stays_open() {
        hide(&app).await;
    } else {
        // Cleaning up waits for async work, which it must not do on one of
        // the threads that are to do it.
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || quit(&handle));
    }
}
