//! Owns the shared endpoint, the host service and the controller sessions.

use super::auth::AttemptLimiter;
use super::awake::Awake;
use super::bulk::{self, Conflict, Leftover, Listing, Rights, Task};
use super::clipboard::{Clip, ClipboardSync};
use super::host::Notes;
use super::link::{self, Link, LinkError};
use super::notes::{self, Board};
use super::protocol::{
    read_message, write_message, Control, RejectReason, Secret, ALPN, MAX_CONTROL_LEN, MAX_VIEWS,
};
use super::servers::Servers;
use super::tunnel::{self, TerminalInput};
use super::unattended::{self, ServiceState, Setup};
use super::visitors::{is_temporary, Visitors};
use super::{host, rendezvous};
use crate::crypto::{decrypt_secret, encrypt_secret};
use crate::database::Database;
use crate::state::AppState;
use iroh::endpoint::Connection;
use iroh::{Endpoint, SecretKey};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, oneshot};

const IDENTITY_KEY: &str = "remote_identity";
const HOST_KEY: &str = "remote_host";
const SERVERS_KEY: &str = "remote_servers";
const HOST_EVENT: &str = "remote-host-changed";
const MIN_PASSWORD_LEN: usize = 8;
/// How long the user has to answer before a visitor is turned away.
const ASK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct HostConfig {
    enabled: bool,
    code: String,
    password: String,
    sync_clipboard: bool,
    allow_files: bool,
    /// Terminals and forwarded ports.
    allow_shell: bool,
    keep_awake: bool,
    /// Leave hosting to the Windows service.
    unattended: bool,
    /// Offer one-time passwords next to the permanent one.
    temporary: bool,
    /// Let the user decide about every connection.
    ask_first: bool,
}

/// The host settings the user can switch.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HostOptions {
    pub enabled: bool,
    pub sync_clipboard: bool,
    pub allow_files: bool,
    pub allow_shell: bool,
    pub keep_awake: bool,
    pub unattended: bool,
    pub temporary: bool,
    pub ask_first: bool,
}

/// Someone waiting for the user to let them in.
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub id: u64,
    pub name: String,
    pub temporary: bool,
    /// Milliseconds left to answer.
    pub left: u64,
}

struct Asking {
    request: Request,
    until: Instant,
    answer: oneshot::Sender<bool>,
}

/// The other side picks its name, so it may contain anything.
fn displayable(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let name = name.trim();
    if name.is_empty() { "?" } else { name }.to_string()
}

impl HostConfig {
    fn setup(&self, servers: Servers) -> Setup {
        Setup {
            code: self.code.clone(),
            password: self.password.clone(),
            sync_clipboard: self.sync_clipboard,
            servers,
            keep_awake: self.keep_awake,
        }
    }

    fn options(&self) -> HostOptions {
        HostOptions {
            enabled: self.enabled,
            sync_clipboard: self.sync_clipboard,
            allow_files: self.allow_files,
            allow_shell: self.allow_shell,
            keep_awake: self.keep_awake,
            unattended: self.unattended,
            temporary: self.temporary,
            ask_first: self.ask_first,
        }
    }
}

/// Where the password for a device's lock screen is kept, encrypted. Not part
/// of the asset, so no export or backup ever contains it.
pub fn unlock_key(session_id: &str) -> String {
    format!("remote_unlock:{session_id}")
}

/// How to stop a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Keep what is there, to go on later.
    Pause,
    Cancel,
}

/// Told about a transfer's bytes so far, and all of them if known.
pub type Progress<'a> = &'a (dyn Fn(u64, Option<u64>) + Send + Sync);

/// How a controller's session came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Closed,
    /// The connection broke; trying again makes sense.
    Lost,
}

/// Told whenever the host's state changes.
type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct HostStatus {
    #[serde(flatten)]
    pub options: HostOptions,
    pub code: String,
    pub password: String,
    pub temporary_password: Option<String>,
    /// Why the host is not reachable by code, if it is not.
    pub error: Option<String>,
    pub controller: Option<String>,
    pub permissions: host::Permissions,
    pub supported: bool,
    pub service: ServiceState,
}

#[derive(Default)]
struct HostRuntime {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    controller: Option<(String, Connection)>,
    error: Option<String>,
    _awake: Option<Awake>,
}

#[derive(Default)]
pub struct RemoteManager {
    /// With the servers it uses.
    endpoint: tokio::sync::Mutex<Option<(Endpoint, Servers)>>,
    host: Mutex<HostRuntime>,
    /// Serialises start/stop/reconfigure.
    host_change: tokio::sync::Mutex<()>,
    limiter: Arc<AttemptLimiter>,
    busy: Arc<AtomicBool>,
    visitors: Mutex<Visitors>,
    asking: Mutex<Option<Asking>>,
    asked: AtomicU64,
    controllers: Mutex<HashMap<String, Controller>>,
    transfers: Mutex<HashMap<String, mpsc::UnboundedSender<Stop>>>,
    /// What transfers that were paused or failed left behind.
    leftovers: Mutex<HashMap<String, Leftover>>,
    terminals: Mutex<HashMap<String, mpsc::Sender<TerminalInput>>>,
    windows: Mutex<Vec<ViewWindow>>,
    /// What a controller has drawn on this computer's screens.
    pub notes: Arc<Board>,
}

/// Takes the frames of one view; false when it is gone.
type ViewSink = Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>;

/// A window of its own for one of a session's displays.
#[derive(Debug, Clone, Serialize)]
pub struct ViewWindow {
    pub label: String,
    #[serde(skip)]
    pub session: String,
    pub display: u32,
    /// The small one that stays in front and stands in for the main picture.
    pub mini: bool,
}

struct Controller {
    outgoing: mpsc::UnboundedSender<Control>,
    /// Besides the main one, with the window each is shown in.
    views: Arc<Mutex<HashMap<u8, (String, ViewSink)>>>,
    connection: Connection,
    /// Listeners by their port on this computer.
    forwards: HashMap<u16, tokio::task::AbortHandle>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.forwards.values().for_each(|task| task.abort());
    }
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

fn load_servers(db: &Database) -> Result<Servers, String> {
    Ok(db
        .load_app_setting_key(SERVERS_KEY)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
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
    async fn endpoint(&self, state: &Arc<AppState>) -> Result<(Endpoint, Servers), String> {
        let mut slot = self.endpoint.lock().await;
        if let Some(open) = slot.as_ref().filter(|(e, _)| !e.is_closed()) {
            return Ok(open.clone());
        }
        let (identity, servers) =
            blocking(state, |db| Ok((load_identity(db)?, load_servers(db)?))).await?;
        // No ALPNs yet: a machine that only controls others accepts nothing.
        let endpoint = tokio::time::timeout(
            Duration::from_secs(15),
            servers.endpoint()?.secret_key(identity).bind(),
        )
        .await
        .map_err(|_| "starting the remote network timed out".to_string())?
        .map_err(|e| e.to_string())?;
        let open = (endpoint, servers);
        *slot = Some(open.clone());
        Ok(open)
    }

    pub async fn servers(&self, state: &Arc<AppState>) -> Result<Servers, String> {
        blocking(state, load_servers).await
    }

    /// Switch to other servers. This ends every session.
    pub async fn set_servers(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
        servers: Servers,
    ) -> Result<(), String> {
        let servers = servers.cleaned()?;
        let _change = self.host_change.lock().await;
        let config = blocking(state, load_config).await?;
        if let Some((endpoint, _)) = self.endpoint.lock().await.take() {
            // Closing waits for the other sides to answer.
            tokio::spawn(async move { endpoint.close().await });
        }
        self.arrange(state, app, config, servers).await?;
        let _ = app.emit(HOST_EVENT, ());
        Ok(())
    }

    pub async fn host_status(&self, state: &Arc<AppState>) -> Result<HostStatus, String> {
        let config = blocking(state, load_config).await?;
        let (permissions, service) =
            tokio::task::spawn_blocking(|| (host::permissions(false), unattended::state()))
                .await
                .map_err(|e| e.to_string())?;
        let offered = config.enabled && config.temporary && !config.unattended;
        let temporary_password = offered.then(|| self.visitors.lock().code(Instant::now()));
        let runtime = self.host.lock();
        Ok(HostStatus {
            temporary_password,
            options: config.options(),
            code: config.code,
            password: config.password,
            error: runtime.error.clone(),
            controller: runtime.controller.as_ref().map(|(name, _)| name.clone()),
            permissions,
            supported: host::platform().is_ok(),
            service,
        })
    }

    /// Change the host settings and bring the service in line with them.
    pub async fn configure_host(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
        options: HostOptions,
        password: Option<String>,
    ) -> Result<(), String> {
        if let Some(password) = &password {
            if password.chars().count() < MIN_PASSWORD_LEN {
                return Err(format!("use at least {MIN_PASSWORD_LEN} characters"));
            }
            if is_temporary(password) {
                return Err("password_looks_temporary".into());
            }
        }
        let _change = self.host_change.lock().await;
        let (config, servers) = blocking(state, move |db| {
            let mut config = load_config(db)?;
            config.enabled = options.enabled;
            config.sync_clipboard = options.sync_clipboard;
            config.allow_files = options.allow_files;
            config.allow_shell = options.allow_shell;
            config.keep_awake = options.keep_awake;
            config.unattended = options.unattended;
            // The service has no window to show or ask anything in.
            config.temporary = options.temporary && !options.unattended;
            config.ask_first = options.ask_first && !options.unattended;
            if let Some(password) = password {
                config.password = password;
            }
            Ok((config, load_servers(db)?))
        })
        .await?;
        self.arrange(state, app, config, servers).await?;
        let _ = app.emit(HOST_EVENT, ());
        Ok(())
    }

    /// Put new settings into effect, then keep them. The service goes first:
    /// the user may say no to Windows' question.
    async fn arrange(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
        config: HostConfig,
        servers: Servers,
    ) -> Result<(), String> {
        let unattended = config.enabled && config.unattended;
        let setup = config.setup(servers.clone());
        tokio::task::spawn_blocking(move || {
            if unattended {
                unattended::elevated_install(&setup)
            } else {
                unattended::elevated_remove()
            }
        })
        .await
        .map_err(|e| e.to_string())??;
        let enabled = config.enabled;
        blocking(state, move |db| {
            let json = serde_json::to_string(&servers).map_err(|e| e.to_string())?;
            db.save_app_setting_key(SERVERS_KEY, &json)?;
            save_config(db, &config)
        })
        .await?;
        self.stop_host().await;
        if enabled && !unattended {
            self.start_host(state, app).await?;
        }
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
        // Two hosts would fight over the same device code.
        let served = enabled
            && tokio::task::spawn_blocking(|| unattended::state().installed)
                .await
                .unwrap_or(false);
        if enabled && !served {
            if let Err(error) = self.start_host(state, app).await {
                self.host.lock().error = Some(error);
            }
        }
    }

    /// Replace the one-time password.
    pub fn renew_code(&self) {
        self.visitors.lock().renew();
    }

    /// Who is waiting for the user's answer.
    pub fn request(&self) -> Option<Request> {
        let asking = self.asking.lock();
        let asking = asking.as_ref()?;
        let left = asking.until.saturating_duration_since(Instant::now());
        Some(Request {
            left: left.as_millis() as u64,
            ..asking.request.clone()
        })
    }

    pub fn answer(&self, id: u64, accept: bool) {
        let mut asking = self.asking.lock();
        // It may be meant for someone who is gone by now.
        if let Some(current) = asking.take_if(|a| a.request.id == id) {
            let _ = current.answer.send(accept);
        }
    }

    pub fn disconnect_controller(&self) {
        // Nobody answers any more, which counts as no.
        self.asking.lock().take();
        if let Some((_, connection)) = self.host.lock().controller.take() {
            connection.close(0u32.into(), b"disconnected by host");
        }
    }

    async fn stop_host(&self) {
        if let Some((endpoint, _)) = self.endpoint.lock().await.as_ref() {
            endpoint.set_alpns(vec![]);
        }
        self.disconnect_controller();
        let mut runtime = self.host.lock();
        for task in runtime.tasks.drain(..) {
            task.abort();
        }
        runtime.error = None;
        runtime._awake = None;
    }

    async fn start_host(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
    ) -> Result<(), String> {
        let config = blocking(state, load_config).await?;
        let (endpoint, servers) = self.endpoint(state).await?;
        let drawn_on = app.clone();
        let (app, manager) = (app.clone(), self.clone());
        let notify = Arc::new(move || {
            let _ = app.emit(HOST_EVENT, ());
            // The question must be seen, or it is always answered with no.
            if manager.asking.lock().is_some() {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
        });
        let notes = notes::show_in(drawn_on, self.notes.clone());
        self.host_on(endpoint, servers, config, notify, Some(notes))
    }

    /// Host without the app: no window, no database, no signed-in user.
    #[cfg(windows)]
    pub async fn host_unattended(
        self: &Arc<Self>,
        setup: Setup,
        identity: SecretKey,
    ) -> Result<(), String> {
        let builder = setup.servers.endpoint()?.secret_key(identity);
        let endpoint = builder.bind().await.map_err(|e| e.to_string())?;
        let config = HostConfig {
            enabled: true,
            code: setup.code,
            password: setup.password,
            sync_clipboard: setup.sync_clipboard,
            // The system account could read and replace everyone's files,
            // and its terminals could do anything at all.
            allow_files: false,
            allow_shell: false,
            keep_awake: setup.keep_awake,
            unattended: true,
            temporary: false,
            ask_first: false,
        };
        self.host_on(endpoint, setup.servers, config, Arc::new(|| {}), None)
    }

    fn host_on(
        self: &Arc<Self>,
        endpoint: Endpoint,
        servers: Servers,
        config: HostConfig,
        notify: Notify,
        notes: Option<Notes>,
    ) -> Result<(), String> {
        host::platform()?;
        let keep_awake = config.keep_awake;
        endpoint.set_alpns(vec![ALPN.to_vec()]);

        let announcer = {
            let (manager, notify) = (self.clone(), notify.clone());
            let (host, code) = (endpoint.id(), config.code.clone());
            tokio::spawn(async move {
                loop {
                    let error = rendezvous::publish(&servers, host, &code).await.err();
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
                        notify();
                    }
                    tokio::time::sleep(wait).await;
                }
            })
        };
        let acceptor = {
            let (manager, notify) = (self.clone(), notify.clone());
            tokio::spawn(async move {
                // Strangers may open connections; bound the unauthenticated ones.
                let slots = Arc::new(tokio::sync::Semaphore::new(8));
                while let Some(incoming) = endpoint.accept().await {
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    let (manager, notify) = (manager.clone(), notify.clone());
                    let (endpoint, config) = (endpoint.clone(), config.clone());
                    let notes = notes.clone();
                    tokio::spawn(async move {
                        let accepted =
                            tokio::time::timeout(Duration::from_secs(10), incoming).await;
                        let Ok(Ok(connection)) = accepted else {
                            return;
                        };
                        let name = device_name();
                        let peer = *connection.remote_id().as_bytes();
                        let asked_for_code = AtomicBool::new(false);
                        let password = |peer: &[u8; 32], temporary: bool| {
                            if !temporary {
                                return config.password.clone();
                            }
                            if !config.temporary {
                                return String::new();
                            }
                            asked_for_code.store(true, Ordering::Relaxed);
                            let mut visitors = manager.visitors.lock();
                            visitors.expected(peer, Instant::now())
                        };
                        let link =
                            link::accept(&endpoint, connection, password, &name, &manager.limiter)
                                .await;
                        drop(slot);
                        match link {
                            Ok(link) => manager.serve(link, &config, &notify, notes).await,
                            Err(LinkError::Rejected(RejectReason::WrongPassword))
                                if asked_for_code.load(Ordering::Relaxed) =>
                            {
                                manager.visitors.lock().refused(&peer);
                            }
                            Err(_) => {}
                        }
                    });
                }
            })
        };
        let mut runtime = self.host.lock();
        runtime.tasks.extend([announcer, acceptor]);
        runtime._awake = keep_awake.then(|| Awake::start(false)).flatten();
        Ok(())
    }

    /// Tell the controller why it has to go.
    async fn turn_away(mut link: Link, reason: &str) {
        let notice = Control::Error {
            message: reason.into(),
        };
        let _ = write_message(&mut link.control_tx, &notice).await;
        let _ = link.control_tx.finish();
        let closed = link.connection.closed();
        let _ = tokio::time::timeout(Duration::from_secs(2), closed).await;
        link.connection.close(0u32.into(), reason.as_bytes());
    }

    /// Let the user decide. Anything but a yes in time is a no.
    async fn ask(&self, link: &mut Link, notify: &Notify) -> Result<(), &'static str> {
        let (answer, answered) = oneshot::channel();
        let until = Instant::now() + ASK_TIMEOUT;
        let id = self.asked.fetch_add(1, Ordering::Relaxed);
        *self.asking.lock() = Some(Asking {
            request: Request {
                id,
                name: displayable(&link.peer_name),
                temporary: link.temporary,
                left: 0,
            },
            until,
            answer,
        });
        notify();
        let told = write_message(&mut link.control_tx, &Control::Asking).await;
        let verdict = tokio::select! {
            _ = link.connection.closed() => Err("closed"),
            answer = tokio::time::timeout(ASK_TIMEOUT, answered) => match answer {
                Ok(Ok(true)) => Ok(()),
                Ok(_) => Err("declined"),
                Err(_) => Err("no_answer"),
            },
        };
        self.asking.lock().take_if(|a| a.request.id == id);
        notify();
        told.map_err(|_| "closed")?;
        verdict
    }

    async fn serve(
        &self,
        mut link: Link,
        config: &HostConfig,
        notify: &Notify,
        notes: Option<Notes>,
    ) {
        let peer = *link.connection.remote_id().as_bytes();
        let before = self.visitors.lock().returning(&peer, Instant::now());
        // Someone coming back after a broken connection, which this side may
        // not have noticed yet, must not find the place taken by themselves.
        let stale = self
            .host
            .lock()
            .controller
            .as_ref()
            .map(|(_, connection)| connection.clone())
            .filter(|old| old.remote_id() == link.connection.remote_id());
        if let Some(stale) = stale {
            stale.close(0u32.into(), b"replaced");
            for _ in 0..30 {
                if !self.busy.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            Self::turn_away(link, "busy").await;
            return;
        }
        let temporary = link.temporary;
        let approved = self.visitors.lock().admit(peer, temporary, before);
        if config.ask_first && !approved {
            if let Err(reason) = self.ask(&mut link, notify).await {
                self.visitors.lock().ended(false, Instant::now());
                self.busy.store(false, Ordering::Release);
                Self::turn_away(link, reason).await;
                return;
            }
            self.visitors.lock().approve();
        }
        let connection = link.connection.clone();
        let name = displayable(&link.peer_name);
        self.host.lock().controller = Some((name, connection.clone()));
        notify();
        // Files and terminals leave no trace on the screen, which is too much
        // for someone who was only let in this once.
        let rights = Rights {
            files: config.allow_files && !temporary,
            shell: config.allow_shell && !temporary,
        };
        if let Ok(platform) = host::platform() {
            let clipboard = config
                .sync_clipboard
                .then(ClipboardSync::start)
                .and_then(Result::ok);
            let _ = host::session::run(link, platform, clipboard, rights, notes.clone()).await;
        }
        let broken = link::is_broken(&connection);
        self.visitors.lock().ended(broken, Instant::now());
        self.host.lock().controller = None;
        self.busy.store(false, Ordering::Release);
        notify();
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
        on_end: impl FnOnce(Ending) + Send + 'static,
    ) -> Result<String, String> {
        let code = rendezvous::normalize_code(code)?;
        let (endpoint, servers) = self.endpoint(state).await?;
        let host = rendezvous::resolve(&servers, &code).await?;
        let link = link::connect(&endpoint, host.into(), password, &device_name())
            .await
            .map_err(describe)?;
        let Link {
            connection,
            mut control_tx,
            mut control_rx,
            peer_name,
            ..
        } = link;

        let (outgoing, mut queue) = mpsc::unbounded_channel::<Control>();
        let uploaded = outgoing.clone();
        let (views, requests) = (Arc::new(Mutex::new(HashMap::new())), outgoing.clone());
        let previous = self.controllers.lock().insert(
            id.clone(),
            Controller {
                outgoing,
                views: views.clone(),
                connection: connection.clone(),
                forwards: HashMap::new(),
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
        tokio::spawn(bulk::serve(
            connection.clone(),
            Rights::default(),
            inbox.clone(),
        ));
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
                let view = frame[1] >> 1;
                if view == 0 {
                    if !on_frame(frame) {
                        break;
                    }
                    continue;
                }
                let sink = views
                    .lock()
                    .get(&view)
                    .map(|(_, sink): &(_, ViewSink)| sink.clone());
                if sink.is_some_and(|sink| !sink(frame)) {
                    views.lock().remove(&view);
                    let _ = requests.send(Control::StopVideo { view });
                }
            }
            let ending = if link::is_broken(&frames) {
                Ending::Lost
            } else {
                Ending::Closed
            };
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
            on_end(ending);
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

    /// Make room for another picture next to the main one, shown in the window
    /// `label`. Returns its number, for starting the video.
    pub fn open_view(
        &self,
        id: &str,
        label: &str,
        sink: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
    ) -> Result<u8, String> {
        let controllers = self.controllers.lock();
        let controller = controllers.get(id).ok_or("not connected")?;
        let mut views = controller.views.lock();
        // A window shows one picture at a time.
        views.retain(|view, (window, _)| {
            let keep = window != label;
            if !keep {
                let _ = controller.outgoing.send(Control::StopVideo { view: *view });
            }
            keep
        });
        let view = (1..MAX_VIEWS).find(|view| !views.contains_key(view));
        let view = view.ok_or("too_many_views")?;
        views.insert(view, (label.into(), Arc::new(sink)));
        Ok(view)
    }

    pub fn windows(&self, session: &str) -> Vec<ViewWindow> {
        let windows = self.windows.lock();
        let ours = windows.iter().filter(|w| w.session == session);
        ours.cloned().collect()
    }

    pub fn add_window(&self, window: ViewWindow) {
        self.windows.lock().push(window);
    }

    /// A window is gone, and so is its view. Returns the session it was for.
    pub fn window_closed(&self, label: &str) -> Option<String> {
        let mut windows = self.windows.lock();
        let at = windows.iter().position(|w| w.label == label)?;
        let session = windows.remove(at).session;
        drop(windows);
        if let Some(controller) = self.controllers.lock().get(&session) {
            controller.views.lock().retain(|view, (window, _)| {
                let keep = window != label;
                if !keep {
                    let stop = Control::StopVideo { view: *view };
                    let _ = controller.outgoing.send(stop);
                }
                keep
            });
        }
        Some(session)
    }

    /// Type the host's system password into its lock screen: the given one,
    /// or else the saved one. Returns whether there was one to send.
    pub async fn unlock(
        &self,
        state: &Arc<AppState>,
        id: &str,
        session_id: String,
        password: Option<String>,
        remember: bool,
    ) -> Result<bool, String> {
        let typed = password.is_some();
        let password = match password {
            Some(password) => password,
            None => {
                let key = unlock_key(&session_id);
                let saved = blocking(state, move |db| {
                    Ok(db.load_app_setting_key(&key)?.map(|p| decrypt_secret(&p)))
                });
                saved.await?.unwrap_or_default()
            }
        };
        if password.is_empty() {
            return Ok(false);
        }
        let secret = Secret(password.clone());
        self.send(id, Control::Unlock { password: secret })?;
        if typed && remember {
            blocking(state, move |db| {
                let sealed = encrypt_secret(&password);
                // Without a keyring it cannot be kept safely, so it is not.
                if sealed.is_empty() {
                    return Err("password_not_saved".into());
                }
                db.save_app_setting_key(&unlock_key(&session_id), &sealed)
            })
            .await?;
        }
        Ok(true)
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

    /// Open `local_port` on this computer as a way to a port of the host.
    pub async fn start_forward(
        &self,
        id: &str,
        local_port: u16,
        host: String,
        port: u16,
    ) -> Result<(), String> {
        self.stop_forward(id, local_port);
        let connection = self.connection(id)?;
        let task = tunnel::forward(connection.clone(), local_port, host, port).await?;
        let mut controllers = self.controllers.lock();
        match controllers.get_mut(id) {
            Some(c) if c.connection.stable_id() == connection.stable_id() => {
                let previous = c.forwards.insert(local_port, task.abort_handle());
                if let Some(previous) = previous {
                    previous.abort();
                }
                Ok(())
            }
            _ => {
                task.abort();
                Err("not connected".into())
            }
        }
    }

    pub fn stop_forward(&self, id: &str, local_port: u16) {
        let mut controllers = self.controllers.lock();
        let task = controllers
            .get_mut(id)
            .and_then(|c| c.forwards.remove(&local_port));
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Open a terminal on the host. `show` gets its output, and an empty
    /// piece when it has ended.
    pub async fn open_terminal(
        &self,
        id: &str,
        terminal: String,
        cols: u16,
        rows: u16,
        show: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
    ) -> Result<(), String> {
        let connection = self.connection(id)?;
        let (tx, rx) = bulk::open_terminal(&connection, cols, rows).await?;
        let input = tunnel::drive_terminal(tx, rx, show);
        let mut terminals = self.terminals.lock();
        terminals.retain(|_, open| !open.is_closed());
        terminals.insert(terminal, input);
        Ok(())
    }

    pub async fn terminal_input(&self, terminal: &str, input: TerminalInput) -> Result<(), String> {
        let sender = self.terminals.lock().get(terminal).cloned();
        let sender = sender.ok_or("not connected")?;
        tokio::time::timeout(Duration::from_secs(30), sender.send(input))
            .await
            .map_err(|_| "the terminal does not respond")?
            .map_err(|_| "not connected".to_string())
    }

    pub fn close_terminal(&self, terminal: &str) {
        self.terminals.lock().remove(terminal);
    }

    /// Run a transfer that `stop_transfer` can stop.
    async fn transfer<T>(
        &self,
        id: &str,
        transfer: String,
        progress: Progress<'_>,
        work: impl AsyncFnOnce(&Connection, &Task<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let connection = self.connection(id)?;
        let task = Task::new(progress);
        let (stop, mut stopped) = mpsc::unbounded_channel();
        self.transfers.lock().insert(transfer.clone(), stop);
        self.leftovers.lock().remove(&transfer);
        let result = tokio::select! {
            result = work(&connection, &task) => result.map_err(|error| {
                if connection.close_reason().is_some() {
                    "connection_lost".into()
                } else {
                    error
                }
            }),
            Some(stop) = stopped.recv() => Err(match stop {
                Stop::Pause => "paused".to_string(),
                Stop::Cancel => "cancelled".to_string(),
            }),
        };
        self.transfers.lock().remove(&transfer);
        let leftover = task.leftover();
        if result.as_ref().is_err_and(|error| error == "cancelled") {
            if let Some(leftover) = leftover {
                leftover.discard(Some(&connection)).await;
            }
        } else if let Some(leftover) = leftover {
            self.leftovers.lock().insert(transfer, leftover);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upload(
        &self,
        id: &str,
        transfer: String,
        local: &Path,
        dir: String,
        name: Option<String>,
        conflict: Conflict,
        progress: Progress<'_>,
    ) -> Result<String, String> {
        self.transfer(id, transfer, progress, async |connection, task| {
            bulk::upload(connection, local, dir, name, conflict, task).await
        })
        .await
    }

    pub async fn download(
        &self,
        id: &str,
        transfer: String,
        remote: String,
        local: &Path,
        progress: Progress<'_>,
    ) -> Result<(), String> {
        self.transfer(id, transfer, progress, async |connection, task| {
            bulk::download(connection, remote, local, task).await
        })
        .await
    }

    /// Download what is in a folder into the local folder `into`.
    pub async fn download_dir(
        &self,
        id: &str,
        transfer: String,
        remote: String,
        into: &Path,
        progress: Progress<'_>,
    ) -> Result<(), String> {
        self.transfer(id, transfer, progress, async |connection, task| {
            bulk::download_dir(connection, remote, into, task).await
        })
        .await
    }

    pub async fn stop_transfer(&self, id: &str, transfer: &str, keep: bool) {
        if let Some(stop) = self.transfers.lock().get(transfer) {
            let _ = stop.send(if keep { Stop::Pause } else { Stop::Cancel });
            return;
        }
        if keep {
            return;
        }
        let leftover = self.leftovers.lock().remove(transfer);
        if let Some(leftover) = leftover {
            leftover.discard(self.connection(id).ok().as_ref()).await;
        }
    }

    pub async fn make_dir(&self, id: &str, dir: String, name: String) -> Result<String, String> {
        bulk::make_dir(&self.connection(id)?, dir, name).await
    }

    pub async fn rename(&self, id: &str, path: String, name: String) -> Result<String, String> {
        bulk::rename(&self.connection(id)?, path, name).await
    }

    pub async fn delete(&self, id: &str, path: String) -> Result<(), String> {
        bulk::delete(&self.connection(id)?, path).await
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
    use super::super::link::tests::connected_pair;
    use super::*;

    async fn asked(answer: Option<bool>) -> (Result<(), &'static str>, Vec<Control>) {
        let (mut controller, mut host, _endpoints) = connected_pair().await;
        host.peer_name = "Ann\n\u{7}".repeat(40);
        let manager = Arc::new(RemoteManager::default());
        let seen = manager.clone();
        let notify: Notify = Arc::new(move || {
            let Some(request) = seen.request() else {
                return;
            };
            assert_eq!(request.name.chars().count(), 64);
            assert!(request.name.starts_with("AnnAnn") && request.left > 29_000);
            // Meant for somebody else.
            seen.answer(request.id + 1, true);
            assert!(seen.request().is_some());
            match answer {
                Some(answer) => seen.answer(request.id, answer),
                None => seen.disconnect_controller(),
            }
        });
        let verdict = manager.ask(&mut host, &notify).await;
        assert!(manager.request().is_none());
        let mut told = vec![read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap()];
        if let Err(reason) = verdict {
            let (_, last) = tokio::join!(RemoteManager::turn_away(host, reason), async {
                let last = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
                controller.connection.close(0u32.into(), b"");
                last
            });
            told.push(last.unwrap());
        }
        (verdict, told)
    }

    #[tokio::test]
    async fn closing_a_window_stops_its_picture() {
        let (controller, _host, _endpoints) = connected_pair().await;
        let manager = RemoteManager::default();
        let (outgoing, mut sent) = mpsc::unbounded_channel();
        let entry = Controller {
            outgoing,
            views: Arc::default(),
            connection: controller.connection.clone(),
            forwards: HashMap::new(),
        };
        manager.controllers.lock().insert("tab".into(), entry);
        for label in ["a", "b"] {
            manager.add_window(ViewWindow {
                label: label.into(),
                session: "tab".into(),
                display: 2,
                mini: false,
            });
        }
        let open = |label| manager.open_view("tab", label, |_| true);
        assert_eq!((open("a"), open("b")), (Ok(1), Ok(2)));
        // Opening it again, as after a reload, replaces the old picture.
        assert_eq!(open("a"), Ok(1));
        assert_eq!(sent.try_recv().unwrap(), Control::StopVideo { view: 1 });
        assert_eq!(manager.window_closed("b").as_deref(), Some("tab"));
        assert_eq!(sent.try_recv().unwrap(), Control::StopVideo { view: 2 });
        assert!(sent.try_recv().is_err());
        assert_eq!(manager.windows("tab").len(), 1);
        assert_eq!(manager.window_closed("b"), None);
        assert!(manager.open_view("other", "a", |_| true).is_err());
    }

    #[tokio::test]
    async fn only_a_yes_lets_someone_in() {
        let (verdict, told) = asked(Some(true)).await;
        assert_eq!((verdict, told), (Ok(()), vec![Control::Asking]));
        // Switching hosting off leaves the question without an answer.
        for answer in [Some(false), None] {
            let (verdict, told) = asked(answer).await;
            assert_eq!(verdict, Err("declined"));
            let message = "declined".into();
            assert_eq!(told, [Control::Asking, Control::Error { message }]);
        }
    }

    #[tokio::test]
    async fn a_visitor_who_leaves_is_no_longer_asked_about() {
        let (controller, mut host, _endpoints) = connected_pair().await;
        let manager = RemoteManager::default();
        let notify: Notify = Arc::new(|| {});
        let (verdict, ()) = tokio::join!(manager.ask(&mut host, &notify), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            controller.connection.close(0u32.into(), b"");
        });
        assert_eq!(verdict, Err("closed"));
        assert!(manager.request().is_none());
    }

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
