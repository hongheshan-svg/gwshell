//! "My devices": the user's own computers, which control each other without
//! a password. Everything here that shows a code or changes who is trusted
//! is refused while somebody controls this computer.

use crate::remote::manager::{DevicesView, PairingView};
use crate::state::AppState;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub async fn remote_devices(state: State<'_, Arc<AppState>>) -> Result<DevicesView, String> {
    state.remote.devices_view(state.inner()).await
}

/// Show a pairing code for a new device.
#[tauri::command]
pub async fn remote_devices_pairing_start(
    state: State<'_, Arc<AppState>>,
) -> Result<PairingView, String> {
    state.remote.start_pairing(state.inner()).await
}

#[tauri::command]
pub async fn remote_devices_pairing_stop(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.stop_pairing(state.inner()).await;
    Ok(())
}

/// Join the group of the device that shows this pairing code.
#[tauri::command]
pub async fn remote_devices_pair(
    code: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.pair_device(state.inner(), code).await
}

#[tauri::command]
pub async fn remote_devices_remove(
    member: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.remove_device(state.inner(), member).await
}

#[tauri::command]
pub async fn remote_devices_leave(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.leave_devices(state.inner()).await
}

/// Whether the devices of the list may open sessions here without a password.
#[tauri::command]
pub async fn remote_devices_allow(
    allow: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.allow_devices(state.inner(), allow).await
}

#[tauri::command]
pub async fn remote_devices_sync(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.sync_devices_now(state.inner()).await;
    Ok(())
}
