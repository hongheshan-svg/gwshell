//! Full colour for still pictures, whatever makes the main picture. A path
//! with a hardware encoder takes one readable copy of the screen once it has
//! held still, and a thread of its own turns that into the colour pictures of
//! `colour.rs`, so that the capture loop is never held up by it.
//!
//! What goes out has to be of the very picture the viewer shows. Three things
//! guard that: the screen counts its changes, a copy is only taken when all of
//! them are in the last main picture, and the result is dropped if a main
//! picture or a change came meanwhile. The main pictures and the colour go
//! through one lock, so their order in the stream is what the checks saw.

use super::colour::{self, ColourEncoder};
use super::software::Picture;
use super::{EncodedFrame, EncoderConfig, Gate, VideoEvent, VideoSink};
use crate::remote::protocol::Codec;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the screen has to hold still before its colour is sent: motion
/// stays 4:2:0 and never waits for this.
pub const STILL: Duration = Duration::from_millis(250);
/// Until the next try after the network had no room for it.
pub const RETRY: Duration = Duration::from_millis(600);

#[derive(Default)]
struct State {
    /// Main pictures sent.
    frames: u64,
    /// Changes of the screen seen, and how many of them the last main picture
    /// was made after.
    changes: u64,
    encoded: u64,
    /// When the last main picture was made, if its colour is still to come.
    since: Option<Instant>,
    /// Not before then: the gate was shut, and asking counts as a miss.
    retry: Option<Instant>,
}

struct Shared {
    sink: VideoSink,
    state: Mutex<State>,
    busy: AtomicBool,
    failed: AtomicBool,
    kbps: AtomicU32,
    started: Instant,
}

/// The screen as it was, and what was true of the stream then.
struct Job {
    picture: Picture,
    /// Quarter turns clockwise to stand upright.
    turns: u32,
    frames: u64,
    changes: u64,
}

pub struct Stills {
    shared: Arc<Shared>,
    config: EncoderConfig,
    gate: Gate,
    jobs: Mutex<Option<SyncSender<Job>>>,
}

impl Stills {
    pub fn new(config: EncoderConfig, gate: Gate, sink: VideoSink) -> Self {
        Self {
            shared: Arc::new(Shared {
                sink,
                state: Mutex::default(),
                busy: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                kbps: AtomicU32::new(config.bitrate_kbps),
                started: Instant::now(),
            }),
            config,
            gate,
            jobs: Mutex::new(None),
        }
    }

    /// Pass an event on. Main pictures are counted, in the order of the colour.
    pub fn emit(&self, event: VideoEvent) {
        if matches!(event, VideoEvent::Frame(_)) {
            let mut state = self.shared.state.lock();
            state.frames += 1;
            (self.shared.sink)(event);
        } else {
            (self.shared.sink)(event);
        }
    }

    /// The screen has a new picture, which no main picture has yet.
    pub fn changed(&self) {
        self.shared.state.lock().changes += 1;
    }

    /// A main picture is made of the screen as it is now.
    pub fn encoded(&self) {
        let mut state = self.shared.state.lock();
        state.encoded = state.changes;
        state.since = Some(Instant::now());
    }

    /// The rate the main pictures go at now: colour is not worth it where it
    /// would take long.
    pub fn set_bitrate(&self, kbps: u32) {
        self.shared.kbps.store(kbps, Ordering::Relaxed);
    }

    /// The screen held still for long enough and a copy may be taken. Asked
    /// every beat, so cheap.
    pub fn ready(&self) -> bool {
        let (width, height) = (self.config.width as usize, self.config.height as usize);
        let shared = &self.shared;
        if !self.config.colour
            || shared.failed.load(Ordering::Relaxed)
            || shared.busy.load(Ordering::Acquire)
            || !colour::affordable(width, height, shared.kbps.load(Ordering::Relaxed))
        {
            return false;
        }
        let now = Instant::now();
        let state = shared.state.lock();
        state.changes == state.encoded
            && state.since.is_some_and(|at| now - at >= STILL)
            && !state.retry.is_some_and(|at| now < at)
    }

    /// Take a copy, if the network has room, and have its colour made. `grab`
    /// gives the screen, with the quarter turns that stand it upright, or
    /// nothing if that cannot be done now. Only after `ready`.
    pub fn offer(&self, grab: impl FnOnce() -> Option<(Picture, u32)>) {
        if !(self.gate)() {
            self.shared.state.lock().retry = Some(Instant::now() + RETRY);
            return;
        }
        let (frames, changes) = {
            let mut state = self.shared.state.lock();
            // One try for each main picture.
            state.since = None;
            (state.frames, state.changes)
        };
        let Some((picture, turns)) = grab() else {
            return;
        };
        let job = Job {
            picture,
            turns,
            frames,
            changes,
        };
        self.shared.busy.store(true, Ordering::Release);
        if self.queue(job).is_err() {
            self.shared.busy.store(false, Ordering::Release);
            self.shared.failed.store(true, Ordering::Relaxed);
        }
    }

    fn queue(&self, job: Job) -> Result<(), String> {
        let mut jobs = self.jobs.lock();
        if jobs.is_none() {
            let (tx, rx) = sync_channel(1);
            let (shared, config) = (self.shared.clone(), self.config);
            std::thread::Builder::new()
                .name("remote-colour".into())
                .spawn(move || work(&shared, config, &rx))
                .map_err(|e| e.to_string())?;
            *jobs = Some(tx);
        }
        let sender = jobs.as_ref().ok_or("no colour thread")?;
        sender.try_send(job).map_err(|e| e.to_string())
    }
}

impl Shared {
    /// Send what was made, unless something came after the copy.
    fn publish(&self, job: &Job, mut pieces: Vec<Vec<u8>>) {
        let state = self.state.lock();
        if state.frames != job.frames || state.changes != job.changes {
            return;
        }
        let capture_us = self.started.elapsed().as_micros() as u64;
        let frame = |data| EncodedFrame {
            codec: Codec::H264,
            keyframe: true,
            data,
            capture_us,
        };
        if pieces.len() == 1 {
            (self.sink)(VideoEvent::Colour(frame(pieces.remove(0))));
        } else {
            for (half, data) in (1..).zip(pieces) {
                (self.sink)(VideoEvent::ColourHalf(half, frame(data)));
            }
        }
    }
}

fn work(shared: &Shared, config: EncoderConfig, jobs: &Receiver<Job>) {
    let mut encoder: Option<ColourEncoder> = None;
    while let Ok(job) = jobs.recv() {
        match make(&mut encoder, &job, config) {
            Ok(Some(pieces)) => shared.publish(&job, pieces),
            Ok(None) => {}
            Err(error) => {
                eprintln!("[remote] colour picture failed: {error}");
                shared.failed.store(true, Ordering::Relaxed);
            }
        }
        shared.busy.store(false, Ordering::Release);
    }
}

fn make(
    encoder: &mut Option<ColourEncoder>,
    job: &Job,
    config: EncoderConfig,
) -> Result<Option<Vec<Vec<u8>>>, String> {
    let turned;
    let picture = if job.turns % 4 == 0 {
        &job.picture
    } else {
        turned = upright(&job.picture, job.turns);
        &turned
    };
    let (width, height) = (picture.width, picture.height);
    // Scaled pictures have no more colour to give.
    if (width, height) != (config.width as usize, config.height as usize)
        || width % 2 != 0
        || !colour::fits(width, height, true)
    {
        return Ok(None);
    }
    let made = match encoder {
        Some(encoder) => encoder.encode(picture),
        None => ColourEncoder::new(width, height, config.fps)
            .and_then(|new| encoder.insert(new).encode(picture)),
    };
    made.map(Some)
}

/// `picture` turned clockwise by `turns` quarter turns, without padding.
pub fn upright(picture: &Picture, turns: u32) -> Picture {
    let (w, h) = (picture.width, picture.height);
    let (width, height) = if turns % 2 == 1 { (h, w) } else { (w, h) };
    let mut pixels = vec![0; width * height * 4];
    for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
        for (x, out) in row.chunks_exact_mut(4).enumerate() {
            let (sx, sy) = match turns % 4 {
                0 => (x, y),
                1 => (y, h - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (w - 1 - y, x),
            };
            let at = sy * picture.stride + sx * 4;
            out.copy_from_slice(&picture.pixels[at..at + 4]);
        }
    }
    Picture {
        pixels,
        width,
        height,
        stride: width * 4,
    }
}

/// The rows of a mapped texture, without what a row pitch adds. Pitch and
/// size come from the driver, so a short buffer gives what fits.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn unpitch(data: &[u8], width: usize, height: usize, pitch: usize) -> Picture {
    let row = width * 4;
    let mut pixels = Vec::with_capacity(row * height);
    for line in 0..height {
        let start = line * pitch;
        match data.get(start..start + row) {
            Some(slice) => pixels.extend_from_slice(slice),
            None => break,
        }
    }
    let height = pixels.len() / row.max(1);
    Picture {
        pixels,
        width,
        height,
        stride: row,
    }
}

/// Looks at the screen from time to time, for a platform that has no loop of
/// its own to do so. Ends when dropped.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Watch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Watch {
    pub fn start(
        stills: Arc<Stills>,
        mut grab: impl FnMut() -> Option<(Picture, u32)> + Send + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("remote-still".into())
            .spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(40));
                    if stills.ready() {
                        stills.offer(&mut grab);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn solid(width: usize, height: usize, pitch: usize) -> Picture {
        let mut pixels = vec![0; pitch * height];
        for line in pixels.chunks_exact_mut(pitch) {
            for p in line[..width * 4].chunks_exact_mut(4) {
                p.copy_from_slice(&[200, 30, 20, 255]);
            }
        }
        Picture {
            pixels,
            width,
            height,
            stride: pitch,
        }
    }

    fn config(colour: bool) -> EncoderConfig {
        EncoderConfig {
            codec: Codec::H264,
            width: 64,
            height: 36,
            fps: 30,
            bitrate_kbps: 5_000,
            colour,
        }
    }

    /// Events as letters: `f` main picture, `c` colour, `1` and `2` halves.
    fn watched(
        config: EncoderConfig,
        open: bool,
    ) -> (Stills, mpsc::Receiver<char>, Arc<AtomicBool>) {
        let (tx, rx) = mpsc::channel();
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(match event {
                VideoEvent::Frame(_) => 'f',
                VideoEvent::Colour(_) => 'c',
                VideoEvent::ColourHalf(half, _) => char::from(b'0' + half),
                _ => '?',
            });
        });
        let allowed = Arc::new(AtomicBool::new(open));
        let flag = allowed.clone();
        let gate: Gate = Arc::new(move || flag.load(Ordering::Relaxed));
        (Stills::new(config, gate, sink), rx, allowed)
    }

    fn frame() -> VideoEvent {
        VideoEvent::Frame(EncodedFrame {
            codec: Codec::Hevc,
            data: vec![0],
            keyframe: true,
            capture_us: 0,
        })
    }

    fn wait_for(rx: &mpsc::Receiver<char>) -> Option<char> {
        rx.recv_timeout(Duration::from_secs(5)).ok()
    }

    #[test]
    fn a_pitch_is_taken_off_the_rows_and_a_short_buffer_gives_what_fits() {
        // Three pixels wide, rows of 20 bytes (8 of padding).
        let mut data = Vec::new();
        for row in 0..3u8 {
            data.extend((0..12).map(|i| row * 16 + i));
            data.extend([99; 8]);
        }
        let picture = unpitch(&data, 3, 3, 20);
        assert_eq!((picture.width, picture.height, picture.stride), (3, 3, 12));
        assert_eq!(picture.pixels[12..24], (16..28).collect::<Vec<u8>>());
        assert!(!picture.pixels.contains(&99));
        // The last row is cut short: it is left out.
        assert_eq!(unpitch(&data[..50], 3, 3, 20).height, 2);
    }

    #[test]
    fn turning_a_picture_stands_it_upright() {
        // 2 wide, 3 high; every pixel is its own number.
        let (w, h) = (2, 3);
        let stride = w * 4 + 4;
        let mut pixels = vec![0; stride * h];
        for y in 0..h {
            for x in 0..w {
                pixels[y * stride + x * 4..][..4].copy_from_slice(&[(y * w + x) as u8; 4]);
            }
        }
        let picture = Picture {
            pixels,
            width: w,
            height: h,
            stride,
        };
        let numbers = |p: &Picture| p.pixels.chunks_exact(4).map(|c| c[0]).collect::<Vec<_>>();
        // 0 1 / 2 3 / 4 5
        assert_eq!(numbers(&upright(&picture, 0)), [0, 1, 2, 3, 4, 5]);
        // A quarter turn clockwise: the left column becomes the top row, reversed.
        let right = upright(&picture, 1);
        assert_eq!((right.width, right.height), (3, 2));
        assert_eq!(numbers(&right), [4, 2, 0, 5, 3, 1]);
        assert_eq!(numbers(&upright(&picture, 2)), [5, 4, 3, 2, 1, 0]);
        let left = upright(&picture, 3);
        assert_eq!(numbers(&left), [1, 3, 5, 0, 2, 4]);
        // Four turns, one after the other, are none.
        let back = (0..4).fold(upright(&picture, 0), |p, _| upright(&p, 1));
        assert_eq!(numbers(&back), numbers(&upright(&picture, 0)));
    }

    #[test]
    fn colour_is_made_once_after_the_screen_held_still() {
        let (stills, rx, _) = watched(config(true), true);
        assert!(!stills.ready(), "no main picture yet");
        stills.emit(frame());
        stills.encoded();
        assert!(!stills.ready(), "too soon");
        std::thread::sleep(STILL + Duration::from_millis(30));
        assert!(stills.ready());
        assert_eq!(wait_for(&rx), Some('f'));
        stills.offer(|| Some((solid(64, 36, 64 * 4 + 16), 0)));
        assert_eq!(wait_for(&rx), Some('c'));
        // Once for each main picture.
        while stills.shared.busy.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        assert!(!stills.ready());
    }

    #[test]
    fn colour_is_not_asked_for_when_it_is_not_wanted_or_cannot_be_had() {
        let wait = STILL + Duration::from_millis(30);
        let (off, ..) = watched(config(false), true);
        off.encoded();
        std::thread::sleep(wait);
        assert!(!off.ready());

        // A change that no main picture has.
        let (stills, _rx, _) = watched(config(true), true);
        stills.encoded();
        stills.changed();
        std::thread::sleep(wait);
        assert!(!stills.ready());
        stills.encoded();
        std::thread::sleep(wait);
        assert!(stills.ready());

        // The line is too slow for it.
        stills.set_bitrate(1);
        assert!(!stills.ready());
        stills.set_bitrate(5_000);
        assert!(stills.ready());

        // No room: not asked again at once.
        let (shut, _rx, _) = watched(config(true), false);
        shut.encoded();
        std::thread::sleep(wait);
        assert!(shut.ready());
        shut.offer(|| unreachable!("the network has no room"));
        assert!(!shut.ready());
    }

    #[test]
    fn colour_of_an_old_picture_is_dropped() {
        let job = |frames, changes| Job {
            picture: Picture::default(),
            turns: 0,
            frames,
            changes,
        };
        let (stills, rx, _) = watched(config(true), true);
        let shared = &stills.shared;
        stills.emit(frame());
        stills.changed();
        stills.encoded();
        // A main picture came after the copy.
        shared.publish(&job(0, 1), vec![vec![1]]);
        // The screen changed after it.
        shared.publish(&job(1, 0), vec![vec![1]]);
        assert_eq!(wait_for(&rx), Some('f'));
        assert!(rx.try_recv().is_err(), "nothing else may be sent");
        shared.publish(&job(1, 1), vec![vec![1]]);
        assert_eq!(wait_for(&rx), Some('c'));
        // Both halves, in order, and nothing of them if the picture is old.
        shared.publish(&job(1, 1), vec![vec![1], vec![2]]);
        shared.publish(&job(2, 1), vec![vec![1], vec![2]]);
        assert_eq!(wait_for(&rx), Some('1'));
        assert_eq!(wait_for(&rx), Some('2'));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_picture_that_does_not_fit_gets_no_colour() {
        let (stills, rx, _) = watched(config(true), true);
        stills.encoded();
        std::thread::sleep(STILL + Duration::from_millis(30));
        // Of another size than the stream.
        stills.offer(|| Some((solid(32, 18, 128), 0)));
        while stills.shared.busy.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        assert!(rx.try_recv().is_err());
        assert!(!stills.shared.failed.load(Ordering::Relaxed));
    }

    #[test]
    fn a_turned_screen_is_made_upright_before_it_is_measured() {
        // Scanned 36 wide and 64 high, stands upright as 64 by 36.
        let (stills, rx, _) = watched(config(true), true);
        stills.encoded();
        std::thread::sleep(STILL + Duration::from_millis(30));
        stills.offer(|| Some((solid(36, 64, 36 * 4), 1)));
        assert_eq!(wait_for(&rx), Some('c'));
    }

    #[test]
    fn the_watch_looks_when_the_screen_is_still() {
        let (stills, rx, _) = watched(config(true), true);
        let stills = Arc::new(stills);
        stills.encoded();
        let _watch = Watch::start(stills.clone(), || Some((solid(64, 36, 64 * 4), 0))).unwrap();
        assert_eq!(wait_for(&rx), Some('c'));
    }
}
