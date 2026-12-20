//! Hardware H.264/HEVC encoding through VideoToolbox.

use super::{append_annex_b, EncodedFrame, EncoderConfig};
use crate::remote::protocol::Codec;
use block2::RcBlock;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
    CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
};
use objc2_core_video::CVImageBuffer;
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_High_AutoLevel,
    kVTProfileLevel_HEVC_Main_AutoLevel, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
};
use std::ptr::{self, NonNull};
use std::sync::Arc;

type Output = dyn Fn(Result<EncodedFrame, String>) + Send + Sync;

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    codec: Codec,
    output: Arc<Output>,
}

// SAFETY: VTCompressionSession may be used from any thread; callers hold the
// encoder behind `&mut self`, so calls never overlap.
unsafe impl Send for Encoder {}

fn check(status: i32, what: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed (OSStatus {status})"))
    }
}

impl Encoder {
    /// `output` runs on a VideoToolbox thread and must not block.
    pub fn new(
        config: EncoderConfig,
        output: impl Fn(Result<EncodedFrame, String>) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let codec_type = match config.codec {
            Codec::H264 => kCMVideoCodecType_H264,
            Codec::Hevc => kCMVideoCodecType_HEVC,
        };
        let create = |spec: Option<&CFDictionary>| {
            let mut session: *mut VTCompressionSession = ptr::null_mut();
            // SAFETY: `session` outlives the call; no C callback is installed
            // because frames use the block-based output handler.
            let status = unsafe {
                VTCompressionSession::create(
                    None,
                    config.width as i32,
                    config.height as i32,
                    codec_type,
                    spec,
                    None,
                    None,
                    None,
                    ptr::null_mut(),
                    NonNull::from(&mut session),
                )
            };
            check(status, "creating the encoder")?;
            let session = NonNull::new(session).ok_or("encoder session is null")?;
            // SAFETY: create returns a +1 reference that we now own.
            Ok::<_, String>(unsafe { CFRetained::from_raw(session) })
        };
        // SAFETY: reading an immutable framework constant.
        let low_latency = unsafe { kVTVideoEncoderSpecification_EnableLowLatencyRateControl };
        let spec = CFDictionary::<CFString, CFType>::from_slices(
            &[low_latency],
            &[CFBoolean::new(true).as_ref()],
        );
        // Not every encoder offers the low-latency rate control.
        let session = create(Some(spec.as_opaque())).or_else(|_| create(None))?;

        let mut encoder = Self {
            session,
            codec: config.codec,
            output: Arc::new(output),
        };
        encoder.configure(config)?;
        Ok(encoder)
    }

    fn set(&self, key: &CFString, value: &CFType) -> i32 {
        // SAFETY: the value types match what each key documents.
        unsafe { VTSessionSetProperty(&self.session, key, Some(value)) }
    }

    fn configure(&mut self, config: EncoderConfig) -> Result<(), String> {
        // SAFETY: reading immutable framework constants.
        unsafe {
            let profile = match config.codec {
                Codec::H264 => kVTProfileLevel_H264_High_AutoLevel,
                Codec::Hevc => kVTProfileLevel_HEVC_Main_AutoLevel,
            };
            check(
                self.set(
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    CFBoolean::new(false),
                ),
                "disabling B-frames",
            )?;
            // Hints: an encoder that lacks one still produces a valid stream.
            self.set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true));
            self.set(kVTCompressionPropertyKey_ProfileLevel, profile);
            self.set(
                kVTCompressionPropertyKey_ExpectedFrameRate,
                &CFNumber::new_i32(config.fps as i32),
            );
            // Keyframes are large; send them only when the controller asks.
            self.set(
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                &CFNumber::new_i32(i32::MAX),
            );
        }
        self.set_bitrate(config.bitrate_kbps)?;
        // SAFETY: the session is valid for the lifetime of `self`.
        check(
            unsafe { self.session.prepare_to_encode_frames() },
            "preparing the encoder",
        )
    }

    /// Adjust the target while running, without forcing a keyframe.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), String> {
        let bits = CFNumber::new_i64(i64::from(kbps) * 1000);
        // SAFETY: reading an immutable framework constant.
        let key = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        check(self.set(key, &bits), "setting the bitrate")
    }

    pub fn encode(
        &mut self,
        image: &CVImageBuffer,
        capture_us: u64,
        force_keyframe: bool,
    ) -> Result<(), String> {
        let output = self.output.clone();
        let codec = self.codec;
        let handler = RcBlock::new(
            move |status: i32, flags: VTEncodeInfoFlags, sample: *mut CMSampleBuffer| {
                if flags.contains(VTEncodeInfoFlags::FrameDropped) {
                    return;
                }
                let frame = check(status, "encoding").and_then(|()| {
                    // SAFETY: VideoToolbox keeps the sample alive for the call.
                    let sample = unsafe { sample.as_ref() }.ok_or("encoder returned no sample")?;
                    read_sample(sample, codec, capture_us)
                });
                output(frame);
            },
        );
        let properties = force_keyframe.then(|| {
            // SAFETY: reading an immutable framework constant.
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            CFDictionary::<CFString, CFType>::from_slices(&[key], &[CFBoolean::new(true).as_ref()])
        });
        // SAFETY: VideoToolbox retains the image and copies the block.
        let status = unsafe {
            self.session.encode_frame_with_output_handler(
                image,
                CMTime::new(capture_us as i64, 1_000_000),
                kCMTimeInvalid,
                properties.as_deref().map(|p| p.as_opaque()),
                ptr::null_mut(),
                RcBlock::as_ptr(&handler),
            )
        };
        check(status, "submitting a frame")
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: last use of the session. An invalid time means "all frames",
        // so no callback is left running when the session goes away.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
        }
    }
}

fn read_sample(
    sample: &CMSampleBuffer,
    codec: Codec,
    capture_us: u64,
) -> Result<EncodedFrame, String> {
    let keyframe = is_keyframe(sample);
    let mut data = Vec::new();
    // SAFETY: plain accessors on a live sample buffer.
    unsafe {
        if keyframe {
            let format = sample
                .format_description()
                .ok_or("sample has no format description")?;
            append_parameter_sets(&mut data, &format, codec)?;
        }
        let block = sample.data_buffer().ok_or("sample has no data")?;
        let len = block.data_length();
        let mut nals = vec![0u8; len];
        if let Some(dest) = NonNull::new(nals.as_mut_ptr().cast()) {
            check(block.copy_data_bytes(0, len, dest), "copying the sample")?;
        }
        append_annex_b(&mut data, &nals)?;
    }
    Ok(EncodedFrame {
        codec,
        data,
        keyframe,
        capture_us,
    })
}

fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    // SAFETY: the attachments are documented as an array of dictionaries with
    // CFString keys, and NotSync is a CFBoolean.
    unsafe {
        let Some(attachments) = sample.sample_attachments_array(false) else {
            return true;
        };
        let attachments: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
            CFRetained::cast_unchecked(attachments);
        let not_sync = attachments
            .get(0)
            .and_then(|a| a.get(kCMSampleAttachmentKey_NotSync))
            .and_then(|v| v.downcast::<CFBoolean>().ok())
            .is_some_and(|v| v.as_bool());
        !not_sync
    }
}

/// SAFETY: `format` must describe a sample of the given codec.
unsafe fn append_parameter_sets(
    out: &mut Vec<u8>,
    format: &CMFormatDescription,
    codec: Codec,
) -> Result<(), String> {
    let read = |index: usize, set: *mut *const u8, len: *mut usize, count: *mut usize| match codec {
        Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            index,
            set,
            len,
            count,
            ptr::null_mut(),
        ),
        Codec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            format,
            index,
            set,
            len,
            count,
            ptr::null_mut(),
        ),
    };
    let mut count = 0;
    check(
        read(0, ptr::null_mut(), ptr::null_mut(), &mut count),
        "counting parameter sets",
    )?;
    for index in 0..count {
        let (mut set, mut len) = (ptr::null(), 0);
        check(
            read(index, &mut set, &mut len, ptr::null_mut()),
            "reading a parameter set",
        )?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(std::slice::from_raw_parts(set, len));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_video::{
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer, CVPixelBufferCreate,
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetHeightOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// A frame whose content shifts with `step`, so P-frames have work to do.
    fn picture(width: usize, height: usize, step: usize) -> CFRetained<CVPixelBuffer> {
        let mut buffer = ptr::null_mut();
        unsafe {
            let status = CVPixelBufferCreate(
                None,
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                None,
                NonNull::from(&mut buffer),
            );
            assert_eq!(status, 0);
            let buffer = CFRetained::from_raw(NonNull::new(buffer).unwrap());
            CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
            for plane in 0..2 {
                let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
                let rows = CVPixelBufferGetHeightOfPlane(&buffer, plane);
                let bytes = std::slice::from_raw_parts_mut(base, stride * rows);
                for (i, b) in bytes.iter_mut().enumerate() {
                    *b = ((i % stride + i / stride + step * 8) / 16 % 200 + 16) as u8;
                }
            }
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
            buffer
        }
    }

    fn nal_kinds(data: &[u8], codec: Codec) -> Vec<u8> {
        data.windows(5)
            .filter(|w| w[..4] == [0, 0, 0, 1])
            .map(|w| match codec {
                Codec::H264 => w[4] & 0x1f,
                Codec::Hevc => (w[4] >> 1) & 0x3f,
            })
            .collect()
    }

    fn run(codec: Codec, width: u32, height: u32) {
        let (tx, rx) = mpsc::channel();
        let mut encoder = Encoder::new(
            EncoderConfig {
                codec,
                width,
                height,
                fps: 60,
                bitrate_kbps: 20_000,
                colour: false,
            },
            move |frame| tx.send((frame, Instant::now())).unwrap(),
        )
        .unwrap();
        let mut latencies = Vec::new();
        for step in 0..30 {
            let image = picture(width as usize, height as usize, step);
            let started = Instant::now();
            encoder
                .encode(&image, step as u64 * 16_667, step == 20)
                .unwrap();
            // One frame out per frame in: the encoder must not hold any back.
            let (frame, done) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let frame = frame.unwrap();
            latencies.push(done - started);
            assert_eq!(frame.capture_us, step as u64 * 16_667);
            assert_eq!(frame.keyframe, step == 0 || step == 20, "frame {step}");
            let kinds = nal_kinds(&frame.data, codec);
            let parameter_sets: &[u8] = match codec {
                Codec::H264 => &[7, 8],
                Codec::Hevc => &[32, 33, 34],
            };
            if frame.keyframe {
                assert!(kinds.starts_with(parameter_sets), "{kinds:?}");
            }
        }
        latencies.sort();
        println!(
            "{codec:?} {width}x{height}: median {:?}, worst {:?}",
            latencies[15], latencies[29]
        );
        encoder.set_bitrate(5_000).unwrap();
    }

    #[test]
    fn h264_frames_come_out_one_for_one() {
        run(Codec::H264, 1920, 1080);
    }

    #[test]
    fn hevc_frames_come_out_one_for_one() {
        run(Codec::Hevc, 3840, 2160);
    }

    /// Writes length-prefixed wire frames to `$GWSHELL_DUMP_DIR` so a browser
    /// engine can be checked against the encoder's real output.
    #[test]
    #[ignore = "writes files for a manual WebKit decode check"]
    fn dump_streams() {
        use crate::remote::protocol::VideoHeader;
        let dir = std::path::PathBuf::from(std::env::var_os("GWSHELL_DUMP_DIR").unwrap());
        for (codec, width, height, name) in [
            (Codec::H264, 1920u32, 1080u32, "h264.bin"),
            (Codec::Hevc, 3840, 2160, "hevc.bin"),
        ] {
            let (tx, rx) = mpsc::channel();
            let config = EncoderConfig {
                codec,
                width,
                height,
                fps: 60,
                bitrate_kbps: 20_000,
                colour: false,
            };
            let mut encoder = Encoder::new(config, move |f| tx.send(f).unwrap()).unwrap();
            let mut file = Vec::new();
            for step in 0..60u32 {
                let image = picture(width as usize, height as usize, step as usize);
                encoder
                    .encode(&image, u64::from(step) * 16_667, step == 0)
                    .unwrap();
                let frame = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                let header = VideoHeader {
                    view: 0,
                    codec,
                    keyframe: frame.keyframe,
                    sequence: step,
                    capture_us: frame.capture_us,
                    width: width as u16,
                    height: height as u16,
                    colour: false,
                    half: 0,
                };
                let len = (VideoHeader::LEN + frame.data.len()) as u32;
                file.extend_from_slice(&len.to_be_bytes());
                file.extend_from_slice(&header.encode());
                file.extend_from_slice(&frame.data);
            }
            std::fs::write(dir.join(name), file).unwrap();
        }
    }
}
