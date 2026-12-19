//! One controller's session on the host: streams video out, applies input.

use super::audio::Packetizer;
use super::gamepad::{self, Pads};
use super::{
    AudioStream, EncodedFrame, EncoderConfig, InputSink, Note, Notes, Platform, VideoEvent,
    VideoStream,
};
use crate::remote::awake::Awake;
use crate::remote::bulk::{self, Rights};
use crate::remote::clipboard::{Clip, ClipboardSync};
use crate::remote::link::{send_frame, Link};
use crate::remote::protocol::{
    read_message, write_message, Codec, Control, Cursor, Display, PowerAction, Secret, StrokePart,
    VideoHeader, MAX_CONTROL_LEN, MAX_VIEWS,
};
use crate::remote::wake;
use iroh::endpoint::{Connection, ConnectionError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc as sync_mpsc, Arc};
use std::time::Duration;
use tokio::sync::mpsc;

/// Frames encoded but not yet handed to the network. Past this, new pictures
/// are skipped: a fresh frame later beats a stale one now.
const MAX_IN_FLIGHT: u32 = 2;
const MIN_BITRATE_KBPS: u32 = 500;
const MAX_BITRATE_KBPS: u32 = 150_000;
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

/// How one view's pictures get along on their way to the network.
#[derive(Default)]
struct Flow {
    in_flight: AtomicU32,
    skipped: AtomicU32,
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
fn watch_lock(platform: &dyn Platform, replies: &mpsc::UnboundedSender<Control>) {
    let mut last = None;
    while !replies.is_closed() {
        let Some(on) = platform.locked() else { return };
        if last != Some(on) {
            last = Some(on);
            let _ = replies.send(Control::Locked { on });
        }
        std::thread::sleep(Duration::from_secs(1));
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
                let gate = Arc::new(move || {
                    let open = gated.in_flight.load(Ordering::Acquire) < MAX_IN_FLIGHT;
                    if !open {
                        gated.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    open
                });
                let events = events.clone();
                let sink = Arc::new(move |event| {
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
                    let mut packets = Packetizer::default();
                    let sink = Box::new(move |samples: &[i16]| {
                        packets.push(samples, |packet| {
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
                    let _ = input.apply(&message);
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

/// One picture on its way to the controller.
struct View {
    kbps: u32,
    ceiling: u32,
    flow: Arc<Flow>,
    sequence: u32,
    frames: mpsc::UnboundedSender<(VideoHeader, Vec<u8>, Arc<Flow>)>,
}

impl View {
    /// Each view sends on its own, so a large frame of one holds up no other.
    fn new(connection: &Connection) -> Self {
        let (frames, mut queue) = mpsc::unbounded_channel::<(VideoHeader, Vec<u8>, Arc<Flow>)>();
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Some((header, data, flow)) = queue.recv().await {
                let result = send_frame(&connection, &header, &data).await;
                flow.in_flight.fetch_sub(1, Ordering::AcqRel);
                if result.is_err() {
                    break;
                }
            }
        });
        Self {
            kbps: 0,
            ceiling: MAX_BITRATE_KBPS,
            flow: Arc::default(),
            sequence: 0,
            frames,
        }
    }
}

/// Serve a controller until either side ends the session.
pub async fn run(
    link: Link,
    platform: Arc<dyn Platform>,
    clipboard: Option<ClipboardSync>,
    rights: Rights,
    notes: Option<Notes>,
) -> Result<(), String> {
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
        Ok::<_, String>((displays, listing.supports_hevc(), wake::own_addresses()))
    })
    .await
    .map_err(|e| e.to_string())?;
    let (displays, hevc_available, wake) = match displays {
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
    };
    write_message(&mut control_tx, &listing).await?;

    let (jobs, job_rx) = sync_mpsc::channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (reply_tx, mut replies) = mpsc::unbounded_channel();
    // Ends by itself once the session drops the receiver.
    let (cursor_tx, mut cursors) = mpsc::channel::<Cursor>(1);
    let pointer = platform.clone();
    std::thread::Builder::new()
        .name("remote-cursor".into())
        .spawn(move || watch_cursor(&*pointer, &cursor_tx))
        .map_err(|e| e.to_string())?;
    let (screen, changes) = (platform.clone(), reply_tx.clone());
    std::thread::Builder::new()
        .name("remote-lock".into())
        .spawn(move || watch_lock(&*screen, &changes))
        .map_err(|e| e.to_string())?;
    let worker_connection = connection.clone();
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
    let transfers = tokio::spawn(bulk::serve(connection.clone(), rights, inbox.clone()));

    let mut views: HashMap<u8, View> = HashMap::new();
    let mut adapt = tokio::time::interval(ADAPT_INTERVAL);
    let result = loop {
        tokio::select! {
            message = messages.recv() => {
                let Some(message) = message else { break Ok(()) };
                match message {
                    Control::StartVideo { view, display, max_fps, max_bitrate_kbps, max_edge, hevc } => {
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
                        };
                        let flow = Arc::new(Flow::default());
                        // Kept if it exists: its numbering goes on.
                        let entry = views.entry(view).or_insert_with(|| View::new(&connection));
                        entry.kbps = ceiling;
                        entry.ceiling = ceiling;
                        entry.flow = flow.clone();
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
                        let _ = jobs.send(Job::LockAtEnd(on));
                    }
                    Control::Silence { on } => {
                        let _ = jobs.send(Job::Silence(on));
                    }
                    Control::Power { action } => {
                        let _ = jobs.send(Job::Power(action));
                    }
                    Control::Unknown => {}
                    Control::SetAudio { on } => {
                        let _ = jobs.send(Job::Audio(on));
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
                    let header = VideoHeader {
                        view,
                        codec,
                        keyframe,
                        sequence: target.sequence,
                        capture_us,
                        width: config.width as u16,
                        height: config.height as u16,
                    };
                    target.sequence = target.sequence.wrapping_add(1);
                    if target.frames.send((header, data, flow)).is_err() {
                        break Err("the video stream closed".into());
                    }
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
            _ = adapt.tick() => {
                for (id, view) in &mut views {
                    let skipped = view.flow.skipped.swap(0, Ordering::Relaxed);
                    let next = next_bitrate(view.kbps, skipped, view.ceiling);
                    if next != view.kbps {
                        view.kbps = next;
                        let _ = jobs.send(Job::Bitrate(*id, next));
                    }
                }
            }
            _ = connection.closed() => break Ok(()),
        }
    };
    if matches!(
        connection.close_reason(),
        Some(ConnectionError::LocallyClosed)
    ) {
        // Ended from this side: its user is here, or the same controller is
        // already coming back.
        let _ = jobs.send(Job::LockAtEnd(false));
    }
    reader.abort();
    transfers.abort();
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
        fn supports_hevc(&self) -> bool {
            true
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            if self.denied {
                return Err("no permission".into());
            }
            Ok(vec![Display {
                id: 7,
                name: "Main".into(),
                width: 3840,
                height: 2160,
                primary: true,
            }])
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

    #[tokio::test]
    async fn the_screen_locks_when_the_connection_goes_away() {
        for (asked, by_host) in [(false, false), (true, false), (true, true)] {
            let wanted = asked && !by_host;
            let (mut controller, host, _endpoints) = connected_pair().await;
            let platform = FakePlatform::default();
            let locked = platform.locked.clone();
            let host_connection = host.connection.clone();
            let running =
                tokio::spawn(run(host, Arc::new(platform), None, Rights::default(), None));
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
            closing.close(0u32.into(), b"gone");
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
    async fn a_session_streams_video_and_applies_input_in_order() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let applied = platform.applied.clone();
        let running = tokio::spawn(run(host, Arc::new(platform), None, Rights::default(), None));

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
        let pong: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(pong, Control::Pong { sent_us: 42 });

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
        let running = tokio::spawn(run(host, Arc::new(platform), None, rights, Some(notes)));
        let start = |view, max_edge| Control::StartVideo {
            view,
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge,
            hevc: true,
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
        tokio::spawn(run(host, Arc::new(platform), None, Rights::default(), None));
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
}
