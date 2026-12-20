//! Screen capture through ScreenCaptureKit. Frames stay in GPU memory and go
//! straight to the encoder.

use super::input::DisplayArea;
use super::software::Picture;
use crate::remote::protocol::Display;
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::AnyClass;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGContext, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGMainDisplayID,
    CGPreflightScreenCaptureAccess,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVImageBuffer,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};
use std::sync::mpsc;
use std::time::Duration;

const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

pub enum CaptureEvent {
    Frame(CFRetained<CVImageBuffer>),
    /// Interleaved 48 kHz stereo.
    Audio(Vec<i16>),
    /// The system or the user ended the capture.
    Stopped(String),
}

type Sink = Box<dyn Fn(CaptureEvent) + Send + Sync>;

struct Ivars {
    sink: Sink,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the ivars are
    // Send + Sync, as callbacks arrive on a dispatch queue.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    struct Receiver;

    unsafe impl NSObjectProtocol for Receiver {}

    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Audio {
                if let Some(samples) = interleaved(sample) {
                    (self.ivars().sink)(CaptureEvent::Audio(samples));
                }
                return;
            }
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // Idle updates (nothing changed on screen) carry no image.
            // SAFETY: the sample is alive for the duration of the callback.
            if let Some(image) = unsafe { sample.image_buffer() } {
                (self.ivars().sink)(CaptureEvent::Frame(image));
            }
        }
    }

    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            (self.ivars().sink)(CaptureEvent::Stopped(
                error.localizedDescription().to_string(),
            ));
        }
    }
);

impl Receiver {
    fn new(sink: Sink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { sink });
        // SAFETY: plain NSObject initialiser.
        unsafe { msg_send![super(this), init] }
    }
}

/// ScreenCaptureKit delivers 32-bit float, one channel after the other.
fn interleave(planar: &[f32]) -> Vec<i16> {
    let (left, right) = planar.split_at(planar.len() / 2);
    let convert = |s: &f32| (s.clamp(-1.0, 1.0) * 32767.0) as i16;
    left.iter()
        .zip(right)
        .flat_map(|(l, r)| [convert(l), convert(r)])
        .collect()
}

fn interleaved(sample: &CMSampleBuffer) -> Option<Vec<i16>> {
    // SAFETY: the sample is alive for the duration of the callback, and the
    // copy is bounded by the length of both buffers.
    unsafe {
        let data = sample.data_buffer()?;
        let mut planar = vec![0f32; data.data_length() / size_of::<f32>()];
        let target = std::ptr::NonNull::new(planar.as_mut_ptr())?.cast();
        let status = data.copy_data_bytes(0, size_of_val(planar.as_slice()), target);
        (status == 0).then(|| interleave(&planar))
    }
}

pub struct Capture {
    stream: Retained<SCStream>,
    filter: Retained<SCContentFilter>,
    _receiver: Retained<Receiver>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: SCStream is documented as usable from any thread; the receiver's
// only state is a Send + Sync closure.
unsafe impl Send for Capture {}

/// Whether this system takes screenshots with ScreenCaptureKit (macOS 14).
pub fn screenshots() -> bool {
    AnyClass::get(c"SCScreenshotManager").is_some()
}

/// Whether macOS lets this app record the screen. Never prompts.
pub fn permitted() -> bool {
    CGPreflightScreenCaptureAccess()
}

fn error_text(error: *mut NSError) -> Option<String> {
    // SAFETY: the pointer is null or a live error for the callback's duration.
    unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string())
}

fn shareable_displays() -> Result<Vec<Retained<SCDisplay>>, String> {
    if !permitted() {
        return Err("screen recording permission is missing".into());
    }
    struct Reply(Result<Vec<Retained<SCDisplay>>, String>);
    // SAFETY: SCDisplay is an immutable description object.
    unsafe impl Send for Reply {}

    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: null or alive for the callback's duration.
            let reply = match unsafe { content.as_ref() } {
                Some(content) => Ok(unsafe { content.displays() }.to_vec()),
                None => Err(error_text(error).unwrap_or_else(|| "no displays".into())),
            };
            let _ = tx.send(Reply(reply));
        },
    );
    // SAFETY: the block is copied by the callee.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    rx.recv_timeout(REPLY_TIMEOUT)
        .map_err(|_| "listing displays timed out".to_string())?
        .0
}

/// Native pixel size; `SCDisplay` only reports points.
pub fn pixel_size(id: u32) -> (u32, u32) {
    let mode = CGDisplayCopyDisplayMode(id);
    (
        CGDisplayMode::pixel_width(mode.as_deref()) as u32,
        CGDisplayMode::pixel_height(mode.as_deref()) as u32,
    )
}

pub fn displays() -> Result<Vec<Display>, String> {
    let main = CGMainDisplayID();
    Ok(shareable_displays()?
        .iter()
        .enumerate()
        .map(|(index, display)| {
            // SAFETY: plain accessor.
            let id = unsafe { display.displayID() };
            let (width, height) = pixel_size(id);
            Display {
                id,
                name: format!("Display {}", index + 1),
                width,
                height,
                primary: id == main,
            }
        })
        .collect())
}

/// The display's place in the global coordinate space mouse events use.
pub fn area(id: u32) -> DisplayArea {
    let bounds = CGDisplayBounds(id);
    DisplayArea {
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    }
}

impl Capture {
    /// `sink` runs on the capture queue and must not block.
    pub fn start(
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        sink: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let display = shareable_displays()?
            .into_iter()
            // SAFETY: plain accessor.
            .find(|d| unsafe { d.displayID() } == display_id)
            .ok_or("that display is no longer connected")?;
        // SAFETY: plain setters on a fresh object.
        let config = unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
            config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            // The controller's own pointer marks the spot without the round trip.
            config.setShowsCursor(false);
            // Enough buffers to keep capturing while one frame encodes.
            config.setQueueDepth(4);
            config
        };
        Self::run(&display, &config, SCStreamOutputType::Screen, sink)
    }

    /// Capture what the computer plays, except this app's own sound: that may
    /// be the other side's, and would come back as an echo.
    pub fn start_audio(
        sink: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let display = shareable_displays()?
            .into_iter()
            .next()
            .ok_or("no display")?;
        // SAFETY: plain setters on a fresh object.
        let config = unsafe {
            let config = SCStreamConfiguration::new();
            config.setCapturesAudio(true);
            config.setExcludesCurrentProcessAudio(true);
            config.setSampleRate(48_000);
            config.setChannelCount(2);
            // A stream always has a picture; keep the unused one negligible.
            config.setWidth(2);
            config.setHeight(2);
            config.setMinimumFrameInterval(CMTime::new(1, 1));
            config
        };
        Self::run(&display, &config, SCStreamOutputType::Audio, sink)
    }

    fn run(
        display: &SCDisplay,
        config: &SCStreamConfiguration,
        kind: SCStreamOutputType,
        sink: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let receiver = Receiver::new(Box::new(sink));
        let queue = DispatchQueue::new("com.gwshell.remote.capture", DispatchQueueAttr::SERIAL);
        // SAFETY: objects are fully initialised and outlive the calls; the
        // receiver and queue are kept alive by `Capture`.
        let (stream, filter) = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                display,
                &NSArray::new(),
            );
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                config,
                Some(ProtocolObject::from_ref(&*receiver)),
            );
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*receiver),
                    kind,
                    Some(&queue),
                )
                .map_err(|e| e.localizedDescription().to_string())?;
            (stream, filter)
        };

        let (tx, rx) = mpsc::channel();
        let started = RcBlock::new(move |error: *mut NSError| {
            let _ = tx.send(error_text(error));
        });
        // SAFETY: the block is copied by the callee.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        match rx.recv_timeout(REPLY_TIMEOUT) {
            Ok(None) => Ok(Self {
                stream,
                filter,
                _receiver: receiver,
                _queue: queue,
            }),
            Ok(Some(error)) => Err(error),
            Err(_) => Err("starting the capture timed out".into()),
        }
    }
}

/// One-off pictures of what a capture shows, for the colour of a screen that
/// holds still: the stream's pictures are 4:2:0 in graphics memory, and a
/// screenshot with the same filter is the same pixels in BGRA.
pub struct Shooter {
    filter: Retained<SCContentFilter>,
    width: u32,
    height: u32,
}

// SAFETY: a content filter is an immutable description, and screenshots may
// be taken from any thread.
unsafe impl Send for Shooter {}
unsafe impl Sync for Shooter {}

impl Capture {
    /// For the pictures of a stream of this size. None on systems that have
    /// no screenshots in ScreenCaptureKit (before macOS 14).
    pub fn shooter(&self, width: u32, height: u32) -> Option<Shooter> {
        screenshots().then(|| Shooter {
            filter: self.filter.clone(),
            width,
            height,
        })
    }
}

impl Shooter {
    /// The screen as the stream sees it, in the colours of the display and
    /// without the pointer, as the stream is. Never asks for permission: the
    /// stream that exists has it already, and it is checked again here.
    pub fn take(&self) -> Option<Picture> {
        if !permitted() {
            return None;
        }
        struct Reply(Option<CFRetained<CGImage>>);
        // SAFETY: a CGImage is immutable.
        unsafe impl Send for Reply {}

        // SAFETY: plain setters on a fresh object.
        let config = unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(self.width as usize);
            config.setHeight(self.height as usize);
            config.setShowsCursor(false);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config
        };
        let (tx, rx) = mpsc::channel();
        let handler = RcBlock::new(move |image: *mut CGImage, _error: *mut NSError| {
            // SAFETY: null or alive for the callback's duration; retained here.
            let image = std::ptr::NonNull::new(image).map(|p| unsafe { CFRetained::retain(p) });
            let _ = tx.send(Reply(image));
        });
        // SAFETY: the block is copied by the callee; the objects outlive it.
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                &self.filter,
                &config,
                Some(&handler),
            );
        }
        let image = rx.recv_timeout(REPLY_TIMEOUT).ok()?.0?;
        bgra(&image, self.width as usize, self.height as usize)
    }
}

/// The pixels of `image` as BGRA, without a change of colour space. None if it
/// is not of the size asked for.
fn bgra(image: &CGImage, width: usize, height: usize) -> Option<Picture> {
    if CGImage::width(Some(image)) != width || CGImage::height(Some(image)) != height {
        return None;
    }
    // Its own space, so that drawing converts nothing.
    let space = CGImage::color_space(Some(image))?;
    let mut pixels = vec![0u8; width * height * 4];
    let info = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: the buffer holds `height` rows of `width * 4` bytes and outlives
    // the context, which is dropped before the pixels are used.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            info,
        )
    }?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&context), rect, Some(image));
    drop(context);
    Some(Picture {
        pixels,
        width,
        height,
        stride: width * 4,
    })
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: stopping a stopped stream only reports an error, ignored here.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_sound_is_interleaved_and_clamped() {
        assert_eq!(
            interleave(&[0.0, 1.0, -2.0, 0.5]),
            [0, -32767, 32767, 16383]
        );
    }

    #[test]
    fn missing_permission_is_an_error_not_a_prompt() {
        if !permitted() {
            assert!(displays().unwrap_err().contains("permission"));
        }
    }

    /// Run by hand from a terminal that has screen recording permission.
    #[test]
    #[ignore = "needs screen recording permission"]
    fn captures_the_main_display() {
        let display = displays().unwrap().into_iter().find(|d| d.primary).unwrap();
        let (tx, rx) = mpsc::channel();
        let _capture = Capture::start(display.id, display.width, display.height, 60, move |e| {
            let _ = tx.send(matches!(e, CaptureEvent::Frame(_)));
        })
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }
}
