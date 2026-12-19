//! A key that makes every window of the app vanish, and brings them back.

use parking_lot::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

/// The registered key.
static KEY: Mutex<Option<String>> = Mutex::new(None);
/// Labels of the windows the key has hidden.
static HIDDEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn visible(app: &AppHandle) -> Vec<(String, WebviewWindow)> {
    let mut windows: Vec<_> = app.webview_windows().into_iter().collect();
    windows.retain(|(_, window)| window.is_visible().unwrap_or(false));
    windows
}

/// Runs on the main thread.
fn toggle(app: &AppHandle) {
    let windows = visible(app);
    if windows.is_empty() {
        #[cfg(target_os = "macos")]
        let _ = app.show();
        let labels = std::mem::take(&mut *HIDDEN.lock());
        for label in labels.iter().filter(|label| *label != "main") {
            if let Some(window) = app.get_webview_window(label) {
                let _ = window.show();
            }
        }
        // Last, so that it ends up in front. If it was in the tray, that is
        // where it stays, unless there is nothing else to bring back.
        if labels.is_empty() || labels.iter().any(|label| label == "main") {
            crate::tray::show(app);
        }
    } else {
        // For the sound of remote computers, which would give it away.
        let _ = app.emit("app-hidden", ());
        *HIDDEN.lock() = windows.iter().map(|(label, _)| label.clone()).collect();
        // Hiding a single full-screen window leaves a black space on a Mac.
        #[cfg(target_os = "macos")]
        let _ = app.hide();
        #[cfg(not(target_os = "macos"))]
        for (_, window) in windows {
            let _ = window.hide();
        }
    }
}

/// Use this key from now on, or none.
#[tauri::command]
pub async fn boss_key_set(key: Option<String>, app: AppHandle) -> Result<(), String> {
    let mut current = KEY.lock();
    if *current == key {
        return Ok(());
    }
    if let Some(old) = current.take() {
        let _ = app.global_shortcut().unregister(old.as_str());
    }
    if let Some(new) = key {
        app.global_shortcut()
            .on_shortcut(new.as_str(), |app, _, event| {
                if event.state() == ShortcutState::Pressed {
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || toggle(&handle));
                }
            })
            .map_err(|e| e.to_string())?;
        *current = Some(new);
    }
    Ok(())
}
