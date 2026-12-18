//! The controlled side: screen capture, encoding and input injection.

pub mod audio;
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
pub mod session;
#[cfg(any(test, not(target_os = "macos")))]
pub mod software;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub mod windows_encoder;

use super::protocol::{Codec, Control, Cursor, Display};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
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
    /// The capture ended on its own, e.g. permission revoked mid-session.
    Stopped(String),
}

/// Asked before each frame is encoded; false skips it. Skipping here keeps the
/// stream decodable, which dropping an encoded frame would not.
pub type Gate = Arc<dyn Fn() -> bool + Send + Sync>;
pub type VideoSink = Arc<dyn Fn(VideoEvent) + Send + Sync>;

/// A running capture-and-encode pipeline. Dropping it stops the capture.
pub trait VideoStream: Send {
    fn request_keyframe(&mut self);
    fn set_bitrate(&mut self, kbps: u32);
}

pub trait InputSink: Send {
    fn apply(&mut self, message: &Control) -> Result<(), String>;
}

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
    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String>;
    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String>;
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
    /// Capture what the computer is playing.
    fn start_audio(&self, _sink: AudioSink) -> Result<AudioStream, String> {
        Err("this system cannot share its sound".into())
    }
}

/// This operating system's implementation.
pub fn platform() -> Result<Arc<dyn Platform>, String> {
    #[cfg(target_os = "macos")]
    return Ok(Arc::new(macos::MacPlatform));
    #[cfg(windows)]
    return Ok(Arc::new(windows::WindowsPlatform));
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
        };
        let (tx, rx) = mpsc::channel();
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let next = || match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(VideoEvent::Frame(frame)) => frame,
            Ok(VideoEvent::Stopped(error)) => panic!("capture stopped: {error}"),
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
            input.apply(&Control::MouseMove { x: at, y: at }).unwrap();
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

        // Machines without a sound device are fine; just say so.
        let sound = platform.start_audio(Box::new(|_| {}));
        println!("sound: {:?}", sound.map(|_| "started"));
    }
}
