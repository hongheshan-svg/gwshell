//! Full-resolution colour for the software path. A 4:2:0 picture has a quarter
//! of the colour of the screen, which blurs small coloured text. Hardware
//! encoders and decoders mostly cannot do 4:4:4, so the colour travels as a
//! second, ordinary 4:2:0 picture whose luma holds U on top of V, each at the
//! full size of the screen. The viewer takes luma from the main picture and
//! chroma from this one. Where that is too high for a decoder (4K), U and V
//! are two pictures of the size of the screen instead.

use super::software::{share_out, threads, Picture, Yuv};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig as H264Config, FrameRate, IntraFramePeriod, QpRange,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::OpenH264API;

/// The most pixels an H.264 picture may have here: 4K, at level 5.1.
const MAX_PIXELS: u64 = 3840 * 2160;
/// The longest side some H.264 decoders take.
const MAX_EDGE: u64 = 4096;
/// What a colour picture takes, in tenths of a bit per pixel of the screen.
/// A desktop of text and flat colour took 1.0 (1080p) to 1.07 (4K, 1 MB)
/// measured, see the test at the end; photos take more, but are not still for
/// long.
const TENTH_BITS_PER_PIXEL: u64 = 11;
/// A colour picture is not worth sending if the bitrate cap needs longer than
/// this for it: the viewer would look at the plain picture meanwhile, and a
/// colour that comes late is of a picture that was changed long ago.
const MAX_WAIT_MS: u64 = 1500;

/// Whether U and V need a picture each: one of twice the height would be
/// larger than a decoder takes.
pub fn halved(width: usize, height: usize) -> bool {
    width as u64 * height as u64 * 2 > MAX_PIXELS
}

/// Whether a screen of this size can have colour pictures: in one picture of
/// twice the height, or, if the viewer takes halves, in two.
pub fn fits(width: usize, height: usize, halves: bool) -> bool {
    let (w, h) = (width as u64, height as u64);
    if !halved(width, height) {
        return true;
    }
    halves && w * h <= MAX_PIXELS && w.max(h) <= MAX_EDGE
}

/// Whether the bitrate cap carries a colour picture in time. It costs about
/// `TENTH_BITS_PER_PIXEL`, which is 1 MB for 4K, and a line that needs more than
/// `MAX_WAIT_MS` for it is better left to the main picture.
pub fn affordable(width: usize, height: usize, kbps: u32) -> bool {
    let bits = width as u64 * height as u64 * TENTH_BITS_PER_PIXEL / 10;
    bits <= u64::from(kbps) * MAX_WAIT_MS
}

/// A chroma value (16 to 240) as the luma of the colour picture. Luma of
/// limited range ends at 235, and what lies above would be cut off.
pub(super) fn squeeze(chroma: i32) -> u8 {
    (16 + ((chroma - 16) * 219 + 112) / 224) as u8
}

/// BT.709 limited range: U and V of one pixel, squeezed.
fn colours([b, g, r]: [i32; 3]) -> [u8; 2] {
    let u = ((-26 * r - 86 * g + 112 * b + 32896) >> 8).clamp(16, 240);
    let v = ((112 * r - 102 * g - 10 * b + 32896) >> 8).clamp(16, 240);
    [squeeze(u), squeeze(v)]
}

impl Yuv {
    /// Fill the luma of a picture from the pixels of `picture`, and make the
    /// chroma neutral. With `part` it is just U (0) or V (1), as high as
    /// `picture`; otherwise U above V, twice as high.
    pub(super) fn load_colour(&mut self, picture: &Picture, part: Option<usize>) {
        let (width, height) = (picture.width, picture.height);
        let high = if part.is_some() { height } else { height * 2 };
        let rows = high.div_ceil(threads()).max(1);
        let [luma, ..] = &mut self.planes;
        std::thread::scope(|scope| {
            for (index, band) in luma.chunks_mut(rows * width).enumerate() {
                scope.spawn(move || {
                    for (n, out) in band.chunks_exact_mut(width).enumerate() {
                        let row = index * rows + n;
                        let (plane, y) = match part {
                            Some(plane) => (plane, row),
                            None => (row / height, row % height),
                        };
                        let start = y * picture.stride;
                        let source = picture.pixels[start..start + width * 4].chunks_exact(4);
                        for (out, p) in out.iter_mut().zip(source) {
                            let pixel = [i32::from(p[0]), i32::from(p[1]), i32::from(p[2])];
                            *out = colours(pixel)[plane];
                        }
                    }
                });
            }
        });
    }
}

/// Makes the colour pictures of one size. Each is a keyframe, so the viewer
/// needs nothing before it.
pub struct ColourEncoder {
    encoder: Encoder,
    yuv: Yuv,
    /// U and V in a picture each.
    halves: bool,
}

impl ColourEncoder {
    pub fn new(width: usize, height: usize, fps: u32) -> Result<Self, String> {
        Self::with_halves(width, height, fps, halved(width, height))
    }

    fn with_halves(width: usize, height: usize, fps: u32, halves: bool) -> Result<Self, String> {
        // Twice as high as the screen, unless that is too much.
        let high = if halves { height } else { height * 2 };
        let settings = H264Config::new()
            // The quality asked for here, not a rate: it is one picture of a
            // screen that holds still.
            .bitrate(BitRate::from_bps(80_000_000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Quality)
            .qp(QpRange::new(10, 26))
            .intra_frame_period(IntraFramePeriod::auto())
            .num_threads(threads() as u16)
            .skip_frames(false)
            .vui(VuiConfig::bt709());
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), settings)
            .map_err(|e| e.to_string())?;
        let yuv = Yuv::new(width, high);
        // It is only set up by its first picture, which nobody gets to see.
        encoder.encode(&yuv).map_err(|e| e.to_string())?;
        share_out(&mut encoder);
        Ok(Self {
            encoder,
            yuv,
            halves,
        })
    }

    /// One picture, or U and then V.
    pub fn encode(&mut self, picture: &Picture) -> Result<Vec<Vec<u8>>, String> {
        let parts: &[Option<usize>] = if self.halves {
            &[Some(0), Some(1)]
        } else {
            &[None]
        };
        parts
            .iter()
            .map(|&part| {
                self.yuv.load_colour(picture, part);
                self.encoder.force_intra_frame();
                let stream = self.encoder.encode(&self.yuv).map_err(|e| e.to_string())?;
                Ok(stream.to_vec())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{software, EncoderConfig};
    use super::*;
    use crate::remote::protocol::Codec;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;
    use std::time::{Duration, Instant};

    /// Thin red and blue lines on a contrasting ground, and some text-like
    /// coloured blocks: what 4:2:0 spoils.
    fn lines(width: usize, height: usize) -> Picture {
        let stride = width * 4 + 8;
        let mut pixels = vec![0; stride * height];
        for y in 0..height {
            for x in 0..width {
                let ground = if (x / 40 + y / 40) % 2 == 0 {
                    [60, 180, 60]
                } else {
                    [220, 220, 220]
                };
                let bgr = if x % 7 == 3 {
                    [30, 30, 230]
                } else if y % 9 == 4 {
                    [230, 40, 30]
                } else {
                    ground
                };
                let at = y * stride + x * 4;
                pixels[at..at + 3].copy_from_slice(&bgr);
                pixels[at + 3] = 255;
            }
        }
        Picture {
            pixels,
            width,
            height,
            stride,
        }
    }

    fn plane(source: &impl YUVSource, which: usize) -> (&[u8], usize) {
        let (y, u, v) = (source.y(), source.u(), source.v());
        let (sy, su, sv) = source.strides();
        [(y, sy), (u, su), (v, sv)][which]
    }

    fn decode(data: &[u8]) -> (Vec<u8>, usize, usize) {
        let mut decoder = Decoder::new().unwrap();
        let picture = decoder.decode(data).unwrap().expect("a picture");
        let (width, height) = picture.dimensions();
        let (luma, stride) = plane(&picture, 0);
        let mut out = Vec::new();
        for row in 0..height {
            out.extend_from_slice(&luma[row * stride..row * stride + width]);
        }
        (out, width, height)
    }

    /// The decoded chroma planes of a main picture, as the viewer would have
    /// them: one value per two pixels each way.
    fn decode_main(data: &[u8]) -> (Vec<u8>, [Vec<u8>; 2], usize, usize) {
        let mut decoder = Decoder::new().unwrap();
        let picture = decoder.decode(data).unwrap().expect("a picture");
        let (width, height) = picture.dimensions();
        let mut planes = [Vec::new(), Vec::new(), Vec::new()];
        for (which, out) in planes.iter_mut().enumerate() {
            let (data, stride) = plane(&picture, which);
            let (w, h) = if which == 0 {
                (width, height)
            } else {
                (width / 2, height / 2)
            };
            for row in 0..h {
                out.extend_from_slice(&data[row * stride..row * stride + w]);
            }
        }
        let [y, u, v] = planes;
        (y, [u, v], width, height)
    }

    /// BT.709 limited range to RGB, as a viewer does.
    fn rgb(y: f32, u: f32, v: f32) -> [f32; 3] {
        let (y, u, v) = ((y - 16.0) / 219.0, (u - 128.0) / 224.0, (v - 128.0) / 224.0);
        [
            (y + 1.5748 * v) * 255.0,
            (y - 0.1873 * u - 0.4681 * v) * 255.0,
            (y + 1.8556 * u) * 255.0,
        ]
        .map(|c| c.clamp(0.0, 255.0))
    }

    #[test]
    fn colour_pictures_bring_back_what_chroma_subsampling_loses() {
        improvement(false);
    }

    #[test]
    fn two_halves_bring_it_back_as_well() {
        improvement(true);
    }

    fn improvement(halves: bool) {
        let (width, height) = (320, 180);
        let picture = lines(width, height);
        // The main picture, as always.
        let mut main = Yuv::new(width, height);
        main.load(&picture);
        let mut encoder = software::encoder(EncoderConfig {
            codec: Codec::H264,
            width: width as u32,
            height: height as u32,
            fps: 30,
            bitrate_kbps: 20_000,
            colour: false,
        })
        .unwrap();
        encoder.force_intra_frame();
        let main_data = encoder.encode(&main).unwrap().to_vec();
        let (luma, [u, v], ..) = decode_main(&main_data);

        let mut colour = ColourEncoder::with_halves(width, height, 30, halves).unwrap();
        let made = colour.encode(&picture).unwrap();
        assert_eq!(made.len(), if halves { 2 } else { 1 });
        // As one list of rows, U above V, either way.
        let mut tinted = Vec::new();
        for data in &made {
            let (luma, cw, ch) = decode(data);
            assert_eq!((cw, ch), (width, if halves { height } else { height * 2 }));
            tinted.extend(luma);
        }

        let (mut plain, mut full, mut count) = (0.0f64, 0.0f64, 0.0f64);
        for y in 0..height {
            for x in 0..width {
                let at = y * width + x;
                let small = (y / 2) * (width / 2) + x / 2;
                let want = &picture.pixels[y * picture.stride + x * 4..][..3];
                let want = [want[2], want[1], want[0]].map(f32::from);
                let old = rgb(
                    f32::from(luma[at]),
                    f32::from(u[small]),
                    f32::from(v[small]),
                );
                // The squeeze undone, as the viewer does.
                let unsqueeze = |c: u8| (f32::from(c) - 16.0) * 224.0 / 219.0 + 16.0;
                let new = rgb(
                    f32::from(luma[at]),
                    unsqueeze(tinted[at]),
                    unsqueeze(tinted[(height + y) * width + x]),
                );
                for c in 0..3 {
                    plain += f64::from((old[c] - want[c]).abs());
                    full += f64::from((new[c] - want[c]).abs());
                }
                count += 3.0;
            }
        }
        let (plain, full) = (plain / count, full / count);
        println!("mean error: 4:2:0 {plain:.2}, with colour {full:.2}");
        assert!(plain > 6.0, "the picture should be hard for 4:2:0: {plain}");
        assert!(full < plain / 3.0, "{full} against {plain}");
    }

    #[test]
    fn halves_are_the_two_parts_of_the_one_picture() {
        let (width, height) = (96, 40);
        let picture = lines(width, height);
        let mut whole = Yuv::new(width, height * 2);
        whole.load_colour(&picture, None);
        let mut half = Yuv::new(width, height);
        let (mut u, mut v) = (Vec::new(), Vec::new());
        half.load_colour(&picture, Some(0));
        u.extend_from_slice(&half.planes[0]);
        half.load_colour(&picture, Some(1));
        v.extend_from_slice(&half.planes[0]);
        let (top, bottom) = whole.planes[0].split_at(width * height);
        assert_eq!((top, bottom), (&u[..], &v[..]));
        assert!(u != v, "the test picture has two different chromas");
    }

    #[test]
    fn what_fits_in_which_form() {
        // Up to 2560x1440 (and a bit more) in one picture of twice the height.
        assert!(!halved(1920, 1080) && !halved(2560, 1440));
        assert!(fits(2560, 1440, false));
        // 4K and Retina only in halves, if the viewer takes them.
        for (w, h) in [(3840, 2160), (2880, 1800), (3456, 2234), (2160, 3840)] {
            assert!(halved(w, h));
            assert!(fits(w, h, true), "{w}x{h}");
            assert!(!fits(w, h, false), "{w}x{h}");
        }
        // Nothing above 4K, in pixels or in the long side.
        assert!(!fits(5120, 2880, true) && !fits(3840, 2400, true));
        assert!(!fits(4320, 1800, true));
    }

    #[test]
    fn colour_waits_for_a_line_that_carries_it_soon_enough() {
        // 1 MB at 4K: 1.5 s at 6 Mbit/s.
        assert!(affordable(3840, 2160, 7_000));
        assert!(!affordable(3840, 2160, 5_500));
        assert!(affordable(1920, 1080, 1_600));
        assert!(!affordable(1920, 1080, 1_400));
        assert!(!affordable(1920, 1080, 0));
    }

    #[test]
    fn squeezed_chroma_stays_inside_the_range_of_luma() {
        assert_eq!(squeeze(16), 16);
        assert_eq!(squeeze(240), 235);
        assert_eq!(squeeze(128), 126);
    }

    /// Run it optimised: debug builds are many times slower.
    #[test]
    #[ignore = "measures this computer"]
    fn how_big_and_slow_colour_pictures_are() {
        measure(1920, 1080);
        measure(3840, 2160);
    }

    fn measure(width: usize, height: usize) {
        let mut picture = lines(width, height);
        // Something like a desktop: light ground, dark text, a few colours.
        for y in 0..height {
            for x in 0..width {
                let at = y * picture.stride + x * 4;
                let text = (x % 9 < 6) && (y % 18 < 11) && ((x / 9 * 7 + y / 18 * 13) % 5 < 3);
                let bgr: [u8; 3] = if y < 40 {
                    [120, 80, 40]
                } else if x < 240 {
                    [235, 230, 225]
                } else if text {
                    match (x / 9 + y / 18) % 4 {
                        0 => [40, 40, 40],
                        1 => [30, 30, 200],
                        2 => [160, 90, 20],
                        _ => [40, 130, 40],
                    }
                } else {
                    [250, 250, 250]
                };
                picture.pixels[at..at + 3].copy_from_slice(&bgr);
            }
        }
        let mut colour = ColourEncoder::new(width, height, 60).unwrap();
        let (mut size, mut time) = (0, Duration::ZERO);
        const RUNS: u32 = 10;
        for _ in 0..RUNS {
            let start = Instant::now();
            size += colour
                .encode(&picture)
                .unwrap()
                .iter()
                .map(Vec::len)
                .sum::<usize>();
            time += start.elapsed();
        }
        println!(
            "colour picture of {width}x{height}: {} KiB, {:?} to make",
            size / RUNS as usize / 1024,
            time / RUNS
        );
    }
}
