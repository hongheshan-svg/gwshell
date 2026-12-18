use crate::remote::bulk::Listing;
use crate::remote::host::{self, Permissions};
use crate::remote::manager::HostStatus;
use crate::remote::protocol::Control;
use crate::state::{find_session, AppState};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, State};

#[tauri::command]
pub async fn remote_host_status(state: State<'_, Arc<AppState>>) -> Result<HostStatus, String> {
    state.remote.host_status(state.inner()).await
}

#[tauri::command]
pub async fn remote_host_configure(
    enabled: bool,
    password: Option<String>,
    sync_clipboard: bool,
    allow_files: bool,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    state
        .remote
        .configure_host(
            state.inner(),
            &app_handle,
            enabled,
            password,
            sync_clipboard,
            allow_files,
        )
        .await
}

#[tauri::command]
pub async fn remote_host_disconnect(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.disconnect_controller();
    Ok(())
}

/// Ask the OS for whatever the host still lacks.
#[tauri::command]
pub async fn remote_host_request_permissions() -> Result<Permissions, String> {
    tokio::task::spawn_blocking(|| host::permissions(true))
        .await
        .map_err(|e| e.to_string())
}

/// Connect as controller to a saved device. `password` overrides the stored
/// one, which never leaves the backend. `frames` receives raw header + Annex-B payloads, plus sound
/// (see `receive_audio`); everything else arrives as `remote-event-{tab}` and `remote-exit-{tab}`.
#[tauri::command]
pub async fn remote_connect(
    tab_id: String,
    session_id: String,
    password: Option<String>,
    frames: Channel<InvokeResponseBody>,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<String, String> {
    // "Save and connect" opens the tab while the save is still in progress.
    let mut session = find_session(state.inner(), &session_id).await;
    for _ in 0..20 {
        if session.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        session = find_session(state.inner(), &session_id).await;
    }
    let session = session.ok_or("session not found")?;
    let code = session.host.unwrap_or_default();
    let password = password
        .or(session.password)
        .filter(|p| !p.is_empty())
        .ok_or("password_required")?;
    let (events, exit) = (app_handle.clone(), app_handle);
    let event_name = format!("remote-event-{tab_id}");
    let exit_name = format!("remote-exit-{tab_id}");
    state
        .remote
        .connect(
            state.inner(),
            tab_id,
            &code,
            &password,
            true,
            move |message| {
                let _ = events.emit(&event_name, message);
            },
            move |frame| frames.send(InvokeResponseBody::Raw(frame)).is_ok(),
            move || {
                let _ = exit.emit(&exit_name, ());
            },
        )
        .await
}

#[tauri::command]
pub async fn remote_send(
    tab_id: String,
    messages: Vec<Control>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    for message in messages {
        state.remote.send(&tab_id, message)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn remote_disconnect(
    tab_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.disconnect(&tab_id);
    Ok(())
}

/// List a directory on the host; without a path, its home directory.
#[tauri::command]
pub async fn remote_file_list(
    tab_id: String,
    path: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<Listing, String> {
    state.remote.list_files(&tab_id, path).await
}

/// Returns the path of the new file on the host. `progress` gets byte counts.
#[tauri::command]
pub async fn remote_file_upload(
    tab_id: String,
    transfer_id: String,
    local_path: PathBuf,
    remote_dir: String,
    progress: Channel<u64>,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let report = move |done| {
        let _ = progress.send(done);
    };
    state
        .remote
        .upload(&tab_id, transfer_id, &local_path, remote_dir, report)
        .await
}

#[tauri::command]
pub async fn remote_file_download(
    tab_id: String,
    transfer_id: String,
    remote_path: String,
    local_path: PathBuf,
    progress: Channel<u64>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let report = move |done| {
        let _ = progress.send(done);
    };
    state
        .remote
        .download(&tab_id, transfer_id, remote_path, &local_path, report)
        .await
}

/// Download a folder as `name` into the local folder `local_dir`.
#[tauri::command]
pub async fn remote_dir_download(
    tab_id: String,
    transfer_id: String,
    remote_path: String,
    name: String,
    local_dir: PathBuf,
    progress: Channel<u64>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let report = move |done| {
        let _ = progress.send(done);
    };
    state
        .remote
        .download_dir(&tab_id, transfer_id, remote_path, &name, &local_dir, report)
        .await
}

#[tauri::command]
pub async fn remote_file_cancel(
    transfer_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.cancel_transfer(&transfer_id);
    Ok(())
}
