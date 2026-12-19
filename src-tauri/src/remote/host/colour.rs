//! Full-resolution colour for the software path. A 4:2:0 picture has a quarter
//! of the colour of the screen, which blurs small coloured text. Hardware
//! encoders and decoders mostly cannot do 4:4:4, so the colour travels as a
//! second, ordinary 4:2:0 picture whose luma holds U on top of V, each at the
//! full size of the screen. The viewer takes luma from the main picture and
//! chroma from this one.

use super::software::{share_out, threads, Picture, Yuv};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig as H264Config, FrameRate, IntraFramePeriod, QpRange,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::OpenH264API;
use std::time::Duration;

/// How long the screen has to hold still before its colour is sent: motion
/// stays 4:2:0 and never waits for this.
pub const STILL: Duration = Duration::from_millis(250);
/// Until the next try after the network had no room for it.
pub const RETRY: Duration = Duration::from_millis(600);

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
    /// Fill the luma of a picture of twice the height of `picture`, and
    /// neutral chroma, from its pixels. Both must have the same size.
    pub(super) fn load_colour(&mut self, picture: &Picture) {
        let (width, height) = (picture.width, picture.height);
        let rows = (height * 2).div_ceil(threads()).max(1);
        let [luma, ..] = &mut self.planes;
        std::thread::scope(|scope| {
            for (index, band) in luma.chunks_mut(rows * width).enumerate() {
                scope.spawn(move || {
                    for (n, out) in band.chunks_exact_mut(width).enumerate() {
                        // U above V.
                        let row = index * rows + n;
                        let (plane, y) = (row / height, row % height);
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
}

impl ColourEncoder {
    pub fn new(width: usize, height: usize, fps: u32) -> Result<Self, String> {
        // Twice as high as the screen.
        let high = height * 2;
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
        Ok(Self { encoder, yuv })
    }

    pub fn encode(&mut self, picture: &Picture) -> Result<Vec<u8>, String> {
        self.yuv.load_colour(picture);
        self.encoder.force_intra_frame();
        let stream = self.encoder.encode(&self.yuv).map_err(|e| e.to_string())?;
        Ok(stream.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{software, EncoderConfig};
    use super::*;
    use crate::remote::protocol::Codec;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;
    use std::time::Instant;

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

        let mut colour = ColourEncoder::new(width, height, 30).unwrap();
        let colour_data = colour.encode(&picture).unwrap();
        let (tinted, cw, ch) = decode(&colour_data);
        assert_eq!((cw, ch), (width, height * 2));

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
    fn squeezed_chroma_stays_inside_the_range_of_luma() {
        assert_eq!(squeeze(16), 16);
        assert_eq!(squeeze(240), 235);
        assert_eq!(squeeze(128), 126);
    }

    /// Run it optimised: debug builds are many times slower.
    #[test]
    #[ignore = "measures this computer"]
    fn how_big_and_slow_a_full_hd_colour_picture_is() {
        let (width, height) = (1920, 1080);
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
            size += colour.encode(&picture).unwrap().len();
            time += start.elapsed();
        }
        println!(
            "colour picture {} KiB, {:?} to make",
            size / RUNS as usize / 1024,
            time / RUNS
        );
    }
}
