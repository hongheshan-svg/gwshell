//! Owns the shared endpoint, the host service and the controller sessions.

use super::auth::AttemptLimiter;
use super::bulk::{self, Listing};
use super::clipboard::{Clip, ClipboardSync};
use super::link::{self, Link, LinkError};
use super::protocol::{read_message, write_message, Control, RejectReason, ALPN, MAX_CONTROL_LEN};
use super::{host, rendezvous};
use crate::crypto::{decrypt_secret, encrypt_secret};
use crate::database::Database;
use crate::state::AppState;
use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, SecretKey};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

const IDENTITY_KEY: &str = "remote_identity";
const HOST_KEY: &str = "remote_host";
const HOST_EVENT: &str = "remote-host-changed";
const MIN_PASSWORD_LEN: usize = 8;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct HostConfig {
    enabled: bool,
    code: String,
    password: String,
    sync_clipboard: bool,
    allow_files: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostStatus {
    pub enabled: bool,
    pub code: String,
    pub password: String,
    pub sync_clipboard: bool,
    pub allow_files: bool,
    /// Why the host is not reachable by code, if it is not.
    pub error: Option<String>,
    pub controller: Option<String>,
    pub permissions: host::Permissions,
    pub supported: bool,
}

#[derive(Default)]
struct HostRuntime {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    controller: Option<(String, Connection)>,
    error: Option<String>,
}

#[derive(Default)]
pub struct RemoteManager {
    endpoint: tokio::sync::Mutex<Option<Endpoint>>,
    host: Mutex<HostRuntime>,
    /// Serialises start/stop/reconfigure.
    host_change: tokio::sync::Mutex<()>,
    limiter: Arc<AttemptLimiter>,
    busy: Arc<AtomicBool>,
    controllers: Mutex<HashMap<String, Controller>>,
    transfers: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
}

struct Controller {
    outgoing: mpsc::UnboundedSender<Control>,
    connection: Connection,
}

fn random_password() -> Result<String, String> {
    // No look-alikes: this gets read out loud and typed by hand.
    const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789A";
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b % 32)] as char)
        .collect())
}

fn load_config(db: &Database) -> Result<HostConfig, String> {
    let mut config: HostConfig = db
        .load_app_setting_key(HOST_KEY)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or(HostConfig {
            sync_clipboard: true,
            ..Default::default()
        });
    config.password = decrypt_secret(&config.password);
    if config.code.is_empty() || config.password.is_empty() {
        if config.code.is_empty() {
            config.code = rendezvous::new_code()?;
        }
        if config.password.is_empty() {
            config.password = random_password()?;
        }
        save_config(db, &config)?;
    }
    Ok(config)
}

fn save_config(db: &Database, config: &HostConfig) -> Result<(), String> {
    let stored = HostConfig {
        password: encrypt_secret(&config.password),
        ..config.clone()
    };
    let json = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
    db.save_app_setting_key(HOST_KEY, &json)
}

/// The long-term identity. Without a keyring it lasts for this run only.
fn load_identity(db: &Database) -> Result<SecretKey, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let stored = db.load_app_setting_key(IDENTITY_KEY)?.unwrap_or_default();
    let decoded = STANDARD
        .decode(decrypt_secret(&stored))
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    if let Some(bytes) = decoded {
        return Ok(SecretKey::from_bytes(&bytes));
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    let sealed = encrypt_secret(&STANDARD.encode(bytes));
    // An existing value we cannot read may be readable again next run.
    if stored.is_empty() && !sealed.is_empty() {
        db.save_app_setting_key(IDENTITY_KEY, &sealed)?;
    }
    Ok(SecretKey::from_bytes(&bytes))
}

async fn blocking<T: Send + 'static>(
    state: &Arc<AppState>,
    work: impl FnOnce(&Database) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || work(&state.db))
        .await
        .map_err(|e| e.to_string())?
}

fn device_name() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|key| std::env::var(key).ok())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("GWShell ({})", std::env::consts::OS))
}

/// Stable codes the frontend translates; anything else is shown as detail.
fn describe(error: LinkError) -> String {
    match error {
        LinkError::Rejected(RejectReason::WrongPassword) => "wrong_password".into(),
        LinkError::Rejected(RejectReason::TooManyAttempts) => "too_many_attempts".into(),
        LinkError::Rejected(RejectReason::Busy) => "busy".into(),
        LinkError::Rejected(RejectReason::Declined) => "declined".into(),
        LinkError::HostUnverified => "host_unverified".into(),
        LinkError::Failed(detail) => detail,
    }
}

/// Marks a message to the WebView as sound; video starts with its codec.
const AUDIO_KIND: u8 = 3;

/// Passes sound on in 20 ms pieces: `[3, 0, 0, 0]`, the big-endian number of
/// the first packet, then little-endian samples.
async fn receive_audio(connection: Connection, forward: Arc<impl Fn(Vec<u8>) -> bool>) {
    const BATCH: u32 = 4;
    let mut batch: Vec<u8> = Vec::new();
    let mut next = 0u32;
    let mut count = 0u32;
    loop {
        let received = tokio::time::timeout(Duration::from_millis(20), connection.read_datagram());
        let packet = match received.await {
            Ok(Ok(packet)) => Some(packet),
            Ok(Err(_)) => return,
            Err(_) => None,
        };
        let parsed = packet
            .as_deref()
            .and_then(|p| p.split_first_chunk::<4>())
            .map(|(sequence, samples)| (u32::from_be_bytes(*sequence), samples));
        let follows = matches!(parsed, Some((sequence, _)) if sequence == next);
        if count > 0 && (!follows || count == BATCH) {
            count = 0;
            if !forward(std::mem::take(&mut batch)) {
                return;
            }
        }
        if let Some((sequence, samples)) = parsed {
            if count == 0 {
                batch.extend_from_slice(&[AUDIO_KIND, 0, 0, 0]);
                batch.extend_from_slice(&sequence.to_be_bytes());
            }
            batch.extend_from_slice(samples);
            next = sequence.wrapping_add(1);
            count += 1;
        }
    }
}

impl RemoteManager {
    async fn endpoint(&self, state: &Arc<AppState>) -> Result<Endpoint, String> {
        let mut slot = self.endpoint.lock().await;
        if let Some(endpoint) = slot.as_ref().filter(|e| !e.is_closed()) {
            return Ok(endpoint.clone());
        }
        let identity = blocking(state, load_identity).await?;
        // No ALPNs yet: a machine that only controls others accepts nothing.
        let endpoint = tokio::time::timeout(
            Duration::from_secs(15),
            Endpoint::builder(presets::N0).secret_key(identity).bind(),
        )
        .await
        .map_err(|_| "starting the remote network timed out".to_string())?
        .map_err(|e| e.to_string())?;
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    pub async fn host_status(&self, state: &Arc<AppState>) -> Result<HostStatus, String> {
        let config = blocking(state, load_config).await?;
        let permissions = tokio::task::spawn_blocking(|| host::permissions(false))
            .await
            .map_err(|e| e.to_string())?;
        let runtime = self.host.lock();
        Ok(HostStatus {
            enabled: config.enabled,
            code: config.code,
            password: config.password,
            sync_clipboard: config.sync_clipboard,
            allow_files: config.allow_files,
            error: runtime.error.clone(),
            controller: runtime.controller.as_ref().map(|(name, _)| name.clone()),
            permissions,
            supported: host::platform().is_ok(),
        })
    }

    /// Change the host settings and bring the service in line with them.
    #[allow(clippy::too_many_arguments)]
    pub async fn configure_host(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
        enabled: bool,
        password: Option<String>,
        sync_clipboard: bool,
        allow_files: bool,
    ) -> Result<(), String> {
        if let Some(password) = &password {
            if password.chars().count() < MIN_PASSWORD_LEN {
                return Err(format!("use at least {MIN_PASSWORD_LEN} characters"));
            }
        }
        let _change = self.host_change.lock().await;
        blocking(state, move |db| {
            let mut config = load_config(db)?;
            config.enabled = enabled;
            config.sync_clipboard = sync_clipboard;
            config.allow_files = allow_files;
            if let Some(password) = password {
                config.password = password;
            }
            save_config(db, &config)
        })
        .await?;
        self.stop_host().await;
        if enabled {
            self.start_host(state, app).await?;
        }
        let _ = app.emit(HOST_EVENT, ());
        Ok(())
    }

    /// Resume hosting after a restart if the user had left it on.
    pub async fn resume_host(self: &Arc<Self>, state: &Arc<AppState>, app: &AppHandle) {
        let _change = self.host_change.lock().await;
        // Read without creating anything for users who never touch this.
        let saved = blocking(state, |db| db.load_app_setting_key(HOST_KEY)).await;
        let enabled = saved
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<HostConfig>(&json).ok())
            .is_some_and(|config| config.enabled);
        if enabled {
            if let Err(error) = self.start_host(state, app).await {
                self.host.lock().error = Some(error);
            }
        }
    }

    pub fn disconnect_controller(&self) {
        if let Some((_, connection)) = self.host.lock().controller.take() {
            connection.close(0u32.into(), b"disconnected by host");
        }
    }

    async fn stop_host(&self) {
        if let Some(endpoint) = self.endpoint.lock().await.as_ref() {
            endpoint.set_alpns(vec![]);
        }
        self.disconnect_controller();
        let mut runtime = self.host.lock();
        for task in runtime.tasks.drain(..) {
            task.abort();
        }
        runtime.error = None;
    }

    async fn start_host(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
    ) -> Result<(), String> {
        host::platform()?;
        let config = blocking(state, load_config).await?;
        let endpoint = self.endpoint(state).await?;
        endpoint.set_alpns(vec![ALPN.to_vec()]);

        let announcer = {
            let (manager, app) = (self.clone(), app.clone());
            let (endpoint, code) = (endpoint.clone(), config.code.clone());
            tokio::spawn(async move {
                loop {
                    let error = rendezvous::publish(&endpoint, &code).await.err();
                    let wait = if error.is_some() {
                        Duration::from_secs(15)
                    } else {
                        rendezvous::REPUBLISH_INTERVAL
                    };
                    let changed = {
                        let mut runtime = manager.host.lock();
                        let changed = runtime.error != error;
                        runtime.error = error;
                        changed
                    };
                    if changed {
                        let _ = app.emit(HOST_EVENT, ());
                    }
                    tokio::time::sleep(wait).await;
                }
            })
        };
        let acceptor = {
            let (manager, app) = (self.clone(), app.clone());
            tokio::spawn(async move {
                // Strangers may open connections; bound the unauthenticated ones.
                let slots = Arc::new(tokio::sync::Semaphore::new(8));
                while let Some(incoming) = endpoint.accept().await {
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    let (manager, app) = (manager.clone(), app.clone());
                    let (endpoint, config) = (endpoint.clone(), config.clone());
                    tokio::spawn(async move {
                        let accepted =
                            tokio::time::timeout(Duration::from_secs(10), incoming).await;
                        let Ok(Ok(connection)) = accepted else {
                            return;
                        };
                        let name = device_name();
                        let link = link::accept(
                            &endpoint,
                            connection,
                            &config.password,
                            &name,
                            &manager.limiter,
                        )
                        .await;
                        drop(slot);
                        if let Ok(link) = link {
                            manager.serve(link, &config, &app).await;
                        }
                    });
                }
            })
        };
        self.host.lock().tasks.extend([announcer, acceptor]);
        Ok(())
    }

    async fn serve(&self, mut link: Link, config: &HostConfig, app: &AppHandle) {
        if self.busy.swap(true, Ordering::AcqRel) {
            let notice = Control::Error {
                message: "busy".into(),
            };
            let _ = write_message(&mut link.control_tx, &notice).await;
            let _ = link.control_tx.finish();
            let closed = link.connection.closed();
            let _ = tokio::time::timeout(Duration::from_secs(2), closed).await;
            link.connection.close(0u32.into(), b"busy");
            return;
        }
        self.host.lock().controller = Some((link.peer_name.clone(), link.connection.clone()));
        let _ = app.emit(HOST_EVENT, ());
        if let Ok(platform) = host::platform() {
            let clipboard = config
                .sync_clipboard
                .then(ClipboardSync::start)
                .and_then(Result::ok);
            let _ = host::session::run(link, platform, clipboard, config.allow_files).await;
        }
        self.host.lock().controller = None;
        self.busy.store(false, Ordering::Release);
        let _ = app.emit(HOST_EVENT, ());
    }

    /// Open a session as controller. Control messages from the host go to
    /// `on_control`, encoded frames to `on_frame`; both end with the session.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        id: String,
        code: &str,
        password: &str,
        sync_clipboard: bool,
        on_control: impl Fn(Control) + Send + Sync + 'static,
        on_frame: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
        on_end: impl FnOnce() + Send + 'static,
    ) -> Result<String, String> {
        let code = rendezvous::normalize_code(code)?;
        let endpoint = self.endpoint(state).await?;
        let host = rendezvous::resolve(&endpoint, &code).await?;
        let link = link::connect(&endpoint, host.into(), password, &device_name())
            .await
            .map_err(describe)?;
        let Link {
            connection,
            mut control_tx,
            mut control_rx,
            peer_name,
        } = link;

        let (outgoing, mut queue) = mpsc::unbounded_channel::<Control>();
        let uploaded = outgoing.clone();
        let previous = self.controllers.lock().insert(
            id.clone(),
            Controller {
                outgoing,
                connection: connection.clone(),
            },
        );
        if let Some(previous) = previous {
            previous.connection.close(0u32.into(), b"replaced");
        }

        let on_control = Arc::new(on_control);
        let report = {
            let on_control = on_control.clone();
            move |message: String| {
                // Copying a file locally is no mistake: stay quiet when the
                // host simply does not take files.
                if message != bulk::FILES_DISABLED {
                    on_control(Control::Error { message });
                }
            }
        };
        let complain = report.clone();
        let mut clipboard = sync_clipboard
            .then(ClipboardSync::start)
            .and_then(Result::ok);
        let inbox = clipboard.as_ref().map(ClipboardSync::inbox);
        // The host may only send clipboard images, never touch our files.
        tokio::spawn(bulk::serve(connection.clone(), false, inbox.clone()));
        let images = connection.clone();
        let writer = tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = queue.recv() => match message {
                        Some(message) => message,
                        None => break,
                    },
                    Some(clip) = ClipboardSync::changed(&mut clipboard) => match clip {
                        Clip::Text(text) => Control::ClipboardText { text },
                        Clip::Files(paths) => {
                            let (images, uploaded) = (images.clone(), uploaded.clone());
                            let report = report.clone();
                            tokio::spawn(async move {
                                let message = match bulk::push_clipboard(&images, paths).await {
                                    Ok(files) => Control::ClipboardFiles { files },
                                    Err(error) => {
                                        report(error);
                                        return;
                                    }
                                };
                                let _ = uploaded.send(message);
                            });
                            continue;
                        }
                        Clip::Image(image) => {
                            let images = images.clone();
                            tokio::spawn(async move { bulk::send_image(&images, image).await });
                            continue;
                        }
                    },
                };
                if write_message(&mut control_tx, &message).await.is_err() {
                    break;
                }
            }
        });
        let files_from = connection.clone();
        let reader = tokio::spawn(async move {
            while let Ok(message) = read_message(&mut control_rx, MAX_CONTROL_LEN).await {
                match message {
                    Control::ClipboardText { text } => {
                        if let Some(inbox) = &inbox {
                            inbox.set(Clip::Text(text));
                        }
                    }
                    Control::ClipboardFiles { files } => {
                        let Some(inbox) = inbox.clone() else { continue };
                        let (from, complain) = (files_from.clone(), complain.clone());
                        tokio::spawn(async move {
                            match bulk::pull_clipboard(&from, files).await {
                                Ok(paths) => inbox.set(Clip::Files(paths)),
                                Err(error) => complain(error),
                            }
                        });
                    }
                    Control::Pong { sent_us } => {
                        on_control(Control::Pong { sent_us });
                        on_control(Control::Route {
                            relayed: link::is_relayed(&files_from),
                        });
                    }
                    message => on_control(message),
                }
            }
        });
        let on_frame = Arc::new(on_frame);
        tokio::spawn(receive_audio(connection.clone(), on_frame.clone()));
        let frames = connection.clone();
        let manager = self.clone();
        tokio::spawn(async move {
            while let Ok(frame) = link::receive_frame(&frames).await {
                if !on_frame(frame) {
                    break;
                }
            }
            frames.close(0u32.into(), b"session ended");
            // The host may have sent a reason just before closing.
            let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
            writer.abort();
            let mut controllers = manager.controllers.lock();
            let ours = controllers
                .get(&id)
                .is_some_and(|c| c.connection.stable_id() == frames.stable_id());
            if ours {
                controllers.remove(&id);
            }
            drop(controllers);
            on_end();
        });
        Ok(peer_name)
    }

    pub fn send(&self, id: &str, message: Control) -> Result<(), String> {
        self.controllers
            .lock()
            .get(id)
            .ok_or("not connected")?
            .outgoing
            .send(message)
            .map_err(|_| "not connected".to_string())
    }

    fn connection(&self, id: &str) -> Result<Connection, String> {
        let controllers = self.controllers.lock();
        let controller = controllers.get(id).ok_or("not connected")?;
        Ok(controller.connection.clone())
    }

    pub async fn list_files(&self, id: &str, path: Option<String>) -> Result<Listing, String> {
        let connection = self.connection(id)?;
        bulk::list_remote(&connection, path).await
    }

    /// Run a transfer that `cancel_transfer` can stop.
    async fn transfer<T>(
        &self,
        transfer: String,
        work: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let cancel = Arc::new(tokio::sync::Notify::new());
        self.transfers
            .lock()
            .insert(transfer.clone(), cancel.clone());
        let result = tokio::select! {
            result = work => result,
            _ = cancel.notified() => Err("cancelled".into()),
        };
        self.transfers.lock().remove(&transfer);
        result
    }

    pub async fn upload(
        &self,
        id: &str,
        transfer: String,
        local: &Path,
        dir: String,
        progress: impl Fn(u64) + Send + Sync,
    ) -> Result<String, String> {
        let connection = self.connection(id)?;
        self.transfer(transfer, bulk::upload(&connection, local, dir, &progress))
            .await
    }

    pub async fn download(
        &self,
        id: &str,
        transfer: String,
        remote: String,
        local: &Path,
        progress: impl Fn(u64) + Send + Sync,
    ) -> Result<(), String> {
        let connection = self.connection(id)?;
        let work = bulk::download(&connection, remote, local, &progress);
        self.transfer(transfer, work).await
    }

    /// Download a folder into the local folder `parent`.
    pub async fn download_dir(
        &self,
        id: &str,
        transfer: String,
        remote: String,
        name: &str,
        parent: &Path,
        progress: impl Fn(u64) + Send + Sync,
    ) -> Result<(), String> {
        let connection = self.connection(id)?;
        let work = bulk::download_dir(&connection, remote, name, parent, &progress);
        self.transfer(transfer, work).await.map(|_| ())
    }

    pub fn cancel_transfer(&self, transfer: &str) {
        if let Some(cancel) = self.transfers.lock().get(transfer) {
            cancel.notify_one();
        }
    }

    pub fn disconnect(&self, id: &str) {
        if let Some(controller) = self.controllers.lock().remove(id) {
            controller.connection.close(0u32.into(), b"closed by user");
        }
    }

    /// Called on exit: tell peers now instead of leaving them to time out.
    pub fn close_all(&self) {
        self.disconnect_controller();
        for (_, controller) in self.controllers.lock().drain() {
            controller.connection.close(0u32.into(), b"app closed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_gets_credentials_once_and_keeps_them() {
        let db = Database::new_in_memory_for_tests().unwrap();
        let first = load_config(&db).unwrap();
        assert!(!first.enabled, "hosting is opt-in");
        assert!(first.password.len() >= MIN_PASSWORD_LEN);
        assert_eq!(load_config(&db).unwrap().code, first.code);
    }

    #[test]
    fn the_password_is_never_stored_readable() {
        let db = Database::new_in_memory_for_tests().unwrap();
        let config = load_config(&db).unwrap();
        let stored = db.load_app_setting_key(HOST_KEY).unwrap().unwrap();
        assert!(!stored.contains(&config.password));
    }
}
