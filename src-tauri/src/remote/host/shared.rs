//! One capture and one encoder per display, however many people look at it.
//! Windows hands out a display only once per process, and encoding the same
//! picture twice would be a waste anywhere.

use super::input::DisplayArea;
use super::resolution::Resizer;
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, Size, VideoEvent, VideoSink,
    VideoStream,
};
use crate::remote::protocol::{Codec, Control, Cursor, Display, PowerAction};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long somebody watching may be unable to keep up before the picture
/// stops for them until the next keyframe.
const PATIENCE: Duration = Duration::from_millis(200);
/// Keyframes are large, so a slow connection must not cause many.
const KEYFRAME_EVERY: Duration = Duration::from_secs(2);

struct Seat {
    id: u64,
    /// Controls the computer, so the picture is made to suit it.
    leads: bool,
    hevc: bool,
    /// Wants the colour pictures, too.
    colour: bool,
    gate: Gate,
    sink: VideoSink,
    /// Nothing before the next keyframe can be decoded.
    waiting: bool,
    asked: Instant,
    behind_since: Option<Instant>,
}

#[derive(Default)]
struct Audience {
    seats: Mutex<Vec<Seat>>,
    /// The capture that counts; another may still deliver its last frames.
    round: AtomicU64,
    ended: AtomicU64,
}

impl Audience {
    fn ready(&self) -> bool {
        let seats = self.seats.lock();
        let led = seats.iter().any(|s| s.leads);
        seats.iter().filter(|s| s.leads || !led).any(|s| (s.gate)())
    }

    fn deliver(&self, round: u64, event: VideoEvent) {
        if self.round.load(Ordering::Acquire) != round {
            return;
        }
        let mut seats = self.seats.lock();
        let frame = match event {
            VideoEvent::Frame(frame) => frame,
            VideoEvent::Stopped(reason) => {
                self.ended.store(round, Ordering::Release);
                for seat in seats.iter() {
                    (seat.sink)(VideoEvent::Stopped(reason.clone()));
                }
                return;
            }
            VideoEvent::Colour(frame) => {
                // Only for those that can use it, and that have its picture.
                for seat in seats.iter().filter(|s| s.colour && !s.waiting) {
                    (seat.sink)(VideoEvent::Colour(frame.clone()));
                }
                return;
            }
            VideoEvent::ColourHalf(half, frame) => {
                for seat in seats.iter().filter(|s| s.colour && !s.waiting) {
                    (seat.sink)(VideoEvent::ColourHalf(half, frame.clone()));
                }
                return;
            }
            VideoEvent::Size(..) | VideoEvent::Behind => return,
        };
        let alone = seats.len() == 1;
        for seat in seats.iter_mut() {
            if frame.keyframe {
                seat.waiting = false;
                seat.behind_since = None;
            }
            // The capture already asked the one who leads.
            if !alone && !seat.leads {
                let open = (seat.gate)();
                if seat.waiting {
                    if open && seat.asked.elapsed() > KEYFRAME_EVERY {
                        seat.asked = Instant::now();
                        (seat.sink)(VideoEvent::Behind);
                    }
                } else if open {
                    seat.behind_since = None;
                } else {
                    let since = *seat.behind_since.get_or_insert_with(Instant::now);
                    seat.waiting = since.elapsed() > PATIENCE;
                }
            }
            if !seat.waiting {
                (seat.sink)(VideoEvent::Frame(frame.clone()));
            }
        }
    }
}

struct Source {
    stream: Option<Box<dyn VideoStream>>,
    config: EncoderConfig,
    audience: Arc<Audience>,
}

/// What is being captured, by display.
#[derive(Clone, Default)]
pub struct Screens {
    sources: Arc<Mutex<HashMap<u32, Source>>>,
    seats: Arc<AtomicU64>,
    resized: Arc<Mutex<HashMap<u32, Resized>>>,
}

/// A display that was given another resolution.
struct Resized {
    /// The session that did so last; it goes back with that one.
    by: u64,
    original: Size,
    resizer: Box<dyn Resizer>,
}

impl Screens {
    /// `platform` as one session sees it. Without `leads` it can only look.
    pub fn open(&self, platform: Arc<dyn Platform>, leads: bool) -> Arc<dyn Platform> {
        Arc::new(Shared {
            id: self.seats.fetch_add(1, Ordering::Relaxed),
            screens: self.clone(),
            platform,
            leads,
        })
    }

    /// Give every display its own resolution back, as nothing else may when
    /// the app quits.
    pub fn restore(&self) {
        self.resized.lock().clear();
    }
}

struct Shared {
    id: u64,
    screens: Screens,
    platform: Arc<dyn Platform>,
    leads: bool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Another session may have taken over meanwhile, the same controller's
        // after a lost connection, for example.
        self.screens.resized.lock().retain(|_, r| r.by != self.id);
    }
}

/// A place in front of one display. Dropping it gives the place up.
struct Ticket {
    screens: Screens,
    display: u32,
    id: u64,
}

impl VideoStream for Ticket {
    fn request_keyframe(&mut self) {
        let mut sources = self.screens.sources.lock();
        let source = sources.get_mut(&self.display);
        if let Some(stream) = source.and_then(|s| s.stream.as_mut()) {
            stream.request_keyframe();
        }
    }

    fn set_bitrate(&mut self, kbps: u32) {
        let mut sources = self.screens.sources.lock();
        let Some(source) = sources.get_mut(&self.display) else {
            return;
        };
        let decides = {
            let seats = source.audience.seats.lock();
            let first = seats.iter().find(|s| s.leads).or(seats.first());
            first.is_some_and(|s| s.id == self.id)
        };
        if let (true, Some(stream)) = (decides, source.stream.as_mut()) {
            source.config.bitrate_kbps = kbps;
            stream.set_bitrate(kbps);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut sources = self.screens.sources.lock();
        let Some(source) = sources.get(&self.display) else {
            return;
        };
        let empty = {
            let mut seats = source.audience.seats.lock();
            seats.retain(|s| s.id != self.id);
            seats.is_empty()
        };
        if empty {
            // Gone before anyone can start the next one.
            sources.remove(&self.display);
        }
    }
}

struct Nothing;

impl InputSink for Nothing {
    fn apply(&mut self, _message: &Control) -> Result<(), String> {
        Ok(())
    }
}

impl Platform for Shared {
    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        let id = self.screens.seats.fetch_add(1, Ordering::Relaxed);
        let mut sources = self.screens.sources.lock();
        let source = sources.entry(display).or_insert_with(|| Source {
            stream: None,
            config,
            audience: Arc::default(),
        });
        let audience = source.audience.clone();
        let round = audience.round.load(Ordering::Acquire);
        let running = source.stream.is_some() && audience.ended.load(Ordering::Acquire) != round;
        let mut wanted = if self.leads || !running {
            config
        } else {
            source.config
        };
        let restart = {
            let mut seats = audience.seats.lock();
            seats.push(Seat {
                id,
                leads: self.leads,
                hevc: config.codec == Codec::Hevc,
                colour: config.colour,
                gate,
                sink: sink.clone(),
                waiting: true,
                asked: Instant::now(),
                behind_since: None,
            });
            // Everyone gets the same stream, so everyone must understand it.
            if !seats.iter().all(|s| s.hevc) {
                wanted.codec = Codec::H264;
            }
            wanted = wanted.within_limits();
            // Made once for all that want it.
            wanted.colour = seats.iter().any(|s| s.colour);
            let restart = !running || wanted != source.config;
            let size = || VideoEvent::Size(wanted.width, wanted.height);
            if restart {
                audience.round.store(round + 1, Ordering::Release);
                for seat in seats.iter_mut() {
                    seat.waiting = true;
                    (seat.sink)(size());
                }
            } else {
                sink(size());
            }
            restart
        };
        let ticket = Ticket {
            screens: self.screens.clone(),
            display,
            id,
        };
        if !restart {
            if let Some(stream) = source.stream.as_mut() {
                stream.request_keyframe();
            }
            return Ok(Box::new(ticket));
        }
        // The old capture has to end first: there can be only one.
        drop(source.stream.take());
        source.config = wanted;
        let (asked, shown) = (audience.clone(), audience.clone());
        let started = self.platform.start_video(
            display,
            wanted,
            Arc::new(move || asked.ready()),
            Arc::new(move |event| shown.deliver(round + 1, event)),
        );
        match started {
            Ok(stream) => {
                source.stream = Some(stream);
                Ok(Box::new(ticket))
            }
            Err(error) => {
                let others = std::mem::take(&mut *audience.seats.lock());
                sources.remove(&display);
                // It takes this lock itself when it goes.
                drop(sources);
                for seat in others.iter().filter(|s| s.id != id) {
                    (seat.sink)(VideoEvent::Stopped(error.clone()));
                }
                Err(error)
            }
        }
    }

    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
        if self.leads {
            self.platform.input(display)
        } else {
            Ok(Box::new(Nothing))
        }
    }

    fn displays(&self) -> Result<Vec<Display>, String> {
        self.platform.displays()
    }
    fn supports_hevc(&self) -> bool {
        self.platform.supports_hevc()
    }
    fn supports_colour(&self) -> bool {
        self.platform.supports_colour()
    }
    fn area(&self, display: u32) -> Result<DisplayArea, String> {
        self.platform.area(display)
    }
    fn size(&self, display: u32) -> Option<Size> {
        self.platform.size(display)
    }
    fn sizes(&self, display: u32) -> Vec<Size> {
        self.platform.sizes(display)
    }
    fn resizer(&self, display: u32) -> Result<Box<dyn Resizer>, String> {
        self.platform.resizer(display)
    }
    fn resize(&self, display: u32, size: Option<Size>) -> Result<(), String> {
        if !self.leads {
            return Err("resolution_failed".into());
        }
        let mut resized = self.screens.resized.lock();
        // The display goes back when this is dropped, also after a failure.
        let before = resized.remove(&display);
        let Some(size) = size else {
            return Ok(());
        };
        let mut entry = match before {
            Some(entry) => entry,
            None => Resized {
                by: self.id,
                original: self.platform.size(display).ok_or("resolution_failed")?,
                resizer: self.platform.resizer(display)?,
            },
        };
        entry.by = self.id;
        entry.resizer.set(size)?;
        resized.insert(display, entry);
        Ok(())
    }
    fn original_size(&self, display: u32) -> Option<Size> {
        self.screens
            .resized
            .lock()
            .get(&display)
            .map(|r| r.original)
    }
    fn cursor(&self) -> Option<Cursor> {
        self.platform.cursor()
    }
    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        self.platform.privacy_screen()
    }
    fn lock(&self) -> Result<(), String> {
        self.platform.lock()
    }
    fn locked(&self) -> Option<bool> {
        self.platform.locked()
    }
    fn unlock(&self, password: &str) -> Result<(), String> {
        self.platform.unlock(password)
    }
    fn silence(&self) -> Result<Box<dyn Send>, String> {
        self.platform.silence()
    }
    fn power(&self, action: PowerAction) -> Result<(), String> {
        self.platform.power(action)
    }
    fn start_audio(&self, sink: AudioSink) -> Result<AudioStream, String> {
        self.platform.start_audio(sink)
    }
    fn mic_support(&self) -> crate::remote::mic::Support {
        self.platform.mic_support()
    }
    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        self.platform.start_mic()
    }
    fn extra_screen_support(&self) -> bool {
        self.platform.extra_screen_support()
    }
    fn add_extra_screen(&self) -> Result<Box<dyn Send>, String> {
        if !self.leads {
            return Err("extra_screen_failed".into());
        }
        self.platform.add_extra_screen()
    }
}

#[cfg(test)]
mod tests {
    use super::super::EncodedFrame;
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Captures that run until dropped; only one per display, as on Windows.
    #[derive(Default)]
    struct Fake {
        running: Arc<Mutex<Vec<(EncoderConfig, Gate, VideoSink)>>>,
        started: AtomicU64,
        keyframes: Arc<AtomicU64>,
        sizes: Arc<Mutex<Vec<Size>>>,
    }
    struct FakeStream(
        Arc<Mutex<Vec<(EncoderConfig, Gate, VideoSink)>>>,
        Arc<AtomicU64>,
    );
    impl VideoStream for FakeStream {
        fn request_keyframe(&mut self) {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
        fn set_bitrate(&mut self, kbps: u32) {
            self.0.lock()[0].0.bitrate_kbps = kbps;
        }
    }
    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.0.lock().clear();
        }
    }
    struct FakeResizer(Arc<Mutex<Vec<Size>>>);
    impl Resizer for FakeResizer {
        fn set(&mut self, size: Size) -> Result<(), String> {
            self.0.lock().push(size);
            if size[0] == 13 {
                return Err("no luck".into());
            }
            Ok(())
        }
    }
    impl Drop for FakeResizer {
        fn drop(&mut self) {
            self.0.lock().push([0, 0]);
        }
    }

    impl Platform for Fake {
        fn size(&self, _: u32) -> Option<Size> {
            Some(self.sizes.lock().last().copied().unwrap_or([1920, 1080]))
        }
        fn resizer(&self, _: u32) -> Result<Box<dyn Resizer>, String> {
            Ok(Box::new(FakeResizer(self.sizes.clone())))
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            Ok(vec![])
        }
        fn start_video(
            &self,
            _: u32,
            config: EncoderConfig,
            gate: Gate,
            sink: VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            let mut running = self.running.lock();
            assert!(running.is_empty(), "already captured");
            if config.width == 13 {
                return Err("no luck".into());
            }
            running.push((config, gate, sink));
            self.started.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FakeStream(
                self.running.clone(),
                self.keyframes.clone(),
            )))
        }
        fn input(&self, _: u32) -> Result<Box<dyn InputSink>, String> {
            Err("real input".into())
        }
    }
    impl Fake {
        fn show(&self, keyframe: bool) {
            let sink = self.running.lock()[0].2.clone();
            sink(VideoEvent::Frame(EncodedFrame {
                codec: Codec::H264,
                data: vec![],
                keyframe,
                capture_us: 0,
            }));
        }
        fn config(&self) -> EncoderConfig {
            self.running.lock()[0].0
        }
    }

    struct Viewer {
        seen: Arc<Mutex<String>>,
        open: Arc<AtomicBool>,
    }
    impl Viewer {
        fn new() -> Self {
            Self {
                seen: Arc::default(),
                open: Arc::new(AtomicBool::new(true)),
            }
        }
        fn join(
            &self,
            platform: &Arc<dyn Platform>,
            config: EncoderConfig,
        ) -> Result<Box<dyn VideoStream>, String> {
            let (seen, open) = (self.seen.clone(), self.open.clone());
            let gate = Arc::new(move || open.load(Ordering::Relaxed));
            let sink = Arc::new(move |event| {
                seen.lock().push_str(&match event {
                    VideoEvent::Frame(f) if f.keyframe => "K".into(),
                    VideoEvent::Frame(_) => "d".into(),
                    VideoEvent::Colour(_) => "c".into(),
                    VideoEvent::ColourHalf(half, _) => format!("h{half}"),
                    VideoEvent::Size(width, _) => format!("[{width}]"),
                    VideoEvent::Behind => "?".into(),
                    VideoEvent::Stopped(_) => "!".into(),
                })
            });
            platform.start_video(1, config, gate, sink)
        }
        fn saw(&self) -> String {
            std::mem::take(&mut *self.seen.lock())
        }
    }

    fn config(codec: Codec, width: u32) -> EncoderConfig {
        EncoderConfig {
            codec,
            width,
            height: 1,
            fps: 60,
            bitrate_kbps: 1000,
            colour: false,
        }
    }

    #[test]
    fn everyone_gets_the_same_picture_made_for_the_one_in_control() {
        let fake = Arc::new(Fake::default());
        let screens = Screens::default();
        let lead = screens.open(fake.clone(), true);
        let guest = screens.open(fake.clone(), false);
        let (ann, bob) = (Viewer::new(), Viewer::new());

        let first = ann.join(&lead, config(Codec::Hevc, 100)).unwrap();
        fake.show(true);
        assert_eq!(ann.saw(), "[100]K");
        let mut second = bob.join(&guest, config(Codec::Hevc, 50)).unwrap();
        assert_eq!(fake.started.load(Ordering::Relaxed), 1, "it keeps running");
        assert_eq!(fake.keyframes.load(Ordering::Relaxed), 1);
        fake.show(false);
        fake.show(true);
        assert_eq!((ann.saw(), bob.saw()), ("dK".into(), "[100]K".into()));
        second.set_bitrate(1);
        assert_eq!(fake.config().bitrate_kbps, 1000);

        // Another size: everyone follows, and the old capture ends first.
        drop(first);
        let first = ann.join(&lead, config(Codec::Hevc, 200)).unwrap();
        fake.show(true);
        assert_eq!((ann.saw(), bob.saw()), ("[200]K".into(), "[200]K".into()));
        // The one in control goes: the other one goes on watching.
        drop(first);
        fake.show(false);
        assert_eq!((ann.saw(), bob.saw()), ("".into(), "d".into()));
        second.set_bitrate(7);
        assert_eq!(fake.config().bitrate_kbps, 7);
        drop(second);
        assert!(fake.running.lock().is_empty());
        assert!(guest.input(1).is_ok() && lead.input(1).is_err());
    }

    #[test]
    fn only_those_who_asked_get_the_colour() {
        let fake = Arc::new(Fake::default());
        let screens = Screens::default();
        let lead = screens.open(fake.clone(), true);
        let guest = screens.open(fake.clone(), false);
        let (ann, bob) = (Viewer::new(), Viewer::new());
        let colour = |on| EncoderConfig {
            colour: on,
            ..config(Codec::H264, 100)
        };
        let _first = ann.join(&lead, colour(false)).unwrap();
        fake.show(true);
        let sink = fake.running.lock()[0].2.clone();
        let tint = || {
            sink(VideoEvent::Colour(EncodedFrame {
                codec: Codec::H264,
                data: vec![],
                keyframe: true,
                capture_us: 0,
            }))
        };
        tint();
        assert_eq!(ann.saw(), "[100]K", "nobody asked yet");
        // The stream starts over, now with the colour.
        let _second = bob.join(&guest, colour(true)).unwrap();
        assert!(fake.config().colour);
        let sink = fake.running.lock()[0].2.clone();
        sink(VideoEvent::Frame(EncodedFrame {
            codec: Codec::H264,
            data: vec![],
            keyframe: true,
            capture_us: 0,
        }));
        sink(VideoEvent::Colour(EncodedFrame {
            codec: Codec::H264,
            data: vec![],
            keyframe: true,
            capture_us: 0,
        }));
        assert_eq!((ann.saw(), bob.saw()), ("[100]K".into(), "[100]Kc".into()));
    }

    #[test]
    fn the_codec_suits_everyone() {
        let fake = Arc::new(Fake::default());
        let screens = Screens::default();
        let lead = screens.open(fake.clone(), true);
        let guest = screens.open(fake.clone(), false);
        let (ann, bob) = (Viewer::new(), Viewer::new());
        let _first = ann.join(&lead, config(Codec::Hevc, 100)).unwrap();
        assert_eq!(fake.config().codec, Codec::Hevc);
        let _second = bob.join(&guest, config(Codec::H264, 50)).unwrap();
        assert_eq!(fake.config(), config(Codec::H264, 100));
    }

    #[test]
    fn a_slow_onlooker_holds_nobody_up() {
        let fake = Arc::new(Fake::default());
        let screens = Screens::default();
        let (ann, bob) = (Viewer::new(), Viewer::new());
        let lead = screens.open(fake.clone(), true);
        let _first = ann.join(&lead, config(Codec::H264, 1)).unwrap();
        let guest = screens.open(fake.clone(), false);
        let _second = bob.join(&guest, config(Codec::H264, 1)).unwrap();
        fake.show(true);
        bob.open.store(false, Ordering::Relaxed);
        assert!((fake.running.lock()[0].1)());
        fake.show(false);
        assert_eq!(bob.saw(), "[1]Kd", "a moment is forgiven");
        std::thread::sleep(PATIENCE + Duration::from_millis(50));
        fake.show(false);
        bob.open.store(true, Ordering::Relaxed);
        fake.show(false);
        assert_eq!(bob.saw(), "", "the gap leaves nothing to decode");
        std::thread::sleep(KEYFRAME_EVERY);
        fake.show(false);
        fake.show(false);
        fake.show(true);
        fake.show(false);
        assert_eq!(bob.saw(), "?Kd");
        assert_eq!(ann.saw(), "[1]KdddddKd");
    }

    #[test]
    fn a_capture_that_fails_ends_for_everyone() {
        let fake = Arc::new(Fake::default());
        let screens = Screens::default();
        let (ann, bob) = (Viewer::new(), Viewer::new());
        let guest = screens.open(fake.clone(), false);
        let second = bob.join(&guest, config(Codec::H264, 1)).unwrap();
        let lead = screens.open(fake.clone(), true);
        assert!(ann.join(&lead, config(Codec::H264, 13)).is_err());
        assert_eq!(bob.saw(), "[1][13]!");
        drop(second);
        // And can be started again.
        let _again = ann.join(&lead, config(Codec::H264, 2)).unwrap();
        let stop = fake.running.lock()[0].2.clone();
        stop(VideoEvent::Stopped("unplugged".into()));
        let _once_more = ann.join(&lead, config(Codec::H264, 2)).unwrap();
        assert_eq!(fake.started.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_resolution_goes_back_with_the_last_session_that_changed_it() {
        let (screens, fake) = (Screens::default(), Arc::new(Fake::default()));
        let sizes = fake.sizes.clone();
        let first = screens.open(fake.clone(), true);
        assert!(screens
            .open(fake.clone(), false)
            .resize(1, Some([800, 600]))
            .is_err());
        first.resize(1, Some([1280, 720])).unwrap();
        // The same controller is back before its old session has ended.
        let second = screens.open(fake, true);
        assert_eq!(second.original_size(1), Some([1920, 1080]));
        second.resize(1, Some([1600, 900])).unwrap();
        drop(first);
        assert_eq!(*sizes.lock(), [[1280, 720], [1600, 900]]);
        assert_eq!(second.original_size(1), Some([1920, 1080]));
        drop(second);
        assert_eq!(sizes.lock().last(), Some(&[0, 0]));
        assert!(screens.resized.lock().is_empty());
    }

    #[test]
    fn a_resolution_that_fails_or_is_no_longer_wanted_is_undone() {
        let (screens, fake) = (Screens::default(), Arc::new(Fake::default()));
        let sizes = fake.sizes.clone();
        let seat = screens.open(fake, true);
        assert!(seat.resize(1, Some([13, 13])).is_err());
        assert_eq!(*sizes.lock(), [[13, 13], [0, 0]]);
        seat.resize(1, Some([800, 600])).unwrap();
        seat.resize(1, None).unwrap();
        assert_eq!(sizes.lock().last(), Some(&[0, 0]));
        assert_eq!(seat.original_size(1), None);
        // Quitting does not wait for the sessions.
        seat.resize(1, Some([800, 600])).unwrap();
        screens.restore();
        assert_eq!(sizes.lock().last(), Some(&[0, 0]));
    }
}
