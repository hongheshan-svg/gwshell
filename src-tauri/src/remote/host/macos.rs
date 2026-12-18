//! macOS implementation of the host platform.

use super::input::Injector;
use super::macos_capture::{area, displays, Capture, CaptureEvent};
use super::macos_encoder::Encoder;
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, VideoEvent, VideoSink,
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
        self.keyframe_due = false;
        Ok(())
    }
}

struct MacVideo {
    _capture: Capture,
    pipeline: Arc<Mutex<Pipeline>>,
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

impl Platform for MacPlatform {
    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(Blackout::start()?))
    }

    fn cursor(&self) -> Option<Cursor> {
        system_cursor()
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

    fn displays(&self) -> Result<Vec<Display>, String> {
        displays()
    }

    fn supports_hevc(&self) -> bool {
        true
    }

    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        let encoded = sink.clone();
        let encoder = Encoder::new(config, move |frame| {
            encoded(match frame {
                Ok(frame) => VideoEvent::Frame(frame),
                Err(error) => VideoEvent::Stopped(error),
            });
        })?;
        let pipeline = Arc::new(Mutex::new(Pipeline {
            encoder,
            last: None,
            keyframe_due: true,
            started: Instant::now(),
        }));
        let (feed, events) = (pipeline.clone(), sink.clone());
        let capture = Capture::start(
            display,
            config.width,
            config.height,
            config.fps,
            move |event| match event {
                CaptureEvent::Frame(image) => {
                    let mut pipeline = feed.lock();
                    pipeline.last = Some(image);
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
        Ok(Box::new(MacVideo {
            _capture: capture,
            pipeline,
            sink,
        }))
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
