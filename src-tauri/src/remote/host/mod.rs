//! The controlled side: screen capture, encoding and input injection.

pub mod audio;
mod colour;
#[cfg(any(test, windows))]
pub mod dimming;
#[cfg(windows)]
mod extra_screen_windows;
pub mod gamepad;
#[cfg(any(test, target_os = "linux"))]
pub mod gamma;
#[cfg(any(test, windows))]
mod hdr;
pub mod input;
pub mod keymap;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod macos_capture;
#[cfg(target_os = "macos")]
pub mod macos_encoder;
#[cfg(target_os = "linux")]
mod mic_linux;
#[cfg(target_os = "macos")]
mod mic_macos;
#[cfg(windows)]
mod mic_windows;
#[cfg(mobile)]
mod no_input;
#[cfg(target_os = "linux")]
mod pipewire;
pub mod resolution;
pub mod session;
pub mod shared;
// On macOS only its pictures and colour are used.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub mod software;
#[cfg(any(test, target_os = "linux"))]
mod spa;
mod stills;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
mod windows_desktop;
#[cfg(windows)]
mod windows_dim;
#[cfg(windows)]
pub mod windows_encoder;
#[cfg(windows)]
mod windows_hdr;
#[cfg(windows)]
pub mod windows_sas;

use super::protocol::{Codec, Control, Cursor, Display, PowerAction, StrokePart};
use input::DisplayArea;
use resolution::Resizer;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

/// Put back monitors that an earlier run left dim.
#[cfg(windows)]
pub fn recover_dimming() {
    windows_dim::recover();
}

/// This process is the unattended service's host, see `remote::unattended`.
pub static UNATTENDED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Also make the colour pictures of `VideoEvent::Colour`.
    pub colour: bool,
}

impl EncoderConfig {
    /// H.264 encoders refuse pictures larger than 4K, so shrink those.
    pub fn within_limits(mut self) -> Self {
        let (long, short) = (self.width.max(self.height), self.width.min(self.height));
        let scale = (3840.0 / f64::from(long)).min(2160.0 / f64::from(short));
        if self.codec == Codec::H264 && scale < 1.0 {
            let even = |v: u32| ((f64::from(v) * scale) as u32 & !1).max(2);
            (self.width, self.height) = (even(self.width), even(self.height));
        }
        self
    }
}

/// One encoded picture in Annex-B form. Keyframes carry their parameter sets,
/// so a decoder can start from any of them.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// May differ from the codec asked for, after a fallback.
    pub codec: Codec,
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub capture_us: u64,
}

pub enum VideoEvent {
    Frame(EncodedFrame),
    /// The full-resolution colour of the last frame, once the screen has held
    /// still for a while. Always a keyframe of a stream of its own.
    Colour(EncodedFrame),
    /// U (1) or V (2) of that colour, each as a picture of the size of the
    /// screen, for screens too large for the one of twice the height. Both
    /// follow the same main picture, one after the other.
    ColourHalf(u8, EncodedFrame),
    /// The capture ended on its own, e.g. permission revoked mid-session.
    Stopped(String),
    /// The size of the frames that follow, where it is not the one asked for.
    Size(u32, u32),
    /// Frames were left out, so the next keyframe is needed.
    Behind,
}

/// Asked before each frame is encoded; false skips it. Skipping here keeps the
/// stream decodable, which dropping an encoded frame would not.
pub type Gate = Arc<dyn Fn() -> bool + Send + Sync>;
pub type VideoSink = Arc<dyn Fn(VideoEvent) + Send + Sync>;

/// Width and height in pixels.
pub type Size = [u32; 2];

/// A running capture-and-encode pipeline. Dropping it stops the capture.
pub trait VideoStream: Send {
    fn request_keyframe(&mut self);
    fn set_bitrate(&mut self, kbps: u32);
}

pub trait InputSink: Send {
    fn apply(&mut self, message: &Control) -> Result<(), String>;
}

/// Something to draw on this computer's screens.
pub enum Note {
    Stroke(u32, DisplayArea, StrokePart),
    Clear,
}

/// Draws notes. May block.
pub type Notes = Arc<dyn Fn(Note) -> Result<(), String> + Send + Sync>;

/// Receives interleaved 48 kHz stereo samples.
pub type AudioSink = Box<dyn FnMut(&[i16]) + Send>;
/// Dropping it stops the capture.
pub type AudioStream = Box<dyn Send>;

/// What a host session needs from the operating system. Methods may block.
pub trait Platform: Send + Sync {
    fn displays(&self) -> Result<Vec<Display>, String>;
    fn supports_hevc(&self) -> bool {
        false
    }
    /// Whether `EncoderConfig::colour` is honoured.
    fn supports_colour(&self) -> bool {
        false
    }
    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String>;
    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String>;
    /// Where a display is, in the coordinates of the mouse.
    fn area(&self, _display: u32) -> Result<DisplayArea, String> {
        Err("that display is no longer connected".into())
    }
    /// The resolution a display is in now.
    fn size(&self, display: u32) -> Option<Size> {
        let area = self.area(display).ok()?;
        Some([area.width as u32, area.height as u32])
    }
    /// The resolutions it can take, the largest first.
    fn sizes(&self, _display: u32) -> Vec<Size> {
        vec![]
    }
    fn resizer(&self, _display: u32) -> Result<Box<dyn Resizer>, String> {
        Err("resolution_failed".into())
    }
    /// Change the resolution until the last session that did so has ended;
    /// None changes it back. Only for a platform from `Screens::open`.
    fn resize(&self, _display: u32, _size: Option<Size>) -> Result<(), String> {
        Err("resolution_failed".into())
    }
    /// The resolution `resize` goes back to, if it was changed.
    fn original_size(&self, _display: u32) -> Option<Size> {
        None
    }
    /// The pointer's current look, or None when it cannot be told.
    fn cursor(&self) -> Option<Cursor> {
        None
    }
    /// Black out the computer's own screens until the result is dropped.
    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        Err("no_privacy_screen".into())
    }
    fn lock(&self) -> Result<(), String> {
        Err("this system cannot be locked remotely".into())
    }
    /// Whether the screen is locked, or None when it cannot be told.
    fn locked(&self) -> Option<bool> {
        None
    }
    /// Type the password into the lock screen. There is no telling here
    /// whether it was right; `locked` changes if so.
    fn unlock(&self, password: &str) -> Result<(), String> {
        type_password(self, password, Duration::from_millis(1500))
    }
    /// Mute the computer's own speakers until the result is dropped.
    fn silence(&self) -> Result<Box<dyn Send>, String> {
        Err("no_silence".into())
    }
    fn power(&self, action: PowerAction) -> Result<(), String> {
        power(action)
    }
    /// Capture what the computer is playing.
    fn start_audio(&self, _sink: AudioSink) -> Result<AudioStream, String> {
        Err("this system cannot share its sound".into())
    }
    /// Whether the controller's microphone can be played here.
    fn mic_support(&self) -> crate::remote::mic::Support {
        Default::default()
    }
    /// Make the virtual microphone and play into it until dropped.
    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        Err("this system has no virtual microphone".into())
    }
    /// Whether a screen that is not there can be made.
    fn extra_screen_support(&self) -> bool {
        false
    }
    /// Make a screen that is not there, until the result is dropped.
    fn add_extra_screen(&self) -> Result<Box<dyn Send>, String> {
        Err("no_extra_screen_driver".into())
    }
}

fn type_password(
    platform: &(impl Platform + ?Sized),
    password: &str,
    settle: Duration,
) -> Result<(), String> {
    // Anywhere else the password would go to whatever has the focus.
    let check = || match platform.locked() {
        Some(true) => Ok(()),
        _ => Err("not_locked".to_string()),
    };
    check()?;
    let displays = platform.displays()?;
    let display = displays.iter().find(|d| d.primary).or(displays.first());
    let mut input = platform.input(display.ok_or("no display")?.id)?;
    let mut press = |codes: &[&str]| -> Result<(), String> {
        let order = codes.iter().map(|c| (c, true));
        for (code, down) in order.chain(codes.iter().rev().map(|c| (c, false))) {
            let code = code.to_string();
            input.apply(&Control::Key { code, down })?;
        }
        Ok(())
    };
    // Wakes the screen and lifts the curtain, but types nothing.
    press(&["ControlLeft"])?;
    std::thread::sleep(settle);
    // Replace whatever was already typed.
    let select = if cfg!(target_os = "macos") {
        "MetaLeft"
    } else {
        "ControlLeft"
    };
    press(&[select, "KeyA"])?;
    check()?;
    let text = password.to_string();
    input.apply(&Control::Text { text })?;
    let mut enter = |down| {
        let code = "Enter".into();
        input.apply(&Control::Key { code, down })
    };
    enter(true)?;
    enter(false)
}

/// Restart or switch off this computer.
fn power(action: PowerAction) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let verb = match action {
            PowerAction::Restart => "restart",
            PowerAction::Shutdown => "shut down",
        };
        let mut command = std::process::Command::new("/usr/bin/osascript");
        command.args([
            "-e",
            &format!("tell application \"System Events\" to {verb}"),
        ]);
        command
    };
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let flag = match action {
            PowerAction::Restart => "/r",
            PowerAction::Shutdown => "/s",
        };
        let mut command = std::process::Command::new("shutdown.exe");
        command
            .args([flag, "/t", "0"])
            .creation_flags(CREATE_NO_WINDOW);
        command
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = {
        let verb = match action {
            PowerAction::Restart => "reboot",
            PowerAction::Shutdown => "poweroff",
        };
        let mut command = std::process::Command::new("systemctl");
        command.arg(verb);
        command
    };
    let output = command.output().map_err(|e| e.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(format!("power_failed: {}", reason.trim()))
}

/// This operating system's implementation.
pub fn platform() -> Result<Arc<dyn Platform>, String> {
    #[cfg(target_os = "macos")]
    return Ok(Arc::new(macos::MacPlatform));
    #[cfg(windows)]
    return Ok(Arc::new(windows::WindowsPlatform));
    #[cfg(target_os = "linux")]
    {
        if wayland::is_wayland() {
            return Ok(Arc::new(wayland::WaylandPlatform::default()));
        }
    }
    #[cfg(target_os = "linux")]
    return linux::LinuxPlatform::detect().map(|p| Arc::new(p) as _);
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    Err("this system cannot be controlled remotely".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Permissions {
    pub screen: bool,
    pub input: bool,
}

/// Current OS permissions; `prompt` asks the user for whichever is missing.
pub fn permissions(prompt: bool) -> Permissions {
    #[cfg(target_os = "macos")]
    {
        use objc2_core_graphics::{
            CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess, CGRequestPostEventAccess,
            CGRequestScreenCaptureAccess,
        };
        Permissions {
            screen: CGPreflightScreenCaptureAccess() || (prompt && CGRequestScreenCaptureAccess()),
            input: CGPreflightPostEventAccess() || (prompt && CGRequestPostEventAccess()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = prompt;
        Permissions {
            screen: true,
            input: true,
        }
    }
}

/// Whether an Annex-B keyframe carries what a decoder needs to start.
#[cfg(any(test, windows))]
pub fn has_parameter_sets(codec: Codec, data: &[u8]) -> bool {
    data.windows(4).any(|w| {
        w[..3] == [0, 0, 1]
            && match codec {
                Codec::H264 => w[3] & 0x1f == 7,
                Codec::Hevc => (w[3] >> 1) & 0x3f == 33,
            }
    })
}

/// Rewrite length-prefixed NAL units (AVCC/HVCC) with Annex-B start codes.
#[cfg(any(test, target_os = "macos"))]
pub fn append_annex_b(out: &mut Vec<u8>, mut nals: &[u8]) -> Result<(), String> {
    while !nals.is_empty() {
        let (len, rest) = nals
            .split_first_chunk::<4>()
            .ok_or("truncated NAL length")?;
        let len = u32::from_be_bytes(*len) as usize;
        let nal = rest.get(..len).ok_or("NAL runs past the sample")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        nals = &rest[len..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    /// Reports being locked as listed, one entry per question.
    struct Screen {
        locked: Mutex<Vec<bool>>,
        typed: Arc<Mutex<Vec<Control>>>,
    }
    struct Keys(Arc<Mutex<Vec<Control>>>);
    impl InputSink for Keys {
        fn apply(&mut self, message: &Control) -> Result<(), String> {
            self.0.lock().push(message.clone());
            Ok(())
        }
    }
    impl Platform for Screen {
        fn displays(&self) -> Result<Vec<Display>, String> {
            Ok(vec![Display {
                id: 1,
                name: String::new(),
                width: 1,
                height: 1,
                primary: true,
            }])
        }
        fn start_video(
            &self,
            _: u32,
            _: EncoderConfig,
            _: Gate,
            _: VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            Err(String::new())
        }
        fn input(&self, _: u32) -> Result<Box<dyn InputSink>, String> {
            Ok(Box::new(Keys(self.typed.clone())))
        }
        fn locked(&self) -> Option<bool> {
            Some(self.locked.lock().remove(0))
        }
    }

    #[test]
    fn a_password_is_only_typed_into_a_lock_screen() {
        for (locked, expected) in [
            (vec![true, true], true),
            (vec![false], false),
            // Unlocked by someone else in the meantime.
            (vec![true, false], false),
        ] {
            let typed = Arc::new(Mutex::new(Vec::new()));
            let screen = Screen {
                locked: Mutex::new(locked),
                typed: typed.clone(),
            };
            let result = type_password(&screen, "pw", Duration::ZERO);
            assert_eq!(result.is_ok(), expected);
            let typed = typed.lock();
            let text = Control::Text { text: "pw".into() };
            assert_eq!(typed.contains(&text), expected);
            // Nothing stays pressed.
            let down = |wanted| {
                let pressed =
                    |m: &&Control| matches!(m, Control::Key { down, .. } if *down == wanted);
                typed.iter().filter(pressed).count()
            };
            assert_eq!(down(true), down(false));
        }
    }

    #[test]
    fn annex_b_replaces_each_length_prefix() {
        let mut out = Vec::new();
        append_annex_b(&mut out, &[0, 0, 0, 2, 0x65, 9, 0, 0, 0, 1, 0x41]).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 9, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn annex_b_rejects_lengths_past_the_end() {
        assert!(append_annex_b(&mut Vec::new(), &[0, 0, 0, 9, 1]).is_err());
        assert!(append_annex_b(&mut Vec::new(), &[0, 0]).is_err());
    }

    #[test]
    fn parameter_sets_are_recognised() {
        assert!(has_parameter_sets(Codec::H264, &[0, 0, 0, 1, 0x67, 1]));
        assert!(!has_parameter_sets(Codec::H264, &[0, 0, 0, 1, 0x65, 1]));
        assert!(has_parameter_sets(Codec::Hevc, &[0, 0, 1, 0x42, 1]));
        assert!(!has_parameter_sets(Codec::Hevc, &[0, 0, 1, 0x26, 1]));
    }
}

/// Run by hand, or on a CI machine with a desktop:
/// `cargo test --lib live_host -- --ignored --nocapture --test-threads=1`
#[cfg(test)]
mod live_host {
    use super::*;
    use enigo::{Enigo, Mouse, Settings};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// The display must be able to take another size; it gets its own back.
    #[test]
    #[ignore = "changes the resolution"]
    fn changes_the_resolution_and_back() {
        let platform = platform().unwrap();
        let id = platform.displays().unwrap()[0].id;
        let own = platform.size(id).unwrap();
        let sizes = platform.sizes(id);
        println!("own: {own:?}, sizes: {sizes:?}");
        let Some(other) = sizes.into_iter().find(|s| *s != own) else {
            println!("no other size to change to");
            return;
        };
        let reaches = |wanted: Size| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while platform.size(id) != Some(wanted) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(platform.size(id), Some(wanted));
        };
        let seat = shared::Screens::default().open(platform.clone(), true);
        let config = EncoderConfig {
            codec: Codec::H264,
            width: own[0] & !1,
            height: own[1] & !1,
            fps: 60,
            bitrate_kbps: 5_000,
            colour: false,
        };
        let (tx, rx) = mpsc::channel();
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let mut video = seat
            .start_video(id, config, Arc::new(|| true), sink)
            .unwrap();
        let mut keyframe = || {
            while rx.try_recv().is_ok() {}
            video.request_keyframe();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "no picture arrived");
                match rx.recv_timeout(Duration::from_secs(10)) {
                    Ok(VideoEvent::Frame(frame)) if frame.keyframe => return,
                    Ok(VideoEvent::Stopped(error)) => panic!("capture stopped: {error}"),
                    _ => {}
                }
            }
        };
        keyframe();
        seat.resize(id, Some(other)).unwrap();
        reaches(other);
        assert_eq!(seat.original_size(id), Some(own));
        // The capture that is running has to get over it.
        std::thread::sleep(Duration::from_secs(1));
        keyframe();
        println!("changed to {other:?}");
        drop(video);
        drop(seat);
        reaches(own);
    }

    #[test]
    #[ignore = "needs a desktop, and moves the pointer"]
    fn captures_the_screen_and_moves_the_pointer() {
        let platform = platform().unwrap();
        let displays = platform.displays().unwrap();
        println!("displays: {displays:?}");
        println!("hevc: {}", platform.supports_hevc());
        let display = displays.iter().find(|d| d.primary).unwrap_or(&displays[0]);

        let config = EncoderConfig {
            codec: Codec::H264,
            width: display.width & !1,
            height: display.height & !1,
            fps: 60,
            bitrate_kbps: 20_000,
            colour: false,
        };
        let (tx, rx) = mpsc::channel();
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let next = || match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(VideoEvent::Frame(frame)) => frame,
            Ok(VideoEvent::Stopped(error)) => panic!("capture stopped: {error}"),
            Ok(_) => unreachable!(),
            Err(_) => panic!("no picture arrived"),
        };
        let mut video = platform
            .start_video(display.id, config, Arc::new(|| true), sink)
            .unwrap();
        let first = next();
        assert!(first.keyframe && has_parameter_sets(first.codec, &first.data));
        println!("first picture: {} bytes", first.data.len());
        let asked = Instant::now();
        video.request_keyframe();
        while !next().keyframe {}
        println!("keyframe on request after {:?}", asked.elapsed());

        let mut input = platform.input(display.id).unwrap();
        let probe = Enigo::new(&Settings::default()).unwrap();
        let mut seen = Vec::new();
        for at in [0.25, 0.75] {
            input
                .apply(&Control::MouseMove {
                    view: 0,
                    x: at,
                    y: at,
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(200));
            seen.push(probe.location().unwrap());
        }
        input
            .apply(&Control::MouseDelta { dx: -40.0, dy: 0.0 })
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        seen.push(probe.location().unwrap());
        println!("pointer: {seen:?}, cursor: {:?}", platform.cursor());
        assert!(seen[1].0 > seen[0].0 && seen[1].1 > seen[0].1);
        assert!(seen[2].0 < seen[1].0);

        #[cfg(windows)]
        {
            let curtain = platform.privacy_screen().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            while rx.try_recv().is_ok() {}
            video.request_keyframe();
            // A black picture would compress to next to nothing.
            let covered = loop {
                let frame = next();
                if frame.keyframe {
                    break frame.data.len();
                }
            };
            println!("keyframe behind the privacy screen: {covered} bytes");
            assert!(covered > first.data.len() / 4);
            drop(curtain);
        }

        // Two people looking at one display, which Windows hands out once.
        drop(video);
        let screens = shared::Screens::default();
        let mut places = Vec::new();
        let mut pictures = Vec::new();
        for (leads, width) in [(true, display.width & !1), (false, 640)] {
            let (tx, rx) = mpsc::channel();
            let sink: VideoSink = Arc::new(move |event| {
                let _ = tx.send(event);
            });
            let shared = screens.open(self::platform().unwrap(), leads);
            let config = EncoderConfig { width, ..config };
            let gate = Arc::new(|| true);
            places.push(shared.start_video(display.id, config, gate, sink).unwrap());
            pictures.push(rx);
        }
        for rx in &pictures {
            let frame = loop {
                match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                    VideoEvent::Frame(frame) => break frame,
                    VideoEvent::Stopped(error) => panic!("capture stopped: {error}"),
                    _ => {}
                }
            };
            assert!(frame.keyframe, "a decoder has to be able to start here");
        }
        println!("two people saw the same display");
        drop(places);

        // Machines without a sound device are fine; just say so.
        let sound = platform.start_audio(Box::new(|_| {}));
        println!("sound: {:?}", sound.map(|_| "started"));
    }

    /// Blacks the ramps out and back. A server without ramps (Xvfb) is fine.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "darkens the display for a moment"]
    fn the_privacy_screen_goes_and_comes_back() {
        let platform = platform().unwrap();
        match platform.privacy_screen() {
            Ok(screen) => {
                let hold = std::env::var("HOLD").ok().and_then(|s| s.parse().ok());
                std::thread::sleep(Duration::from_millis(hold.unwrap_or(300)));
                drop(screen);
                println!("ramps set and restored");
            }
            Err(error) => {
                assert_eq!(error, "no_privacy_screen");
                println!("no ramps on this display");
            }
        }
    }
}
