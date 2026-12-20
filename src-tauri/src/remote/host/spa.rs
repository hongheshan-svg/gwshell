//! The parts of PipeWire's format that capture needs, with no library in sight:
//! building and reading parameter pods, turning a frame's bytes into a
//! `Picture` and reading the pointer's picture.
//!
//! Layouts are those of libspa 0.3 (`spa/pod`, `spa/buffer/meta.h`).

// Only Linux uses most of this outside the tests.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::software::Picture;
use crate::remote::protocol::Cursor;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;

const TYPE_ID: u32 = 3;
const TYPE_INT: u32 = 4;
const TYPE_RECTANGLE: u32 = 10;
const TYPE_FRACTION: u32 = 11;
const TYPE_CHOICE: u32 = 19;
const TYPE_OBJECT: u32 = 15;

const OBJECT_FORMAT: u32 = 0x40003;
const OBJECT_BUFFERS: u32 = 0x40004;
const OBJECT_META: u32 = 0x40005;

pub const PARAM_ENUM_FORMAT: u32 = 3;
pub const PARAM_FORMAT: u32 = 4;
pub const PARAM_BUFFERS: u32 = 5;
pub const PARAM_META: u32 = 6;

const FORMAT_MEDIA_TYPE: u32 = 1;
const FORMAT_MEDIA_SUBTYPE: u32 = 2;
const FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const FORMAT_VIDEO_SIZE: u32 = 0x20003;
const FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;

const MEDIA_VIDEO: u32 = 2;
const SUBTYPE_RAW: u32 = 1;

const BUFFERS_BUFFERS: u32 = 1;
const BUFFERS_BLOCKS: u32 = 2;
const BUFFERS_DATA_TYPE: u32 = 6;
const META_TYPE: u32 = 1;
const META_SIZE: u32 = 2;

const CHOICE_RANGE: u32 = 1;
const CHOICE_ENUM: u32 = 3;

pub const META_HEADER: u32 = 1;
pub const META_CROP: u32 = 2;
pub const META_CURSOR: u32 = 5;
pub const META_TRANSFORM: u32 = 8;

pub const DATA_MEM_PTR: u32 = 1;
pub const DATA_MEM_FD: u32 = 2;

pub const CHUNK_CORRUPTED: i32 = 1;
pub const CHUNK_EMPTY: i32 = 2;
/// Set in the header meta of a frame that is not whole.
pub const HEADER_CORRUPTED: u32 = 1 << 1;

/// Sizes of `spa_meta_cursor` and `spa_meta_bitmap`.
const CURSOR_HEAD: usize = 28;
const BITMAP_HEAD: usize = 20;

/// A pod is built in bytes; they must reach PipeWire aligned to 8.
fn pod(kind: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + body.len() + 7);
    bytes.extend((body.len() as u32).to_ne_bytes());
    bytes.extend(kind.to_ne_bytes());
    bytes.extend(body);
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn id(value: u32) -> Vec<u8> {
    pod(TYPE_ID, &words(&[value]))
}

fn int(value: u32) -> Vec<u8> {
    pod(TYPE_INT, &words(&[value]))
}

/// `values` are the elements one after the other, `size` bytes each.
fn choice(kind: u32, child: u32, size: u32, values: &[u32]) -> Vec<u8> {
    let mut body = words(&[kind, 0, size, child]);
    body.extend(words(values));
    pod(TYPE_CHOICE, &body)
}

fn object(kind: u32, param: u32, properties: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut body = words(&[kind, param]);
    for (key, value) in properties {
        body.extend(words(&[*key, 0]));
        body.extend(value);
    }
    pod(TYPE_OBJECT, &body)
}

/// Pixel layouts we take, in the order of preference. Values are those of
/// `enum spa_video_format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgbx,
    Bgrx,
    Rgba,
    Bgra,
}

impl PixelFormat {
    pub const ALL: [Self; 4] = [Self::Bgrx, Self::Bgra, Self::Rgbx, Self::Rgba];

    pub fn from_spa(value: u32) -> Option<Self> {
        Some(match value {
            7 => Self::Rgbx,
            8 => Self::Bgrx,
            11 => Self::Rgba,
            12 => Self::Bgra,
            _ => return None,
        })
    }

    pub fn to_spa(self) -> u32 {
        match self {
            Self::Rgbx => 7,
            Self::Bgrx => 8,
            Self::Rgba => 11,
            Self::Bgra => 12,
        }
    }

    /// Whether red comes first in memory, unlike in a `Picture`.
    fn swapped(self) -> bool {
        matches!(self, Self::Rgbx | Self::Rgba)
    }
}

/// What we offer: any of the formats above, at any size and rate.
pub fn format_offer() -> Vec<u8> {
    let formats: Vec<u32> = std::iter::once(PixelFormat::ALL[0])
        .chain(PixelFormat::ALL)
        .map(PixelFormat::to_spa)
        .collect();
    object(
        OBJECT_FORMAT,
        PARAM_ENUM_FORMAT,
        &[
            (FORMAT_MEDIA_TYPE, id(MEDIA_VIDEO)),
            (FORMAT_MEDIA_SUBTYPE, id(SUBTYPE_RAW)),
            (
                FORMAT_VIDEO_FORMAT,
                choice(CHOICE_ENUM, TYPE_ID, 4, &formats),
            ),
            (
                FORMAT_VIDEO_SIZE,
                choice(
                    CHOICE_RANGE,
                    TYPE_RECTANGLE,
                    8,
                    &[1920, 1080, 1, 1, 16384, 16384],
                ),
            ),
            (
                FORMAT_VIDEO_FRAMERATE,
                choice(CHOICE_RANGE, TYPE_FRACTION, 8, &[60, 1, 0, 1, 1000, 1]),
            ),
        ],
    )
}

/// Memory we can read: plain or file-backed, not DMA-BUF.
pub fn buffers_request() -> Vec<u8> {
    object(
        OBJECT_BUFFERS,
        PARAM_BUFFERS,
        &[
            (
                BUFFERS_BUFFERS,
                choice(CHOICE_RANGE, TYPE_INT, 4, &[4, 2, 8]),
            ),
            (BUFFERS_BLOCKS, int(1)),
            (
                BUFFERS_DATA_TYPE,
                int((1 << DATA_MEM_PTR) | (1 << DATA_MEM_FD)),
            ),
        ],
    )
}

/// Room for a pointer picture of up to 256 by 256 pixels.
pub fn cursor_request() -> Vec<u8> {
    let size = |side: u32| (CURSOR_HEAD + BITMAP_HEAD) as u32 + side * side * 4;
    object(
        OBJECT_META,
        PARAM_META,
        &[
            (META_TYPE, id(META_CURSOR)),
            (
                META_SIZE,
                choice(CHOICE_RANGE, TYPE_INT, 4, &[size(64), size(1), size(256)]),
            ),
        ],
    )
}

/// Room for the crop a compositor may put on a frame.
pub fn crop_request() -> Vec<u8> {
    object(
        OBJECT_META,
        PARAM_META,
        &[(META_TYPE, id(META_CROP)), (META_SIZE, int(16))],
    )
}

/// Room for the header, which says when a frame is not whole.
pub fn header_request() -> Vec<u8> {
    object(
        OBJECT_META,
        PARAM_META,
        &[(META_TYPE, id(META_HEADER)), (META_SIZE, int(32))],
    )
}

/// The same bytes, in memory PipeWire may read as pods.
pub fn aligned(bytes: &[u8]) -> Vec<u64> {
    let mut words = vec![0u64; bytes.len().div_ceil(8)];
    for (word, chunk) in words.iter_mut().zip(bytes.chunks(8)) {
        let mut padded = [0u8; 8];
        padded[..chunk.len()].copy_from_slice(chunk);
        *word = u64::from_ne_bytes(padded);
    }
    words
}

/// What the compositor settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_ne_bytes(bytes.get(at..end)?.try_into().ok()?))
}

/// Read a format pod as PipeWire hands it to us.
pub fn parse_format(bytes: &[u8]) -> Option<Negotiated> {
    if word(bytes, 4)? != TYPE_OBJECT {
        return None;
    }
    let end = 8usize
        .checked_add(word(bytes, 0)? as usize)?
        .min(bytes.len());
    let (mut format, mut size) = (None, None);
    // Skips the object's type and id.
    let mut at = 16;
    while at + 16 <= end {
        let key = word(bytes, at)?;
        // Past the key and flags, the value's own header.
        let (length, kind) = (word(bytes, at + 8)? as usize, word(bytes, at + 12)?);
        let mut value = at + 16;
        let mut kind = kind;
        // A fixed choice (the kind "none") wraps a single value.
        if kind == TYPE_CHOICE {
            // Past the choice's own type and flags comes the element's header.
            kind = word(bytes, value + 12)?;
            value += 16;
        }
        match (key, kind) {
            (FORMAT_VIDEO_FORMAT, TYPE_ID) => format = PixelFormat::from_spa(word(bytes, value)?),
            (FORMAT_VIDEO_SIZE, TYPE_RECTANGLE) => {
                size = Some((word(bytes, value)?, word(bytes, value + 4)?));
            }
            _ => {}
        }
        let value = at + 16;
        at = value.checked_add(length.next_multiple_of(8))?;
    }
    let (width, height) = size?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(Negotiated {
        format: format?,
        width,
        height,
    })
}

/// The part of a frame that is the picture, in its pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// Read a `spa_meta_region`; None when it is empty or outside the frame.
pub fn parse_crop(meta: &[u8], frame: (usize, usize)) -> Option<Region> {
    let signed = |at| word(meta, at).map(|v| v as i32);
    let region = Region {
        x: usize::try_from(signed(0)?).ok()?,
        y: usize::try_from(signed(4)?).ok()?,
        width: word(meta, 8)? as usize,
        height: word(meta, 12)? as usize,
    };
    let inside = region.x.checked_add(region.width)? <= frame.0
        && region.y.checked_add(region.height)? <= frame.1;
    (region.width > 0 && region.height > 0 && inside).then_some(region)
}

/// Copy a region of `frame` into `picture`, red and blue in our order.
/// False when the bytes are not as large as they claim.
pub fn copy_frame(
    frame: &[u8],
    stride: usize,
    format: PixelFormat,
    region: Region,
    picture: &mut Picture,
) -> bool {
    let row = region.width * 4;
    let last = (region.y + region.height).saturating_sub(1);
    let fits = stride >= row
        && region.width > 0
        && region.height > 0
        && last
            .checked_mul(stride)
            .and_then(|start| start.checked_add(region.x * 4 + row))
            .is_some_and(|end| end <= frame.len());
    if !fits {
        return false;
    }
    picture.width = region.width;
    picture.height = region.height;
    picture.stride = row;
    picture.pixels.resize(row * region.height, 0);
    for (line, target) in picture.pixels.chunks_exact_mut(row).enumerate() {
        let start = (region.y + line) * stride + region.x * 4;
        target.copy_from_slice(&frame[start..start + row]);
        if format.swapped() {
            for pixel in target.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
    }
    true
}

/// Undo the turn and flip a compositor says it applied to a frame
/// (`spa_meta_videotransform`: quarter turns clockwise, plus 4 for flipped
/// first). No compositor we know sends it, so this is only checked on paper.
pub fn undo_transform(picture: &mut Picture, transform: u32) {
    let (turns, flipped) = ((transform & 3) as usize, transform & 4 != 0);
    if turns == 0 && !flipped {
        return;
    }
    let (width, height) = (picture.width, picture.height);
    let source = std::mem::take(&mut picture.pixels);
    let (new_width, new_height) = if turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    let mut pixels = vec![0u8; source.len()];
    for y in 0..height {
        for x in 0..width {
            // Where this pixel goes after turning back by `turns` quarters.
            let (mut tx, ty) = match turns {
                0 => (x, y),
                1 => (y, width - 1 - x),
                2 => (width - 1 - x, height - 1 - y),
                _ => (height - 1 - y, x),
            };
            if flipped {
                tx = new_width - 1 - tx;
            }
            let from = (y * width + x) * 4;
            let to = (ty * new_width + tx) * 4;
            pixels[to..to + 4].copy_from_slice(&source[from..from + 4]);
        }
    }
    picture.pixels = pixels;
    picture.width = new_width;
    picture.height = new_height;
    picture.stride = new_width * 4;
}

/// What a `spa_meta_cursor` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerMeta {
    /// Changes with the picture, not with the position.
    pub id: u32,
    pub hotspot: (u32, u32),
    pub bitmap: Option<PointerBitmap>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerBitmap {
    pub format: u32,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    /// Where the pixels start in the meta.
    pub offset: usize,
}

pub fn parse_pointer(meta: &[u8]) -> Option<PointerMeta> {
    let id = word(meta, 0)?;
    let at = |offset| word(meta, offset).map(|v| (v as i32).max(0) as u32);
    let hotspot = (at(16)?, at(20)?);
    let start = word(meta, 24)? as usize;
    let bitmap = if start < CURSOR_HEAD || meta.len() < start.checked_add(BITMAP_HEAD)? {
        None
    } else {
        let (width, height) = (
            word(meta, start + 4)? as usize,
            word(meta, start + 8)? as usize,
        );
        let stride = word(meta, start + 12)? as i32;
        let pixels = start.checked_add(word(meta, start + 16)? as usize)?;
        let size = usize::try_from(stride).ok()?.checked_mul(height)?;
        let sane = width > 0
            && height > 0
            && width <= 1024
            && height <= 1024
            && usize::try_from(stride).ok()? >= width * 4
            && pixels.checked_add(size)? <= meta.len();
        sane.then(|| PointerBitmap {
            format: word(meta, start).unwrap_or(0),
            width,
            height,
            stride: stride as usize,
            offset: pixels,
        })
    };
    Some(PointerMeta {
        id,
        hotspot,
        bitmap,
    })
}

/// The pointer as the controller wants it: a PNG and where its tip is.
pub fn pointer_image(meta: &[u8], pointer: &PointerMeta) -> Option<Cursor> {
    let bitmap = pointer.bitmap.as_ref()?;
    let format = PixelFormat::from_spa(bitmap.format)?;
    let mut rgba = Vec::with_capacity(bitmap.width * bitmap.height * 4);
    for line in 0..bitmap.height {
        let start = bitmap.offset + line * bitmap.stride;
        for pixel in meta.get(start..start + bitmap.width * 4)?.chunks_exact(4) {
            // The tip of an arrow is not a square, so keep the alpha.
            let [first, green, third, last] = [pixel[0], pixel[1], pixel[2], pixel[3]];
            let (red, blue) = if format.swapped() {
                (first, third)
            } else {
                (third, first)
            };
            let opaque = matches!(format, PixelFormat::Rgbx | PixelFormat::Bgrx);
            rgba.extend([red, green, blue, if opaque { 255 } else { last }]);
        }
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, bitmap.width as u32, bitmap.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().ok()?.write_image_data(&rgba).ok()?;
    Some(Cursor::Image {
        png_base64: STANDARD.encode(png),
        x: pointer.hotspot.0,
        y: pointer.hotspot.1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8], at: usize) -> u32 {
        word(bytes, at).unwrap()
    }

    #[test]
    fn pods_are_padded_and_sized() {
        let offer = format_offer();
        assert_eq!(offer.len() % 8, 0);
        assert_eq!(read(&offer, 4), TYPE_OBJECT);
        assert_eq!(read(&offer, 0) as usize, offer.len() - 8);
        assert_eq!(read(&offer, 8), OBJECT_FORMAT);
        assert_eq!(read(&offer, 12), PARAM_ENUM_FORMAT);
        // A pod with a 4 byte body still takes 16 bytes.
        assert_eq!(int(7).len(), 16);
        assert_eq!(aligned(&offer).len() * 8, offer.len());
    }

    #[test]
    fn a_choice_carries_its_element_size() {
        let c = choice(CHOICE_RANGE, TYPE_RECTANGLE, 8, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(read(&c, 8), CHOICE_RANGE);
        assert_eq!(read(&c, 16), 8);
        assert_eq!(read(&c, 20), TYPE_RECTANGLE);
        assert_eq!(c.len(), 8 + 8 + 8 + 24);
    }

    fn negotiated(format: u32, width: u32, height: u32) -> Vec<u8> {
        object(
            OBJECT_FORMAT,
            PARAM_FORMAT,
            &[
                (FORMAT_MEDIA_TYPE, id(MEDIA_VIDEO)),
                (FORMAT_VIDEO_FORMAT, id(format)),
                (
                    FORMAT_VIDEO_SIZE,
                    pod(TYPE_RECTANGLE, &words(&[width, height])),
                ),
                (FORMAT_VIDEO_FRAMERATE, pod(TYPE_FRACTION, &words(&[0, 1]))),
            ],
        )
    }

    #[test]
    fn the_settled_format_is_read() {
        let bytes = negotiated(12, 2560, 1440);
        assert_eq!(
            parse_format(&bytes),
            Some(Negotiated {
                format: PixelFormat::Bgra,
                width: 2560,
                height: 1440
            })
        );
        assert_eq!(parse_format(&negotiated(99, 10, 10)), None);
        assert_eq!(parse_format(&negotiated(8, 0, 10)), None);
        // Cut short anywhere, it is refused and never read beyond its end.
        for end in 0..bytes.len() {
            let _ = parse_format(&bytes[..end]);
        }
    }

    #[test]
    fn a_format_in_fixed_choices_is_read() {
        let fixed = |child: u32, size: u32, values: &[u32]| choice(0, child, size, values);
        let bytes = object(
            OBJECT_FORMAT,
            PARAM_FORMAT,
            &[
                (FORMAT_VIDEO_FORMAT, fixed(TYPE_ID, 4, &[8])),
                (FORMAT_VIDEO_SIZE, fixed(TYPE_RECTANGLE, 8, &[640, 360])),
            ],
        );
        let found = parse_format(&bytes).unwrap();
        assert_eq!(
            (found.format, found.width, found.height),
            (PixelFormat::Bgrx, 640, 360)
        );
    }

    #[test]
    fn crops_must_lie_in_the_frame() {
        let region = |x: i32, y: i32, w: u32, h: u32| {
            let mut bytes = x.to_ne_bytes().to_vec();
            bytes.extend(y.to_ne_bytes());
            bytes.extend(words(&[w, h]));
            bytes
        };
        assert_eq!(
            parse_crop(&region(10, 20, 100, 50), (200, 100)),
            Some(Region {
                x: 10,
                y: 20,
                width: 100,
                height: 50
            })
        );
        assert_eq!(parse_crop(&region(150, 0, 100, 50), (200, 100)), None);
        assert_eq!(parse_crop(&region(0, 0, 0, 0), (200, 100)), None);
        assert_eq!(parse_crop(&region(-1, 0, 5, 5), (200, 100)), None);
    }

    #[test]
    fn frames_respect_stride_crop_and_channel_order() {
        // 3 x 2 pixels with 4 bytes of padding per line; red comes first.
        let mut frame = vec![0u8; 16 * 2];
        for (i, pixel) in frame.chunks_mut(4).enumerate() {
            pixel.copy_from_slice(&[i as u8, 100, 200, 255]);
        }
        let mut picture = Picture::default();
        let all = Region {
            x: 0,
            y: 0,
            width: 3,
            height: 2,
        };
        assert!(copy_frame(&frame, 16, PixelFormat::Rgbx, all, &mut picture));
        assert_eq!((picture.width, picture.height, picture.stride), (3, 2, 12));
        assert_eq!(&picture.pixels[..4], &[200, 100, 0, 255]);
        // The second line starts after the padding: pixel 4 of the frame.
        assert_eq!(&picture.pixels[12..16], &[200, 100, 4, 255]);
        let part = Region {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        };
        assert!(copy_frame(
            &frame,
            16,
            PixelFormat::Bgrx,
            part,
            &mut picture
        ));
        assert_eq!(picture.pixels.len(), 8);
        assert_eq!(&picture.pixels[..4], &[5, 100, 200, 255]);
        // A frame that is too short is refused, not read past its end.
        assert!(!copy_frame(
            &frame[..20],
            16,
            PixelFormat::Bgrx,
            all,
            &mut picture
        ));
        assert!(!copy_frame(&frame, 8, PixelFormat::Bgrx, all, &mut picture));
    }

    #[test]
    fn turning_back_swaps_the_sides() {
        let mut picture = Picture {
            pixels: (0u8..6).flat_map(|i| [i, 0, 0, 0]).collect(),
            width: 3,
            height: 2,
            stride: 12,
        };
        // A frame that came turned a quarter clockwise is tall.
        undo_transform(&mut picture, 1);
        assert_eq!((picture.width, picture.height), (2, 3));
        let first: Vec<u8> = picture.pixels.chunks(4).map(|p| p[0]).collect();
        assert_eq!(first, [2, 5, 1, 4, 0, 3]);
        undo_transform(&mut picture, 2);
        let first: Vec<u8> = picture.pixels.chunks(4).map(|p| p[0]).collect();
        assert_eq!(first, [3, 0, 4, 1, 5, 2]);
        let mut flat = Picture {
            pixels: (0u8..4).flat_map(|i| [i, 0, 0, 0]).collect(),
            width: 2,
            height: 2,
            stride: 8,
        };
        undo_transform(&mut flat, 4);
        let first: Vec<u8> = flat.pixels.chunks(4).map(|p| p[0]).collect();
        assert_eq!(first, [1, 0, 3, 2]);
    }

    fn pointer_meta(id: u32, width: u32, height: u32, with_bitmap: bool) -> Vec<u8> {
        let mut meta = words(&[id, 0, 0, 0, 3, 4]);
        meta.extend(words(&[if with_bitmap { 28 } else { 0 }]));
        if with_bitmap {
            meta.extend(words(&[12, width, height, width * 4, 20]));
            for i in 0..width * height {
                // BGRA: a blue pixel, half transparent.
                meta.extend([255, 0, i as u8, 128]);
            }
        }
        meta
    }

    #[test]
    fn the_pointer_comes_as_a_png_with_its_tip() {
        let meta = pointer_meta(7, 2, 2, true);
        let pointer = parse_pointer(&meta).unwrap();
        assert_eq!((pointer.id, pointer.hotspot), (7, (3, 4)));
        let Some(Cursor::Image { png_base64, x, y }) = pointer_image(&meta, &pointer) else {
            panic!("no picture");
        };
        assert_eq!((x, y), (3, 4));
        let png = STANDARD.decode(png_base64).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        // Blue first in memory means the red value of 0 and blue of 255.
        assert_eq!(&pixels[..4], &[0, 0, 255, 128]);
    }

    #[test]
    fn a_pointer_without_picture_or_with_a_lying_size_is_no_picture() {
        let plain = pointer_meta(1, 0, 0, false);
        assert_eq!(parse_pointer(&plain).unwrap().bitmap, None);
        let mut cut = pointer_meta(1, 4, 4, true);
        cut.truncate(cut.len() - 4);
        assert_eq!(parse_pointer(&cut).unwrap().bitmap, None);
        let huge = pointer_meta(1, 5000, 5000, true);
        assert_eq!(parse_pointer(&huge).unwrap().bitmap, None);
        assert_eq!(parse_pointer(&[1, 2, 3]), None);
    }
}
