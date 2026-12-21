//! A phone has no global keys.

#[tauri::command]
pub async fn boss_key_set(key: Option<String>) -> Result<(), String> {
    match key {
        Some(_) => Err("not on this device".into()),
        None => Ok(()),
    }
}
