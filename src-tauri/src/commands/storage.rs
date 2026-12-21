#[path = "asset_io.rs"]
mod asset_io;
#[path = "full_backup.rs"]
mod full_backup;

use crate::crypto;
use crate::session::{self, SessionConfig};
use crate::ssh_config;
use crate::state::{redacted_sessions_for_frontend, AppState};
use std::collections::HashSet;
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub async fn save_app_settings(
    value: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.save_app_settings(&value))
        .await
        .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn load_app_settings(state: State<'_, Arc<AppState>>) -> Result<Option<String>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.load_app_settings())
        .await
        .map_err(|e| format!("task join: {}", e))?
}

/// Append a chunk of terminal output to this session's daily log file under
/// `{data_local_dir}/gwshell/logs/{name}-{YYYY-MM-DD}.log`. The session name is
/// sanitized so it can't escape the logs directory or hit reserved characters.
#[tauri::command]
pub async fn append_session_log(session_name: String, data: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let safe: String = session_name
            .chars()
            .map(|c| {
                if r#"\/:*?"<>|"#.contains(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let safe = safe.trim().trim_matches('.');
        let name = if safe.is_empty() { "session" } else { safe };
        let dir = crate::paths::data_local_dir()
            .ok_or("Cannot determine data directory")?
            .join("gwshell")
            .join("logs");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-{}.log", name, chrono_date_today()));
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        // Logs hold everything the remote echoed (tokens, secrets printed by
        // commands): keep them owner-only on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            opts.mode(0o600);
        }
        let mut f = opts.open(&path).map_err(|e| e.to_string())?;
        // `mode` only applies on create; tighten logs written by older builds.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

// ---- Command History Commands ----

#[tauri::command]
pub async fn get_command_history(
    limit: u32,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<crate::history::HistoryEntry>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || Ok(state.db.load_command_history(limit)))
        .await
        .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn save_command_history(
    command: String,
    cwd: Option<String>,
    scope: Option<String>,
    session_type: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    let cwd = cwd.unwrap_or_default();
    let scope = scope.unwrap_or_default();
    let session_type = session_type.unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        state
            .db
            .save_command_history(&command, &cwd, &scope, &session_type);
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

// ---- Snippet Commands ----

#[tauri::command]
pub async fn save_snippet(
    id: String,
    data: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.save_snippet(&id, &data))
        .await
        .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn get_snippets(state: State<'_, Arc<AppState>>) -> Result<Vec<String>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.get_snippets())
        .await
        .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn delete_snippet(id: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || state.db.delete_snippet(&id))
        .await
        .map_err(|e| format!("task join: {}", e))?
}

// ---- Storage Operations ----

#[tauri::command]
pub async fn export_sessions_data(
    path: String,
    session_ids: Option<Vec<String>>,
    format: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<usize, String> {
    let full = format
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("full"));
    if full {
        // It holds every secret, and a visitor could take it along.
        state.remote.check_unguarded().await?;
    }
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let mut sessions = state.db.get_sessions()?;
        // The devices of "My devices" belong to this computer's list.
        sessions.retain(|s| !crate::remote::member_sessions::is_member_session(s));
        if let Some(ids) = session_ids {
            let allow: HashSet<String> = ids.into_iter().collect();
            sessions.retain(|s| allow.contains(&s.id));
        }
        if full {
            // Sessions from the DB are already decrypted; bundle them with
            // their secrets and key files into a sealed full backup.
            let content = full_backup::build(&sessions, full_backup::read_key_file)?;
            write_owner_only(&path, &content)?;
            return Ok(sessions.len());
        }
        let is_csv = format
            .as_deref()
            .map(|f| f.eq_ignore_ascii_case("csv"))
            .unwrap_or_else(|| path.to_ascii_lowercase().ends_with(".csv"));
        let content = if is_csv {
            asset_io::export_sessions_to_csv(&sessions)
        } else {
            asset_io::export_sessions_to_json(&sessions)?
        };
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        Ok(sessions.len())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn export_assets_csv_template(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        std::fs::write(&path, asset_io::csv_template()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn import_sessions_data(
    path: String,
    state: State<'_, Arc<AppState>>,
) -> Result<usize, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;

        if let Some(mut backup) = full_backup::parse(&raw)? {
            let keys_dir = crate::paths::data_local_dir()
                .ok_or("Cannot determine data directory")?
                .join("gwshell")
                .join("keys");
            full_backup::restore_key_files(&mut backup.sessions, &backup.keys, &keys_dir, |p| {
                std::path::PathBuf::from(ssh_config::expand_tilde(p))
            })?;
            let existing = state.sessions.lock().clone();
            let mut merged = backup.sessions;
            for session in &mut merged {
                // Secrets in the backup win; fields it left unset keep what
                // this machine already stores for the same session.
                session.merge_secrets_from(existing.iter().find(|s| s.id == session.id));
            }
            return persist_imported(&state, merged);
        }

        let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw).trim_start();
        let is_csv = path.to_ascii_lowercase().ends_with(".csv")
            || (!trimmed.starts_with('[') && !trimmed.starts_with('{'));
        let imported = if is_csv {
            asset_io::parse_sessions_from_csv(&raw, &chrono_date_today())?
        } else {
            asset_io::parse_sessions_from_json(&raw)?
        };

        let existing = state.sessions.lock().clone();
        let sessions = &existing;
        let mut merged = Vec::with_capacity(imported.len());
        for mut session in imported {
            // Exports never contain secrets, so re-importing a backup over existing
            // sessions must preserve stored credentials. For CSV rows (which carry
            // no id), match by (name, host, port) so repeated CSV imports update
            // in-place instead of duplicating entries or losing saved passwords.
            let matched = sessions.iter().find(|s| s.id == session.id).or_else(|| {
                if is_csv {
                    sessions.iter().find(|s| {
                        s.name == session.name && s.host == session.host && s.port == session.port
                    })
                } else {
                    None
                }
            });
            if let Some(prev) = matched {
                session.id = prev.id.clone();
                session.merge_secrets_from(Some(prev));
            }
            merged.push(session);
        }
        persist_imported(&state, merged)
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

/// Import hosts from an OpenSSH client config as SSH session assets.
///
/// `path` defaults to `~/.ssh/config`. Hosts whose alias matches an existing
/// session name are skipped (idempotent re-import). Returns the number of
/// sessions actually created.
#[tauri::command]
pub async fn import_ssh_config(
    path: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<usize, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let config_path = match path {
            Some(p) => std::path::PathBuf::from(p),
            None => dirs::home_dir()
                .ok_or("Cannot determine home directory")?
                .join(".ssh")
                .join("config"),
        };
        let content = std::fs::read_to_string(&config_path)
            .map_err(|e| format!("{}: {}", config_path.display(), e))?;
        let hosts = ssh_config::parse_ssh_config(&content);

        let mut imported = 0usize;
        let mut sessions = state.sessions.lock();
        for h in hosts {
            if sessions.iter().any(|s| s.name == h.alias) {
                continue;
            }
            let auth_method = if h.identity_file.is_some() {
                session::AuthMethod::PublicKey
            } else {
                session::AuthMethod::Password
            };
            let config = SessionConfig {
                name: h.alias.clone(),
                host: Some(h.host_name.unwrap_or(h.alias)),
                port: h.port,
                username: h.user,
                auth_method,
                private_key_path: h.identity_file.map(|p| ssh_config::expand_tilde(&p)),
                jump_host: h.jump_host,
                jump_port: h.jump_port,
                jump_username: h.jump_user,
                group: Some("SSH Config".to_string()),
                created_at: Some(chrono_date_today()),
                ..Default::default()
            };
            state.db.save_session(&config)?;
            sessions.push(config);
            imported += 1;
        }
        Ok(imported)
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

/// Save imported sessions, then refresh the in-memory cache from the DB.
///
/// The per-session SQLite + OS-keyring writes run WITHOUT holding
/// `state.sessions`: a large import (or a slow keychain) would otherwise stall
/// every connect / list call queued behind that lock until the import ends.
/// The cache is reloaded even when a save fails, so it never drifts from what
/// actually reached the DB.
fn persist_imported(
    state: &Arc<AppState>,
    mut imported: Vec<SessionConfig>,
) -> Result<usize, String> {
    // Another computer's list of devices means nothing here.
    imported.retain(|s| !crate::remote::member_sessions::is_member_session(s));
    let count = imported.len();
    let saved = imported
        .iter()
        .try_for_each(|session| state.db.save_session(session));
    let reloaded = state
        .db
        .get_sessions()
        .map(|fresh| *state.sessions.lock() = fresh);
    saved?;
    reloaded?;
    Ok(count)
}

/// Write a file readable only by the owner on Unix (full backups hold secrets).
fn write_owner_only(path: &str, content: &str) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(content.as_bytes()).map_err(|e| e.to_string())
}

/// Today's date as `YYYY-MM-DD` without pulling in a date crate: civil-date
/// conversion from the Unix epoch (Howard Hinnant's algorithm).
fn chrono_date_today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{:04}-{:02}-{:02}", year, month, day)
}

#[tauri::command]
pub async fn clear_local_data(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        state.db.clear_all_sessions()?;
        state.sessions.lock().clear();
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

// ---- Session Management Commands ----
//
// All commands go through `spawn_blocking` so none can stall the WebView main
// UI thread while `save_session` or `import_*` holds `state.sessions` across
// SQLite / OS-keyring I/O.

#[tauri::command]
pub async fn save_session(
    mut config: SessionConfig,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        // Hold the cache lock across merge + persist so a concurrent save of
        // the same session can't interleave and resurrect/lose a secret.
        let mut sessions = state.sessions.lock();
        // The WebView only has redacted copies: unset secrets mean "unchanged".
        config.merge_secrets_from(sessions.iter().find(|s| s.id == config.id));
        state.db.save_session(&config)?;
        if let Some(existing) = sessions.iter_mut().find(|s| s.id == config.id) {
            *existing = config;
        } else {
            sessions.push(config);
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

#[tauri::command]
pub async fn get_sessions(state: State<'_, Arc<AppState>>) -> Result<Vec<SessionConfig>, String> {
    // Offload lock acquisition off the main UI thread so a concurrent
    // save_session / import_* (which holds `sessions` across SQLite + keyring
    // I/O) can never stall the WebView event loop.
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let sessions = state.sessions.lock();
        redacted_sessions_for_frontend(&sessions)
    })
    .await
    .map_err(|e| format!("task join: {}", e))
}

#[tauri::command]
pub async fn delete_session(
    session_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        // Only drop from the in-memory cache if the DB delete actually succeeded,
        // otherwise the session reappears on next launch (cache/DB divergence).
        state.db.delete_session(&session_id)?;
        let unlock_key = crate::remote::manager::unlock_key(&session_id);
        state.db.delete_app_setting_key(&unlock_key)?;
        state.sessions.lock().retain(|s| s.id != session_id);
        Ok(())
    })
    .await
    .map_err(|e| format!("task join: {}", e))?
}

/// Whether credentials can be encrypted at rest on this machine. When false, the
/// frontend warns the user that saved passwords/TOTP secrets are stored
/// unencrypted (no OS keyring backend is available).
#[tauri::command]
pub async fn secret_storage_available() -> bool {
    tokio::task::spawn_blocking(crypto::secret_storage_available)
        .await
        .unwrap_or(false)
}
