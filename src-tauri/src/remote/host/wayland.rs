//! Linux host for Wayland sessions, through the desktop's own portals:
//! `org.freedesktop.portal.ScreenCast` for the pictures (PipeWire, see
//! `pipewire.rs`) and `org.freedesktop.portal.RemoteDesktop` for the mouse and
//! keyboard. The desktop asks its user once; its answer is kept as a restore
//! token, so later sessions need no question. Nothing here goes around the
//! portal: where it says no, there is no capture and no input.

use super::input::{take_whole, DisplayArea};
use super::keymap::native_code;
use super::linux::LinuxPlatform;
use super::pipewire::PipewireGrabber;
use super::software::{self, Grabber, Picture};
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, VideoSink, VideoStream,
};
use crate::remote::protocol::{Control, Cursor, Display, MouseButton};
use crate::state::AppState;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";

/// The settings key of the portal's restore token.
const TOKEN_KEY: &str = "remote_wayland_restore_token";

/// How long the person at the computer has to answer the portal's question.
const ANSWER: Duration = Duration::from_secs(120);

/// After a refusal, nobody is asked again for this long.
const DECLINE_MEMORY: Duration = Duration::from_secs(300);

/// Whether this session is a Wayland one, going by what the login sets.
pub fn is_wayland() -> bool {
    session_is_wayland(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
    )
}

fn session_is_wayland(session_type: Option<&str>, wayland_display: bool) -> bool {
    match session_type {
        Some("wayland") => true,
        // An X11 session that happens to have a nested compositor stays X11.
        Some("x11") | Some("tty") | Some("mir") => false,
        _ => wayland_display,
    }
}

/// Where the restore token is kept.
static STORE: Mutex<Option<Arc<AppState>>> = Mutex::new(None);

/// Keep the portal's restore token in this app's database.
pub fn keep_token_in(state: Arc<AppState>) {
    *STORE.lock() = Some(state);
}

fn saved_token() -> Option<String> {
    let state = STORE.lock().clone()?;
    state
        .db
        .load_app_setting_key(TOKEN_KEY)
        .ok()
        .flatten()
        .filter(|token| !token.is_empty())
}

fn save_token(token: &str) {
    let Some(state) = STORE.lock().clone() else {
        return;
    };
    if let Err(error) = state.db.save_app_setting_key(TOKEN_KEY, token) {
        eprintln!("[remote] the screen share token was not saved: {error}");
    }
}

fn forget_token() {
    if let Some(state) = STORE.lock().clone() {
        let _ = state.db.delete_app_setting_key(TOKEN_KEY);
    }
}

/// One shared screen, as the portal describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub node: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

fn inner<'a, 'b>(mut value: &'a Value<'b>) -> &'a Value<'b> {
    while let Value::Value(next) = value {
        value = next;
    }
    value
}

fn pair(value: &Value) -> Option<(i32, i32)> {
    let Value::Structure(fields) = inner(value) else {
        return None;
    };
    match fields.fields() {
        [a, b] => match (inner(a), inner(b)) {
            (Value::I32(a), Value::I32(b)) => Some((*a, *b)),
            _ => None,
        },
        _ => None,
    }
}

/// Read the `a(ua{sv})` of a Start response.
fn parse_streams(value: &Value) -> Vec<Stream> {
    let Value::Array(items) = inner(value) else {
        return vec![];
    };
    items
        .iter()
        .filter_map(|item| {
            let Value::Structure(entry) = inner(item) else {
                return None;
            };
            let [node, properties] = entry.fields() else {
                return None;
            };
            let (Value::U32(node), Value::Dict(properties)) = (inner(node), inner(properties))
            else {
                return None;
            };
            let find = |name: &str| {
                properties.iter().find_map(|(key, value)| match inner(key) {
                    Value::Str(key) if key.as_str() == name => pair(value),
                    _ => None,
                })
            };
            Some(Stream {
                node: *node,
                position: find("position"),
                size: find("size").filter(|(w, h)| *w > 0 && *h > 0),
            })
        })
        .collect()
}

/// Pointer pictures as metadata if the desktop can, or none at all: the
/// controller shows the pointer itself, so one in the picture would be two.
fn cursor_mode(available: u32) -> u32 {
    if available & 4 != 0 {
        4
    } else if available & 1 != 0 {
        1
    } else {
        2
    }
}

fn evdev_button(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
    }
}

/// The X keysym of a typed character; None for what cannot be typed.
fn keysym(c: char) -> Option<i32> {
    Some(match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as i32,
        c if c.is_control() => return None,
        c => 0x0100_0000 + c as i32,
    })
}

type Results = HashMap<String, OwnedValue>;

fn token(kind: &str) -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    format!(
        "gwshell_{kind}_{}_{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Where the portal answers a request made with `token`.
fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

fn bus_error(error: impl std::fmt::Display) -> String {
    format!("wayland_no_portal: {error}")
}

/// Make a request and wait for the portal's answer. `send` gets the token to
/// put in its options.
fn ask(
    connection: &Connection,
    wait: Duration,
    send: impl FnOnce(&str) -> zbus::Result<()>,
) -> Result<Results, String> {
    let token = token("request");
    let unique = connection.unique_name().ok_or("wayland_no_portal")?;
    let path = request_path(unique.as_str(), &token);
    let request = Proxy::new(
        connection,
        DESTINATION,
        path,
        "org.freedesktop.portal.Request",
    )
    .map_err(bus_error)?;
    // Listening before asking, or a quick answer would be missed.
    let mut answers = request.receive_signal("Response").map_err(bus_error)?;
    send(&token).map_err(bus_error)?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("remote-portal".into())
        .spawn(move || {
            let _request = request;
            let answer = answers
                .next()
                .and_then(|m| m.body().deserialize::<(u32, Results)>().ok());
            let _ = tx.send(answer);
        })
        .map_err(|e| e.to_string())?;
    match rx.recv_timeout(wait) {
        Ok(Some((0, results))) => Ok(results),
        // The user pressed cancel.
        Ok(Some((1, _))) => Err("wayland_declined".into()),
        Ok(_) => Err("wayland_failed".into()),
        Err(_) => Err("wayland_timeout".into()),
    }
}

type Options<'a> = HashMap<&'a str, Value<'a>>;

fn text_of(results: &Results, key: &str) -> Option<String> {
    match inner(results.get(key)?) {
        Value::Str(text) => Some(text.as_str().to_string()),
        Value::ObjectPath(path) => Some(path.as_str().to_string()),
        _ => None,
    }
}

/// Ask to be remembered, so that the next share needs no answer.
fn persist<'a>(options: &mut Options<'a>, restore: &'a Option<String>) {
    options.insert("persist_mode", Value::from(2u32));
    if let Some(token) = restore {
        options.insert("restore_token", Value::from(token.as_str()));
    }
}

/// An open share: what the portal agreed to show, and to let us do.
pub struct Portal {
    connection: Connection,
    session: OwnedObjectPath,
    cast: Proxy<'static>,
    /// Present when the portal lets us press keys and move the mouse.
    remote: Option<Proxy<'static>>,
    streams: Vec<Stream>,
    /// Sizes learned from the pictures, for streams that gave none.
    learned: Mutex<Vec<Option<(u32, u32)>>>,
    closed: Arc<AtomicBool>,
    cursor: Arc<Mutex<Option<Cursor>>>,
}

impl Portal {
    fn open() -> Result<Self, String> {
        let connection = Connection::session().map_err(bus_error)?;
        // Newer portals want to know who is asking. Old ones have no such call.
        if let Ok(registry) = Proxy::new(
            &connection,
            DESTINATION,
            PATH,
            "org.freedesktop.host.portal.Registry",
        ) {
            let options = Options::new();
            let _ = registry.call_method("Register", &("com.gwshell.desktop", options));
        }
        let cast = Proxy::new(&connection, DESTINATION, PATH, SCREEN_CAST).map_err(bus_error)?;
        let modes: u32 = cast
            .get_property("AvailableCursorModes")
            .map_err(|_| "wayland_no_portal: ScreenCast is not offered".to_string())?;
        let remote = Proxy::new(&connection, DESTINATION, PATH, REMOTE_DESKTOP)
            .ok()
            .filter(|p| {
                p.get_property::<u32>("AvailableDeviceTypes")
                    .is_ok_and(|types| types & 3 != 0)
            });

        let saved = saved_token();
        let (session, results) =
            match Self::start(&connection, &cast, remote.as_ref(), modes, &saved) {
                // A token the portal no longer knows is not worth keeping.
                Err(error) if saved.is_some() && error == "wayland_failed" => {
                    forget_token();
                    Self::start(&connection, &cast, remote.as_ref(), modes, &None)?
                }
                other => other?,
            };
        if let Some(token) = text_of(&results, "restore_token") {
            save_token(&token);
        }
        let streams = results
            .get("streams")
            .map(|v| parse_streams(v))
            .unwrap_or_default();
        if streams.is_empty() {
            return Err("wayland_declined".into());
        }
        let devices = match results.get("devices").map(|v| inner(v)) {
            Some(Value::U32(devices)) => *devices,
            _ => 0,
        };
        let remote = remote.filter(|_| devices & 3 != 0);

        let closed = Arc::new(AtomicBool::new(false));
        watch_close(&connection, &session, &closed);
        let portal = Self {
            connection,
            session,
            cast,
            remote,
            learned: Mutex::new(vec![None; streams.len()]),
            streams,
            closed,
            cursor: Arc::default(),
        };
        portal.learn_sizes();
        Ok(portal)
    }

    /// Make a session, say what we want and let the user answer.
    fn start(
        connection: &Connection,
        cast: &Proxy<'static>,
        remote: Option<&Proxy<'static>>,
        modes: u32,
        restore: &Option<String>,
    ) -> Result<(OwnedObjectPath, Results), String> {
        let first = remote.unwrap_or(cast);
        let created = ask(connection, Duration::from_secs(10), |token| {
            let mut options = Options::new();
            options.insert("handle_token", Value::from(token));
            options.insert("session_handle_token", Value::from(token));
            first.call_method("CreateSession", &options).map(drop)
        })?;
        let session = text_of(&created, "session_handle")
            .and_then(|path| OwnedObjectPath::try_from(path).ok())
            .ok_or("wayland_failed")?;
        match Self::agree(connection, cast, remote, modes, restore, &session) {
            Ok(started) => Ok((session, started)),
            Err(error) => {
                // Takes the desktop's question away too, if it still stands.
                close_session(connection, &session);
                Err(error)
            }
        }
    }

    /// Say what this session is to show and do, and let the user answer.
    fn agree(
        connection: &Connection,
        cast: &Proxy<'static>,
        remote: Option<&Proxy<'static>>,
        modes: u32,
        restore: &Option<String>,
        session: &OwnedObjectPath,
    ) -> Result<Results, String> {
        let first = remote.unwrap_or(cast);
        // Kept until the user has said yes, or never.
        if let Some(remote) = remote {
            ask(connection, Duration::from_secs(10), |token| {
                let mut options = Options::new();
                options.insert("handle_token", Value::from(token));
                // Keyboard and pointer.
                options.insert("types", Value::from(3u32));
                persist(&mut options, restore);
                remote
                    .call_method("SelectDevices", &(session, options))
                    .map(drop)
            })?;
        }
        ask(connection, Duration::from_secs(10), |token| {
            let mut options = Options::new();
            options.insert("handle_token", Value::from(token));
            // Whole monitors.
            options.insert("types", Value::from(1u32));
            options.insert("multiple", Value::from(true));
            options.insert("cursor_mode", Value::from(cursor_mode(modes)));
            if remote.is_none() {
                persist(&mut options, restore);
            }
            cast.call_method("SelectSources", &(session, options))
                .map(drop)
        })?;
        ask(connection, ANSWER, |token| {
            let mut options = Options::new();
            options.insert("handle_token", Value::from(token));
            first
                .call_method("Start", &(session, "", options))
                .map(drop)
        })
    }

    /// Ask the pictures for the size of streams the portal gave none for.
    fn learn_sizes(&self) {
        for (index, stream) in self.streams.iter().enumerate() {
            if stream.size.is_some() {
                continue;
            }
            let Ok(mut grabber) = self.grabber(index as u32) else {
                continue;
            };
            let until = Instant::now() + Duration::from_secs(3);
            let mut picture = Picture::default();
            while Instant::now() < until {
                let _ = grabber.grab(&mut picture, Duration::from_millis(100));
                if let Some(size) = grabber.size() {
                    self.learned.lock()[index] = Some(size);
                    break;
                }
            }
        }
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn stream(&self, display: u32) -> Result<&Stream, String> {
        self.streams
            .get(display as usize)
            .ok_or_else(|| "that display is no longer connected".into())
    }

    fn size_of(&self, display: u32) -> Option<(u32, u32)> {
        let stream = self.streams.get(display as usize)?;
        match stream.size {
            Some((w, h)) => Some((w as u32, h as u32)),
            None => self.learned.lock().get(display as usize).copied().flatten(),
        }
    }

    fn displays(&self) -> Vec<Display> {
        (0..self.streams.len() as u32)
            .map(|id| {
                let (width, height) = self.size_of(id).unwrap_or((0, 0));
                Display {
                    id,
                    name: format!("Display {}", id + 1),
                    width,
                    height,
                    primary: id == 0,
                }
            })
            .collect()
    }

    fn area(&self, display: u32) -> Result<DisplayArea, String> {
        let stream = self.stream(display)?;
        let (width, height) = self.size_of(display).ok_or("the size is not known yet")?;
        let (x, y) = stream.position.unwrap_or((0, 0));
        Ok(DisplayArea {
            x: x.into(),
            y: y.into(),
            width: width.into(),
            height: height.into(),
        })
    }

    /// A new connection to PipeWire for one of the share's streams.
    fn grabber(&self, display: u32) -> Result<PipewireGrabber, String> {
        let node = self.stream(display)?.node;
        let options = Options::new();
        let reply = self
            .cast
            .call_method("OpenPipeWireRemote", &(&self.session, options))
            .map_err(|e| format!("wayland_closed: {e}"))?;
        let fd: zbus::zvariant::OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| format!("wayland_failed: {e}"))?;
        PipewireGrabber::open(OwnedFd::from(fd), node, self.cursor.clone())
    }

    /// Input, sent without waiting: it must never hold up the session.
    fn notify<A, B>(&self, method: &str, a: A, b: B) -> Result<(), String>
    where
        A: serde::Serialize + zbus::zvariant::Type,
        B: serde::Serialize + zbus::zvariant::Type,
    {
        let remote = self.remote.as_ref().ok_or("wayland_no_input")?;
        if self.closed() {
            return Err("wayland_closed".into());
        }
        remote
            .call_noreply(method, &(&self.session, Options::new(), a, b))
            .map_err(|e| e.to_string())
    }

    fn notify_at(&self, stream: u32, x: f64, y: f64) -> Result<(), String> {
        let remote = self.remote.as_ref().ok_or("wayland_no_input")?;
        if self.closed() {
            return Err("wayland_closed".into());
        }
        remote
            .call_noreply(
                "NotifyPointerMotionAbsolute",
                &(&self.session, Options::new(), stream, x, y),
            )
            .map_err(|e| e.to_string())
    }
}

impl Drop for Portal {
    fn drop(&mut self) {
        // The desktop shows that the screen is shared for as long as this lasts.
        close_session(&self.connection, &self.session);
    }
}

fn close_session(connection: &Connection, session: &OwnedObjectPath) {
    if let Ok(session) = Proxy::new(
        connection,
        DESTINATION,
        session.as_str(),
        "org.freedesktop.portal.Session",
    ) {
        let _ = session.call_noreply("Close", &());
    }
}

/// Note when the session ends, whoever ends it.
fn watch_close(connection: &Connection, session: &OwnedObjectPath, closed: &Arc<AtomicBool>) {
    let Ok(proxy) = Proxy::new(
        connection,
        DESTINATION,
        session.as_str().to_string(),
        "org.freedesktop.portal.Session",
    ) else {
        return;
    };
    let Ok(mut signals) = proxy.receive_signal("Closed") else {
        return;
    };
    let closed = closed.clone();
    let _ = std::thread::Builder::new()
        .name("remote-portal-close".into())
        .spawn(move || {
            let _proxy = proxy;
            if signals.next().is_some() {
                closed.store(true, Ordering::Release);
            }
        });
}

/// The share every session of this process uses; it ends with the last one.
static CURRENT: Mutex<Weak<Portal>> = Mutex::new(Weak::new());
static OPENING: Mutex<()> = Mutex::new(());
static DECLINED: Mutex<Option<Instant>> = Mutex::new(None);

fn shared() -> Result<Arc<Portal>, String> {
    // Two sessions starting together must not ask the user twice.
    let _opening = OPENING.lock();
    let known = CURRENT.lock().upgrade().filter(|p| !p.closed());
    if let Some(portal) = known {
        return Ok(portal);
    }
    let declined = *DECLINED.lock();
    if declined.is_some_and(|at| at.elapsed() < DECLINE_MEMORY) {
        return Err("wayland_declined".into());
    }
    match Portal::open() {
        Ok(portal) => {
            let portal = Arc::new(portal);
            *CURRENT.lock() = Arc::downgrade(&portal);
            *DECLINED.lock() = None;
            Ok(portal)
        }
        Err(error) => {
            if error == "wayland_declined" {
                *DECLINED.lock() = Some(Instant::now());
            }
            Err(error)
        }
    }
}

/// What one session has of the share.
#[derive(Default)]
pub struct WaylandPlatform {
    held: Mutex<Option<Arc<Portal>>>,
}

impl WaylandPlatform {
    /// The share, asking for it if there is none: only for what starts
    /// something, never for what merely looks.
    fn ensure(&self) -> Result<Arc<Portal>, String> {
        let held = self.held.lock();
        if let Some(portal) = held.as_ref().filter(|p| !p.closed()) {
            return Ok(portal.clone());
        }
        // Not under the lock: the user may take minutes.
        drop(held);
        let portal = shared()?;
        *self.held.lock() = Some(portal.clone());
        Ok(portal)
    }

    fn current(&self) -> Option<Arc<Portal>> {
        self.held.lock().clone().filter(|p| !p.closed())
    }
}

/// Keeps the share alive for as long as its pictures are wanted.
struct Capture {
    grabber: PipewireGrabber,
    portal: Arc<Portal>,
}

impl Grabber for Capture {
    fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
        if self.portal.closed() {
            return Err("wayland_closed".into());
        }
        self.grabber.grab(picture, wait)
    }
}

impl Platform for WaylandPlatform {
    fn displays(&self) -> Result<Vec<Display>, String> {
        Ok(self.ensure()?.displays())
    }

    fn supports_colour(&self) -> bool {
        true
    }

    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        let portal = self.ensure()?;
        portal.stream(display)?;
        let open = move || {
            let grabber = portal.grabber(display)?;
            Ok(Capture { grabber, portal })
        };
        Ok(Box::new(software::start(open, config, gate, sink)?))
    }

    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
        let portal = self.ensure()?;
        if portal.remote.is_none() {
            return Err("wayland_no_input".into());
        }
        let stream = portal.stream(display)?.node;
        Ok(Box::new(WaylandInput {
            portal,
            stream,
            display,
            held: Held::default(),
            scroll: (0.0, 0.0),
        }))
    }

    fn area(&self, display: u32) -> Result<DisplayArea, String> {
        self.current()
            .ok_or_else(|| "that display is no longer connected".to_string())?
            .area(display)
    }

    fn cursor(&self) -> Option<Cursor> {
        self.current()?.cursor.lock().clone()
    }

    fn locked(&self) -> Option<bool> {
        LinuxPlatform::default().locked()
    }

    fn lock(&self) -> Result<(), String> {
        LinuxPlatform::default().lock()
    }

    fn start_audio(&self, sink: AudioSink) -> Result<AudioStream, String> {
        LinuxPlatform::default().start_audio(sink)
    }

    fn mic_support(&self) -> crate::remote::mic::Support {
        LinuxPlatform::default().mic_support()
    }

    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        LinuxPlatform::default().start_mic()
    }
}

/// What the controller holds down, to let it go when the session ends.
#[derive(Default)]
struct Held {
    keys: Vec<i32>,
    buttons: Vec<i32>,
}

impl Held {
    fn track(list: &mut Vec<i32>, item: i32, down: bool) {
        list.retain(|held| *held != item);
        if down {
            list.push(item);
        }
    }
}

struct WaylandInput {
    portal: Arc<Portal>,
    stream: u32,
    display: u32,
    held: Held,
    scroll: (f64, f64),
}

fn state(down: bool) -> u32 {
    u32::from(down)
}

impl WaylandInput {
    fn press_keysym(&self, symbol: i32) -> Result<(), String> {
        for down in [true, false] {
            self.portal
                .notify("NotifyKeyboardKeysym", symbol, state(down))?;
        }
        Ok(())
    }

    fn release_all(&mut self) {
        for key in std::mem::take(&mut self.held.keys) {
            let _ = self.portal.notify("NotifyKeyboardKeycode", key, 0u32);
        }
        for button in std::mem::take(&mut self.held.buttons) {
            let _ = self.portal.notify("NotifyPointerButton", button, 0u32);
        }
    }
}

impl InputSink for WaylandInput {
    fn apply(&mut self, message: &Control) -> Result<(), String> {
        match message {
            Control::MouseMove { x, y, .. } => {
                let area = self.portal.area(self.display)?;
                let at = |fraction: f64, size: f64| {
                    if fraction.is_finite() {
                        (fraction.clamp(0.0, 1.0) * size).min(size - 1.0).max(0.0)
                    } else {
                        0.0
                    }
                };
                self.portal
                    .notify_at(self.stream, at(*x, area.width), at(*y, area.height))
            }
            Control::MouseDelta { dx, dy } => {
                let finite = |v: f64| {
                    if v.is_finite() {
                        v.clamp(-10_000.0, 10_000.0)
                    } else {
                        0.0
                    }
                };
                self.portal
                    .notify("NotifyPointerMotion", finite(*dx), finite(*dy))
            }
            Control::MouseButton { button, down } => {
                let button = evdev_button(*button);
                Held::track(&mut self.held.buttons, button, *down);
                self.portal
                    .notify("NotifyPointerButton", button, state(*down))
            }
            Control::Scroll { dx, dy } => {
                let x = take_whole(&mut self.scroll.0, *dx, 100.0);
                let y = take_whole(&mut self.scroll.1, *dy, 100.0);
                if y != 0 {
                    // Axis 0 is vertical, 1 horizontal.
                    self.portal.notify("NotifyPointerAxisDiscrete", 0u32, y)?;
                }
                if x != 0 {
                    self.portal.notify("NotifyPointerAxisDiscrete", 1u32, x)?;
                }
                Ok(())
            }
            Control::Key { code, down } => {
                let Some(native) = native_code(code) else {
                    return Ok(());
                };
                // The table gives X11 codes, which are evdev ones plus 8.
                let key = i32::from(native) - 8;
                Held::track(&mut self.held.keys, key, *down);
                self.portal
                    .notify("NotifyKeyboardKeycode", key, state(*down))
            }
            Control::Text { text } => text
                .chars()
                .filter_map(keysym)
                .try_for_each(|symbol| self.press_keysym(symbol)),
            Control::ReleaseAll => {
                self.release_all();
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl Drop for WaylandInput {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_type_decides() {
        assert!(session_is_wayland(Some("wayland"), false));
        assert!(!session_is_wayland(Some("x11"), true));
        assert!(session_is_wayland(None, true));
        assert!(!session_is_wayland(None, false));
        assert!(session_is_wayland(Some(""), true));
    }

    #[test]
    fn the_portal_answers_on_the_senders_path() {
        assert_eq!(
            request_path(":1.42", "abc"),
            "/org/freedesktop/portal/desktop/request/1_42/abc"
        );
    }

    #[test]
    fn pointer_pictures_are_taken_when_offered() {
        assert_eq!(cursor_mode(1 | 2 | 4), 4);
        assert_eq!(cursor_mode(1 | 2), 1);
        assert_eq!(cursor_mode(2), 2);
    }

    #[test]
    fn typed_characters_become_keysyms() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('\n'), Some(0xff0d));
        assert_eq!(keysym('\u{7}'), None);
        assert_eq!(keysym('中'), Some(0x0100_0000 + 0x4e2d));
    }

    #[test]
    fn buttons_are_evdev_ones() {
        assert_eq!(evdev_button(MouseButton::Left), 0x110);
        assert_eq!(evdev_button(MouseButton::Forward), 0x114);
    }

    #[test]
    fn streams_are_read_from_a_start_response() {
        use zbus::zvariant::{Array, Dict, Signature, StructureBuilder};
        let entry = |node: u32, size: Option<(i32, i32)>| {
            let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
            dict.add("position", Value::new((0i32, 10i32))).unwrap();
            if let Some(size) = size {
                dict.add("size", Value::new(size)).unwrap();
            }
            Value::Structure(
                StructureBuilder::new()
                    .add_field(node)
                    .append_field(Value::Dict(dict))
                    .build()
                    .unwrap(),
            )
        };
        let signature = Signature::Structure(
            [
                Signature::U32,
                Signature::Dict {
                    key: Signature::Str.into(),
                    value: Signature::Variant.into(),
                },
            ]
            .into(),
        );
        let mut array = Array::new(&signature);
        array.append(entry(51, Some((1920, 1080)))).unwrap();
        array.append(entry(52, None)).unwrap();
        let streams = parse_streams(&Value::Array(array));
        assert_eq!(
            streams,
            [
                Stream {
                    node: 51,
                    position: Some((0, 10)),
                    size: Some((1920, 1080))
                },
                Stream {
                    node: 52,
                    position: Some((0, 10)),
                    size: None
                }
            ]
        );
        assert!(parse_streams(&Value::from(3u32)).is_empty());
    }

    /// With a Wayland desktop and its portals running, as in a headless test
    /// compositor:
    /// `cargo test --lib live_wayland -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a Wayland desktop with portals, and asks its user"]
    fn live_wayland() {
        use crate::remote::host::VideoEvent;
        use std::sync::atomic::AtomicUsize;
        let platform = WaylandPlatform::default();
        let displays = platform.displays().unwrap();
        println!("displays: {displays:?}");
        let portal = platform.ensure().unwrap();
        println!(
            "streams: {:?}, input: {}",
            portal.streams,
            portal.remote.is_some()
        );
        let mut grabber = portal.grabber(0).unwrap();
        let mut picture = Picture::default();
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until && picture.pixels.is_empty() {
            grabber
                .grab(&mut picture, Duration::from_millis(200))
                .unwrap();
        }
        assert!(!picture.pixels.is_empty(), "no picture arrived");
        println!(
            "picture: {}x{}, first pixel {:?}, area {:?}",
            picture.width,
            picture.height,
            &picture.pixels[..4],
            platform.area(0)
        );
        drop(grabber);

        let frames = Arc::new(AtomicUsize::new(0));
        let counted = frames.clone();
        let sink: VideoSink = Arc::new(move |event| match event {
            VideoEvent::Frame(_) => {
                counted.fetch_add(1, Ordering::Relaxed);
            }
            VideoEvent::Stopped(error) => println!("stopped: {error}"),
            _ => {}
        });
        let config = EncoderConfig {
            codec: crate::remote::protocol::Codec::H264,
            width: displays[0].width & !1,
            height: displays[0].height & !1,
            fps: 30,
            bitrate_kbps: 4000,
            colour: false,
        };
        let stream = platform
            .start_video(0, config, Arc::new(|| true), sink)
            .unwrap();
        std::thread::sleep(Duration::from_secs(3));
        println!("encoded frames: {}", frames.load(Ordering::Relaxed));
        assert!(frames.load(Ordering::Relaxed) > 0);
        drop(stream);
        match platform.input(0) {
            Ok(mut input) => {
                for (x, y) in [(0.25, 0.25), (0.5, 0.5)] {
                    input.apply(&Control::MouseMove { view: 0, x, y }).unwrap();
                }
                input
                    .apply(&Control::Key {
                        code: "KeyA".into(),
                        down: true,
                    })
                    .unwrap();
                input
                    .apply(&Control::Key {
                        code: "KeyA".into(),
                        down: false,
                    })
                    .unwrap();
                println!("input sent");
            }
            Err(error) => println!("no input: {error}"),
        }
        // Ending it must end the share.
        drop(platform);
        drop(portal);
        std::thread::sleep(Duration::from_millis(500));
        assert!(CURRENT.lock().upgrade().is_none());
    }
}
