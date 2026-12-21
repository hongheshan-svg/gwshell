//! A phone does not start apps with the system.

#[tauri::command]
pub async fn autostart_enabled() -> Result<bool, String> {
    Ok(false)
}

#[tauri::command]
pub async fn autostart_set(_on: bool) -> Result<(), String> {
    Err("not on this device".into())
}
