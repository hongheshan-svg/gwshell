//! Owns the shared endpoint, the host service and the controller sessions.

use super::auth::AttemptLimiter;
use super::awake::Awake;
use super::bulk::{self, Conflict, Leftover, Listing, Rights, Task};
use super::clipboard::{Clip, ClipboardSync};
use super::devices_net::Devices;
use super::host::session::Desk;
use super::host::shared::Screens;
use super::host::Notes;
use super::link::{self, Arriving, Link, LinkError, Wish};
use super::log::{self, Visit};
use super::mic;
use super::notes::{self, Board};
use super::presence::{self, Presence};
use super::protocol::{
    read_message, write_message, Control, RejectReason, Secret, ALPN, DEVICES_ALPN,
    MAX_CONTROL_LEN, MAX_VIEWS, MEMBER_ALPN, WAKE_ALPN,
};
use super::servers::Servers;
use super::sound::{self, Incoming};
use super::terminal::{self, TerminalInput};
use super::timer::Timer;
use super::tunnel;
use super::unattended::{self, ServiceState, Setup};
use super::visitors::{is_temporary, Visitors};
use super::{host, nearby, rendezvous, wake_helper};
use crate::crypto::{decrypt_secret, encrypt_secret};
use crate::database::Database;
use crate::session::SessionType;
use crate::state::AppState;
use iroh::endpoint::{BindOpts, Connection};
use iroh::{Endpoint, SecretKey};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, oneshot};

const IDENTITY_KEY: &str = "remote_identity";
const HOST_KEY: &str = "remote_host";
const SERVERS_KEY: &str = "remote_servers";
/// For connecting through relays only; its id is part of a device's record.
const RELAY_KEY: &str = "remote_relay_identity";
const DEVICES_KEY: &str = "remote_devices";
const HOST_EVENT: &str = "remote-host-changed";
const MIN_PASSWORD_LEN: usize = 8;
/// Each gets the whole picture, which the connection here has to carry.
const MAX_WATCHERS: usize = 4;
/// How long before this computer goes off the window comes to the front.
const WARNING: Duration = Duration::from_secs(60);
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
    /// Accept nothing but those.
    temporary_only: bool,
    /// Let the user decide about every connection.
    ask_first: bool,
    /// Closing the window ends hosting, instead of hiding the app.
    quit_on_close: bool,
    /// Lock the app while it is controlled, as it holds access to servers.
    lock_app: bool,
    /// Minutes without input after which a session ends; 0 for never.
    idle_minutes: u32,
    /// Lock the screen after every session, whatever the controller wants.
    lock_at_end: bool,
    /// Send Wake-on-LAN packets for other computers of the user. Only a few
    /// of them, only after the permanent password, so it is on from the start.
    #[serde(default = "yes")]
    wake_helper: bool,
    /// Let the devices of "My devices" in without a password. They paired
    /// on purpose, so it is on from the start.
    #[serde(default = "yes")]
    devices: bool,
    /// Answer who asks for this computer without a server. It answers only
    /// those who know the device code, so it is on from the start.
    #[serde(default = "yes")]
    nearby: bool,
}

fn yes() -> bool {
    true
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
    pub temporary_only: bool,
    pub ask_first: bool,
    pub quit_on_close: bool,
    pub lock_app: bool,
    pub idle_minutes: u32,
    pub lock_at_end: bool,
    pub wake_helper: bool,
    pub nearby: bool,
}

/// Who is connected to this computer.
#[derive(Debug, Clone, Serialize)]
pub struct Visitor {
    /// Who controls it.
    pub name: Option<String>,
    pub watchers: Vec<String>,
    /// Files can be sent to them.
    pub files: bool,
    /// The app should lock itself.
    pub lock: bool,
    /// Their microphone is played here, for programs to hear.
    pub mic: bool,
}

/// Someone waiting for the user to let them in.
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub id: u64,
    pub name: String,
    pub temporary: bool,
    /// They only want to look.
    pub watch: bool,
    /// Milliseconds left to answer.
    pub left: u64,
    /// A computer asks to join "My devices", not to control this one.
    pub join: bool,
    /// One of the user's own devices, which needs no password.
    pub member: bool,
    /// Joining by account: the code to compare with the other screen.
    pub compare: String,
}

type Teller = Arc<dyn Fn(Tell) + Send + Sync>;

/// What the window is told about the user's devices.
#[derive(Clone, Copy)]
enum Tell {
    /// A question to the user came or went: show the window.
    Asked,
    /// The pairing code is no longer good.
    Pairing,
    /// The state of the account sign-in changed.
    Account,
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
    /// Whether this kind of password opens the door at all.
    fn accepts(&self, temporary: bool) -> bool {
        if temporary {
            self.temporary
        } else {
            !self.temporary_only
        }
    }

    fn setup(&self, servers: Servers) -> Setup {
        Setup {
            code: self.code.clone(),
            password: self.password.clone(),
            sync_clipboard: self.sync_clipboard,
            servers,
            keep_awake: self.keep_awake,
            lock_at_end: self.lock_at_end,
            nearby: self.nearby,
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
            temporary_only: self.temporary_only,
            ask_first: self.ask_first,
            quit_on_close: self.quit_on_close,
            lock_app: self.lock_app,
            idle_minutes: self.idle_minutes,
            lock_at_end: self.lock_at_end,
            wake_helper: self.wake_helper,
            nearby: self.nearby,
        }
    }
}

/// Where the password for a device's lock screen is kept, encrypted. Not part
/// of the asset, so no export or backup ever contains it.
pub fn unlock_key(session_id: &str) -> String {
    format!("remote_unlock:{session_id}")
}

fn presence_enabled(db: &Database) -> bool {
    matches!(db.load_app_setting_key(presence::SETTING_KEY), Ok(Some(v)) if v == "1")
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
    /// The host has another controller now.
    TakenOver,
    /// Nothing was done for as long as the host allows.
    Idle,
}

/// How the user wants to connect.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Connecting {
    /// Never go directly, which helps where the direct path is the worse one.
    pub relay_only: bool,
    pub take_over: bool,
    #[serde(default)]
    pub watch: bool,
    /// Rather fail than send pictures through a relay.
    #[serde(default)]
    pub direct_only: bool,
}

/// How long a direct way may take to be found.
const DIRECT_WITHIN: Duration = Duration::from_secs(10);

impl Connecting {
    pub(super) fn wish(self) -> Wish {
        Wish {
            take_over: self.take_over,
            watch: self.watch,
        }
    }

    /// The relay may help to find the direct way, but nothing more.
    pub(super) async fn check(self, connection: &Connection) -> Result<(), String> {
        if self.direct_only && !link::goes_direct(connection, DIRECT_WITHIN).await {
            connection.close(0u32.into(), b"no direct path");
            return Err("no_direct_path".into());
        }
        Ok(())
    }
}

/// Told when somebody comes and goes.
type Record = Arc<dyn Fn(Visit) + Send + Sync>;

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
    /// Somebody is in control, so the settings are closed and the passwords
    /// left out: what is on the screen here, they see and can click.
    pub guarded: bool,
    pub permissions: host::Permissions,
    pub supported: bool,
    pub service: ServiceState,
}

#[derive(Default)]
struct HostRuntime {
    record: Option<Record>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    controller: Option<(String, Connection)>,
    /// Those who only look.
    watchers: Vec<(String, Connection)>,
    error: Option<String>,
    _awake: Option<Awake>,
    stay_open: bool,
    lock_app: bool,
    /// Hosting runs; whether it also helps to wake others.
    serving: Option<bool>,
    /// Where files for the controller go.
    offer: Option<mpsc::UnboundedSender<Vec<PathBuf>>>,
}

#[derive(Default)]
pub struct RemoteManager {
    /// With the servers it uses.
    endpoint: tokio::sync::Mutex<Option<(Endpoint, Servers)>>,
    /// For sessions that must not go directly. Made when first needed.
    relay_only: tokio::sync::Mutex<Option<Endpoint>>,
    host: Mutex<HostRuntime>,
    /// Serialises start/stop/reconfigure.
    host_change: tokio::sync::Mutex<()>,
    limiter: Arc<AttemptLimiter>,
    /// Requests to wake computers for others.
    wakes: wake_helper::Throttle,
    busy: Arc<AtomicBool>,
    /// The controller's microphone is on, for the banner.
    mic_on: Arc<AtomicBool>,
    visitors: Mutex<Visitors>,
    asking: Mutex<Option<Asking>>,
    asked: AtomicU64,
    controllers: Mutex<HashMap<String, Controller>>,
    transfers: Mutex<HashMap<String, mpsc::UnboundedSender<Stop>>>,
    /// What transfers that were paused or failed left behind.
    leftovers: Mutex<HashMap<String, Leftover>>,
    /// The user's own computers, which trust each other.
    pub devices: Arc<Devices>,
    /// The sign-in that lets the user's computers find each other.
    account: account_api::AccountState,
    /// Accepts connections for `DEVICES_ALPN` while hosting is off.
    door: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Not the app's handle itself: dropping one links the whole window
    /// system into the tests, which cannot start with it on Windows.
    tell: Mutex<Option<Teller>>,
    pairing_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    syncer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// By id, with the session each belongs to.
    terminals: Mutex<HashMap<String, (String, mpsc::Sender<TerminalInput>)>>,
    windows: Mutex<Vec<ViewWindow>>,
    screens: Screens,
    /// When this computer goes off, if a controller has planned it.
    pub timer: Timer,
    /// What a controller has drawn on this computer's screens.
    pub notes: Arc<Board>,
    /// Recent confirmations before a saved unlock password is used.
    presence: presence::Gate,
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
    /// Present while the microphone is on.
    mic: Option<mic::Sender>,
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
            wake_helper: true,
            devices: true,
            nearby: true,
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
    load_key(db, IDENTITY_KEY).map(|(key, _)| key)
}

/// A key kept in the database, made on first use. Whether it is kept: without
/// a keyring it lasts for this run only, and nobody can trust it for longer.
fn load_key(db: &Database, name: &str) -> Result<(SecretKey, bool), String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let stored = db.load_app_setting_key(name)?.unwrap_or_default();
    let decoded = STANDARD
        .decode(decrypt_secret(&stored))
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    if let Some(bytes) = decoded {
        return Ok((SecretKey::from_bytes(&bytes), true));
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    let sealed = encrypt_secret(&STANDARD.encode(bytes));
    // An existing value we cannot read may be readable again next run.
    let kept = stored.is_empty() && !sealed.is_empty();
    if kept {
        db.save_app_setting_key(name, &sealed)?;
    }
    Ok((SecretKey::from_bytes(&bytes), kept))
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
        LinkError::Rejected(RejectReason::NotMember) => "not_member".into(),
        LinkError::HostUnverified => "host_unverified".into(),
        LinkError::Failed(detail) => detail,
    }
}

/// Marks a message to the WebView as sound; video starts with its codec.
const AUDIO_KIND: u8 = 3;

/// Passes sound on in 10 ms pieces: `[3, 0, 0, 0]`, the big-endian number of
/// the first packet, then little-endian samples.
async fn receive_audio(connection: Connection, forward: Arc<impl Fn(Vec<u8>) -> bool>) {
    // 10 ms: fewer, larger pieces would only delay the sound.
    const BATCH: u32 = 2;
    let Ok(mut incoming) = Incoming::new() else {
        return;
    };
    let mut batch: Vec<u8> = Vec::new();
    let (mut next, mut count) = (0u32, 0u32);
    let mut open = true;
    while open {
        let lone = Instant::now() + Duration::from_millis(20);
        let until = incoming.deadline().map_or(lone, |at| at.min(lone));
        let received = tokio::time::timeout_at(until.into(), connection.read_datagram());
        let packet = match received.await {
            Ok(Ok(packet)) => Some(packet),
            Ok(Err(_)) => return,
            Err(_) => None,
        };
        let mut out = |sequence: u32, samples: &[i16; sound::SAMPLES]| {
            if count > 0 && sequence != next {
                count = 0;
                open &= forward(std::mem::take(&mut batch));
            }
            if count == 0 {
                batch.extend_from_slice(&[AUDIO_KIND, 0, 0, 0]);
                batch.extend_from_slice(&sequence.to_be_bytes());
            }
            batch.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
            next = sequence.wrapping_add(1);
            count += 1;
            if count == BATCH {
                count = 0;
                open &= forward(std::mem::take(&mut batch));
            }
        };
        let now = Instant::now();
        let parsed = packet.as_deref().and_then(|p| p.split_first_chunk::<4>());
        if let Some((sequence, piece)) = parsed {
            incoming.take(now, u32::from_be_bytes(*sequence), piece, &mut out);
        }
        if incoming.deadline().is_some_and(|at| at <= now) {
            incoming.give_up(now, &mut out);
        }
        // Nothing follows for now, so do not keep the last one back.
        if packet.is_none() && now >= lone && count > 0 {
            count = 0;
            open &= forward(std::mem::take(&mut batch));
        }
    }
}

/// On the port a router can be told to pass on, or any other if it is taken.
async fn bind(servers: &Servers, identity: SecretKey) -> Result<Endpoint, String> {
    let builder = || Ok::<_, String>(servers.endpoint()?.secret_key(identity.clone()));
    let (v4, v6) = (
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, nearby::QUIC_PORT)),
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, nearby::QUIC_PORT)),
    );
    let known = builder()?
        .bind_addr(v4)
        .map_err(|e| e.to_string())?
        .bind_addr_with_opts(v6, BindOpts::default().set_is_required(false))
        .map_err(|e| e.to_string())?;
    let any = builder()?;
    let binding = async {
        match known.bind().await {
            Ok(endpoint) => Ok(endpoint),
            Err(_) => any.bind().await,
        }
    };
    tokio::time::timeout(Duration::from_secs(15), binding)
        .await
        .map_err(|_| "starting the remote network timed out".to_string())?
        .map_err(|e| e.to_string())
}

/// Two ways at once: the first that works counts. If none does, the error of
/// the second is the one worth showing.
pub(super) async fn either<T>(
    near: impl Future<Output = Result<T, String>>,
    far: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::pin!(near, far);
    tokio::select! {
        result = &mut near => match result {
            Ok(value) => Ok(value),
            Err(_) => far.await,
        },
        result = &mut far => match result {
            Ok(value) => Ok(value),
            Err(error) => near.await.map_err(|_| error),
        },
    }
}

/// Reach a host by its code: without a server if it is near or at the typed
/// address, and through the lookup server at the same time.
async fn reach(
    endpoint: &Endpoint,
    servers: &Servers,
    code: &str,
    typed: Option<&(String, u16)>,
) -> Result<Connection, String> {
    let key = rendezvous::key_for(code).await?.public();
    let typed = match typed {
        Some(address) => nearby::look_up(address).await,
        None => Vec::new(),
    };
    let near = async {
        let host = nearby::find(key, typed.clone()).await.ok_or("not near")?;
        link::dial(endpoint, host).await.map_err(describe)
    };
    let far = async {
        let host = rendezvous::resolve_key(servers, key).await?;
        link::dial(endpoint, nearby::expected(host, &typed))
            .await
            .map_err(describe)
    };
    either(near, far).await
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
        let endpoint = bind(&servers, identity).await?;
        let open = (endpoint, servers);
        *slot = Some(open.clone());
        Ok(open)
    }

    /// An endpoint that only knows relays. It has an identity of its own, as
    /// a relay serves each identity once. The identity lasts, so that the
    /// devices of "My devices" can know it.
    async fn relay_endpoint(
        &self,
        state: &Arc<AppState>,
        servers: &Servers,
    ) -> Result<Endpoint, String> {
        let mut slot = self.relay_only.lock().await;
        if let Some(open) = slot.as_ref().filter(|e| !e.is_closed()) {
            return Ok(open.clone());
        }
        let (identity, _) = blocking(state, |db| load_key(db, RELAY_KEY)).await?;
        let builder = servers
            .endpoint()?
            .clear_ip_transports()
            .secret_key(identity);
        let endpoint = tokio::time::timeout(Duration::from_secs(15), builder.bind())
            .await
            .map_err(|_| "starting the remote network timed out".to_string())?
            .map_err(|e| e.to_string())?;
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    /// Ask the other saved computers to wake one in their network; how many
    /// sent the packets. They are not told anything else about it.
    pub async fn wake_through_helpers(
        &self,
        state: &Arc<AppState>,
        target: &str,
        addresses: Vec<String>,
    ) -> Result<usize, String> {
        let target = target.to_string();
        let owned = state.clone();
        // Decrypted like for a connection; never leaves the backend.
        let helpers = tokio::task::spawn_blocking(move || {
            let sessions = owned.sessions.lock();
            let mut codes = std::collections::HashSet::new();
            sessions
                .iter()
                .filter(|s| s.session_type == SessionType::RemoteDesktop && s.id != target)
                .filter_map(|s| {
                    let code = s.host.clone()?;
                    let password = s.password.clone().filter(|p| !p.is_empty())?;
                    codes
                        .insert(code.clone())
                        .then_some(wake_helper::Helper { code, password })
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| e.to_string())?;
        if helpers.is_empty() {
            return Ok(0);
        }
        let (endpoint, servers) = self.endpoint(state).await?;
        Ok(wake_helper::ask_all(&endpoint, &servers, helpers, &device_name(), &addresses).await)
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
        self.check_unguarded().await?;
        let config = blocking(state, load_config).await?;
        if let Some((endpoint, _)) = self.endpoint.lock().await.take() {
            // Closing waits for the other sides to answer.
            tokio::spawn(async move { endpoint.close().await });
        }
        if let Some(endpoint) = self.relay_only.lock().await.take() {
            tokio::spawn(async move { endpoint.close().await });
        }
        self.arrange(state, app, config, servers).await?;
        self.account_resume(state).await;
        let _ = app.emit(HOST_EVENT, ());
        Ok(())
    }

    pub async fn host_status(&self, state: &Arc<AppState>) -> Result<HostStatus, String> {
        let config = blocking(state, load_config).await?;
        let (permissions, service) =
            tokio::task::spawn_blocking(|| (host::permissions(false), unattended::state()))
                .await
                .map_err(|e| e.to_string())?;
        let guarded = self.controlled() || service.controlled;
        let offered = config.enabled && config.temporary && !config.unattended && !guarded;
        let temporary_password = offered.then(|| self.visitors.lock().code(Instant::now()));
        let runtime = self.host.lock();
        Ok(HostStatus {
            temporary_password,
            options: config.options(),
            code: config.code,
            password: if guarded {
                String::new()
            } else {
                config.password
            },
            guarded,
            error: runtime.error.clone(),
            controller: runtime.controller.as_ref().map(|(name, _)| name.clone()),
            permissions,
            supported: host::platform().is_ok(),
            service,
        })
    }

    /// Whether somebody controls this computer, and with it this app.
    fn controlled(&self) -> bool {
        self.host.lock().controller.is_some()
    }

    /// The same, also when they came through the service.
    async fn guarded(&self) -> bool {
        self.controlled()
            || tokio::task::spawn_blocking(|| unattended::state().controlled)
                .await
                .unwrap_or(false)
    }

    /// Refuse what a visitor must not do, such as giving themselves rights.
    pub async fn check_unguarded(&self) -> Result<(), String> {
        if self.guarded().await {
            return Err("being_controlled".into());
        }
        Ok(())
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
        // Turning it all off is always possible, but nothing else with it.
        let off = self.guarded().await && !options.enabled;
        if !off {
            self.check_unguarded().await?;
        }
        let (config, servers) = blocking(state, move |db| {
            let mut config = load_config(db)?;
            config.enabled = options.enabled;
            if off {
                return Ok((config, load_servers(db)?));
            }
            config.sync_clipboard = options.sync_clipboard;
            config.allow_files = options.allow_files;
            config.allow_shell = options.allow_shell;
            config.keep_awake = options.keep_awake;
            config.unattended = options.unattended;
            config.quit_on_close = options.quit_on_close;
            config.lock_app = options.lock_app;
            config.idle_minutes = options.idle_minutes;
            config.lock_at_end = options.lock_at_end;
            config.wake_helper = options.wake_helper;
            config.nearby = options.nearby;
            // The service has no window to show or ask anything in.
            config.temporary = options.temporary && !options.unattended;
            config.temporary_only = options.temporary_only && config.temporary;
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
        if !enabled {
            // Whoever planned it has no say here any more.
            self.timer.cancel();
        }
        let started = if enabled && !unattended {
            self.start_host(state, app).await
        } else {
            Ok(())
        };
        // The devices may still need the door, with hosting on or off.
        self.refresh_door(state).await;
        started
    }

    /// Resume hosting after a restart if the user had left it on.
    pub async fn resume_host(self: &Arc<Self>, state: &Arc<AppState>, app: &AppHandle) {
        let _change = self.host_change.lock().await;
        let _ = blocking(state, |db| {
            super::dim_setting::on_start(db);
            Ok(())
        })
        .await;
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
        // Without a group of devices this makes no traffic at all.
        self.devices_start(state, app).await;
    }

    /// Replace the one-time password.
    pub fn renew_code(&self) {
        self.visitors.lock().renew();
    }

    /// Give this computer another device code, for when the old one got into
    /// the wrong hands: whoever knows it can disturb connecting by it.
    pub async fn new_device_code(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
    ) -> Result<(), String> {
        let _change = self.host_change.lock().await;
        self.check_unguarded().await?;
        let (config, servers) = blocking(state, |db| {
            let mut config = load_config(db)?;
            config.code = rendezvous::new_code()?;
            Ok((config, load_servers(db)?))
        })
        .await?;
        self.arrange(state, app, config, servers).await?;
        let _ = app.emit(HOST_EVENT, ());
        Ok(())
    }

    /// Set the next one-time password by hand.
    pub async fn choose_code(&self, code: String) -> Result<(), String> {
        self.check_unguarded().await?;
        let mut visitors = self.visitors.lock();
        visitors
            .choose(code, Instant::now())
            .map_err(str::to_string)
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
            // Whoever controls this computer must not let others join.
            let accept = accept && !(current.request.join && self.controlled());
            let _ = current.answer.send(accept);
        }
    }

    pub fn disconnect_controller(&self) {
        // Nobody answers any more, which counts as no.
        self.asking.lock().take();
        let mut runtime = self.host.lock();
        let watchers = std::mem::take(&mut runtime.watchers);
        for (_, connection) in runtime.controller.take().into_iter().chain(watchers) {
            connection.close(0u32.into(), b"disconnected by host");
        }
        drop(runtime);
        terminal::forget();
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
        runtime.stay_open = false;
        runtime.serving = None;
        runtime.record = None;
    }

    async fn start_host(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
    ) -> Result<(), String> {
        let config = blocking(state, load_config).await?;
        #[cfg(target_os = "linux")]
        host::wayland::keep_token_in(state.clone());
        let (endpoint, servers) = self.endpoint(state).await?;
        let drawn_on = app.clone();
        let (app, manager) = (app.clone(), self.clone());
        let notify = Arc::new(move || {
            let _ = app.emit(HOST_EVENT, ());
            // The question must be seen, or it is always answered with no.
            // So must the last chance to stop this computer from going off.
            let soon = manager.timer.plan().is_some_and(|p| p.left() <= WARNING);
            if soon || manager.asking.lock().is_some() {
                crate::tray::show(&app);
            }
        });
        let stored_in = state.clone();
        let (entries, mut visits) = mpsc::unbounded_channel::<Visit>();
        // One after the other, or the end could be stored before the start.
        tokio::spawn(async move {
            while let Some(visit) = visits.recv().await {
                let stored = blocking(&stored_in, |db| log::record(db, visit)).await;
                if let Err(error) = stored {
                    eprintln!("[remote] the visit was not recorded: {error}");
                }
            }
        });
        let record: Record = Arc::new(move |visit| {
            let _ = entries.send(visit);
        });
        let (stay_open, lock_app) = (!config.quit_on_close, config.lock_app);
        let notes = notes::show_in(drawn_on, self.notes.clone());
        self.host_on(endpoint, servers, config, notify, Some(notes))?;
        let mut runtime = self.host.lock();
        runtime.stay_open = stay_open;
        runtime.lock_app = lock_app;
        runtime.record = Some(record);
        Ok(())
    }

    /// Host without the app: no window, no database, no signed-in user.
    #[cfg(windows)]
    pub async fn host_unattended(
        self: &Arc<Self>,
        setup: Setup,
        identity: SecretKey,
        log: fn(&str),
        mark_controlled: fn(bool),
    ) -> Result<(), String> {
        let endpoint = bind(&setup.servers, identity).await?;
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
            temporary_only: false,
            ask_first: false,
            quit_on_close: false,
            lock_app: false,
            idle_minutes: 0,
            lock_at_end: setup.lock_at_end,
            // The service takes no settings of this kind.
            wake_helper: false,
            // It cannot know the list: it asks for the password.
            devices: false,
            nearby: setup.nearby,
        };
        let manager = Arc::downgrade(self);
        let notify = Arc::new(move || {
            let Some(manager) = manager.upgrade() else {
                return;
            };
            mark_controlled(manager.controlled());
            let error = manager.host.lock().error.clone();
            if let Some(error) = error {
                log(&error);
            }
        });
        self.host_on(endpoint, setup.servers, config, notify, None)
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
        self.host.lock().serving = Some(config.wake_helper);
        // This acceptor takes over from the one that served only the devices.
        if let Some(door) = self.door.lock().take() {
            door.abort();
        }
        endpoint.set_alpns(self.wanted_alpns());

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
        let answering = config.nearby.then(|| {
            let (endpoint, code) = (endpoint.clone(), config.code.clone());
            tokio::spawn(async move {
                let Ok(key) = rendezvous::key_for(&code).await else {
                    return;
                };
                let keys = [key, endpoint.secret_key().clone()];
                nearby::serve(&endpoint, &keys, nearby::PORT).await;
            })
        });
        let acceptor = {
            let (manager, notify) = (self.clone(), notify.clone());
            tokio::spawn(async move {
                // Strangers may open connections; bound the unauthenticated ones.
                let slots = Arc::new(tokio::sync::Semaphore::new(32));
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
                        if connection.alpn() == DEVICES_ALPN {
                            // Pairing and syncing: never near a session either.
                            manager.serve_devices(&endpoint, connection).await;
                            drop(slot);
                            return;
                        }
                        if connection.alpn() == MEMBER_ALPN {
                            // Only the devices of the list, and only as the
                            // host allows it: one-time codes only means no.
                            let allowed = config.accepts(false);
                            let link = link::accept_member(
                                connection,
                                |id| allowed && manager.devices.may_open_session(id),
                                &name,
                            )
                            .await;
                            drop(slot);
                            if let Ok(link) = link {
                                manager.serve(link, &config, &notify, notes).await;
                            }
                            return;
                        }
                        if connection.alpn() == WAKE_ALPN {
                            // Not a session: it never gets near one.
                            let _ = wake_helper::serve(
                                &endpoint,
                                connection,
                                config.wake_helper && config.accepts(false),
                                &config.password,
                                &name,
                                &manager.limiter,
                                &manager.wakes,
                                wake_helper::send_for_real(),
                            )
                            .await;
                            drop(slot);
                            return;
                        }
                        let peer = *connection.remote_id().as_bytes();
                        let asked_for_code = AtomicBool::new(false);
                        let password = |peer: &[u8; 32], temporary: bool| {
                            // An empty one lets nobody in.
                            if !config.accepts(temporary) {
                                return String::new();
                            }
                            if !temporary {
                                return config.password.clone();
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
        let planner = {
            let mut plans = self.timer.subscribe();
            tokio::spawn(async move {
                loop {
                    let plan = *plans.borrow_and_update();
                    if let Some(plan) = plan {
                        let wait = plan.left().saturating_sub(WARNING);
                        if let Ok(changed) = tokio::time::timeout(wait, plans.changed()).await {
                            if changed.is_err() {
                                return;
                            }
                            notify();
                            continue;
                        }
                        notify();
                    }
                    if plans.changed().await.is_err() {
                        return;
                    }
                    notify();
                }
            })
        };
        let mut runtime = self.host.lock();
        runtime.tasks.extend([announcer, acceptor, planner]);
        runtime.tasks.extend(answering);
        runtime._awake = keep_awake.then(|| Awake::start(false)).flatten();
        Ok(())
    }

    /// Who is connected to this computer through the app.
    pub fn visitor(&self) -> Option<Visitor> {
        let runtime = self.host.lock();
        let name = runtime.controller.as_ref().map(|(name, _)| name.clone());
        let watchers: Vec<_> = runtime.watchers.iter().map(|w| w.0.clone()).collect();
        (name.is_some() || !watchers.is_empty()).then(|| Visitor {
            name,
            watchers,
            files: runtime.offer.is_some(),
            lock: runtime.lock_app,
            mic: self.mic_on.load(Ordering::Acquire),
        })
    }

    /// Let the controller fetch these.
    pub fn offer(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let runtime = self.host.lock();
        let offer = runtime.offer.as_ref().ok_or(bulk::FILES_DISABLED)?;
        offer.send(paths).map_err(|_| "not connected".into())
    }

    /// Whether closing the window should leave the app running.
    pub fn stays_open(&self) -> bool {
        self.host.lock().stay_open
    }

    /// Note the start of a visit; what it returns notes the end.
    fn visit(&self, link: &Link) -> impl FnOnce() {
        let record = self.host.lock().record.clone();
        let visit = Visit {
            id: uuid::Uuid::new_v4().to_string(),
            name: displayable(&link.peer_name),
            watch: link.wish.watch,
            temporary: link.temporary,
            from: log::now(),
            to: None,
        };
        if let Some(record) = &record {
            record(visit.clone());
        }
        move || {
            if let Some(record) = record {
                record(Visit {
                    to: Some(log::now()),
                    ..visit
                });
            }
        }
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
                watch: link.wish.watch,
                left: 0,
                join: false,
                member: link.member,
                compare: String::new(),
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

    /// End the present session if the new controller may take its place.
    async fn make_room(&self, link: &Link) {
        // Someone coming back after a broken connection, which this side may
        // not have noticed yet, must not find the place taken by themselves.
        let current = self.host.lock().controller.clone();
        let reason = current.and_then(|(_, old)| {
            if old.remote_id() == link.connection.remote_id() {
                Some((old, None))
            } else if link.wish.take_over && !link.temporary {
                // Whoever knows the permanent password is at home here; a
                // one-time visitor is not.
                Some((old, Some(link::TAKEN_OVER)))
            } else {
                None
            }
        });
        if let Some((old, reason)) = reason {
            match reason {
                Some(reason) => old.close(0u32.into(), reason),
                None => terminal::replace(&old),
            }
            for _ in 0..30 {
                if !self.busy.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    /// Show the screen to someone, next to whoever controls it.
    async fn serve_watcher(&self, mut link: Link, config: &HostConfig, notify: &Notify) {
        // One-time passwords are for one helper, and are used up by that.
        if link.temporary {
            Self::turn_away(link, "watch_refused").await;
            return;
        }
        if config.ask_first {
            // One question at a time: a second would count as a no to the first.
            if self.asking.lock().is_some() {
                Self::turn_away(link, "busy").await;
                return;
            }
            if let Err(reason) = self.ask(&mut link, notify).await {
                Self::turn_away(link, reason).await;
                return;
            }
        }
        let connection = link.connection.clone();
        let admitted = {
            let mut runtime = self.host.lock();
            let watchers = &mut runtime.watchers;
            // Coming back after a broken connection.
            watchers.retain(|(_, old)| {
                let same = old.remote_id() == connection.remote_id();
                if same {
                    terminal::replace(old);
                }
                !same
            });
            let room = watchers.len() < MAX_WATCHERS;
            if room {
                watchers.push((displayable(&link.peer_name), connection.clone()));
            }
            room
        };
        if !admitted {
            Self::turn_away(link, "watch_full").await;
            return;
        }
        let leaves = self.visit(&link);
        notify();
        if let Ok(platform) = host::platform() {
            let platform = self.screens.open(platform, false);
            let desk = Desk {
                watch: true,
                timer: self.timer.clone(),
                ..Default::default()
            };
            let _ = host::session::run(link, platform, None, Rights::default(), desk).await;
        }
        leaves();
        let id = connection.stable_id();
        let mut runtime = self.host.lock();
        runtime.watchers.retain(|(_, c)| c.stable_id() != id);
        drop(runtime);
        notify();
    }

    async fn serve(
        &self,
        mut link: Link,
        config: &HostConfig,
        notify: &Notify,
        notes: Option<Notes>,
    ) {
        if link.wish.watch {
            self.serve_watcher(link, config, notify).await;
            return;
        }
        let peer = *link.connection.remote_id().as_bytes();
        let before = self.visitors.lock().returning(&peer, Instant::now());
        self.make_room(&link).await;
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
        let leaves = self.visit(&link);
        self.host.lock().controller = Some((name, connection.clone()));
        // Nobody shows a pairing code to someone who controls this computer.
        self.devices.cancel_pairing();
        // Removed while the session began: the removal has been seen by now.
        if link.member && !self.devices.may_open_session(&connection.remote_id()) {
            connection.close(0u32.into(), b"removed");
        }
        // Files and terminals leave no trace on the screen, which is too much
        // for someone who was only let in this once.
        let rights = Rights {
            files: config.allow_files && !temporary,
            shell: config.allow_shell && !temporary,
            // As far as the mouse reaches, which a one-time visitor has too.
            // The service has nobody there to start programs for.
            apps: !host::UNATTENDED.load(Ordering::Acquire),
        };
        let (offer, offering) = mpsc::unbounded_channel();
        // The controller has the mouse too, so it could pick any file itself.
        // The service has nobody in front of it to pick files.
        if notes.is_some() && rights.files {
            self.host.lock().offer = Some(offer);
        }
        notify();
        let desk = Desk {
            notes,
            offering: Some(offering),
            watch: false,
            lock_at_end: config.lock_at_end,
            timer: self.timer.clone(),
            idle: (config.idle_minutes > 0)
                .then(|| Duration::from_secs(u64::from(config.idle_minutes) * 60)),
            on_mic: Some({
                let (flag, notify) = (self.mic_on.clone(), notify.clone());
                Arc::new(move |on| {
                    flag.store(on, Ordering::Release);
                    notify();
                })
            }),
        };
        if let Ok(platform) = host::platform() {
            let platform = self.screens.open(platform, true);
            let clipboard = config
                .sync_clipboard
                .then(ClipboardSync::start)
                .and_then(Result::ok);
            let _ = host::session::run(link, platform, clipboard, rights, desk).await;
        }
        leaves();
        let broken = link::is_broken(&connection);
        self.visitors.lock().ended(broken, Instant::now());
        let mut runtime = self.host.lock();
        runtime.controller = None;
        runtime.offer = None;
        drop(runtime);
        self.mic_on.store(false, Ordering::Release);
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
        address: Option<String>,
        password: &str,
        how: Connecting,
        on_control: impl Fn(Control) + Send + Sync + 'static,
        on_frame: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
        on_end: impl FnOnce(Ending) + Send + 'static,
    ) -> Result<String, String> {
        let member = code.strip_prefix(super::member_sessions::PREFIX);
        let code = match member {
            Some(_) => String::new(),
            None => rendezvous::normalize_code(code)?,
        };
        let member = member.map(str::to_string);
        let typed = address
            .filter(|a| !a.trim().is_empty() && !how.relay_only)
            .map(|a| nearby::parse_address(&a))
            .transpose()?;
        let (mut endpoint, servers) = self.endpoint(state).await?;
        if how.relay_only {
            endpoint = self.relay_endpoint(state, &servers).await?;
        }
        let name = device_name();
        let wish = how.wish();
        let link = match member {
            Some(member) => {
                self.connect_member(&endpoint, &member, typed.as_ref(), &name, how)
                    .await?
            }
            None => {
                let connection = link::keep_trying(|| async {
                    if how.relay_only {
                        let host = rendezvous::resolve(&servers, &code).await?;
                        return link::dial(&endpoint, host.into()).await.map_err(describe);
                    }
                    reach(&endpoint, &servers, &code, typed.as_ref()).await
                })
                .await?;
                how.check(&connection).await?;
                link::introduce(&endpoint, connection, password, &name, wish)
                    .await
                    .map_err(describe)?
            }
        };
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
                mic: None,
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
        // What is copied here is none of their business when only looking.
        let mut clipboard = (!how.watch).then(ClipboardSync::start).and_then(Result::ok);
        let inbox = clipboard.as_ref().map(ClipboardSync::inbox);
        // The host may only send clipboard images, never touch our files.
        tokio::spawn(bulk::serve(
            connection.clone(),
            Rights::default(),
            inbox.clone(),
            Default::default(),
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
            let mut pulling: Option<tokio::task::JoinHandle<()>> = None;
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
                        let pull = tokio::spawn(async move {
                            match bulk::pull_clipboard(&from, files).await {
                                Ok(paths) => inbox.set(Clip::Files(paths)),
                                Err(error) => complain(error),
                            }
                        });
                        // Only the latest copy counts, and one at a time keeps
                        // a host from filling this disk.
                        if let Some(old) = pulling.replace(pull) {
                            old.abort();
                        }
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
        let detoured = Arc::new(AtomicBool::new(false));
        if how.direct_only {
            let (connection, detoured) = (connection.clone(), detoured.clone());
            tokio::spawn(async move {
                link::falls_back(&connection).await;
                if connection.close_reason().is_none() {
                    detoured.store(true, Ordering::Release);
                    connection.close(0u32.into(), b"no direct path");
                }
            });
        }
        let frames = connection.clone();
        let manager = self.clone();
        tokio::spawn(async move {
            while let Ok((view, arriving)) = link::next_frame(&frames).await {
                let frame = match arriving {
                    Arriving::Picture(frame) => frame,
                    Arriving::Colour(colour) => {
                        let (on_frame, views) = (on_frame.clone(), views.clone());
                        tokio::spawn(async move {
                            let Some(frame) = colour.await else { return };
                            if view == 0 {
                                on_frame(frame);
                                return;
                            }
                            let sink = views.lock().get(&view).map(|(_, sink)| sink.clone());
                            if let Some(sink) = sink {
                                sink(frame);
                            }
                        });
                        continue;
                    }
                };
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
            // A new attempt finds the direct way again, or says there is none.
            let ending = if link::is_broken(&frames) || detoured.load(Ordering::Acquire) {
                Ending::Lost
            } else if link::is_closed_for(&frames, link::TAKEN_OVER) {
                Ending::TakenOver
            } else if link::is_closed_for(&frames, link::IDLE) {
                Ending::Idle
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
        let mut controllers = self.controllers.lock();
        let controller = controllers.get_mut(id).ok_or("not connected")?;
        if let Control::SetMic { on } = &message {
            // Each time from the start, with new numbers.
            controller.mic = if *on { Some(mic::Sender::new()?) } else { None };
        }
        controller
            .outgoing
            .send(message)
            .map_err(|_| "not connected".to_string())
    }

    /// Microphone sound as 16-bit mono samples at 48 kHz, for the host. Only
    /// goes out between `SetMic` on and off.
    pub fn send_mic(&self, id: &str, samples: &[u8]) -> Result<(), String> {
        let mut controllers = self.controllers.lock();
        let controller = controllers.get_mut(id).ok_or("not connected")?;
        if let Some(sender) = controller.mic.as_mut() {
            sender.push(&controller.connection, samples, Instant::now());
        }
        Ok(())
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
                let (has_saved, confirm, english) = blocking(state, move |db| {
                    let has = db.load_app_setting_key(&key)?.is_some();
                    Ok((has, presence_enabled(db), crate::tray::english(db)))
                })
                .await?;
                if !has_saved {
                    return Ok(false);
                }
                // Before the password is even read, so it stays sealed.
                let guarded = self.guarded().await;
                let reason = if english {
                    "unlock a remote computer with its saved password"
                } else {
                    "用保存的密码解锁远程电脑"
                };
                let target = session_id.as_str();
                self.presence
                    .allow_saved(&presence::System, confirm, guarded, target, reason)
                    .await?;
                // Somebody may have connected while the prompt was open.
                if self.guarded().await {
                    return Err("being_controlled".into());
                }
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

    /// What this computer can confirm with, and whether the check is on.
    pub async fn presence_info(
        &self,
        state: &Arc<AppState>,
    ) -> Result<(Option<&'static str>, bool), String> {
        let enabled = blocking(state, |db| Ok(presence_enabled(db)));
        let kind = tokio::task::spawn_blocking(|| presence::System.kind().map(|k| k.code()));
        let kind = kind.await.map_err(|e| e.to_string())?;
        Ok((kind, enabled.await?))
    }

    /// Turn the check on or off. Off needs the confirmation itself.
    pub async fn set_presence(&self, state: &Arc<AppState>, wanted: bool) -> Result<(), String> {
        let (current, english) = blocking(state, |db| {
            Ok((presence_enabled(db), crate::tray::english(db)))
        })
        .await?;
        let reason = if english {
            "turn off the confirmation before unlocking"
        } else {
            "关闭解锁前的确认"
        };
        let guarded = self.guarded().await;
        self.presence
            .allow_change(&presence::System, current, wanted, guarded, reason)
            .await?;
        if self.guarded().await {
            return Err("being_controlled".into());
        }
        blocking(state, move |db| {
            if wanted {
                db.save_app_setting_key(presence::SETTING_KEY, "1")
            } else {
                db.delete_app_setting_key(presence::SETTING_KEY)
            }
        })
        .await
    }

    fn connection(&self, id: &str) -> Result<Connection, String> {
        let controllers = self.controllers.lock();
        let controller = controllers.get(id).ok_or("not connected")?;
        Ok(controller.connection.clone())
    }

    pub async fn list_apps(&self, id: &str) -> Result<Vec<super::apps::App>, String> {
        let connection = self.connection(id)?;
        bulk::list_apps(&connection).await
    }

    pub async fn start_app(&self, id: &str, app: String) -> Result<(), String> {
        let connection = self.connection(id)?;
        bulk::start_app(&connection, app).await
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
        self: &Arc<Self>,
        id: &str,
        terminal: String,
        cols: u16,
        rows: u16,
        show: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
    ) -> Result<(), String> {
        let (manager, session) = (self.clone(), id.to_string());
        let reach = move || manager.connection(&session).ok();
        let input = terminal::run(reach, (cols, rows), show).await?;
        let mut terminals = self.terminals.lock();
        terminals.retain(|_, (_, open)| !open.is_closed());
        terminals.insert(terminal, (id.to_string(), input));
        Ok(())
    }

    pub async fn terminal_input(&self, terminal: &str, input: TerminalInput) -> Result<(), String> {
        let open = self.terminals.lock().get(terminal).cloned();
        let (_, sender) = open.ok_or("not connected")?;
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

    /// With `coming_back`, only to connect again: terminals wait for that.
    pub fn disconnect(&self, id: &str, coming_back: bool) {
        if !coming_back {
            self.terminals.lock().retain(|_, (of, _)| of != id);
        }
        if let Some(controller) = self.controllers.lock().remove(id) {
            let reason = if coming_back {
                link::COMING_BACK
            } else {
                b"closed by user"
            };
            controller.connection.close(0u32.into(), reason);
        }
    }

    /// Called on exit: tell peers now instead of leaving them to time out.
    pub fn close_all(&self) {
        self.disconnect_controller();
        for (_, controller) in self.controllers.lock().drain() {
            controller.connection.close(0u32.into(), b"app closed");
        }
        // The sessions will not get around to it any more.
        self.screens.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::super::link::tests::connected_pair;
    use super::*;
    use crate::remote::protocol::VideoHeader;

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

    #[test]
    fn each_kind_of_password_can_be_turned_off() {
        let config = |temporary, temporary_only| HostConfig {
            temporary,
            temporary_only,
            ..Default::default()
        };
        let accepts = |c: HostConfig| (c.accepts(true), c.accepts(false));
        assert_eq!(accepts(config(false, false)), (false, true));
        assert_eq!(accepts(config(true, false)), (true, true));
        assert_eq!(accepts(config(true, true)), (true, false));
        // Settings from before this existed keep the permanent password.
        let old: HostConfig = serde_json::from_str(r#"{"temporary":true}"#).unwrap();
        assert_eq!(accepts(old), (true, true));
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
            mic: None,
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
    async fn only_the_permanent_password_can_take_over() {
        for (take_over, temporary) in [(true, false), (true, true), (false, false)] {
            let (first, present, _first_endpoints) = connected_pair().await;
            let (_second, mut newcomer, _endpoints) = connected_pair().await;
            (newcomer.wish.take_over, newcomer.temporary) = (take_over, temporary);
            let manager = RemoteManager::default();
            assert!(manager.check_unguarded().await.is_ok());
            manager.host.lock().controller = Some(("Ann".into(), present.connection));
            assert!(manager.check_unguarded().await.is_err());
            manager.make_room(&newcomer).await;
            let closed = first.connection.closed();
            let closed = tokio::time::timeout(Duration::from_millis(300), closed).await;
            let allowed = take_over && !temporary;
            assert_eq!(closed.is_ok(), allowed);
            assert_eq!(
                link::is_closed_for(&first.connection, link::TAKEN_OVER),
                allowed
            );
        }
    }

    /// The next picture that can stand alone, with its size.
    async fn next_keyframe(connection: &Connection) -> (VideoHeader, Vec<u8>) {
        let wait = async {
            loop {
                let frame = link::receive_frame(connection).await.unwrap();
                let header = VideoHeader::decode(&frame).unwrap();
                if header.keyframe {
                    return (header, frame[VideoHeader::LEN..].to_vec());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .expect("no picture arrived")
    }

    /// Everything but the window: real screens, encoders and connections.
    /// With `GWSHELL_DUMP` it leaves the pictures there.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a desktop"]
    async fn live_host_shows_one_screen_to_two_people() {
        let manager = Arc::new(RemoteManager::default());
        let visits = Arc::new(Mutex::new(Vec::new()));
        let noted = visits.clone();
        manager.host.lock().record = Some(Arc::new(move |visit| noted.lock().push(visit)));
        let notify: Notify = Arc::new(|| {});
        let serve = |link: Link| {
            let (manager, notify) = (manager.clone(), notify.clone());
            let config = HostConfig::default();
            tokio::spawn(async move { manager.serve(link, &config, &notify, None).await })
        };
        let (mut lead, host, _lead_endpoints) = connected_pair().await;
        let (mut viewer, mut viewed, _viewer_endpoints) = connected_pair().await;
        viewed.wish.watch = true;
        let tasks = [serve(host), serve(viewed)];

        let mut display = None;
        for (link, watches) in [(&mut lead, false), (&mut viewer, true)] {
            let first = read_message(&mut link.control_rx, MAX_CONTROL_LEN).await;
            let Ok(Control::Displays {
                displays, watching, ..
            }) = first
            else {
                panic!("{first:?}");
            };
            assert_eq!(watching, watches);
            display = displays
                .iter()
                .find(|d| d.primary)
                .or(displays.first())
                .cloned();
        }
        let display = display.unwrap();
        println!("{display:?}");
        assert!(manager.check_unguarded().await.is_err());
        assert_eq!(manager.visitor().unwrap().watchers.len(), 1);

        let start = |max_edge| Control::StartVideo {
            view: 0,
            display: display.id,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge,
            hevc: false,
            colour: false,
            halves: false,
        };
        let dump = |name: &str, data: &[u8]| {
            if let Some(dir) = std::env::var_os("GWSHELL_DUMP") {
                std::fs::write(Path::new(&dir).join(name), data).unwrap();
            }
        };
        // The one in control decides about the size, also when coming second.
        write_message(&mut viewer.control_tx, &start(480))
            .await
            .unwrap();
        let (header, _) = next_keyframe(&viewer.connection).await;
        assert_eq!(header.width.max(header.height), 480);
        for (edge, name) in [(800, "small"), (0, "full")] {
            write_message(&mut lead.control_tx, &start(edge))
                .await
                .unwrap();
            let wanted = match edge {
                0 => display.width.max(display.height) & !1,
                edge => edge,
            };
            for (link, who) in [(&lead, "lead"), (&viewer, "viewer")] {
                loop {
                    let (header, data) = next_keyframe(&link.connection).await;
                    println!(
                        "{who}: {}x{}, {} bytes",
                        header.width,
                        header.height,
                        data.len()
                    );
                    // Pictures of the size before may still be on their way.
                    if u32::from(header.width.max(header.height)) == wanted {
                        dump(&format!("{name}-{who}.h264"), &data);
                        break;
                    }
                }
            }
        }

        // One leaving must not take the picture from the other.
        viewer.connection.close(0u32.into(), b"");
        let again = Control::RequestKeyframe { view: 0 };
        for _ in 0..3 {
            write_message(&mut lead.control_tx, &again).await.unwrap();
            next_keyframe(&lead.connection).await;
        }
        lead.connection.close(0u32.into(), b"");
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(20), task)
                .await
                .expect("the session goes on")
                .unwrap();
        }
        assert!(manager.visitor().is_none());
        assert!(manager.check_unguarded().await.is_ok());
        let ended = visits
            .lock()
            .iter()
            .filter(|v: &&Visit| v.to.is_some())
            .count();
        assert_eq!((visits.lock().len(), ended), (4, 2));
    }

    #[tokio::test]
    async fn watching_needs_the_permanent_password_and_a_free_place() {
        let config = HostConfig::default();
        let notify: Notify = Arc::new(|| {});
        for (temporary, reason) in [(true, "watch_refused"), (false, "watch_full")] {
            let manager = RemoteManager::default();
            let mut present = Vec::new();
            for _ in 0..MAX_WATCHERS {
                let (controller, host, endpoints) = connected_pair().await;
                let watcher = ("Bob".into(), host.connection.clone());
                manager.host.lock().watchers.push(watcher);
                present.push((controller, host, endpoints));
            }
            let (mut controller, mut host, _endpoints) = connected_pair().await;
            host.temporary = temporary;
            let (_, message) = tokio::join!(manager.serve_watcher(host, &config, &notify), async {
                let message: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
                    .await
                    .unwrap();
                controller.connection.close(0u32.into(), b"");
                message
            });
            let message_expected = reason.to_string();
            assert_eq!(
                message,
                Control::Error {
                    message: message_expected
                }
            );
            // Ending things ends them for everyone.
            manager.disconnect_controller();
            for (controller, ..) in &present {
                let closed = controller.connection.closed();
                tokio::time::timeout(Duration::from_secs(5), closed)
                    .await
                    .unwrap();
            }
            assert!(manager.visitor().is_none());
        }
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

    async fn meet_by_code(code: &str, typed: Option<&(String, u16)>) -> Result<Connection, String> {
        let servers = Servers::default();
        let mut key = [0; 32];
        getrandom::getrandom(&mut key).unwrap();
        let controller = bind(&servers, SecretKey::from_bytes(&key)).await?;
        let started = Instant::now();
        let connection = reach(&controller, &servers, code, typed).await?;
        println!("reached after {:?}", started.elapsed());
        Ok(connection)
    }

    /// Two computers in a network without internet. On the one:
    /// `NEARBY=host`, on the other `NEARBY=controller`, or the host's address.
    #[tokio::test]
    #[ignore = "needs two computers in one network"]
    async fn found_in_the_local_network() {
        const CODE: &str = "314159265358";
        let role = std::env::var("NEARBY").unwrap();
        if role == "host" {
            let servers = Servers::default();
            let host = bind(&servers, SecretKey::from_bytes(&[4; 32])).await;
            let host = host.unwrap();
            host.set_alpns(vec![ALPN.to_vec()]);
            println!("bound to {:?}", host.bound_sockets());
            let keys = [rendezvous::key_for(CODE).await.unwrap()];
            let accept = async {
                while let Some(incoming) = host.accept().await {
                    if let Ok(connection) = incoming.await {
                        tokio::spawn(async move { connection.closed().await });
                    }
                }
            };
            let serving = nearby::serve(&host, &keys, nearby::PORT);
            let _ = tokio::time::timeout(Duration::from_secs(40), async {
                tokio::join!(serving, accept)
            })
            .await;
            return;
        }
        let typed = (role != "controller").then(|| nearby::parse_address(&role).unwrap());
        let connection = meet_by_code(CODE, typed.as_ref()).await.unwrap();
        let direct_only = Connecting {
            direct_only: true,
            ..Default::default()
        };
        direct_only.check(&connection).await.unwrap();
        assert!(meet_by_code("271828182845", None).await.is_err());
    }

    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn found_through_the_lookup_server_if_nobody_near_answers() {
        let servers = Servers::default();
        let host = servers.endpoint().unwrap().alpns(vec![ALPN.to_vec()]);
        let host = host.bind().await.unwrap();
        let online = tokio::time::timeout(Duration::from_secs(20), host.online());
        online.await.unwrap();
        let code = rendezvous::new_code().unwrap();
        rendezvous::publish(&servers, host.id(), &code)
            .await
            .unwrap();
        // Nobody listens there any more.
        let stale = nearby::parse_address("127.0.0.1:9").unwrap();
        let (reached, _accepted) = tokio::join!(meet_by_code(&code, Some(&stale)), async {
            host.accept().await.unwrap().await
        });
        assert_eq!(reached.unwrap().remote_id(), host.id());
    }

    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn a_relayed_connection_is_refused_if_only_direct_will_do() {
        let servers = Servers::default();
        let builder = || servers.endpoint().unwrap().clear_ip_transports();
        let host = builder().alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let online = tokio::time::timeout(Duration::from_secs(20), host.online());
        online.await.unwrap();
        let controller = builder().bind().await.unwrap();
        let (dialled, _accepted) = tokio::join!(link::dial(&controller, host.addr()), async {
            host.accept().await.unwrap().await.unwrap()
        });
        let connection = dialled.unwrap();
        Connecting::default().check(&connection).await.unwrap();
        // This is what ends a session that loses its direct way.
        let falls = tokio::time::timeout(Duration::from_secs(5), link::falls_back(&connection));
        falls.await.unwrap();
        let direct_only = Connecting {
            direct_only: true,
            ..Default::default()
        };
        assert_eq!(
            direct_only.check(&connection).await,
            Err("no_direct_path".into())
        );
        assert!(connection.close_reason().is_some());
    }
}

#[path = "manager_devices.rs"]
mod devices_api;
pub use devices_api::{DevicesView, PairingView};
#[path = "manager_account.rs"]
mod account_api;
pub use account_api::AccountView;
