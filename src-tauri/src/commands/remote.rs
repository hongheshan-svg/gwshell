use crate::remote::apps::App;
use crate::remote::bulk::{self, Conflict, Listing};
use crate::remote::host::{self, Permissions};
use crate::remote::log::{self, Visit};
use crate::remote::manager::{
    unlock_key, Connecting, HostOptions, HostStatus, Request, ViewWindow, Visitor,
};
use crate::remote::notes::Stroke;
use crate::remote::protocol::{Control, PowerAction};
use crate::remote::saving::{self, Saving};
use crate::remote::servers::Servers;
use crate::remote::terminal::TerminalInput;
use crate::state::{find_session, AppState};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
#[cfg(desktop)]
use tauri::{WebviewUrl, WebviewWindowBuilder, WindowEvent};

#[tauri::command]
pub async fn remote_host_status(state: State<'_, Arc<AppState>>) -> Result<HostStatus, String> {
    state.remote.host_status(state.inner()).await
}

#[tauri::command]
pub async fn remote_host_configure(
    options: HostOptions,
    password: Option<String>,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    state
        .remote
        .configure_host(state.inner(), &app_handle, options, password)
        .await
}

#[tauri::command]
pub async fn remote_host_disconnect(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.disconnect_controller();
    Ok(())
}

/// Who is waiting to be let in, if anyone.
#[tauri::command]
pub async fn remote_host_request(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<Request>, String> {
    Ok(state.remote.request())
}

#[tauri::command]
pub async fn remote_host_answer(
    id: u64,
    accept: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.answer(id, accept);
    Ok(())
}

/// Choose the next one-time password instead of getting a random one.
#[tauri::command]
pub async fn remote_host_choose_code(
    code: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.choose_code(code).await
}

#[derive(Serialize)]
pub struct PlannedPower {
    action: PowerAction,
    left_ms: u64,
}

/// Whether a visitor has told this computer to go off later.
#[tauri::command]
pub async fn remote_host_power_plan(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<PlannedPower>, String> {
    Ok(state.remote.timer.plan().map(|plan| PlannedPower {
        action: plan.action,
        left_ms: plan.left().as_millis() as u64,
    }))
}

#[tauri::command]
pub async fn remote_host_power_cancel(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.timer.cancel();
    Ok(())
}

/// Replace the one-time password.
#[tauri::command]
pub async fn remote_host_renew_code(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.renew_code();
    Ok(())
}

/// Replace the device code; the old one stops working.
#[tauri::command]
pub async fn remote_host_new_device_code(
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    state
        .remote
        .new_device_code(state.inner(), &app_handle)
        .await
}

/// Whether the monitors may be dimmed during the privacy screen.
#[tauri::command]
pub async fn remote_dim_status(
    state: State<'_, Arc<AppState>>,
) -> Result<crate::remote::dim_setting::DimStatus, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || crate::remote::dim_setting::status(&state.db))
        .await
        .map_err(|e| e.to_string())?
}

/// Whoever controls this computer must not switch it on for themselves.
#[tauri::command]
pub async fn remote_dim_set(on: bool, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.check_unguarded().await?;
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || crate::remote::dim_setting::save(&state.db, on))
        .await
        .map_err(|e| e.to_string())?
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
    how: Connecting,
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
    // A device of "My devices" needs no password; its host names a member.
    let password = if code.starts_with(crate::remote::member_sessions::PREFIX) {
        String::new()
    } else {
        // A visitor may go on to another computer only with a password they
        // know themselves, not with the one saved here.
        if !password.as_ref().is_some_and(|p| !p.is_empty()) {
            state.remote.check_unguarded().await?;
        }
        password
            .or(session.password)
            .filter(|p| !p.is_empty())
            .ok_or("password_required")?
    };
    let (events, exit) = (app_handle.clone(), app_handle);
    let event_name = format!("remote-event-{tab_id}");
    let exit_name = format!("remote-exit-{tab_id}");
    state
        .remote
        .connect(
            state.inner(),
            tab_id,
            &code,
            session.direct_address,
            &password,
            how,
            move |message| {
                let _ = events.emit(&event_name, message);
            },
            move |frame| frames.send(InvokeResponseBody::Raw(frame)).is_ok(),
            move |ending| {
                let _ = exit.emit(&exit_name, ending);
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

/// A piece of the microphone: raw 16-bit mono samples at 48 kHz.
#[tauri::command]
pub async fn remote_mic_send(
    request: tauri::ipc::Request<'_>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let tab_id = request.headers().get("tab-id");
    let tab_id = tab_id.and_then(|id| id.to_str().ok()).ok_or("no id")?;
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else {
        return Err("expected raw data".into());
    };
    state.remote.send_mic(tab_id, data)
}

#[tauri::command]
pub async fn remote_disconnect(
    tab_id: String,
    coming_back: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.disconnect(&tab_id, coming_back);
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

/// The programs installed on the host.
#[tauri::command]
pub async fn remote_apps_list(
    tab_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<App>, String> {
    state.remote.list_apps(&tab_id).await
}

/// Start one of them, by the id the list gave.
#[tauri::command]
pub async fn remote_apps_start(
    tab_id: String,
    id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.start_app(&tab_id, id).await
}

/// Bytes done, and all of them if known.
type Progress = Channel<(u64, Option<u64>)>;

/// Returns the path of the new file on the host. Repeating an upload that was
/// interrupted continues it.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn remote_file_upload(
    tab_id: String,
    transfer_id: String,
    local_path: PathBuf,
    remote_dir: String,
    name: Option<String>,
    conflict: Conflict,
    progress: Progress,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let report = move |done, total| {
        let _ = progress.send((done, total));
    };
    state
        .remote
        .upload(
            &tab_id,
            transfer_id,
            &local_path,
            remote_dir,
            name,
            conflict,
            &report,
        )
        .await
}

#[tauri::command]
pub async fn remote_file_download(
    tab_id: String,
    transfer_id: String,
    remote_path: String,
    local_path: PathBuf,
    progress: Progress,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let report = move |done, total| {
        let _ = progress.send((done, total));
    };
    state
        .remote
        .download(&tab_id, transfer_id, remote_path, &local_path, &report)
        .await
}

/// Make a folder called `name`, or numbered if taken, for a download.
#[tauri::command]
pub async fn remote_local_dir(parent: PathBuf, name: String) -> Result<PathBuf, String> {
    tokio::task::spawn_blocking(move || bulk::new_local_dir(&parent, &name))
        .await
        .map_err(|e| e.to_string())?
}

/// Download what is in a folder into the local folder `into`.
#[tauri::command]
pub async fn remote_dir_download(
    tab_id: String,
    transfer_id: String,
    remote_path: String,
    into: PathBuf,
    progress: Progress,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let report = move |done, total| {
        let _ = progress.send((done, total));
    };
    state
        .remote
        .download_dir(&tab_id, transfer_id, remote_path, &into, &report)
        .await
}

/// Stop a transfer; `keep` leaves the unfinished copy to continue from.
#[tauri::command]
pub async fn remote_file_stop(
    tab_id: String,
    transfer_id: String,
    keep: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state
        .remote
        .stop_transfer(&tab_id, &transfer_id, keep)
        .await;
    Ok(())
}

#[tauri::command]
pub async fn remote_file_make_dir(
    tab_id: String,
    remote_dir: String,
    name: String,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    state.remote.make_dir(&tab_id, remote_dir, name).await
}

#[tauri::command]
pub async fn remote_file_rename(
    tab_id: String,
    path: String,
    name: String,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    state.remote.rename(&tab_id, path, name).await
}

/// Delete a file, or a folder with everything in it, for good.
#[tauri::command]
pub async fn remote_file_delete(
    tab_id: String,
    path: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.delete(&tab_id, path).await
}

/// Turn on a computer in the local network by its hardware addresses.
#[tauri::command]
pub async fn remote_wake(addresses: Vec<String>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || crate::remote::wake::wake(&addresses))
        .await
        .map_err(|e| e.to_string())?
}

/// Ask the user's other saved computers to wake one in their own network.
/// How many of them sent the packets.
#[tauri::command]
pub async fn remote_wake_helpers(
    addresses: Vec<String>,
    session_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<usize, String> {
    state
        .remote
        .wake_through_helpers(state.inner(), &session_id, addresses)
        .await
}

#[tauri::command]
pub async fn remote_servers(state: State<'_, Arc<AppState>>) -> Result<Servers, String> {
    state.remote.servers(state.inner()).await
}

/// Use other relay and lookup servers; ends every remote session.
#[tauri::command]
pub async fn remote_set_servers(
    servers: Servers,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    state
        .remote
        .set_servers(state.inner(), &app_handle, servers)
        .await
}

/// Make a port the host can reach available on this computer.
#[tauri::command]
pub async fn remote_forward_start(
    tab_id: String,
    local_port: u16,
    host: String,
    port: u16,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state
        .remote
        .start_forward(&tab_id, local_port, host, port)
        .await
}

#[tauri::command]
pub async fn remote_forward_stop(
    tab_id: String,
    local_port: u16,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.stop_forward(&tab_id, local_port);
    Ok(())
}

/// Open a terminal on the host. `output` gets raw bytes, then an empty piece
/// once it has ended.
#[tauri::command]
pub async fn remote_terminal_open(
    tab_id: String,
    terminal_id: String,
    cols: u16,
    rows: u16,
    output: Channel<InvokeResponseBody>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let show = move |data| output.send(InvokeResponseBody::Raw(data)).is_ok();
    state
        .remote
        .open_terminal(&tab_id, terminal_id, cols, rows, show)
        .await
}

/// The caller sends one piece at a time, so they stay in order.
#[tauri::command]
pub async fn remote_terminal_write(
    terminal_id: String,
    data: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    for piece in data.as_bytes().chunks(16 * 1024) {
        let input = TerminalInput::Data(piece.to_vec());
        state.remote.terminal_input(&terminal_id, input).await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn remote_terminal_resize(
    terminal_id: String,
    cols: u16,
    rows: u16,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let input = TerminalInput::Resize { cols, rows };
    state.remote.terminal_input(&terminal_id, input).await
}

#[tauri::command]
pub async fn remote_terminal_close(
    terminal_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.close_terminal(&terminal_id);
    Ok(())
}

/// Unlock the host's screen with its system password, or the saved one.
/// Returns whether there was a password to send; if it was right, the host
/// reports being unlocked.
#[tauri::command]
pub async fn remote_unlock(
    tab_id: String,
    session_id: String,
    password: Option<String>,
    remember: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<bool, String> {
    state
        .remote
        .unlock(state.inner(), &tab_id, session_id, password, remember)
        .await
}

#[derive(serde::Serialize)]
pub struct PresenceInfo {
    /// What this computer confirms with: `touch_id`, `hello`, or none.
    kind: Option<&'static str>,
    enabled: bool,
}

/// Whether unlocking with a saved password asks for this computer's
/// fingerprint or login first, and whether it can.
#[tauri::command]
pub async fn remote_presence(state: State<'_, Arc<AppState>>) -> Result<PresenceInfo, String> {
    let (kind, enabled) = state.remote.presence_info(state.inner()).await?;
    Ok(PresenceInfo { kind, enabled })
}

/// Switching it off asks for the confirmation too.
#[tauri::command]
pub async fn remote_presence_set(
    enabled: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.set_presence(state.inner(), enabled).await
}

#[tauri::command]
pub async fn remote_unlock_saved(
    session_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<bool, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let saved = state.db.load_app_setting_key(&unlock_key(&session_id))?;
        Ok(saved.is_some())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn remote_unlock_forget(
    session_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.delete_app_setting_key(&unlock_key(&session_id)))
        .await
        .map_err(|e| e.to_string())?
}

/// A phone has one window only.
#[cfg(mobile)]
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn remote_window_open(
    _tab_id: String,
    _display: u32,
    _mini: bool,
    _title: String,
    _aspect: f64,
    _setup: serde_json::Value,
) -> Result<(), String> {
    Err("not on this device".into())
}

/// Open a window for one display of a session, or the mini window. `setup`
/// is handed to its page as it is.
#[cfg(desktop)]
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn remote_window_open(
    tab_id: String,
    display: u32,
    mini: bool,
    title: String,
    aspect: f64,
    setup: serde_json::Value,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    let open = state.remote.windows(&tab_id);
    if let Some(known) = open
        .iter()
        .find(|w| w.display == display || (mini && w.mini))
    {
        if let Some(window) = app_handle.get_webview_window(&known.label) {
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        return Ok(());
    }
    let label = ["remote-view-", &uuid::Uuid::new_v4().to_string()].concat();
    let aspect = if aspect.is_finite() {
        aspect.clamp(0.2, 5.0)
    } else {
        1.6
    };
    let width = if mini { 480.0 } else { 1280.0 };
    let mut builder =
        WebviewWindowBuilder::new(&app_handle, &label, WebviewUrl::App("index.html".into()))
            .title(title)
            .initialization_script(format!("window.__GWSHELL_VIEW__={setup};"))
            .inner_size(width, width / aspect)
            .min_inner_size(240.0, 135.0)
            .always_on_top(mini);
    // Each further display goes to a further monitor, as far as there are any.
    if !mini {
        let here = window.current_monitor().ok().flatten();
        let monitors = window.available_monitors().unwrap_or_default();
        let free = monitors
            .iter()
            .filter(|m| {
                here.as_ref()
                    .is_some_and(|here| here.position() != m.position())
            })
            .nth(open.iter().filter(|w| !w.mini).count());
        if let Some(monitor) = free {
            let at = monitor.position().to_logical::<f64>(monitor.scale_factor());
            builder = builder.position(at.x + 40.0, at.y + 40.0);
        }
    }
    state.remote.add_window(ViewWindow {
        label: label.clone(),
        session: tab_id.clone(),
        display,
        mini,
    });
    let built = builder.build().map_err(|e| e.to_string());
    let (remote, app) = (state.remote.clone(), app_handle.clone());
    let report = move |tab: &str| {
        let _ = app.emit(&format!("remote-windows-{tab}"), remote.windows(tab));
    };
    let remote = state.remote.clone();
    match built {
        Ok(view) => {
            report(&tab_id);
            view.on_window_event(move |event| {
                if matches!(event, WindowEvent::Destroyed) {
                    if let Some(tab) = remote.window_closed(&label) {
                        report(&tab);
                    }
                }
            });
            Ok(())
        }
        Err(error) => {
            remote.window_closed(&label);
            Err(error)
        }
    }
}

/// The windows open for a session. Changes come as `remote-windows` events.
#[tauri::command]
pub async fn remote_windows(
    tab_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<ViewWindow>, String> {
    Ok(state.remote.windows(&tab_id))
}

/// Close the windows of a session: all of them, or only the mini window.
#[tauri::command]
pub async fn remote_windows_close(
    tab_id: String,
    mini_only: bool,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    for view in state.remote.windows(&tab_id) {
        if mini_only && !view.mini {
            continue;
        }
        if let Some(window) = app_handle.get_webview_window(&view.label) {
            let _ = window.destroy();
        }
    }
    Ok(())
}

/// Called by such a window: `frames` gets its pictures from now on. Returns
/// the number to start the video with.
#[tauri::command]
pub async fn remote_view_open(
    tab_id: String,
    frames: Channel<InvokeResponseBody>,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
) -> Result<u8, String> {
    state
        .remote
        .open_view(&tab_id, window.label(), move |frame| {
            frames.send(InvokeResponseBody::Raw(frame)).is_ok()
        })
}

/// What has been drawn on a display of this computer.
#[tauri::command]
pub async fn remote_notes(
    display: u32,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<Stroke>, String> {
    Ok(state.remote.notes.strokes(display))
}

/// Who controls this computer right now.
#[tauri::command]
pub async fn remote_host_controller(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<Visitor>, String> {
    Ok(state.remote.visitor())
}

/// Offer files and folders of this computer to whoever controls it, if they
/// have access to files.
#[tauri::command]
pub async fn remote_host_offer(
    paths: Vec<PathBuf>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.offer(paths)
}

/// Where to put a file the host offers, without replacing anything.
#[tauri::command]
pub async fn remote_local_file(parent: PathBuf, name: String) -> Result<PathBuf, String> {
    tokio::task::spawn_blocking(move || bulk::free_path(&parent, &name))
        .await
        .map_err(|e| e.to_string())?
}

/// Show a downloaded file or folder in the system's file manager.
#[tauri::command]
pub async fn remote_reveal(path: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || tauri_plugin_opener::reveal_item_in_dir(path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Make the mini window of a session see-through: 1 is solid.
#[tauri::command]
pub async fn remote_mini_opacity(
    tab_id: String,
    opacity: f64,
    state: State<'_, Arc<AppState>>,
    app_handle: AppHandle,
) -> Result<(), String> {
    let windows = state.remote.windows(&tab_id);
    let Some(mini) = windows.iter().find(|w| w.mini) else {
        return Ok(());
    };
    let Some(window) = app_handle.get_webview_window(&mini.label) else {
        return Ok(());
    };
    // Any less and it could not be found again.
    let opacity = if opacity.is_finite() {
        opacity.clamp(0.2, 1.0)
    } else {
        1.0
    };
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            if let Err(error) = crate::window::set_opacity(&target, opacity) {
                eprintln!("[remote] window opacity: {error}");
            }
        })
        .map_err(|e| e.to_string())
}

/// Who has been connected to this computer, latest first.
#[tauri::command]
pub async fn remote_host_log(state: State<'_, Arc<AppState>>) -> Result<Vec<Visit>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || log::load(&state.db))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn remote_host_log_clear(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    // Or visitors could remove their own traces.
    state.remote.check_unguarded().await?;
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || log::clear(&state.db))
        .await
        .map_err(|e| e.to_string())?
}

/// Make a file for a screenshot or recording in the user's folder for those.
#[tauri::command]
pub async fn remote_save_begin(kind: saving::Kind, title: String) -> Result<Saving, String> {
    tokio::task::spawn_blocking(move || saving::begin(kind, &title))
        .await
        .map_err(|e| e.to_string())?
}

/// The next piece: raw bytes, with the id in a header.
#[tauri::command]
pub async fn remote_save_append(request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let id = request.headers().get("saving-id");
    let id = id
        .and_then(|id| id.to_str().ok())
        .ok_or("no id")?
        .to_string();
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else {
        return Err("expected raw data".into());
    };
    let data = data.clone();
    tokio::task::spawn_blocking(move || saving::append(&id, &data))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn remote_save_finish(id: String) -> Result<(), String> {
    // Closing a file may take a while on a network drive.
    tokio::task::spawn_blocking(move || saving::finish(&id))
        .await
        .map_err(|e| e.to_string())
}
