//! Capture loop with software H.264, for systems without a hardware path yet.

use super::colour::{self, ColourEncoder};
use super::{EncodedFrame, EncoderConfig, Gate, VideoEvent, VideoSink, VideoStream};
use crate::remote::protocol::Codec;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig as H264Config, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::YUVSource;
use openh264::OpenH264API;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A BGRA picture in system memory.
#[derive(Default)]
pub struct Picture {
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

pub trait Grabber {
    /// Refresh `picture`; false when the screen has not changed. Waits for a
    /// change, but no longer than `wait`.
    fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String>;
}

/// How many threads to share the work of a frame between.
pub(super) fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 4))
}

/// Source position of a target line or column in 1/256 pixels.
fn step(from: usize, to: usize, at: usize) -> usize {
    let centre = (2 * at + 1) * from * 128 / to;
    centre.saturating_sub(128).min((from - 1) * 256)
}

pub(super) struct Yuv {
    pub(super) planes: [Vec<u8>; 3],
    width: usize,
    height: usize,
}

impl YUVSource for Yuv {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.planes[0]
    }
    fn u(&self) -> &[u8] {
        &self.planes[1]
    }
    fn v(&self) -> &[u8] {
        &self.planes[2]
    }
}

impl Yuv {
    pub(super) fn new(width: usize, height: usize) -> Self {
        let chroma = width / 2 * (height / 2);
        Self {
            planes: [
                vec![16; width * height],
                vec![128; chroma],
                vec![128; chroma],
            ],
            width,
            height,
        }
    }

    /// Scale and convert to BT.709 limited range.
    pub(super) fn load(&mut self, picture: &Picture) {
        if picture.width == 0 || picture.height == 0 {
            return;
        }
        let (width, height) = (self.width, self.height);
        let columns: Vec<usize> = (0..width).map(|x| step(picture.width, width, x)).collect();
        // Bands of whole pairs of lines, as two of them share their colours.
        let pairs = (height / 2).div_ceil(threads()).max(1);
        let [luma, blue, red] = &mut self.planes;
        let bands = luma
            .chunks_mut(pairs * 2 * width)
            .zip(blue.chunks_mut(pairs * (width / 2)))
            .zip(red.chunks_mut(pairs * (width / 2)));
        std::thread::scope(|scope| {
            for (index, ((luma, blue), red)) in bands.enumerate() {
                let columns = &columns;
                let first = index * pairs * 2;
                scope.spawn(move || convert(picture, columns, (first, height), [luma, blue, red]));
            }
        });
    }
}

/// Convert the lines from `first` on that fit into `planes`, of `height` in
/// all.
fn convert(
    picture: &Picture,
    columns: &[usize],
    (first, height): (usize, usize),
    [all_luma, blue, red]: [&mut [u8]; 3],
) {
    let width = columns.len();
    let native = picture.width == width && picture.height == height;
    let mut row = vec![[0i32; 3]; width];
    let mut chroma = vec![[0i32; 3]; width / 2];
    for (index, luma) in all_luma.chunks_exact_mut(width).enumerate() {
        let y = first + index;
        if native {
            let start = y * picture.stride;
            let source = picture.pixels[start..start + width * 4].chunks_exact(4);
            for (out, p) in row.iter_mut().zip(source) {
                *out = [i32::from(p[0]), i32::from(p[1]), i32::from(p[2])];
            }
        } else {
            let sy = step(picture.height, height, y);
            let (y0, fy) = (sy / 256, (sy % 256) as i32);
            let y1 = (y0 + 1).min(picture.height - 1);
            let (top, bottom) = (y0 * picture.stride, y1 * picture.stride);
            for (out, &sx) in row.iter_mut().zip(columns) {
                let (x0, fx) = (sx / 256, (sx % 256) as i32);
                let x1 = (x0 + 1).min(picture.width - 1);
                for (c, value) in out.iter_mut().enumerate() {
                    let at = |line: usize, x: usize| i32::from(picture.pixels[line + x * 4 + c]);
                    let upper = at(top, x0) * (256 - fx) + at(top, x1) * fx;
                    let lower = at(bottom, x0) * (256 - fx) + at(bottom, x1) * fx;
                    *value = (upper * (256 - fy) + lower * fy + 32768) >> 16;
                }
            }
        }
        for (out, [b, g, r]) in luma.iter_mut().zip(&row) {
            *out = ((47 * r + 157 * g + 16 * b + 4224) >> 8) as u8;
        }
        if y % 2 == 0 {
            chroma.fill([0; 3]);
        }
        for (sum, pair) in chroma.iter_mut().zip(row.chunks_exact(2)) {
            for c in 0..3 {
                sum[c] += pair[0][c] + pair[1][c];
            }
        }
        if y % 2 == 1 {
            let line = index / 2 * (width / 2);
            for (x, [b, g, r]) in chroma.iter().enumerate() {
                blue[line + x] = ((-26 * r - 86 * g + 112 * b + 131_584) >> 10) as u8;
                red[line + x] = ((112 * r - 102 * g - 10 * b + 131_584) >> 10) as u8;
            }
        }
    }
}

/// What the session asks of a running capture thread.
#[derive(Default)]
pub struct Controls {
    stop: AtomicBool,
    keyframe: AtomicBool,
    bitrate_kbps: AtomicU32,
}

impl Controls {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    pub fn keyframe_due(&self) -> bool {
        self.keyframe.load(Ordering::Acquire)
    }
    pub fn set_keyframe_due(&self, due: bool) {
        self.keyframe.store(due, Ordering::Release);
    }
    /// A bitrate that has not been applied yet.
    pub fn take_bitrate(&self) -> Option<u32> {
        match self.bitrate_kbps.swap(0, Ordering::AcqRel) {
            0 => None,
            kbps => Some(kbps),
        }
    }
}

pub struct CaptureThread {
    controls: Arc<Controls>,
    thread: Option<JoinHandle<()>>,
}

impl VideoStream for CaptureThread {
    fn request_keyframe(&mut self) {
        self.controls.set_keyframe_due(true);
    }
    fn set_bitrate(&mut self, kbps: u32) {
        self.controls.bitrate_kbps.store(kbps, Ordering::Release);
    }
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        self.controls.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Software capture. `open` runs on the capture thread, as grabbers may be
/// tied to it.
#[cfg(any(test, target_os = "linux"))]
pub fn start<G: Grabber>(
    open: impl FnOnce() -> Result<G, String> + Send + 'static,
    config: EncoderConfig,
    gate: Gate,
    sink: VideoSink,
) -> Result<CaptureThread, String> {
    let events = sink.clone();
    spawn(sink, move |controls| {
        run(open()?, config, controls, &gate, &events)
    })
}

/// Run `body` on a thread of its own; its error ends the stream.
pub fn spawn(
    sink: VideoSink,
    body: impl FnOnce(&Controls) -> Result<(), String> + Send + 'static,
) -> Result<CaptureThread, String> {
    let controls = Arc::new(Controls {
        keyframe: AtomicBool::new(true),
        ..Default::default()
    });
    let shared = controls.clone();
    let thread = std::thread::Builder::new()
        .name("remote-capture".into())
        .spawn(move || {
            if let Err(error) = body(&shared) {
                sink(VideoEvent::Stopped(error));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(CaptureThread {
        controls,
        thread: Some(thread),
    })
}

fn set_bitrate(encoder: &mut Encoder, kbps: u32) {
    let mut info = openh264_sys2::SBitrateInfo {
        iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
        iBitrate: (kbps * 1000) as i32,
    };
    // SAFETY: this option takes a pointer to SBitrateInfo, which outlives the
    // call. A refusal leaves the previous bitrate in place.
    unsafe {
        encoder.raw_api().set_option(
            openh264_sys2::ENCODER_OPTION_BITRATE,
            std::ptr::from_mut(&mut info).cast(),
        );
    }
}

pub(super) fn encoder(config: EncoderConfig) -> Result<Encoder, String> {
    let settings = H264Config::new()
        .bitrate(BitRate::from_bps(config.bitrate_kbps * 1000))
        .max_frame_rate(FrameRate::from_hz(config.fps as f32))
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .intra_frame_period(IntraFramePeriod::auto())
        .num_threads(threads() as u16)
        // The gate decides what to skip; the encoder must not.
        .skip_frames(false)
        .vui(VuiConfig::bt709());
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), settings)
        .map_err(|e| e.to_string())?;
    // It is only set up by its first picture, which nobody gets to see.
    encoder
        .encode(&Yuv::new(config.width as usize, config.height as usize))
        .map_err(|e| e.to_string())?;
    share_out(&mut encoder);
    Ok(encoder)
}

/// Cut pictures into slices, as a thread can only work on one of its own. The
/// wrapper has no setting for it.
pub(super) fn share_out(encoder: &mut Encoder) {
    let mut params = openh264_sys2::SEncParamExt::default();
    let option = openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT;
    // SAFETY: this option takes a pointer to SEncParamExt, which outlives the
    // calls. A refusal leaves one slice, which is only slower.
    unsafe {
        let api = encoder.raw_api();
        if api.get_option(option, std::ptr::from_mut(&mut params).cast()) != 0 {
            return;
        }
        params.iMultipleThreadIdc = threads() as u16;
        let slices = &mut params.sSpatialLayers[0].sSliceArgument;
        slices.uiSliceMode = openh264_sys2::SM_FIXEDSLCNUM_SLICE;
        slices.uiSliceNum = threads() as u32;
        api.set_option(option, std::ptr::from_mut(&mut params).cast());
    }
}

/// The colour pictures that follow still ones.
#[derive(Default)]
struct Tint {
    encoder: Option<ColourEncoder>,
    /// When the last picture went out, if its colour is still to come.
    since: Option<Instant>,
    /// Not before then: the gate was shut, and asking counts as a miss.
    retry: Option<Instant>,
    failed: bool,
}

impl Tint {
    fn due(&mut self, now: Instant) {
        self.since = Some(now);
    }

    /// The screen held still for long enough. Asked every beat, so cheap.
    fn ready(&self) -> bool {
        let now = Instant::now();
        !self.failed
            && self.since.is_some_and(|at| now - at >= colour::STILL)
            && !self.retry.is_some_and(|at| now < at)
    }

    /// The gate was shut; it is asked rarely, as every miss slows the stream.
    fn shut(&mut self) {
        self.retry = Some(Instant::now() + colour::RETRY);
    }

    fn send(&mut self, picture: &Picture, config: EncoderConfig, start: Instant, sink: &VideoSink) {
        self.since = None;
        // Scaled pictures have no more colour to give.
        let (width, height) = (picture.width, picture.height);
        if (width, height) != (config.width as usize, config.height as usize) || width % 2 != 0 {
            return;
        }
        let made = match &mut self.encoder {
            Some(encoder) => encoder.encode(picture),
            None => ColourEncoder::new(width, height, config.fps)
                .and_then(|encoder| self.encoder.insert(encoder).encode(picture)),
        };
        match made {
            Ok(data) => sink(VideoEvent::Colour(EncodedFrame {
                codec: Codec::H264,
                keyframe: true,
                data,
                capture_us: start.elapsed().as_micros() as u64,
            })),
            Err(error) => {
                eprintln!("[remote] colour picture failed: {error}");
                self.failed = true;
            }
        }
    }
}

/// Until the next look at a gate that was shut.
pub const RETRY: Duration = Duration::from_millis(2);

pub fn run<G: Grabber>(
    mut grabber: G,
    config: EncoderConfig,
    controls: &Controls,
    gate: &Gate,
    sink: &VideoSink,
) -> Result<(), String> {
    let mut encoder = encoder(config)?;
    let mut picture = Picture::default();
    let mut yuv = Yuv::new(config.width as usize, config.height as usize);
    let interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));
    let started = Instant::now();
    let mut next = started;
    // A change seen while the gate was shut still has to be shown later.
    let mut pending = false;
    // Whether the last picture sent still lacks its full colour.
    let mut tint = Tint::default();
    while !controls.stopped() {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        let begun = Instant::now();
        // What is due already must not wait for yet another change.
        let wait = if pending || controls.keyframe_due() {
            Duration::ZERO
        } else {
            interval
        };
        pending |= grabber.grab(&mut picture, wait)?;
        let keyframe = controls.keyframe_due();
        if picture.pixels.is_empty() || !(pending || keyframe) {
            if config.colour && tint.ready() {
                if gate() {
                    tint.send(&picture, config, started, sink);
                } else {
                    tint.shut();
                }
            }
            next = begun + interval;
            continue;
        }
        if !gate() {
            next = Instant::now() + RETRY;
            continue;
        }
        // Keep the beat after a slightly late frame, but never catch up.
        next = (next + interval).max(Instant::now());
        if let Some(bitrate) = controls.take_bitrate() {
            set_bitrate(&mut encoder, bitrate);
        }
        if keyframe {
            controls.set_keyframe_due(false);
            encoder.force_intra_frame();
        }
        if pending {
            yuv.load(&picture);
        }
        pending = false;
        let capture_us = started.elapsed().as_micros() as u64;
        let stream = encoder.encode(&yuv).map_err(|e| e.to_string())?;
        let data = stream.to_vec();
        if !data.is_empty() {
            tint.due(Instant::now());
            sink(VideoEvent::Frame(EncodedFrame {
                codec: Codec::H264,
                keyframe: matches!(stream.frame_type(), FrameType::IDR),
                data,
                capture_us,
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn solid(width: usize, height: usize, bgr: [u8; 3]) -> Picture {
        let stride = width * 4 + 32;
        let mut pixels = vec![0; stride * height];
        for line in pixels.chunks_exact_mut(stride) {
            for p in line[..width * 4].chunks_exact_mut(4) {
                p[..3].copy_from_slice(&bgr);
            }
        }
        Picture {
            pixels,
            width,
            height,
            stride,
        }
    }

    #[test]
    fn colours_convert_to_bt709_at_any_scale() {
        let near = |got: u8, want: u8| assert!(got.abs_diff(want) <= 2, "{got} vs {want}");
        for (bgr, [y, u, v]) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([0, 0, 255], [63, 102, 240]),
            ([255, 0, 0], [32, 240, 118]),
        ] {
            for size in [(64, 48), (32, 24), (100, 70)] {
                let mut yuv = Yuv::new(size.0, size.1);
                yuv.load(&solid(64, 48, bgr));
                for (plane, want) in yuv.planes.iter().zip([y, u, v]) {
                    near(plane[0], want);
                    near(*plane.last().unwrap(), want);
                }
            }
        }
    }

    /// Changes every third grab, like a mostly still screen.
    struct Fake(u32);
    impl Grabber for Fake {
        fn grab(&mut self, picture: &mut Picture, _wait: Duration) -> Result<bool, String> {
            self.0 += 1;
            if self.0 % 3 != 1 {
                return Ok(false);
            }
            *picture = solid(640, 360, [self.0 as u8, 80, 160]);
            Ok(true)
        }
    }

    #[test]
    fn the_pipeline_delivers_frames_and_keyframes_on_request() {
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 180,
            fps: 120,
            bitrate_kbps: 2000,
            colour: false,
        };
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let mut video = start(|| Ok(Fake(0)), config, Arc::new(|| true), sink).unwrap();
        let next = || match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            VideoEvent::Frame(frame) => frame,
            VideoEvent::Stopped(error) => panic!("{error}"),
            VideoEvent::Colour(_) | VideoEvent::Size(..) | VideoEvent::Behind => unreachable!(),
        };
        let first = next();
        assert!(first.keyframe);
        assert!(first.data.starts_with(&[0, 0, 0, 1, 0x67]), "SPS first");
        assert!(!next().keyframe);
        video.set_bitrate(500);
        video.request_keyframe();
        assert!((0..10).any(|_| next().keyframe));
    }

    #[test]
    fn a_picture_held_back_goes_out_as_soon_as_it_may() {
        struct Once(bool);
        impl Grabber for Once {
            fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
                if std::mem::replace(&mut self.0, false) {
                    *picture = solid(320, 180, [10, 80, 160]);
                    return Ok(true);
                }
                std::thread::sleep(wait);
                Ok(false)
            }
        }
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 180,
            // A beat of a second, which would show if it were waited for.
            fps: 1,
            bitrate_kbps: 2000,
            colour: false,
        };
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let (open, asked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (gate_open, gate_asked) = (open.clone(), asked.clone());
        let gate = Arc::new(move || {
            gate_asked.store(true, Ordering::Release);
            gate_open.load(Ordering::Acquire)
        });
        let _video = start(|| Ok(Once(true)), config, gate, sink).unwrap();
        while !asked.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        open.store(true, Ordering::Release);
        let event = rx.recv_timeout(Duration::from_millis(500));
        assert!(matches!(event, Ok(VideoEvent::Frame(_))));
    }

    #[test]
    fn a_still_screen_gets_its_colour_once() {
        /// Changes for the first half second only.
        struct Stops(Instant);
        impl Grabber for Stops {
            fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
                if self.0.elapsed() < Duration::from_millis(500) {
                    *picture = solid(320, 180, [self.0.elapsed().as_millis() as u8, 80, 160]);
                    std::thread::sleep(Duration::from_millis(5));
                    return Ok(true);
                }
                std::thread::sleep(wait);
                Ok(false)
            }
        }
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 180,
            fps: 60,
            bitrate_kbps: 2000,
            colour: true,
        };
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let _video = start(
            || Ok(Stops(Instant::now())),
            config,
            Arc::new(|| true),
            sink,
        )
        .unwrap();
        // Nothing but pictures while it moves; then one colour, a while after
        // the last picture.
        let (mut last, mut tinted) = (Instant::now(), None);
        while tinted.is_none() {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                VideoEvent::Frame(_) => last = Instant::now(),
                VideoEvent::Colour(frame) => tinted = Some((frame, last.elapsed())),
                _ => unreachable!(),
            }
        }
        let (frame, waited) = tinted.unwrap();
        assert!(frame.keyframe && frame.data.starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(
            waited >= colour::STILL - Duration::from_millis(30),
            "{waited:?}"
        );
        // Once per still screen.
        let more = rx.recv_timeout(Duration::from_millis(800));
        assert!(
            more.is_err(),
            "another picture of a screen that holds still"
        );
    }

    #[test]
    fn threads_share_a_picture_and_large_screens_are_shrunk() {
        let config = |codec, width, height| EncoderConfig {
            codec,
            width,
            height,
            fps: 60,
            bitrate_kbps: 2000,
            colour: false,
        };
        for (codec, from, to) in [
            (Codec::H264, (5120, 2880), (3840, 2160)),
            (Codec::H264, (5120, 1440), (3840, 1080)),
            (Codec::H264, (1440, 5120), (1080, 3840)),
            (Codec::H264, (2560, 1440), (2560, 1440)),
            (Codec::Hevc, (5120, 2880), (5120, 2880)),
        ] {
            let fits = config(codec, from.0, from.1).within_limits();
            assert_eq!((fits.width, fits.height), to);
        }
        let mut encoder = encoder(config(Codec::H264, 640, 360)).unwrap();
        encoder.force_intra_frame();
        let mut yuv = Yuv::new(640, 360);
        yuv.load(&solid(640, 360, [200, 80, 160]));
        let data = encoder.encode(&yuv).unwrap().to_vec();
        let slices = data.windows(4).filter(|w| w == &[0, 0, 1, 0x65]).count();
        assert_eq!(slices, threads());
    }

    /// Run it optimised: debug builds are many times slower.
    #[test]
    #[ignore = "measures this computer"]
    fn how_long_a_full_hd_frame_takes() {
        const FRAMES: u32 = 60;
        let (width, height) = (1920, 1080);
        let mut encoder = encoder(EncoderConfig {
            codec: Codec::H264,
            width: width as u32,
            height: height as u32,
            fps: 60,
            bitrate_kbps: 20_000,
            colour: false,
        })
        .unwrap();
        let mut picture = solid(width, height, [200, 80, 160]);
        let mut yuv = Yuv::new(width, height);
        let (mut converting, mut encoding) = (Duration::ZERO, Duration::ZERO);
        for n in 0..FRAMES as usize {
            for (i, p) in picture.pixels.chunks_exact_mut(4).enumerate() {
                // Moving stripes with some noise in them.
                p[n % 3] = ((i / 7 + n * 5) ^ ((i * i) >> 9)) as u8;
            }
            let start = Instant::now();
            yuv.load(&picture);
            converting += start.elapsed();
            let start = Instant::now();
            assert!(!encoder.encode(&yuv).unwrap().to_vec().is_empty());
            encoding += start.elapsed();
        }
        println!("converting {:?}", converting / FRAMES);
        println!("encoding {:?}", encoding / FRAMES);
    }

    #[test]
    fn a_grabber_that_fails_reports_why() {
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 180,
            fps: 60,
            bitrate_kbps: 2000,
            colour: false,
        };
        let sink: VideoSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let open = || Err::<Fake, _>("no screen".to_string());
        let _video = start(open, config, Arc::new(|| true), sink).unwrap();
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, VideoEvent::Stopped(e) if e == "no screen"));
    }
}
