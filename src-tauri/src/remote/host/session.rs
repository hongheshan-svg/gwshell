//! One controller's session on the host: streams video out, applies input.

use super::audio::Packetizer;
use super::colour;
use super::gamepad::{self, Pads};
use super::{
    AudioStream, EncodedFrame, EncoderConfig, InputSink, Note, Notes, Platform, Size, VideoEvent,
    VideoStream,
};
use crate::remote::awake::Awake;
use crate::remote::bulk::{self, Rights, Slots};
use crate::remote::clipboard::{Clip, ClipboardSync};
use crate::remote::link::{self, room, send_colour, send_frame, Link};
use crate::remote::mic::HostMic;
use crate::remote::protocol::{
    read_message, write_message, Codec, Control, Cursor, Display, PowerAction, Secret, StrokePart,
    VideoHeader, MAX_CONTROL_LEN, MAX_VIEWS,
};
use crate::remote::terminal;
use crate::remote::timer::Timer;
use crate::remote::wake;
use iroh::endpoint::{Connection, ConnectionError};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc as sync_mpsc, Arc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Frames encoded but not yet handed to the network. Past this, new pictures
/// are skipped: a fresh frame later beats a stale one now.
const MAX_IN_FLIGHT: u32 = 2;
const MIN_BITRATE_KBPS: u32 = 500;
const MAX_BITRATE_KBPS: u32 = 150_000;
/// How long after a loss more are expected.
const LOSSY_FOR: Duration = Duration::from_secs(15);
const ADAPT_INTERVAL: Duration = Duration::from_millis(500);

/// Back off fast when pictures were skipped, recover slowly when none were.
fn next_bitrate(current: u32, skipped: u32, ceiling: u32) -> u32 {
    let next = match skipped {
        0 => current + current / 20,
        1 | 2 => current,
        _ => current / 4 * 3,
    };
    next.clamp(MIN_BITRATE_KBPS.min(ceiling), ceiling)
}

/// Even dimensions within `max_edge`, keeping the aspect ratio.
fn fit(display: &Display, max_edge: u32) -> (u32, u32) {
    let long = display.width.max(display.height).max(1);
    let scale = if max_edge == 0 || max_edge >= long {
        1.0
    } else {
        f64::from(max_edge) / f64::from(long)
    };
    let even = |v: u32| ((f64::from(v) * scale).round() as u32 & !1).max(2);
    (even(display.width), even(display.height))
}

/// Whether a display's picture can come with its full colour: it has to be
/// sent at its own size, and small enough for H.264 to hold it twice as high,
/// or, if the viewer takes halves, once as high. The bitrate cap must carry
/// the colour picture in good time.
fn fits_colour(
    display: &Display,
    (width, height): (u32, u32),
    halves: bool,
    ceiling_kbps: u32,
) -> bool {
    let (w, h) = (width as usize, height as usize);
    (width, height) == (display.width, display.height)
        && colour::fits(w, h, halves)
        && colour::affordable(w, h, ceiling_kbps)
}

/// How one view's pictures get along on their way to the network.
#[derive(Default)]
struct Flow {
    in_flight: AtomicU32,
    /// Bytes the other side has not confirmed, and how many may be.
    unconfirmed: AtomicU64,
    room: AtomicU64,
    /// The same in frames.
    travelling: AtomicU32,
    skipped: AtomicU32,
    /// The sequence of the newest main picture handed to the network, so that
    /// the colour of an older one is given up if it is still on its way.
    newest: AtomicU32,
}

impl Flow {
    /// Whether another picture would go out at once. What has to wait on this
    /// side is old by the time it is sent.
    fn is_open(&self) -> bool {
        let waiting = self.unconfirmed.load(Ordering::Acquire);
        self.in_flight.load(Ordering::Acquire) < MAX_IN_FLIGHT
            && (
                // One may always be on its way: a fast line has little room,
                // but is soon done.
                self.travelling.load(Ordering::Acquire) <= 1
                    || waiting < self.room.load(Ordering::Acquire)
            )
    }
}

/// What a capture produced, with the settings it was started with.
struct Output {
    view: u8,
    flow: Arc<Flow>,
    config: EncoderConfig,
    event: VideoEvent,
}

enum Job {
    StartVideo {
        view: u8,
        display: u32,
        config: EncoderConfig,
        flow: Arc<Flow>,
    },
    StopVideo(u8),
    Keyframe(u8),
    Stroke(u8, StrokePart),
    ClearStrokes,
    Audio(bool),
    Privacy(bool),
    Lock,
    Unlock(Secret),
    LockAtEnd(bool),
    Silence(bool),
    Power(PowerAction),
    Resize(u32, Option<Size>),
    Bitrate(u8, u32),
    Input(Control),
}

/// Report the pointer's look whenever it changes.
fn watch_cursor(platform: &dyn Platform, changes: &mpsc::Sender<Cursor>) {
    let mut last = None;
    while !changes.is_closed() {
        let current = platform.cursor();
        if current.is_some() && current != last {
            last = current.clone();
            if current.is_some_and(|cursor| changes.blocking_send(cursor).is_err()) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Report when the screen is locked or unlocked.
fn watch_lock(
    platform: &dyn Platform,
    replies: &mpsc::UnboundedSender<Control>,
    locked: &AtomicBool,
) {
    let mut last = None;
    while !replies.is_closed() {
        let Some(on) = platform.locked() else { return };
        if last != Some(on) {
            last = Some(on);
            locked.store(on, Ordering::Release);
            let _ = replies.send(Control::Locked { on });
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Report each display's resolution, and again whenever it changes.
fn watch_modes(
    platform: &dyn Platform,
    displays: &[u32],
    replies: &mpsc::UnboundedSender<Control>,
) {
    let mut last = HashMap::new();
    while !replies.is_closed() {
        for &display in displays {
            // Neither can be told while it is changing.
            let (Ok(area), Some(size)) = (platform.area(display), platform.size(display)) else {
                continue;
            };
            if last.insert(display, (area, size)) != Some((area, size)) {
                let _ = replies.send(Control::Modes {
                    display,
                    size,
                    original: platform.original_size(display).unwrap_or(size),
                    sizes: platform.sizes(display),
                });
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// Owns the OS handles on a thread of its own: capture setup and input calls
/// may block, and input must be applied in order.
fn worker(
    platform: Arc<dyn Platform>,
    jobs: sync_mpsc::Receiver<Job>,
    events: mpsc::UnboundedSender<Output>,
    replies: mpsc::UnboundedSender<Control>,
    notes: Option<Notes>,
    connection: Connection,
    sound_twice: Arc<AtomicBool>,
) {
    let mut videos: HashMap<u8, Box<dyn VideoStream>> = HashMap::new();
    let mut inputs: HashMap<u8, Box<dyn InputSink>> = HashMap::new();
    let mut shown: HashMap<u8, u32> = HashMap::new();
    // The view the pointer is in. Keys and buttons go through its input, as
    // each one knows only what it holds down itself.
    let mut aimed = 0;
    let mut audio: Option<AudioStream> = None;
    let mut privacy: Option<Box<dyn Send>> = None;
    let mut silence: Option<Box<dyn Send>> = None;
    let mut lock_at_end = false;
    let mut pads = Pads::new(gamepad::plug_in);
    // A sleeping screen has no picture to send.
    let _awake = Awake::start(true);
    for job in jobs {
        match job {
            Job::StartVideo {
                view,
                display,
                config,
                flow,
            } => {
                // Release held keys and the old capture before replacing them.
                inputs.remove(&view);
                videos.remove(&view);
                shown.insert(view, display);
                let gated = flow.clone();
                let beat = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));
                let counted = Mutex::new(None::<Instant>);
                let gate = Arc::new(move || {
                    let open = gated.is_open();
                    if !open {
                        // One picture may ask many times, but is missed once.
                        let mut counted = counted.lock();
                        if !counted.is_some_and(|at| at.elapsed() < beat) {
                            *counted = Some(Instant::now());
                            gated.skipped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    open
                });
                let events = events.clone();
                let sink = Arc::new(move |event| {
                    // Colour does not count: the next picture goes ahead of it.
                    let is_frame = matches!(event, VideoEvent::Frame(_));
                    if is_frame {
                        flow.in_flight.fetch_add(1, Ordering::AcqRel);
                    }
                    let output = Output {
                        view,
                        flow: flow.clone(),
                        config,
                        event,
                    };
                    if events.send(output).is_err() && is_frame {
                        flow.in_flight.fetch_sub(1, Ordering::AcqRel);
                    }
                });
                match platform.start_video(display, config, gate, sink) {
                    Ok(stream) => {
                        videos.insert(view, stream);
                    }
                    Err(error) => {
                        let _ = replies.send(Control::Error { message: error });
                    }
                }
                // Viewing still works without input permission.
                match platform.input(display) {
                    Ok(sink) => {
                        inputs.insert(view, sink);
                    }
                    Err(error) => {
                        let _ = replies.send(Control::Error { message: error });
                    }
                }
            }
            Job::StopVideo(view) => {
                inputs.remove(&view);
                videos.remove(&view);
                shown.remove(&view);
            }
            Job::Stroke(view, part) => {
                let (Some(notes), Some(&display)) = (&notes, shown.get(&view)) else {
                    continue;
                };
                let drawn = platform
                    .area(display)
                    .and_then(|area| notes(Note::Stroke(display, area, part)));
                if let Err(message) = drawn {
                    let _ = replies.send(Control::Error { message });
                }
            }
            Job::ClearStrokes => {
                if let Some(notes) = &notes {
                    let _ = notes(Note::Clear);
                }
            }
            Job::Privacy(on) => {
                drop(privacy.take());
                if on {
                    match platform.privacy_screen() {
                        Ok(screen) => privacy = Some(screen),
                        Err(error) => {
                            let _ = replies.send(Control::Error { message: error });
                        }
                    }
                }
                // What is, not what was asked: the controller must never
                // believe the screen is dark when it is not.
                let _ = replies.send(Control::Privacy {
                    on: privacy.is_some(),
                });
            }
            Job::LockAtEnd(on) => lock_at_end = on,
            Job::Silence(on) => {
                drop(silence.take());
                if on {
                    match platform.silence() {
                        Ok(muted) => silence = Some(muted),
                        Err(error) => {
                            let _ = replies.send(Control::Error { message: error });
                        }
                    }
                }
                let _ = replies.send(Control::Silence {
                    on: silence.is_some(),
                });
            }
            Job::Power(action) => {
                // The system may first ask its user, so do not wait here.
                let (platform, replies) = (platform.clone(), replies.clone());
                std::thread::spawn(move || {
                    if let Err(message) = platform.power(action) {
                        let _ = replies.send(Control::Error { message });
                    }
                });
            }
            Job::Resize(display, size) => {
                if let Err(error) = platform.resize(display, size) {
                    let _ = replies.send(Control::Error { message: error });
                }
            }
            Job::Unlock(password) => {
                if let Err(error) = platform.unlock(&password.0) {
                    let _ = replies.send(Control::Error { message: error });
                }
            }
            Job::Lock => {
                if let Err(error) = platform.lock() {
                    let _ = replies.send(Control::Error { message: error });
                }
            }
            Job::Audio(on) => {
                drop(audio.take());
                if on {
                    let connection = connection.clone();
                    let mut packets = match Packetizer::new() {
                        Ok(packets) => packets,
                        Err(message) => {
                            let _ = replies.send(Control::Error { message });
                            continue;
                        }
                    };
                    let twice = sound_twice.clone();
                    let sink = Box::new(move |samples: &[i16]| {
                        packets.push(samples, twice.load(Ordering::Relaxed), |packet| {
                            // Late sound is worthless: lost packets stay lost.
                            let _ = connection.send_datagram(packet.into());
                        });
                    });
                    match platform.start_audio(sink) {
                        Ok(stream) => audio = Some(stream),
                        Err(error) => {
                            let _ = replies.send(Control::Error { message: error });
                        }
                    }
                }
            }
            Job::Keyframe(view) => {
                if let Some(video) = videos.get_mut(&view) {
                    video.request_keyframe();
                }
            }
            Job::Bitrate(view, kbps) => {
                if let Some(video) = videos.get_mut(&view) {
                    video.set_bitrate(kbps);
                }
            }
            Job::Input(Control::Gamepad { index, state }) => {
                if let Err(message) = pads.update(index, &state) {
                    let _ = replies.send(Control::Error { message });
                }
            }
            Job::Input(Control::GamepadGone { index }) => pads.unplug(index),
            Job::Input(message) => {
                if message == Control::ReleaseAll {
                    pads.release();
                }
                if let Control::MouseMove { view, .. } = message {
                    if view != aimed && inputs.contains_key(&view) {
                        if let Some(left) = inputs.get_mut(&aimed) {
                            let _ = left.apply(&Control::ReleaseAll);
                        }
                        aimed = view;
                    }
                    if view != aimed {
                        continue;
                    }
                }
                if !inputs.contains_key(&aimed) {
                    // That view is gone; any other one will do for the keys.
                    aimed = inputs.keys().copied().min().unwrap_or(0);
                }
                if let Some(input) = inputs.get_mut(&aimed) {
                    // Only Ctrl+Alt+Del is worth a word when it fails.
                    let failed = input.apply(&message).err();
                    if let Some(message) = failed.filter(|e| e.starts_with("sas_")) {
                        let _ = replies.send(Control::Error { message });
                    }
                }
            }
        }
    }
    // Keys the controller still held would spoil the shortcut on a Mac.
    drop(inputs);
    if let Some(notes) = &notes {
        let _ = notes(Note::Clear);
    }
    if lock_at_end {
        // Before the privacy screen goes, or others get a glimpse.
        if let Err(error) = platform.lock() {
            eprintln!("The screen could not be locked: {error}");
        }
    }
}

/// Turns running totals into the recent share of lost packets.
#[derive(Default)]
struct LossMeter {
    sent: u64,
    lost: u64,
    told: u16,
}

impl LossMeter {
    /// The new share in thousandths, if it changed.
    fn next(&mut self, sent: u64, lost: u64) -> Option<u16> {
        let sent_now = sent.saturating_sub(self.sent);
        // Too few say nothing: one of three lost is not 33 %.
        if sent_now < 50 && lost == self.lost && self.told == 0 {
            return None;
        }
        let lost_now = lost.saturating_sub(self.lost);
        (self.sent, self.lost) = (sent, lost);
        let share = (lost_now * 1000 / sent_now.max(1)).min(1000) as u16;
        (std::mem::replace(&mut self.told, share) != share).then_some(share)
    }
}

/// One picture on its way to the controller.
struct View {
    kbps: u32,
    ceiling: u32,
    flow: Arc<Flow>,
    /// Of the frames now coming, unless they are as asked for.
    size: Option<(u32, u32)>,
    sequence: u32,
    frames: mpsc::UnboundedSender<(VideoHeader, Vec<u8>, Arc<Flow>)>,
}

impl View {
    /// Each view sends on its own, so a large frame of one holds up no other.
    fn new(connection: &Connection) -> Self {
        Self {
            kbps: 0,
            ceiling: MAX_BITRATE_KBPS,
            flow: Arc::default(),
            size: None,
            sequence: 0,
            frames: Self::sender(connection),
        }
    }

    fn sender(connection: &Connection) -> mpsc::UnboundedSender<(VideoHeader, Vec<u8>, Arc<Flow>)> {
        let (frames, mut queue) = mpsc::unbounded_channel::<(VideoHeader, Vec<u8>, Arc<Flow>)>();
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Some((header, data, flow)) = queue.recv().await {
                let len = data.len() as u64;
                flow.unconfirmed.fetch_add(len, Ordering::AcqRel);
                flow.travelling.fetch_add(1, Ordering::AcqRel);
                flow.room.store(room(&connection), Ordering::Release);
                let result = send_frame(&connection, &header, &data).await;
                flow.in_flight.fetch_sub(1, Ordering::AcqRel);
                let Ok(arrived) = result else { break };
                let connection = connection.clone();
                tokio::spawn(async move {
                    arrived.await;
                    flow.unconfirmed.fetch_sub(len, Ordering::AcqRel);
                    flow.travelling.fetch_sub(1, Ordering::AcqRel);
                    flow.room.store(room(&connection), Ordering::Release);
                });
            }
        });
        frames
    }
}

/// What the app around the session adds to it.
#[derive(Default)]
pub struct Desk {
    pub notes: Option<Notes>,
    /// Files the user picks for the controller.
    pub offering: Option<mpsc::UnboundedReceiver<Vec<PathBuf>>>,
    /// The peer may only look.
    pub watch: bool,
    /// End the session when nothing was done in it for this long.
    pub idle: Option<Duration>,
    /// Lock the screen afterwards, whatever the controller asks for.
    pub lock_at_end: bool,
    /// Switches this computer off later.
    pub timer: Timer,
    /// Told when the controller's microphone is switched on or off.
    pub on_mic: Option<Arc<dyn Fn(bool) + Send + Sync>>,
}

/// What somebody who only looks may ask for.
fn harmless(message: &Control) -> bool {
    matches!(
        message,
        Control::StartVideo { .. }
            | Control::StopVideo { .. }
            | Control::RequestKeyframe { .. }
            | Control::SetAudio { .. }
            | Control::Ping { .. }
    )
}

/// Whether somebody is at work there. What the app sends by itself, such as
/// what was copied there, does not count.
fn shows_presence(message: &Control) -> bool {
    matches!(
        message,
        Control::MouseMove { .. }
            | Control::MouseDelta { .. }
            | Control::MouseButton { .. }
            | Control::Scroll { .. }
            | Control::Key { .. }
            | Control::Text { .. }
            | Control::Gamepad { .. }
            | Control::Stroke { .. }
    )
}

/// Looks after the controller's microphone until the session ends. Apart from
/// it, as the sound server may take its time and input must not wait.
async fn switch_mic(
    platform: Arc<dyn Platform>,
    connection: Connection,
    mut wishes: mpsc::UnboundedReceiver<bool>,
    replies: mpsc::UnboundedSender<Control>,
    tell: Option<Arc<dyn Fn(bool) + Send + Sync>>,
) {
    let mut mic = None;
    while let Some(mut on) = wishes.recv().await {
        // Only the latest counts.
        while let Ok(later) = wishes.try_recv() {
            on = later;
        }
        let now = set_mic(&platform, &connection, &mut mic, on).await;
        let on = now.unwrap_or_else(|message| {
            let _ = replies.send(Control::Error { message });
            false
        });
        if let Some(tell) = &tell {
            tell(on);
        }
        let _ = replies.send(Control::Mic { on });
    }
    if mic.is_some() {
        let _ = tokio::task::spawn_blocking(move || drop(mic)).await;
        if let Some(tell) = &tell {
            tell(false);
        }
    }
}

/// Looks after the screen made for the controller until the session ends.
async fn switch_extra_screen(
    platform: Arc<dyn Platform>,
    mut wishes: mpsc::UnboundedReceiver<bool>,
    replies: mpsc::UnboundedSender<Control>,
) {
    let mut screen: Option<Box<dyn Send>> = None;
    while let Some(mut on) = wishes.recv().await {
        while let Ok(later) = wishes.try_recv() {
            on = later;
        }
        if on == screen.is_some() {
            continue;
        }
        let platform = platform.clone();
        let old = screen.take();
        let change = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::task::spawn_blocking(move || set_extra_screen(&*platform, old, on)),
        )
        .await;
        match change {
            Ok(Ok(Ok((made, message)))) => {
                screen = made;
                let _ = replies.send(message);
            }
            Ok(Ok(Err(message))) => {
                let _ = replies.send(Control::Error { message });
            }
            _ => {
                let message = "extra_screen_failed".into();
                let _ = replies.send(Control::Error { message });
            }
        }
    }
    if screen.is_some() {
        let _ = tokio::task::spawn_blocking(move || drop(screen)).await;
    }
}

/// How long Windows may take to show a screen that came or went.
const SCREENS_SETTLE: Duration = Duration::from_secs(5);

/// Make the screen, or take it away (`old`), and tell the displays then.
fn set_extra_screen(
    platform: &dyn Platform,
    old: Option<Box<dyn Send>>,
    on: bool,
) -> Result<(Option<Box<dyn Send>>, Control), String> {
    let before = platform.displays()?;
    drop(old);
    let made = if on {
        Some(platform.add_extra_screen()?)
    } else {
        None
    };
    let deadline = Instant::now() + SCREENS_SETTLE;
    let mut now = platform.displays()?;
    while now.len() == before.len() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        now = platform.displays()?;
    }
    let display = made.as_ref().and_then(|_| new_display(&before, &now));
    if made.is_some() && display.is_none() {
        return Err("extra_screen_failed".into());
    }
    Ok((
        made,
        Control::ExtraScreen {
            displays: now,
            display,
        },
    ))
}

/// The display that came: by name and size, as numbers may move.
fn new_display(before: &[Display], now: &[Display]) -> Option<u32> {
    let known = |d: &Display| {
        before
            .iter()
            .any(|b| b.name == d.name && (b.width, b.height) == (d.width, d.height))
    };
    let mut fresh = now.iter().filter(|d| !known(d));
    let first = fresh.next()?;
    // A screen of the same name and size as another would be guessed.
    fresh.next().is_none().then_some(first.id)
}

/// Switch the controller's microphone on or off; returns how it is now.
async fn set_mic(
    platform: &Arc<dyn Platform>,
    connection: &Connection,
    mic: &mut Option<HostMic>,
    on: bool,
) -> Result<bool, String> {
    if let Some(old) = mic.take() {
        // Removing the virtual device talks to the sound server.
        let _ = tokio::task::spawn_blocking(move || drop(old)).await;
    }
    if !on {
        return Ok(false);
    }
    let platform = platform.clone();
    let speaker = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking(move || platform.start_mic()),
    )
    .await
    .map_err(|_| "starting the microphone timed out".to_string())?
    .map_err(|e| e.to_string())??;
    *mic = Some(HostMic::start(connection.clone(), speaker)?);
    Ok(true)
}

/// Serve a controller until either side ends the session.
pub async fn run(
    link: Link,
    platform: Arc<dyn Platform>,
    clipboard: Option<ClipboardSync>,
    rights: Rights,
    desk: Desk,
) -> Result<(), String> {
    let Desk {
        notes,
        mut offering,
        watch,
        idle,
        lock_at_end,
        timer,
        on_mic,
    } = desk;
    let mut plans = timer.subscribe();
    // Tell the controller what is planned already.
    plans.mark_changed();
    let allow_files = rights.files;
    let mut clipboard = clipboard;
    let Link {
        connection,
        mut control_tx,
        mut control_rx,
        ..
    } = link;
    let listing = platform.clone();
    let displays = tokio::task::spawn_blocking(move || {
        // Finding out about HEVC may take a trial run of the encoder.
        let displays = listing.displays()?;
        Ok::<_, String>((
            displays,
            listing.supports_hevc(),
            listing.supports_colour(),
            wake::own_addresses(),
            listing.mic_support(),
            listing.extra_screen_support(),
        ))
    })
    .await
    .map_err(|e| e.to_string())?;
    let (mut displays, hevc_available, colour_available, wake, mic_support, extra_screen) =
        match displays {
            Ok(found) => found,
            Err(message) => {
                let notice = Control::Error {
                    message: message.clone(),
                };
                let _ = write_message(&mut control_tx, &notice).await;
                let _ = control_tx.finish();
                // Let the explanation arrive before the connection goes away.
                let _ = tokio::time::timeout(Duration::from_secs(2), connection.closed()).await;
                connection.close(0u32.into(), b"unavailable");
                return Err(message);
            }
        };
    let listing = Control::Displays {
        displays: displays.clone(),
        os: std::env::consts::OS.into(),
        wake,
        unattended: super::UNATTENDED.load(Ordering::Acquire),
        shell: rights.shell,
        notes: notes.is_some(),
        apps: rights.apps,
        colour: colour_available,
        watching: watch,
        // Someone who only looks cannot use it, so it is not offered.
        mic: mic_support.available && !watch,
        mic_name: mic_support.name.clone(),
        extra_screen: extra_screen && !watch,
    };
    write_message(&mut control_tx, &listing).await?;

    let (jobs, job_rx) = sync_mpsc::channel();
    let _ = jobs.send(Job::LockAtEnd(lock_at_end));
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (reply_tx, mut replies) = mpsc::unbounded_channel();
    let later_tx = reply_tx.clone();
    // Ends by itself once the session drops the receiver.
    let (cursor_tx, mut cursors) = mpsc::channel::<Cursor>(1);
    let pointer = platform.clone();
    std::thread::Builder::new()
        .name("remote-cursor".into())
        .spawn(move || watch_cursor(&*pointer, &cursor_tx))
        .map_err(|e| e.to_string())?;
    let (screen, changes) = (platform.clone(), reply_tx.clone());
    let slots = Slots::default();
    let locked = slots.locked.clone();
    std::thread::Builder::new()
        .name("remote-lock".into())
        .spawn(move || watch_lock(&*screen, &changes, &locked))
        .map_err(|e| e.to_string())?;
    let (screen, changes) = (platform.clone(), reply_tx.clone());
    let shown: Vec<u32> = displays.iter().map(|d| d.id).collect();
    std::thread::Builder::new()
        .name("remote-modes".into())
        .spawn(move || watch_modes(&*screen, &shown, &changes))
        .map_err(|e| e.to_string())?;
    let worker_connection = connection.clone();
    // Never on by itself, and gone with the session.
    let (mic_wishes, wishes) = mpsc::unbounded_channel();
    let microphone = tokio::spawn(switch_mic(
        platform.clone(),
        connection.clone(),
        wishes,
        reply_tx.clone(),
        on_mic,
    ));
    let (screen_wishes, wishes) = mpsc::unbounded_channel();
    let extra = tokio::spawn(switch_extra_screen(
        platform.clone(),
        wishes,
        reply_tx.clone(),
    ));
    let sound_twice = Arc::new(AtomicBool::new(false));
    let twice = sound_twice.clone();
    std::thread::Builder::new()
        .name("remote-host".into())
        .spawn(move || {
            worker(
                platform,
                job_rx,
                event_tx,
                reply_tx,
                notes,
                worker_connection,
                twice,
            )
        })
        .map_err(|e| e.to_string())?;

    // Reading a message is not cancel-safe, so it gets a task of its own.
    let (message_tx, mut messages) = mpsc::channel::<Control>(256);
    let reader = tokio::spawn(async move {
        while let Ok(message) = read_message(&mut control_rx, MAX_CONTROL_LEN).await {
            if message_tx.send(message).await.is_err() {
                break;
            }
        }
    });

    let inbox = clipboard.as_ref().map(ClipboardSync::inbox);
    let transfers = tokio::spawn(bulk::serve(
        connection.clone(),
        rights,
        inbox.clone(),
        slots.clone(),
    ));
    let mut active = Instant::now();
    let mut left_idle = false;
    let mut loss = LossMeter::default();
    let mut last_loss = None::<Instant>;

    let mut views: HashMap<u8, View> = HashMap::new();
    let mic_allowed = mic_support.available && !watch;
    let mut adapt = tokio::time::interval(ADAPT_INTERVAL);
    let result = loop {
        tokio::select! {
            message = messages.recv() => {
                let Some(message) = message else { break Ok(()) };
                if watch && !harmless(&message) {
                    continue;
                }
                if shows_presence(&message) {
                    active = Instant::now();
                }
                match message {
                    Control::StartVideo { view, display, max_fps, max_bitrate_kbps, max_edge, hevc, colour, halves } => {
                        let Some(target) = displays.iter().find(|d| d.id == display && view < MAX_VIEWS) else {
                            let notice = Control::Error { message: "unknown display".into() };
                            if let Err(e) = write_message(&mut control_tx, &notice).await {
                                break Err(e);
                            }
                            continue;
                        };
                        let (width, height) = fit(target, max_edge);
                        let ceiling = max_bitrate_kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
                        let config = EncoderConfig {
                            codec: if hevc && hevc_available { Codec::Hevc } else { Codec::H264 },
                            width,
                            height,
                            fps: max_fps.clamp(1, 240),
                            bitrate_kbps: ceiling,
                            colour: colour && colour_available && fits_colour(target, (width, height), halves, ceiling),
                        };
                        let flow = Arc::new(Flow::default());
                        // Kept if it exists: its numbering goes on.
                        let entry = views.entry(view).or_insert_with(|| View::new(&connection));
                        entry.kbps = ceiling;
                        entry.ceiling = ceiling;
                        entry.flow = flow.clone();
                        entry.size = None;
                        let _ = jobs.send(Job::StartVideo { view, display, config, flow });
                    }
                    Control::StopVideo { view } => {
                        views.remove(&view);
                        let _ = jobs.send(Job::StopVideo(view));
                    }
                    Control::RequestKeyframe { view } => {
                        let _ = jobs.send(Job::Keyframe(view));
                    }
                    Control::Stroke { view, part } => {
                        let _ = jobs.send(Job::Stroke(view, part));
                    }
                    Control::ClearStrokes => {
                        let _ = jobs.send(Job::ClearStrokes);
                    }
                    Control::ClipboardFiles { files } => {
                        if let Some(inbox) = inbox.as_ref().filter(|_| allow_files) {
                            let paths = files.into_iter().map(|f| f.path.into()).collect();
                            inbox.set(Clip::Files(paths));
                        }
                    }
                    Control::Privacy { on } => {
                        let _ = jobs.send(Job::Privacy(on));
                    }
                    Control::Lock => {
                        let _ = jobs.send(Job::Lock);
                    }
                    Control::Unlock { password } => {
                        let _ = jobs.send(Job::Unlock(password));
                    }
                    Control::LockAtEnd { on } => {
                        let _ = jobs.send(Job::LockAtEnd(on || lock_at_end));
                    }
                    Control::Silence { on } => {
                        let _ = jobs.send(Job::Silence(on));
                    }
                    Control::Power { action } => {
                        let _ = jobs.send(Job::Power(action));
                    }
                    Control::SetMode { display, size } => {
                        if displays.iter().any(|d| d.id == display) {
                            let _ = jobs.send(Job::Resize(display, size));
                        }
                    }
                    Control::PowerTimer { action: None, .. } => timer.cancel(),
                    Control::PowerTimer { action: Some(action), minutes } => {
                        // The session, and with it its platform, may be gone by then.
                        let tell = later_tx.clone();
                        timer.set(action, minutes, move || {
                            if let Err(message) = super::power(action) {
                                eprintln!("[remote] {message}");
                                let _ = tell.send(Control::Error { message });
                            }
                        });
                    }
                    Control::Unknown => {}
                    Control::SetAudio { on } => {
                        let _ = jobs.send(Job::Audio(on));
                    }
                    Control::SetMic { on } => {
                        let _ = mic_wishes.send(on && mic_allowed);
                    }
                    Control::SetExtraScreen { on } => {
                        let _ = screen_wishes.send(on && extra_screen);
                    }
                    Control::Ping { sent_us } => {
                        if let Err(e) = write_message(&mut control_tx, &Control::Pong { sent_us }).await {
                            break Err(e);
                        }
                    }
                    Control::ClipboardText { text } => {
                        if let Some(inbox) = &inbox {
                            inbox.set(Clip::Text(text));
                        }
                    }
                    input => {
                        let _ = jobs.send(Job::Input(input));
                    }
                }
            }
            event = events.recv() => match event {
                Some(Output { view, flow, config, event: VideoEvent::Frame(frame) }) => {
                    let EncodedFrame { codec, data, keyframe, capture_us } = frame;
                    let Some(target) = views.get_mut(&view) else { continue };
                    let (width, height) = target
                        .size
                        .filter(|_| Arc::ptr_eq(&flow, &target.flow))
                        .unwrap_or((config.width, config.height));
                    let header = VideoHeader {
                        view,
                        codec,
                        keyframe,
                        sequence: target.sequence,
                        capture_us,
                        width: width as u16,
                        height: height as u16,
                        colour: false,
                        half: 0,
                    };
                    target.sequence = target.sequence.wrapping_add(1);
                    flow.newest.store(header.sequence, Ordering::Release);
                    if target.frames.send((header, data, flow)).is_err() {
                        break Err("the video stream closed".into());
                    }
                }
                Some(Output { view, flow, config, event: event @ (VideoEvent::Colour(_) | VideoEvent::ColourHalf(..)) }) => {
                    let (half, frame) = match event {
                        VideoEvent::ColourHalf(half, frame) => (half, frame),
                        VideoEvent::Colour(frame) => (0, frame),
                        _ => continue,
                    };
                    let target = views
                        .get_mut(&view)
                        .filter(|t| Arc::ptr_eq(&flow, &t.flow) && t.sequence > 0);
                    let Some(target) = target else { continue };
                    // Made right after the last picture sent, so it belongs to it.
                    let header = VideoHeader {
                        view,
                        codec: frame.codec,
                        keyframe: true,
                        sequence: target.sequence.wrapping_sub(1),
                        capture_us: frame.capture_us,
                        width: config.width as u16,
                        height: config.height as u16,
                        colour: true,
                        half,
                    };
                    let connection = connection.clone();
                    tokio::spawn(async move {
                        let newest = || flow.newest.load(Ordering::Acquire) == header.sequence;
                        let _ = send_colour(&connection, &header, &frame.data, newest).await;
                    });
                }
                Some(Output { view, flow, event: VideoEvent::Size(width, height), .. }) => {
                    let target = views.get_mut(&view);
                    if let Some(target) = target.filter(|t| Arc::ptr_eq(&flow, &t.flow)) {
                        target.size = Some((width, height));
                    }
                }
                Some(Output { view, event: VideoEvent::Behind, .. }) => {
                    let _ = jobs.send(Job::Keyframe(view));
                }
                Some(Output { event: VideoEvent::Stopped(message), .. }) => {
                    if let Err(e) = write_message(&mut control_tx, &Control::Error { message }).await {
                        break Err(e);
                    }
                }
                None => break Err("the capture worker stopped".into()),
            },
            Some(cursor) = cursors.recv() => {
                if let Err(e) = write_message(&mut control_tx, &Control::Cursor { cursor }).await {
                    break Err(e);
                }
            }
            Some(message) = replies.recv() => {
                if let Control::Modes { display, size: [width, height], .. } = message {
                    // What the next picture is made from.
                    if let Some(known) = displays.iter_mut().find(|d| d.id == display) {
                        (known.width, known.height) = (width, height);
                    }
                }
                if let Control::ExtraScreen { displays: now, .. } = &message {
                    displays = now.clone();
                }
                if let Err(e) = write_message(&mut control_tx, &message).await {
                    break Err(e);
                }
            }
            Ok(()) = plans.changed() => {
                let plan = *plans.borrow_and_update();
                let message = Control::PowerPlan {
                    action: plan.map(|p| p.action),
                    left_s: plan.map_or(0, |p| p.left().as_secs()),
                };
                if let Err(e) = write_message(&mut control_tx, &message).await {
                    break Err(e);
                }
            }
            Some(clip) = ClipboardSync::changed(&mut clipboard) => match clip {
                Clip::Text(text) => {
                    if let Err(e) = write_message(&mut control_tx, &Control::ClipboardText { text }).await {
                        break Err(e);
                    }
                }
                Clip::Files(paths) => {
                    if !allow_files {
                        continue;
                    }
                    let found = tokio::task::spawn_blocking(move || bulk::describe_files(&paths));
                    let message = match found.await.map_err(|e| e.to_string()).and_then(|f| f) {
                        Ok(files) => Control::ClipboardFiles { files },
                        Err(message) => Control::Error { message },
                    };
                    if let Err(e) = write_message(&mut control_tx, &message).await {
                        break Err(e);
                    }
                }
                Clip::Image(image) => {
                    let connection = connection.clone();
                    tokio::spawn(async move { bulk::send_image(&connection, image).await });
                }
            },
            Some(paths) = async { offering.as_mut()?.recv().await } => {
                let entries = tokio::task::spawn_blocking(|| bulk::describe_offer(paths)).await;
                let entries = entries.unwrap_or_default();
                if !entries.is_empty() {
                    if let Err(e) = write_message(&mut control_tx, &Control::Offer { entries }).await {
                        break Err(e);
                    }
                }
            }
            _ = adapt.tick() => {
                // A long transfer or an open terminal is work, too.
                if slots.in_use() {
                    active = Instant::now();
                }
                if idle.is_some_and(|most| active.elapsed() >= most) {
                    left_idle = true;
                    connection.close(0u32.into(), link::IDLE);
                    break Ok(());
                }
                let stats = connection.stats();
                if let Some(permille) = loss.next(stats.sent_packets, stats.lost_packets) {
                    if let Err(e) = write_message(&mut control_tx, &Control::Loss { permille }).await {
                        break Err(e);
                    }
                }
                for (id, view) in &mut views {
                    let skipped = view.flow.skipped.swap(0, Ordering::Relaxed);
                    let next = next_bitrate(view.kbps, skipped, view.ceiling);
                    if next != view.kbps {
                        view.kbps = next;
                        let _ = jobs.send(Job::Bitrate(*id, next));
                    }
                }
                if loss.told >= 5 {
                    last_loss = Some(Instant::now());
                }
                let lossy = last_loss.is_some_and(|at| at.elapsed() < LOSSY_FOR);
                sound_twice.store(lossy, Ordering::Relaxed);
            }
            _ = connection.closed() => break Ok(()),
        }
    };
    // A message on its way when the connection ends is no failure of its own.
    let result = result.or_else(|error| match connection.close_reason() {
        Some(_) => Ok(()),
        None => Err(error),
    });
    let ended_here = matches!(
        connection.close_reason(),
        Some(ConnectionError::LocallyClosed)
    );
    // Nobody may be here when it ends by itself.
    if ended_here && !left_idle {
        // Ended from this side: the same controller is already back, or the
        // user here did it, who needs no lock. But the controller can click
        // "Disconnect" too, so that does not undo what the host insists on.
        let back = terminal::may_come_back(&connection);
        let _ = jobs.send(Job::LockAtEnd(lock_at_end && !back));
    }
    reader.abort();
    transfers.abort();
    drop(mic_wishes);
    drop(screen_wishes);
    let _ = tokio::time::timeout(Duration::from_secs(10), microphone).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), extra).await;
    connection.close(0u32.into(), b"session ended");
    // Dropping `jobs` ends the worker, which stops the capture and lifts any
    // key or button the controller still held.
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::host::input::DisplayArea;
    use crate::remote::link::{receive_frame, tests::connected_pair};
    use crate::remote::protocol::MouseButton;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct FakePlatform {
        applied: Arc<Mutex<Vec<Control>>>,
        bitrates: Arc<Mutex<Vec<u32>>>,
        denied: bool,
        locked: Arc<std::sync::atomic::AtomicBool>,
        /// A virtual microphone is there: whether it is made, and what it heard.
        heard: Option<Heard>,
        /// A screen that is not there can be made: whether it is.
        extra: Option<Arc<std::sync::atomic::AtomicBool>>,
    }
    struct Unplug(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Unplug {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    type Heard = Arc<Mutex<(bool, Vec<i16>)>>;
    struct Cable(Heard);
    impl crate::remote::mic::Speaker for Cable {
        fn play(&mut self, samples: &[i16]) {
            self.0.lock().1.extend_from_slice(samples);
        }
    }
    impl Drop for Cable {
        fn drop(&mut self) {
            self.0.lock().0 = false;
        }
    }
    struct FakeVideo {
        sink: super::super::VideoSink,
        bitrates: Arc<Mutex<Vec<u32>>>,
    }
    struct FakeInput(Arc<Mutex<Vec<Control>>>);

    fn frame(keyframe: bool) -> VideoEvent {
        VideoEvent::Frame(EncodedFrame {
            codec: Codec::Hevc,
            data: vec![keyframe as u8; 1000],
            keyframe,
            capture_us: 5,
        })
    }

    impl VideoStream for FakeVideo {
        fn request_keyframe(&mut self) {
            (self.sink)(frame(true));
        }
        fn set_bitrate(&mut self, kbps: u32) {
            self.bitrates.lock().push(kbps);
        }
    }
    impl InputSink for FakeInput {
        fn apply(&mut self, message: &Control) -> Result<(), String> {
            self.0.lock().push(message.clone());
            Ok(())
        }
    }
    impl Platform for FakePlatform {
        fn mic_support(&self) -> crate::remote::mic::Support {
            crate::remote::mic::Support {
                available: self.heard.is_some(),
                name: "Fake Cable".into(),
            }
        }
        fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
            let heard = self.heard.clone().ok_or("no cable")?;
            heard.lock().0 = true;
            Ok(Box::new(Cable(heard)))
        }
        fn size(&self, _display: u32) -> Option<Size> {
            Some([3840, 2160])
        }
        fn supports_hevc(&self) -> bool {
            true
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            if self.denied {
                return Err("no permission".into());
            }
            let main = Display {
                id: 7,
                name: "Main".into(),
                width: 3840,
                height: 2160,
                primary: true,
            };
            let mut all = vec![main];
            if self
                .extra
                .as_ref()
                .is_some_and(|e| e.load(Ordering::Acquire))
            {
                // Before the other, so that one's number moves.
                all.insert(
                    0,
                    Display {
                        id: 7,
                        name: "ParsecVDA".into(),
                        width: 1920,
                        height: 1080,
                        primary: false,
                    },
                );
                all[1].id = 8;
            }
            Ok(all)
        }
        fn extra_screen_support(&self) -> bool {
            self.extra.is_some()
        }
        fn add_extra_screen(&self) -> Result<Box<dyn Send>, String> {
            let extra = self.extra.clone().ok_or("no_extra_screen_driver")?;
            extra.store(true, Ordering::Release);
            Ok(Box::new(Unplug(extra)))
        }
        fn start_video(
            &self,
            _display: u32,
            _config: EncoderConfig,
            gate: super::super::Gate,
            sink: super::super::VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            assert!(gate());
            sink(frame(true));
            sink(frame(false));
            Ok(Box::new(FakeVideo {
                sink,
                bitrates: self.bitrates.clone(),
            }))
        }
        fn input(&self, _display: u32) -> Result<Box<dyn InputSink>, String> {
            Ok(Box::new(FakeInput(self.applied.clone())))
        }
        fn area(&self, _display: u32) -> Result<DisplayArea, String> {
            Ok(DisplayArea {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 50.0,
            })
        }
        fn lock(&self) -> Result<(), String> {
            self.locked.store(true, Ordering::Release);
            Ok(())
        }
    }

    /// A screen that can send its colour, as one picture or in halves
    /// as its size asks. Notes what it was asked for.
    struct Tinted(Arc<Mutex<Vec<(bool, Codec)>>>, (u32, u32));
    impl Platform for Tinted {
        fn supports_colour(&self) -> bool {
            true
        }
        fn supports_hevc(&self) -> bool {
            true
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            Ok(vec![Display {
                id: 7,
                name: "Main".into(),
                width: self.1 .0,
                height: self.1 .1,
                primary: true,
            }])
        }
        fn start_video(
            &self,
            _display: u32,
            config: EncoderConfig,
            _gate: super::super::Gate,
            sink: super::super::VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            self.0.lock().push((config.colour, config.codec));
            sink(frame(true));
            sink(frame(false));
            if config.colour {
                let piece = |data| EncodedFrame {
                    codec: Codec::H264,
                    data: vec![data; 50],
                    keyframe: true,
                    capture_us: 9,
                };
                if super::super::colour::halved(config.width as usize, config.height as usize) {
                    sink(VideoEvent::ColourHalf(1, piece(1)));
                    sink(VideoEvent::ColourHalf(2, piece(2)));
                } else {
                    sink(VideoEvent::Colour(piece(7)));
                }
            }
            Ok(Box::new(FakeVideo {
                sink,
                bitrates: Arc::default(),
            }))
        }
        fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
            FakePlatform::default().input(display)
        }
    }

    #[tokio::test]
    async fn colour_names_the_picture_it_belongs_to_and_is_only_made_when_asked() {
        struct Case {
            screen: (u32, u32),
            max_edge: u32,
            kbps: u32,
            hevc: bool,
            colour: bool,
            halves: bool,
            // The colour pictures to come, by half.
            made: &'static [u8],
        }
        let full_hd = (1920, 1080);
        let case = |screen, hevc, colour, halves, made| Case {
            screen,
            max_edge: 0,
            kbps: 20_000,
            hevc,
            colour,
            halves,
            made,
        };
        let cases = [
            case(full_hd, false, true, false, &[0]),
            case(full_hd, false, false, false, &[]),
            Case {
                max_edge: 1280,
                ..case(full_hd, false, true, false, &[])
            },
            // HEVC main pictures take the H.264 colour as well.
            case(full_hd, true, true, false, &[0]),
            // 4K only in halves, and only for a viewer that takes them.
            case((3840, 2160), false, true, true, &[1, 2]),
            case((3840, 2160), true, true, true, &[1, 2]),
            case((3840, 2160), false, true, false, &[]),
            case((2880, 1800), false, true, true, &[1, 2]),
            // Nothing above 4K.
            case((5120, 2880), false, true, true, &[]),
            // A line that needs long for it.
            Case {
                kbps: 4_000,
                ..case((3840, 2160), false, true, true, &[])
            },
        ];
        for (n, case) in cases.iter().enumerate() {
            let (mut controller, host, _endpoints) = connected_pair().await;
            let asked = Arc::new(Mutex::new(vec![]));
            tokio::spawn(run(
                host,
                Arc::new(Tinted(asked.clone(), case.screen)),
                None,
                Rights::default(),
                Desk::default(),
            ));
            let listing: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
                .await
                .unwrap();
            assert!(matches!(listing, Control::Displays { colour: true, .. }));
            let message = Control::StartVideo {
                view: 0,
                display: 7,
                max_fps: 60,
                max_bitrate_kbps: case.kbps,
                max_edge: case.max_edge,
                hevc: case.hevc,
                colour: case.colour,
                halves: case.halves,
            };
            write_message(&mut controller.control_tx, &message)
                .await
                .unwrap();
            let mut seen = vec![];
            while seen.len() < 2 + case.made.len() {
                let frame = receive_frame(&controller.connection).await.unwrap();
                seen.push(VideoHeader::decode(&frame).unwrap());
            }
            let mut colours: Vec<_> = seen.iter().filter(|h| h.colour).collect();
            colours.sort_by_key(|h| h.half);
            assert_eq!(
                colours.iter().map(|h| h.half).collect::<Vec<_>>(),
                case.made,
                "case {n}"
            );
            // Both halves belong to the main picture that came before them,
            // after pictures 0 and 1, so to picture 1.
            for tint in &colours {
                assert_eq!((tint.sequence, tint.keyframe), (1, true), "case {n}");
                assert_eq!(
                    (tint.width, tint.height),
                    (case.screen.0 as u16, case.screen.1 as u16)
                );
                assert_eq!(tint.codec, Codec::H264);
            }
            assert_eq!(seen.iter().filter(|h| !h.colour).count(), 2);
            let (made, codec) = *asked.lock().last().unwrap();
            assert_eq!(made, !case.made.is_empty(), "case {n}");
            assert_eq!(codec == Codec::Hevc, case.hevc, "case {n}");
        }
    }

    /// Makes pictures as large as the bitrate allows, 60 times a second.
    struct Movie;
    struct MovieVideo(Arc<AtomicU32>);
    impl Drop for MovieVideo {
        fn drop(&mut self) {
            self.0.store(0, Ordering::Release);
        }
    }
    impl VideoStream for MovieVideo {
        fn request_keyframe(&mut self) {}
        fn set_bitrate(&mut self, kbps: u32) {
            self.0.store(kbps, Ordering::Release);
        }
    }
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    fn clock_us() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
    }
    impl Platform for Movie {
        fn size(&self, display: u32) -> Option<Size> {
            FakePlatform::default().size(display)
        }
        fn supports_hevc(&self) -> bool {
            true
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            FakePlatform::default().displays()
        }
        fn start_video(
            &self,
            _display: u32,
            config: EncoderConfig,
            gate: super::super::Gate,
            sink: super::super::VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            let rate = Arc::new(AtomicU32::new(config.bitrate_kbps));
            let wanted = rate.clone();
            let desktop = std::env::var_os("DESKTOP").is_some();
            std::thread::spawn(move || loop {
                // On a desktop there is mostly nothing new, then a lot.
                std::thread::sleep(Duration::from_micros(if desktop {
                    290_000
                } else {
                    16_667
                }));
                let kbps = wanted.load(Ordering::Acquire);
                if kbps == 0 {
                    break;
                }
                if gate() {
                    sink(VideoEvent::Frame(EncodedFrame {
                        codec: Codec::Hevc,
                        data: vec![
                            0;
                            if desktop {
                                40_000
                            } else {
                                kbps as usize * 1000 / 8 / 60
                            }
                        ],
                        keyframe: false,
                        capture_us: clock_us(),
                    }));
                }
            });
            Ok(Box::new(MovieVideo(rate)))
        }
        fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
            FakePlatform::default().input(display)
        }
        fn area(&self, display: u32) -> Result<DisplayArea, String> {
            FakePlatform::default().area(display)
        }
        fn start_audio(&self, mut sink: super::super::AudioSink) -> Result<AudioStream, String> {
            std::thread::spawn(move || {
                for piece in 0..2000u64 {
                    let due = Duration::from_millis(piece * 5);
                    std::thread::sleep(due.saturating_sub(Duration::from_micros(clock_us())));
                    sink(&std::array::from_fn::<i16, 480, _>(|i| {
                        (i % 96) as i16 * 100
                    }));
                }
            });
            Ok(Box::new(()))
        }
    }

    /// Run by hand, with `tc qdisc replace dev lo root netem …` for a poor line.
    /// `DESKTOP` shows something new now and then only, `FILES` copies a file
    /// at the same time.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "measures for some seconds"]
    async fn pictures_over_this_line() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let copied = Arc::new(AtomicU64::new(0));
        if std::env::var_os("FILES").is_some() {
            let (from, to) = (host.connection.clone(), controller.connection.clone());
            let copied = copied.clone();
            tokio::spawn(async move {
                let (mut file, _keep) = from.open_bi().await.unwrap();
                while file.write_all(&[1; 1 << 16]).await.is_ok() {}
            });
            tokio::spawn(async move {
                let (_keep, mut file) = to.accept_bi().await.unwrap();
                let mut buffer = vec![0; 1 << 16];
                while let Ok(Some(got)) = file.read(&mut buffer).await {
                    copied.fetch_add(got as u64, Ordering::Relaxed);
                }
            });
        }
        tokio::spawn(run(
            host,
            Arc::new(Movie),
            None,
            Rights::default(),
            Desk::default(),
        ));
        let start = Control::StartVideo {
            view: 0,
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: std::env::var("KBPS").map_or(20_000, |v| v.parse().unwrap()),
            max_edge: 0,
            hevc: true,
            colour: false,
            halves: false,
        };
        write_message(&mut controller.control_tx, &start)
            .await
            .unwrap();
        write_message(&mut controller.control_tx, &Control::SetAudio { on: true })
            .await
            .unwrap();
        let sound = controller.connection.clone();
        let sound = tokio::spawn(async move {
            let mut heard = std::collections::BTreeMap::new();
            while let Ok(Ok(packet)) =
                tokio::time::timeout(Duration::from_secs(2), sound.read_datagram()).await
            {
                // Its number tells when it was made.
                let made = u64::from(packet[2]) * 1280 + u64::from(packet[3]) * 5;
                let late = (clock_us() / 1000).saturating_sub(made);
                heard.entry(packet[..4].to_vec()).or_insert(late);
            }
            let mut late: Vec<u64> = heard.into_values().collect();
            late.sort_unstable();
            let at = |percent: usize| late.get(late.len() * percent / 100).copied();
            format!(
                "sound: {} of 2000, {:?}, 95% {:?}",
                late.len(),
                at(50),
                at(95)
            )
        });
        let (began, mut seen) = (Instant::now(), Vec::new());
        while began.elapsed() < Duration::from_secs(10) {
            let next = receive_frame(&controller.connection);
            let Ok(frame) = tokio::time::timeout(Duration::from_secs(1), next).await else {
                continue;
            };
            let frame = frame.unwrap();
            let sent = VideoHeader::decode(&frame).unwrap().capture_us;
            seen.push(((clock_us() - sent) / 1000, frame.len()));
        }
        let copied = copied.load(Ordering::Relaxed) * 8 / 10_000;
        let bytes: usize = seen.iter().map(|(_, len)| len).sum();
        let mut late: Vec<u64> = seen.iter().map(|(late, _)| *late).collect();
        late.sort_unstable();
        let at = |percent: usize| late.get(late.len() * percent / 100).copied();
        println!(
            "{} a second, {} kbit/s, delay in ms: median {:?}, 95% {:?}, worst {:?}; {}; files {copied} kbit/s",
            seen.len() / 10,
            bytes * 8 / 10_000,
            at(50),
            at(95),
            late.last(),
            sound.await.unwrap()
        );
    }

    #[tokio::test]
    async fn the_screen_locks_when_the_connection_goes_away() {
        // The last two: the host insists, and the controller may have clicked
        // "Disconnect" there, or be back with a new connection.
        for (asked, by_host, insists, back) in [
            (false, false, false, false),
            (true, false, false, false),
            (true, true, false, false),
            (false, true, true, false),
            (false, true, true, true),
        ] {
            let wanted = (asked && !by_host) || (insists && !back);
            let (mut controller, host, _endpoints) = connected_pair().await;
            let platform = FakePlatform::default();
            let locked = platform.locked.clone();
            let host_connection = host.connection.clone();
            let running = tokio::spawn(run(
                host,
                Arc::new(platform),
                None,
                Rights::default(),
                Desk {
                    lock_at_end: insists,
                    ..Default::default()
                },
            ));
            for message in [
                Control::LockAtEnd { on: true },
                Control::LockAtEnd { on: asked },
                Control::Ping { sent_us: 1 },
            ] {
                write_message(&mut controller.control_tx, &message)
                    .await
                    .unwrap();
            }
            loop {
                let answer: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
                    .await
                    .unwrap();
                if answer == (Control::Pong { sent_us: 1 }) {
                    break;
                }
            }
            assert!(!locked.load(Ordering::Acquire));
            let closing = if by_host {
                &host_connection
            } else {
                &controller.connection
            };
            if back {
                terminal::replace(closing);
            } else {
                closing.close(0u32.into(), b"gone");
            }
            running.await.unwrap().unwrap();
            // The worker finishes on a thread of its own.
            for _ in 0..100 {
                if locked.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(if wanted { 50 } else { 5 })).await;
            }
            assert_eq!(locked.load(Ordering::Acquire), wanted);
        }
    }

    #[tokio::test]
    async fn switching_off_later_is_planned_for_the_computer_not_the_session() {
        for watch in [false, true] {
            let (mut controller, host, _endpoints) = connected_pair().await;
            let timer = Timer::default();
            let desk = Desk {
                watch,
                timer: timer.clone(),
                ..Default::default()
            };
            let platform = Arc::new(FakePlatform::default());
            let running = tokio::spawn(run(host, platform, None, Rights::default(), desk));
            let shutdown = Some(PowerAction::Shutdown);
            for action in [shutdown, None, shutdown] {
                let order = Control::PowerTimer {
                    action,
                    minutes: 30,
                };
                write_message(&mut controller.control_tx, &order)
                    .await
                    .unwrap();
            }
            write_message(&mut controller.control_tx, &Control::Ping { sent_us: 1 })
                .await
                .unwrap();
            let mut plans = vec![];
            let mut answered = false;
            // Plans that follow each other closely may be told as one.
            while !answered || (!watch && plans.last() != Some(&shutdown)) || plans.is_empty() {
                let message: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
                    .await
                    .unwrap();
                match message {
                    Control::PowerPlan { action, left_s } => {
                        assert!(left_s <= 30 * 60);
                        plans.push(action);
                    }
                    Control::Pong { .. } => answered = true,
                    _ => {}
                }
            }
            controller.connection.close(0u32.into(), b"");
            running.await.unwrap().unwrap();
            assert_eq!(timer.plan().map(|p| p.action), shutdown.filter(|_| !watch));
        }
    }

    #[tokio::test]
    async fn someone_watching_sees_everything_and_changes_nothing() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let (applied, locked) = (platform.applied.clone(), platform.locked.clone());
        let desk = Desk {
            watch: true,
            ..Default::default()
        };
        let running = run(host, Arc::new(platform), None, Rights::default(), desk);
        let running = tokio::spawn(running);
        let listing: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert!(matches!(listing, Control::Displays { watching: true, .. }));
        let start = Control::StartVideo {
            view: 0,
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: 1000,
            max_edge: 0,
            hevc: true,
            colour: false,
            halves: false,
        };
        let key = Control::Key {
            code: "KeyV".into(),
            down: true,
        };
        let (lock, at_end) = (Control::Lock, Control::LockAtEnd { on: true });
        for message in [start, key, lock, at_end, Control::Ping { sent_us: 1 }] {
            write_message(&mut controller.control_tx, &message)
                .await
                .unwrap();
        }
        receive_frame(&controller.connection).await.unwrap();
        loop {
            let message: Result<Control, _> =
                read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            if message.unwrap() == (Control::Pong { sent_us: 1 }) {
                break;
            }
        }
        controller.connection.close(0u32.into(), b"");
        running.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(applied.lock().is_empty());
        assert!(!locked.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_session_nobody_uses_ends_and_locks_the_screen() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let locked = platform.locked.clone();
        let desk = Desk {
            idle: Some(Duration::from_millis(1500)),
            lock_at_end: true,
            ..Default::default()
        };
        let started = Instant::now();
        let running = tokio::spawn(run(host, Arc::new(platform), None, Rights::default(), desk));
        let mut send = controller.control_tx;
        // The host insists on it.
        write_message(&mut send, &Control::LockAtEnd { on: false })
            .await
            .unwrap();
        tokio::spawn(async move {
            // Keeps it open for a while, then only says it is still there.
            for n in 0..40 {
                let message = match n {
                    0..=9 => Control::Scroll { dx: 0.0, dy: 1.0 },
                    _ => Control::Ping { sent_us: 1 },
                };
                if write_message(&mut send, &message).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        while read_message::<_, Control>(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .is_ok()
        {}
        running.await.unwrap().unwrap();
        assert!(started.elapsed() > Duration::from_millis(2200));
        controller.connection.closed().await;
        assert!(link::is_closed_for(&controller.connection, link::IDLE));
        for _ in 0..100 {
            if locked.load(Ordering::Acquire) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the screen stayed open");
    }

    #[tokio::test]
    async fn files_the_user_picks_reach_the_controller() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plan.txt");
        std::fs::write(&file, "plan").unwrap();
        let (offer, offering) = mpsc::unbounded_channel();
        let desk = Desk {
            offering: Some(offering),
            ..Default::default()
        };
        let platform = Arc::new(FakePlatform::default());
        let rights = Rights {
            files: true,
            shell: false,
            ..Default::default()
        };
        tokio::spawn(run(host, platform, None, rights, desk));
        offer.send(vec![file]).unwrap();
        let entries = loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            if let Control::Offer { entries } = message.unwrap() {
                break entries;
            }
        };
        assert_eq!(entries[0].name, "plan.txt");
        let to = dir.path().join("copy.txt");
        let path = entries[0].path.clone();
        let task = bulk::Task::new(&|_, _| {});
        bulk::download(&controller.connection, path, &to, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"plan");
    }

    #[tokio::test]
    async fn a_session_streams_video_and_applies_input_in_order() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let applied = platform.applied.clone();
        let running = tokio::spawn(run(
            host,
            Arc::new(platform),
            None,
            Rights::default(),
            Desk::default(),
        ));

        let listing: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert!(matches!(listing, Control::Displays { displays, .. } if displays[0].id == 7));

        let inputs = [
            Control::MouseMove {
                view: 0,
                x: 0.5,
                y: 0.5,
            },
            Control::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            Control::Key {
                code: "KeyV".into(),
                down: true,
            },
        ];
        let start = Control::StartVideo {
            view: 0,
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge: 1920,
            hevc: true,
            colour: false,
            halves: false,
        };
        write_message(&mut controller.control_tx, &start)
            .await
            .unwrap();
        for input in &inputs {
            write_message(&mut controller.control_tx, input)
                .await
                .unwrap();
        }
        write_message(
            &mut controller.control_tx,
            &Control::RequestKeyframe { view: 0 },
        )
        .await
        .unwrap();

        for (sequence, keyframe) in [(0, true), (1, false), (2, true)] {
            let frame = receive_frame(&controller.connection).await.unwrap();
            let header = VideoHeader::decode(&frame).unwrap();
            assert_eq!((header.sequence, header.keyframe), (sequence, keyframe));
            assert_eq!((header.width, header.height), (1920, 1080));
            assert_eq!(header.codec, Codec::Hevc);
        }
        // The keyframe job was queued after the inputs, so they have run.
        assert_eq!(*applied.lock(), inputs);

        write_message(&mut controller.control_tx, &Control::Ping { sent_us: 42 })
            .await
            .unwrap();
        // The resolution and the plan for switching off, which there is none
        // of, come unasked.
        let mut told = vec![];
        for _ in 0..3 {
            let message: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
                .await
                .unwrap();
            told.push(message);
        }
        assert!(told.contains(&Control::Pong { sent_us: 42 }), "{told:?}");
        let no_plan = Control::PowerPlan {
            action: None,
            left_s: 0,
        };
        assert!(told.contains(&no_plan), "{told:?}");
        let modes = Control::Modes {
            display: 7,
            size: [3840, 2160],
            original: [3840, 2160],
            sizes: vec![],
        };
        assert!(told.contains(&modes), "{told:?}");

        controller.connection.close(0u32.into(), b"bye");
        assert_eq!(running.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn views_run_side_by_side() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let applied = platform.applied.clone();
        let noted = Arc::new(Mutex::new(Vec::new()));
        let seen = noted.clone();
        let notes: Notes = Arc::new(move |note| {
            seen.lock().push(match note {
                Note::Stroke(display, area, part) => Some((display, area.width, part.id)),
                Note::Clear => None,
            });
            Ok(())
        });
        let rights = Rights::default();
        let desk = Desk {
            notes: Some(notes),
            ..Default::default()
        };
        let running = tokio::spawn(run(host, Arc::new(platform), None, rights, desk));
        let start = |view, max_edge| Control::StartVideo {
            view,
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge,
            hevc: true,
            colour: false,
            halves: false,
        };
        let aim = |view| Control::MouseMove {
            view,
            x: 0.5,
            y: 0.5,
        };
        let stroke = |view| Control::Stroke {
            view,
            part: StrokePart {
                id: 9,
                color: 0,
                width: 0.01,
                points: vec![[0.5, 0.5]],
            },
        };
        let space = |down| Control::Key {
            code: "Space".into(),
            down,
        };
        for message in [
            start(0, 1920),
            start(3, 1280),
            // Refused: there is no such view.
            start(MAX_VIEWS, 0),
            aim(0),
            space(true),
            aim(3),
            // Not started, so there is nowhere to point at.
            aim(5),
            stroke(3),
            stroke(5),
            Control::RequestKeyframe { view: 3 },
            Control::StopVideo { view: 3 },
            space(false),
            Control::RequestKeyframe { view: 3 },
            Control::RequestKeyframe { view: 0 },
        ] {
            write_message(&mut controller.control_tx, &message)
                .await
                .unwrap();
        }
        let mut main = Vec::new();
        let mut side = Vec::new();
        while main.len() < 3 {
            let frame = receive_frame(&controller.connection).await.unwrap();
            let header = VideoHeader::decode(&frame).unwrap();
            let (list, width) = match header.view {
                0 => (&mut main, 1920),
                3 => (&mut side, 1280),
                other => panic!("view {other}"),
            };
            assert_eq!(header.width, width);
            list.push(header.sequence);
        }
        // Streams may overtake each other, and stopping drops what is left.
        main.sort();
        assert_eq!(main, [0, 1, 2]);
        assert!(side.len() <= 3, "{side:?}");
        let expected = [
            aim(0),
            space(true),
            // Nothing stays pressed in the view the pointer has left.
            Control::ReleaseAll,
            aim(3),
            space(false),
        ];
        assert_eq!(*applied.lock(), expected);

        controller.connection.close(0u32.into(), b"bye");
        running.await.unwrap().unwrap();
        for _ in 0..100 {
            if noted.lock().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Whatever was drawn goes away with the session.
        assert_eq!(*noted.lock(), [Some((7, 100.0, 9)), None]);
    }

    #[tokio::test]
    async fn a_host_that_cannot_capture_says_why() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform {
            denied: true,
            ..Default::default()
        };
        tokio::spawn(run(
            host,
            Arc::new(platform),
            None,
            Rights::default(),
            Desk::default(),
        ));
        let message: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(
            message,
            Control::Error {
                message: "no permission".into()
            }
        );
    }

    #[test]
    fn only_changes_in_loss_are_reported() {
        let mut loss = LossMeter::default();
        assert_eq!(loss.next(1000, 0), None);
        assert_eq!(loss.next(2000, 20), Some(20));
        assert_eq!(loss.next(3000, 40), None);
        assert_eq!(loss.next(3000, 40), Some(0));
        assert_eq!(loss.next(3010, 40), None);
    }

    #[test]
    fn bitrate_backs_off_fast_and_recovers_within_the_ceiling() {
        assert_eq!(next_bitrate(20_000, 10, 20_000), 15_000);
        assert_eq!(next_bitrate(10_000, 0, 20_000), 10_500);
        assert_eq!(next_bitrate(20_000, 0, 20_000), 20_000);
        assert_eq!(next_bitrate(600, 10, 20_000), MIN_BITRATE_KBPS);
    }

    #[test]
    fn scaling_keeps_the_aspect_ratio_and_even_sizes() {
        let display = |width, height| Display {
            id: 1,
            name: String::new(),
            width,
            height,
            primary: true,
        };
        assert_eq!(fit(&display(3840, 2160), 0), (3840, 2160));
        assert_eq!(fit(&display(3840, 2160), 1920), (1920, 1080));
        assert_eq!(fit(&display(1080, 1920), 1280), (720, 1280));
        assert_eq!(fit(&display(1367, 769), 0), (1366, 768));
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it did not happen");
    }

    async fn listing(controller: &mut Link) -> (bool, String) {
        let first = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
        let Ok(Control::Displays { mic, mic_name, .. }) = first else {
            panic!("{first:?}");
        };
        (mic, mic_name)
    }

    #[tokio::test]
    async fn the_microphone_is_offered_off_by_itself_and_ends_with_the_session() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let heard = Arc::new(Mutex::new((false, Vec::new())));
        let platform = Arc::new(FakePlatform {
            heard: Some(heard.clone()),
            ..Default::default()
        });
        let told = Arc::new(Mutex::new(Vec::new()));
        let log = told.clone();
        let desk = Desk {
            on_mic: Some(Arc::new(move |on| log.lock().push(on))),
            ..Default::default()
        };
        let running = tokio::spawn(run(host, platform, None, Rights::default(), desk));
        assert_eq!(listing(&mut controller).await, (true, "Fake Cable".into()));
        // Nothing is played until it was asked for.
        let mut packets = Packetizer::new().unwrap();
        let loud = [3000i16; 480 * 8];
        packets.push(&loud, false, |p| {
            let _ = controller.connection.send_datagram(p.into());
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!heard.lock().0 && heard.lock().1.is_empty());

        write_message(&mut controller.control_tx, &Control::SetMic { on: true })
            .await
            .unwrap();
        loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            if matches!(message, Ok(Control::Mic { on: true })) {
                break;
            }
        }
        assert!(heard.lock().0);
        let mut sequence = 0;
        until(|| {
            packets.push(&loud, false, |p| {
                sequence += 1;
                let _ = controller.connection.send_datagram(p.into());
            });
            !heard.lock().1.is_empty()
        })
        .await;
        write_message(&mut controller.control_tx, &Control::SetMic { on: false })
            .await
            .unwrap();
        loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            if matches!(message, Ok(Control::Mic { on: false })) {
                break;
            }
        }
        assert!(!heard.lock().0);
        // Again, then the connection goes: it ends and the device is removed.
        write_message(&mut controller.control_tx, &Control::SetMic { on: true })
            .await
            .unwrap();
        until(|| heard.lock().0).await;
        controller.connection.close(0u32.into(), b"");
        running.await.unwrap().unwrap();
        assert!(!heard.lock().0);
        assert_eq!(*told.lock(), [true, false, true, false]);
        assert!(sequence > 0);
    }

    #[tokio::test]
    async fn somebody_who_only_watches_has_no_microphone() {
        assert!(!harmless(&Control::SetMic { on: true }));
        let (mut controller, host, _endpoints) = connected_pair().await;
        let heard = Arc::new(Mutex::new((false, Vec::new())));
        let platform = Arc::new(FakePlatform {
            heard: Some(heard.clone()),
            ..Default::default()
        });
        let desk = Desk {
            watch: true,
            ..Default::default()
        };
        let running = tokio::spawn(run(host, platform, None, Rights::default(), desk));
        assert!(!listing(&mut controller).await.0);
        for message in [Control::SetMic { on: true }, Control::Ping { sent_us: 1 }] {
            write_message(&mut controller.control_tx, &message)
                .await
                .unwrap();
        }
        loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            match message {
                Ok(Control::Pong { .. }) => break,
                Ok(Control::Mic { .. }) => panic!("a watcher has a microphone"),
                _ => {}
            }
        }
        assert!(!heard.lock().0);
        controller.connection.close(0u32.into(), b"");
        running.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn no_cable_no_microphone() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = Arc::new(FakePlatform::default());
        let running = tokio::spawn(run(
            host,
            platform,
            None,
            Rights::default(),
            Desk::default(),
        ));
        assert!(!listing(&mut controller).await.0);
        write_message(&mut controller.control_tx, &Control::SetMic { on: true })
            .await
            .unwrap();
        loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            if matches!(message, Ok(Control::Mic { on: false })) {
                break;
            }
        }
        controller.connection.close(0u32.into(), b"");
        running.await.unwrap().unwrap();
    }

    async fn next_screens(controller: &mut Link) -> (Vec<Display>, Option<u32>) {
        loop {
            let message = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            match message {
                Ok(Control::ExtraScreen { displays, display }) => return (displays, display),
                Ok(Control::Error { message }) => panic!("{message}"),
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[tokio::test]
    async fn an_extra_screen_comes_when_asked_and_goes_with_the_session() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let made = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let platform = Arc::new(FakePlatform {
            extra: Some(made.clone()),
            ..Default::default()
        });
        let running = tokio::spawn(run(
            host,
            platform,
            None,
            Rights::default(),
            Desk::default(),
        ));
        let first = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
        assert!(matches!(
            first,
            Ok(Control::Displays {
                extra_screen: true,
                ..
            })
        ));
        assert!(!made.load(Ordering::Acquire));

        let on = Control::SetExtraScreen { on: true };
        write_message(&mut controller.control_tx, &on)
            .await
            .unwrap();
        let (displays, display) = next_screens(&mut controller).await;
        assert_eq!(displays.len(), 2);
        // Found by name and size, not by its number.
        assert_eq!(display, Some(7));
        assert!(made.load(Ordering::Acquire));
        // Its new number is the one pictures are asked for by.
        let start = Control::StartVideo {
            view: 0,
            display: 8,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge: 0,
            hevc: true,
            colour: false,
            halves: false,
        };
        write_message(&mut controller.control_tx, &start)
            .await
            .unwrap();
        let picture = tokio::time::timeout(
            Duration::from_secs(5),
            receive_frame(&controller.connection),
        );
        assert!(picture.await.unwrap().is_ok());

        let off = Control::SetExtraScreen { on: false };
        write_message(&mut controller.control_tx, &off)
            .await
            .unwrap();
        let (displays, display) = next_screens(&mut controller).await;
        assert_eq!((displays.len(), display), (1, None));
        assert!(!made.load(Ordering::Acquire));

        write_message(&mut controller.control_tx, &on)
            .await
            .unwrap();
        next_screens(&mut controller).await;
        controller.connection.close(0u32.into(), b"");
        running.await.unwrap().unwrap();
        assert!(!made.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn no_extra_screen_without_the_driver_or_for_a_watcher() {
        for (driver, watch) in [(false, false), (true, true)] {
            let (mut controller, host, _endpoints) = connected_pair().await;
            let made = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let platform = Arc::new(FakePlatform {
                extra: driver.then(|| made.clone()),
                ..Default::default()
            });
            let desk = Desk {
                watch,
                ..Default::default()
            };
            let running = tokio::spawn(run(host, platform, None, Rights::default(), desk));
            let first = read_message(&mut controller.control_rx, MAX_CONTROL_LEN).await;
            assert!(matches!(
                first,
                Ok(Control::Displays {
                    extra_screen: false,
                    ..
                })
            ));
            let on = Control::SetExtraScreen { on: true };
            write_message(&mut controller.control_tx, &on)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!made.load(Ordering::Acquire));
            controller.connection.close(0u32.into(), b"");
            running.await.unwrap().unwrap();
        }
    }

    #[test]
    fn the_new_screen_is_told_by_name_and_size() {
        let screen = |id, name: &str, width| Display {
            id,
            name: name.into(),
            width,
            height: 1080,
            primary: false,
        };
        let before = [screen(1, "Dell", 1920)];
        let now = [screen(1, "ParsecVDA", 1920), screen(2, "Dell", 1920)];
        assert_eq!(new_display(&before, &now), Some(1));
        // Two that look alike: no guessing.
        let twins = [
            screen(1, "Dell", 1920),
            screen(2, "A", 1280),
            screen(3, "B", 1280),
        ];
        assert_eq!(new_display(&before, &twins), None);
        assert_eq!(new_display(&before, &before), None);
    }
}
