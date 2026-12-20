//! macOS implementation of the host platform.

use super::input::Injector;
use super::macos_capture::{area, displays, pixel_size, screenshots, Capture, CaptureEvent};
use super::macos_encoder::Encoder;
use super::resolution::{self, Resizer};
use super::stills::{Stills, Watch};
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, Size, VideoEvent, VideoSink,
    VideoStream,
};
use crate::remote::protocol::{Control, Cursor, Display};
use objc2_core_foundation::CFRetained;
use objc2_core_video::CVImageBuffer;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Instant;

pub struct MacPlatform;

struct Pipeline {
    encoder: Encoder,
    /// The newest picture. A still screen produces no new ones, yet a
    /// controller may need a keyframe at any time.
    last: Option<CFRetained<CVImageBuffer>>,
    keyframe_due: bool,
    started: Instant,
    stills: Arc<Stills>,
}

// SAFETY: CVImageBuffer is reference counted and only read here; the mutex
// around the pipeline serialises every use.
unsafe impl Send for Pipeline {}

impl Pipeline {
    fn encode_last(&mut self) -> Result<(), String> {
        let Some(image) = self.last.clone() else {
            return Ok(());
        };
        let capture_us = self.started.elapsed().as_micros() as u64;
        self.encoder.encode(&image, capture_us, self.keyframe_due)?;
        self.stills.encoded();
        self.keyframe_due = false;
        Ok(())
    }
}

struct MacVideo {
    /// First, so that nothing looks at the screen while the capture ends.
    _watch: Option<Watch>,
    _capture: Capture,
    pipeline: Arc<Mutex<Pipeline>>,
    stills: Arc<Stills>,
    sink: VideoSink,
}

impl VideoStream for MacVideo {
    fn request_keyframe(&mut self) {
        let mut pipeline = self.pipeline.lock();
        pipeline.keyframe_due = true;
        if let Err(error) = pipeline.encode_last() {
            (self.sink)(VideoEvent::Stopped(error));
        }
    }

    fn set_bitrate(&mut self, kbps: u32) {
        // A refused change leaves the previous bitrate in place.
        self.stills.set_bitrate(kbps);
        let _ = self.pipeline.lock().encoder.set_bitrate(kbps);
    }
}

impl InputSink for Injector {
    fn apply(&mut self, message: &Control) -> Result<(), String> {
        Injector::apply(self, message)
    }
}

/// The pointer's own picture: macOS does not say which standard one it is.
fn system_cursor() -> Option<Cursor> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSCursor};
    use objc2_foundation::NSDictionary;
    objc2::rc::autoreleasepool(|_| {
        // Deprecated in favour of drawing the pointer into the capture, which
        // would make it lag behind the hand by a full round trip.
        #[allow(deprecated)]
        let cursor = NSCursor::currentSystemCursor()?;
        let (image, spot) = (cursor.image(), cursor.hotSpot());
        let width = image.size().width as isize;
        let pictures = NSBitmapImageRep::imageRepsWithData(&*image.TIFFRepresentation()?);
        // One pixel per point, as the browser shows it.
        let pictures: Vec<_> = pictures
            .iter()
            .filter_map(|p| p.downcast::<NSBitmapImageRep>().ok())
            .collect();
        let picture = pictures
            .iter()
            .find(|p| p.pixelsWide() == width)
            .or(pictures.first())?;
        // SAFETY: an empty property list is valid for PNG.
        let png = unsafe {
            picture.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )?
        };
        Some(Cursor::Image {
            png_base64: STANDARD.encode(png.to_vec()),
            x: spot.x.max(0.0) as u32,
            y: spot.y.max(0.0) as u32,
        })
    })
}

/// Turns every display's output black. Captures are taken before that step, and
/// macOS undoes it by itself should the app crash.
struct Blackout;

impl Blackout {
    fn start() -> Result<Self, String> {
        let blackout = Self;
        for display in displays()? {
            // Minimum, maximum and gamma for each colour.
            let error = objc2_core_graphics::CGSetDisplayTransferByFormula(
                display.id, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0,
            );
            if error != objc2_core_graphics::CGError::Success {
                return Err("the screen could not be blacked out".into());
            }
        }
        Ok(blackout)
    }
}

impl Drop for Blackout {
    fn drop(&mut self) {
        objc2_core_graphics::CGDisplayRestoreColorSyncSettings();
    }
}

fn volume_script(script: &str) -> Result<String, String> {
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("no_silence".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The mute switch, put back unless the user had already muted the sound.
struct Muted(bool);

impl Muted {
    fn start() -> Result<Self, String> {
        // Some outputs, such as HDMI screens, have no switch: "missing value".
        let before = volume_script("output muted of (get volume settings)")?;
        match before.as_str() {
            "true" => Ok(Self(false)),
            "false" => {
                volume_script("set volume output muted true")?;
                Ok(Self(true))
            }
            _ => Err("no_silence".into()),
        }
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        if self.0 {
            let _ = volume_script("set volume output muted false");
        }
    }
}

impl Platform for MacPlatform {
    fn silence(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(Muted::start()?))
    }

    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(Blackout::start()?))
    }

    fn cursor(&self) -> Option<Cursor> {
        system_cursor()
    }

    fn locked(&self) -> Option<bool> {
        use objc2_core_foundation::{CFBoolean, CFString, CFType};
        let session = objc2_core_graphics::CGSessionCopyCurrentDictionary()?;
        // SAFETY: the session dictionary has strings as keys and property
        // list objects as values.
        let session = unsafe { session.cast_unchecked::<CFString, CFType>() };
        // The entry only exists while the screen is locked.
        let entry = session.get(&CFString::from_static_str("CGSSessionScreenIsLocked"));
        Some(entry.is_some_and(|on| {
            on.downcast_ref::<CFBoolean>()
                .is_some_and(CFBoolean::as_bool)
        }))
    }

    /// There is no public call for this, but there is a shortcut.
    fn lock(&self) -> Result<(), String> {
        let mut keys = Injector::new(area(objc2_core_graphics::CGMainDisplayID()))?;
        for code in ["ControlLeft", "MetaLeft", "KeyQ"] {
            keys.apply(&Control::Key {
                code: code.into(),
                down: true,
            })?;
        }
        // Dropping the injector lifts the keys.
        Ok(())
    }

    fn size(&self, display: u32) -> Option<Size> {
        let (width, height) = pixel_size(display);
        (width > 0).then_some([width, height])
    }

    fn sizes(&self, display: u32) -> Vec<Size> {
        resolution::sizes(display)
    }

    fn resizer(&self, display: u32) -> Result<Box<dyn Resizer>, String> {
        resolution::open(display)
    }

    fn displays(&self) -> Result<Vec<Display>, String> {
        displays()
    }

    fn supports_hevc(&self) -> bool {
        true
    }

    fn supports_colour(&self) -> bool {
        screenshots()
    }

    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        // Main pictures go through it, so that the colour knows their order.
        let stills = Arc::new(Stills::new(config, gate.clone(), sink.clone()));
        let encoded = stills.clone();
        let encoder = Encoder::new(config, move |frame| {
            encoded.emit(match frame {
                Ok(frame) => VideoEvent::Frame(frame),
                Err(error) => VideoEvent::Stopped(error),
            });
        })?;
        let pipeline = Arc::new(Mutex::new(Pipeline {
            encoder,
            last: None,
            keyframe_due: true,
            started: Instant::now(),
            stills: stills.clone(),
        }));
        let (feed, events, changes) = (pipeline.clone(), sink.clone(), stills.clone());
        let capture = Capture::start(
            display,
            config.width,
            config.height,
            config.fps,
            move |event| match event {
                CaptureEvent::Frame(image) => {
                    let mut pipeline = feed.lock();
                    pipeline.last = Some(image);
                    changes.changed();
                    if gate() {
                        if let Err(error) = pipeline.encode_last() {
                            events(VideoEvent::Stopped(error));
                        }
                    }
                }
                CaptureEvent::Audio(_) => {}
                CaptureEvent::Stopped(reason) => events(VideoEvent::Stopped(reason)),
            },
        )?;
        // The colour of a still screen: a screenshot of the same content, as
        // long as it is the size of the pictures.
        let watch = match capture.shooter(config.width, config.height) {
            Some(shooter) if config.colour => {
                Watch::start(stills.clone(), move || shooter.take().map(|p| (p, 0))).ok()
            }
            _ => None,
        };
        Ok(Box::new(MacVideo {
            _watch: watch,
            _capture: capture,
            pipeline,
            stills,
            sink,
        }))
    }

    fn area(&self, display: u32) -> Result<super::input::DisplayArea, String> {
        Ok(area(display))
    }

    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
        Ok(Box::new(Injector::new(area(display))?))
    }

    fn start_audio(&self, sink: AudioSink) -> Result<AudioStream, String> {
        let sink = Mutex::new(sink);
        Ok(Box::new(Capture::start_audio(move |event| {
            if let CaptureEvent::Audio(samples) = event {
                sink.lock()(&samples);
            }
        })?))
    }

    fn mic_support(&self) -> crate::remote::mic::Support {
        super::mic_macos::support()
    }

    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        Ok(Box::new(super::mic_macos::CableMic::start()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_state_can_be_read() {
        // None without a logged-in desktop, as on some CI machines.
        println!("locked: {:?}", MacPlatform.locked());
    }

    #[test]
    fn the_pointer_is_a_png_when_there_is_one() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        // None without a logged-in desktop, as on some CI machines.
        if let Some(Cursor::Image { png_base64, .. }) = system_cursor() {
            let png = STANDARD.decode(png_base64).unwrap();
            assert!(png.starts_with(b"\x89PNG"));
        }
    }
}
