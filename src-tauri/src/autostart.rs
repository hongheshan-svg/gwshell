//! Starting with the system, so this computer can be reached after a restart.

use auto_launch::{AutoLaunch, AutoLaunchBuilder};

/// Tells the app that the system started it, not the user.
pub const ARGUMENT: &str = "--minimized";

fn entry() -> Result<AutoLaunch, String> {
    // An AppImage runs from a mount point that is gone after a restart.
    let program = std::env::var_os("APPIMAGE")
        .map(Into::into)
        .map_or_else(std::env::current_exe, Ok)
        .map_err(|e| e.to_string())?;
    AutoLaunchBuilder::new()
        .set_app_name("GWShell")
        .set_app_path(&program.to_string_lossy())
        .set_args(&[ARGUMENT])
        .build()
        .map_err(|e| e.to_string())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn autostart_enabled() -> Result<bool, String> {
    blocking(|| entry()?.is_enabled().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn autostart_set(on: bool) -> Result<(), String> {
    blocking(move || {
        let entry = entry()?;
        let done = if on { entry.enable() } else { entry.disable() };
        done.map_err(|e| e.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "changes what starts with this computer"]
    async fn starts_with_the_system_until_switched_off() {
        autostart_set(true).await.unwrap();
        assert!(autostart_enabled().await.unwrap());
        autostart_set(false).await.unwrap();
        assert!(!autostart_enabled().await.unwrap());
    }
}
