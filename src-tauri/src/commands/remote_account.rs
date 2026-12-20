//! Signing in with an account so that one's computers find each other. The
//! token stays in the backend; the window only sees what to show.

use crate::remote::manager::AccountView;
use crate::state::AppState;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub async fn remote_account(state: State<'_, Arc<AppState>>) -> Result<AccountView, String> {
    state.remote.account_view(state.inner()).await
}

/// Open the sign-in page in the browser.
#[tauri::command]
pub async fn remote_account_login(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.account_login(state.inner(), &app).await
}

#[tauri::command]
pub async fn remote_account_refresh(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.account_refresh(state.inner()).await
}

/// Ask the computer with this endpoint id to take this one in.
#[tauri::command]
pub async fn remote_account_ask(
    endpoint: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.account_ask(state.inner(), endpoint).await
}

/// Whether the code on this screen is the same as on the other computer.
#[tauri::command]
pub async fn remote_account_answer(
    same: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    state.remote.account_answer(same).await
}

#[tauri::command]
pub async fn remote_account_logout(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.account_logout(state.inner()).await
}

/// Delete the account and its computers on the login server.
#[tauri::command]
pub async fn remote_account_delete(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.remote.account_delete(state.inner()).await
}
