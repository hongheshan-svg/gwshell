//! Hardware H.264/HEVC encoding through Media Foundation. Pictures stay in GPU
//! memory: the video processor scales and converts them, and the graphics
//! card's encoder reads the result directly.

use super::software::Picture;
use super::stills::unpitch;
use super::windows_hdr::{self, ToneMapper};
use super::{EncodedFrame, EncoderConfig};
use crate::remote::protocol::Codec;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

type Output = Arc<dyn Fn(Result<EncodedFrame, String>) + Send + Sync>;
type Win<T> = windows::core::Result<T>;

const POOL: usize = 8;
/// Pictures inside the encoder at once; fewer than `POOL`, so a texture is
/// never written while it is still being read.
const MAX_INSIDE: u32 = 4;

struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Win<Self> {
        // SAFETY: balanced by MFShutdown in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE)? };
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        // SAFETY: balances the MFStartup in `start`.
        let _ = unsafe { MFShutdown() };
    }
}

/// A source picture's size and how far it must be turned to stand upright.
#[derive(Clone, Copy)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    /// Quarter turns clockwise.
    pub quarter_turns: u32,
    /// Pictures come as FP16 scRGB from a display in HDR; the factor that
    /// makes the white of SDR programs 1.0. None for the usual 8-bit ones.
    pub hdr: Option<f32>,
}

/// Scales BGRA pictures and converts them to NV12 on the GPU.
struct Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    source: ID3D11Texture2D,
    input: ID3D11VideoProcessorInputView,
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    /// For readable copies of `source`, made when first needed.
    staging: Option<ID3D11Texture2D>,
    /// Makes `source` from an HDR desktop.
    tone: Option<ToneMapper>,
}

fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Win<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: both pointers outlive the call.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

impl Converter {
    fn new(device: &ID3D11Device, source: Source, config: &EncoderConfig) -> Win<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: config.fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source.width,
            InputHeight: source.height,
            OutputFrameRate: rate,
            OutputWidth: config.width,
            OutputHeight: config.height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        // Bit 1: limited RGB, bit 2: BT.709, bits 4-5: 1 limited, 2 full range.
        let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
        let bt709 = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: 1 << 2 | 1 << 4,
        };
        // SAFETY: plain COM calls; every pointer outlives its call.
        unsafe {
            let context = device.GetImmediateContext()?;
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video: ID3D11VideoContext = context.cast()?;
            let formats = video_device.CreateVideoProcessorEnumerator(&content)?;
            let processor = video_device.CreateVideoProcessor(&formats, 0)?;
            video.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb);
            video.VideoProcessorSetOutputColorSpace(&processor, &bt709);
            // No driver "enhancements": they blur text and add delay.
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            if source.quarter_turns != 0 {
                video.VideoProcessorSetStreamRotation(
                    &processor,
                    0,
                    true,
                    D3D11_VIDEO_PROCESSOR_ROTATION(source.quarter_turns as i32),
                );
            }
            let picture = texture(
                device,
                source.width,
                source.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )?;
            let mut input = None;
            video_device.CreateVideoProcessorInputView(
                &picture,
                &formats,
                &input_desc,
                Some(&mut input),
            )?;
            let pool = (0..POOL)
                .map(|_| {
                    let target = texture(device, config.width, config.height, DXGI_FORMAT_NV12)?;
                    let mut view = None;
                    video_device.CreateVideoProcessorOutputView(
                        &target,
                        &formats,
                        &output_desc,
                        Some(&mut view),
                    )?;
                    Ok((target, view.ok_or(E_POINTER)?))
                })
                .collect::<Win<Vec<_>>>()?;
            let tone = source
                .hdr
                .map(|scale| {
                    ToneMapper::new(
                        device,
                        &context,
                        &picture,
                        source.width,
                        source.height,
                        scale,
                    )
                })
                .transpose()?;
            Ok(Self {
                device: device.clone(),
                context,
                video,
                processor,
                source: picture,
                input: input.ok_or(E_POINTER)?,
                pool,
                next: 0,
                staging: None,
                tone,
            })
        }
    }

    /// Convert the current picture into the next texture of the pool.
    fn convert(&mut self) -> Win<ID3D11Texture2D> {
        let (target, view) = &self.pool[self.next];
        self.next = (self.next + 1) % POOL;
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        }];
        // SAFETY: the views belong to this processor's device. The stream's
        // reference is dropped right after the call that borrows it.
        let result = unsafe {
            let result = self
                .video
                .VideoProcessorBlt(&self.processor, view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result
        };
        result.map(|()| target.clone())
    }
}

/// Whether a texture of the desktop is in the format the pictures are made
/// from. An FP16 desktop of a display in HDR is not, and is first tone mapped.
pub fn is_bgra8(texture: &ID3D11Texture2D) -> bool {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` outlives the call.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
}

struct Shared {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Codec,
    stop: AtomicBool,
    /// Inputs the encoder has asked for and not yet received.
    wanted: AtomicU32,
    inside: AtomicU32,
}

// SAFETY: hardware transforms are free-threaded (asynchronous MFTs must be),
// and everything else in here is atomic.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct Encoder {
    converter: Converter,
    shared: Arc<Shared>,
    settings: ICodecAPI,
    thread: Option<JoinHandle<()>>,
    fps: u32,
    /// Quarter turns clockwise that the video processor gives each picture.
    turns: u32,
    _manager: IMFDXGIDeviceManager,
    // Last: everything above must be released before Media Foundation stops.
    _foundation: MediaFoundation,
}

fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

fn media_type(format: &GUID, config: &EncoderConfig) -> Win<IMFMediaType> {
    // SAFETY: plain attribute setters on a fresh object.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, format)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(config.width, config.height))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pair(config.fps, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

/// Every hardware encoder for `codec`, best first.
fn candidates(codec: Codec) -> Win<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: on success `list` holds `count` initialised entries that are
    // ours to take, in an allocation that is ours to free.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        let found = (0..count as usize)
            .filter_map(|i| list.add(i).read())
            .collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}

/// Configure one encoder. Fails when it belongs to another graphics card.
fn prepare(
    activate: &IMFActivate,
    manager: &IMFDXGIDeviceManager,
    config: &EncoderConfig,
) -> Win<(IMFTransform, ICodecAPI)> {
    // SAFETY: plain COM calls; the manager outlives the transform.
    unsafe {
        let transform: IMFTransform = activate.ActivateObject()?;
        let attributes = transform.GetAttributes()?;
        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let settings: ICodecAPI = transform.cast()?;
        // Not every driver knows every knob; the defaults still work.
        let set = |key: &GUID, value: VARIANT| {
            let _ = settings.SetValue(key, &value);
        };
        set(&CODECAPI_AVLowLatencyMode, true.into());
        set(
            &CODECAPI_AVEncCommonRateControlMode,
            (eAVEncCommonRateControlMode_CBR.0 as u32).into(),
        );
        let bitrate = config.bitrate_kbps * 1000;
        set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
        set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
        // Keyframes are big: send them on request only.
        set(&CODECAPI_AVEncMPVGOPSize, u32::MAX.into());

        let output = media_type(&subtype(config.codec), config)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        if config.codec == Codec::H264 {
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        }
        transform.SetOutputType(0, &output, 0)?;
        transform.SetInputType(0, &media_type(&MFVideoFormat_NV12, config)?, 0)?;
        let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        if transform.GetOutputStreamInfo(0)?.dwFlags & provides == 0 {
            return Err(MF_E_UNEXPECTED.into());
        }
        Ok((transform, settings))
    }
}

impl Encoder {
    /// `output` runs on the encoder's thread and must not block.
    pub fn new(
        device: &ID3D11Device,
        source: Source,
        config: EncoderConfig,
        output: impl Fn(Result<EncodedFrame, String>) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::open(device, source, config, Arc::new(output))
            .map_err(|e| format!("no usable hardware encoder: {e}"))
    }

    fn open(
        device: &ID3D11Device,
        source: Source,
        config: EncoderConfig,
        output: Output,
    ) -> Win<Self> {
        let foundation = MediaFoundation::start()?;
        // SAFETY: plain COM calls; every pointer outlives its call.
        unsafe {
            // Media Foundation uses the device from threads of its own.
            let shared_device: ID3D11Multithread = device.cast()?;
            let _ = shared_device.SetMultithreadProtected(true);
            let converter = Converter::new(device, source, &config)?;
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(E_POINTER)?;
            manager.ResetDevice(device, token)?;

            let mut last_error = MF_E_TOPO_CODEC_NOT_FOUND.into();
            for activate in candidates(config.codec)? {
                let (transform, settings) = match prepare(&activate, &manager, &config) {
                    Ok(ready) => ready,
                    Err(error) => {
                        last_error = error;
                        let _ = activate.ShutdownObject();
                        continue;
                    }
                };
                let events: IMFMediaEventGenerator = transform.cast()?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                let shared = Arc::new(Shared {
                    transform,
                    events,
                    codec: config.codec,
                    stop: AtomicBool::new(false),
                    wanted: AtomicU32::new(0),
                    inside: AtomicU32::new(0),
                });
                let pump = shared.clone();
                let thread = std::thread::Builder::new()
                    .name("remote-encoder".into())
                    .spawn(move || pump.run(&output))
                    .map_err(|_| windows::core::Error::from(E_POINTER))?;
                return Ok(Self {
                    converter,
                    shared,
                    settings,
                    thread: Some(thread),
                    fps: config.fps,
                    turns: source.quarter_turns,
                    _manager: manager,
                    _foundation: foundation,
                });
            }
            Err(last_error)
        }
    }

    /// Replace the current picture. It may be encoded any number of times.
    /// False if it is in a format that cannot be shown right: the previous
    /// picture stays.
    pub fn load(&self, picture: &ID3D11Texture2D) -> bool {
        let converter = &self.converter;
        if let Some(tone) = &converter.tone {
            if windows_hdr::is_fp16(picture) {
                tone.draw(picture);
                return true;
            }
        }
        if !is_bgra8(picture) {
            return false;
        }
        // SAFETY: same device, size and format, as `Source` described it.
        unsafe { converter.context.CopyResource(&converter.source, picture) };
        true
    }

    /// The user changed how bright SDR programs are.
    pub fn set_hdr_scale(&mut self, scale: f32) {
        if let Some(tone) = &mut self.converter.tone {
            tone.set_scale(scale);
        }
    }

    /// A copy of the current picture that the CPU can read, as the screen
    /// scans it, and the quarter turns that stand it upright. It is a plain
    /// BGRA copy of what the main picture is made from, without the pointer,
    /// which neither has.
    pub fn still(&mut self) -> Win<(Picture, u32)> {
        let converter = &mut self.converter;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` outlives the call.
        unsafe { converter.source.GetDesc(&mut desc) };
        let staging = match &converter.staging {
            Some(staging) => staging.clone(),
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..desc
                };
                let mut staging = None;
                // SAFETY: both pointers outlive the call.
                unsafe {
                    converter
                        .device
                        .CreateTexture2D(&desc, None, Some(&mut staging))?
                };
                converter.staging.insert(staging.ok_or(E_POINTER)?).clone()
            }
        };
        let (width, height) = (desc.Width as usize, desc.Height as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the copy is of two textures of one size and format; mapped
        // memory holds `RowPitch` bytes for each of the rows until Unmap, and
        // is only read before that.
        let picture = unsafe {
            converter.context.CopyResource(&staging, &converter.source);
            converter
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let len = pitch * height.saturating_sub(1) + width * 4;
            let data = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len);
            let picture = unpitch(data, width, height, pitch);
            converter.context.Unmap(&staging, 0);
            picture
        };
        Ok((picture, self.turns))
    }

    pub fn ready(&self) -> bool {
        self.shared.wanted.load(Ordering::Acquire) > 0
            && self.shared.inside.load(Ordering::Acquire) < MAX_INSIDE
    }

    /// Encode the current picture. Call only when `ready`.
    pub fn encode(&mut self, capture_us: u64, keyframe: bool) -> Result<(), String> {
        self.submit(capture_us, keyframe).map_err(|e| e.to_string())
    }

    fn submit(&mut self, capture_us: u64, keyframe: bool) -> Win<()> {
        let picture = self.converter.convert()?;
        // SAFETY: plain COM calls on live objects.
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &picture, 0, false)?;
            buffer.SetCurrentLength(buffer.GetMaxLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(capture_us as i64 * 10)?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.fps.max(1)))?;
            if keyframe {
                self.settings
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
            }
            self.shared.wanted.fetch_sub(1, Ordering::AcqRel);
            self.shared.inside.fetch_add(1, Ordering::AcqRel);
            self.shared.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// A refused change leaves the previous bitrate in place.
    pub fn set_bitrate(&self, kbps: u32) {
        // SAFETY: both pointers outlive the call.
        let _ = unsafe {
            self.settings
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &(kbps * 1000).into())
        };
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: nothing uses the transform any more.
        unsafe {
            let _ = self
                .shared
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            if let Ok(object) = self.shared.transform.cast::<IMFShutdown>() {
                let _ = object.Shutdown();
            }
        }
    }
}

impl Shared {
    /// Polls instead of blocking, so that stopping never waits on a driver.
    fn run(&self, output: &Output) {
        while !self.stop.load(Ordering::Acquire) {
            // SAFETY: plain COM calls on live objects.
            let event = unsafe {
                self.events
                    .GetEvent(MF_EVENT_FLAG_NO_WAIT)
                    .and_then(|event| {
                        event.GetStatus()?.ok()?;
                        event.GetType()
                    })
            };
            let result = match event {
                Ok(kind) if kind == METransformNeedInput.0 as u32 => {
                    self.wanted.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                Ok(kind) if kind == METransformHaveOutput.0 as u32 => self.take_output(),
                Ok(_) => continue,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(Some(frame)) => output(Ok(frame)),
                Ok(None) => {}
                Err(error) => {
                    output(Err(format!("the hardware encoder failed: {error}")));
                    return;
                }
            }
        }
    }

    fn take_output(&self) -> Win<Option<EncodedFrame>> {
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER::default()];
        let mut status = 0;
        // SAFETY: the transform fills in the sample and event references,
        // which are taken out, and so released, exactly once.
        let (result, sample) = unsafe {
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            (result, ManuallyDrop::take(&mut buffers[0].pSample))
        };
        if let Err(error) = result {
            if error.code() != MF_E_TRANSFORM_STREAM_CHANGE {
                return Err(error);
            }
            // The encoder settled on details of its own: accept them.
            // SAFETY: plain COM calls on live objects.
            unsafe {
                let kind = self.transform.GetOutputAvailableType(0, 0)?;
                self.transform.SetOutputType(0, &kind, 0)?;
            }
            return Ok(None);
        }
        let Some(sample) = sample else {
            return Ok(None);
        };
        self.inside.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: the buffer stays locked while its bytes are copied.
        unsafe {
            let keyframe = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .unwrap_or_default()
                != 0;
            let capture_us = sample.GetSampleTime()? as u64 / 10;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut bytes, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut bytes, None, Some(&mut len))?;
            let encoded = std::slice::from_raw_parts(bytes, len as usize);
            let mut data = Vec::new();
            if keyframe && !super::has_parameter_sets(self.codec, encoded) {
                data = self.parameter_sets().unwrap_or_default();
            }
            data.extend_from_slice(encoded);
            buffer.Unlock()?;
            Ok(Some(EncodedFrame {
                codec: self.codec,
                data,
                keyframe,
                capture_us,
            }))
        }
    }

    fn parameter_sets(&self) -> Win<Vec<u8>> {
        // SAFETY: the blob is sized by the call before it is read.
        unsafe {
            let kind = self.transform.GetOutputCurrentType(0)?;
            let mut blob = vec![0; kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
            kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)?;
            Ok(blob)
        }
    }
}

fn default_device() -> Win<ID3D11Device> {
    let mut device = None;
    // SAFETY: the out pointer outlives the call.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    device.ok_or_else(|| E_POINTER.into())
}

/// Whether the main graphics card really encodes HEVC, found out by trying.
pub fn supports_hevc() -> bool {
    let config = EncoderConfig {
        codec: Codec::Hevc,
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 10_000,
        colour: false,
    };
    let source = Source {
        width: 1920,
        height: 1080,
        quarter_turns: 0,
        hdr: None,
    };
    default_device()
        .map_err(|e| e.to_string())
        .and_then(|device| Encoder::new(&device, source, config, |_| {}))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    /// Run by hand on a machine with a graphics card:
    /// `cargo test --lib windows_encoder -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a hardware encoder"]
    fn encodes_on_the_graphics_card() {
        for (codec, width, height) in [
            (Codec::H264, 1920, 1080),
            (Codec::H264, 3840, 2160),
            (Codec::Hevc, 3840, 2160),
        ] {
            let source = Source {
                width,
                height,
                quarter_turns: 0,
                hdr: None,
            };
            let config = EncoderConfig {
                codec,
                width,
                height,
                fps: 144,
                bitrate_kbps: 40_000,
                colour: false,
            };
            let (tx, rx) = mpsc::channel();
            let device = default_device().unwrap();
            let opened = Encoder::new(&device, source, config, move |frame| {
                let _ = tx.send(frame);
            });
            let mut encoder = match opened {
                Ok(encoder) => encoder,
                Err(error) => {
                    println!("{codec:?} {width}x{height}: {error}");
                    continue;
                }
            };
            let mut times = Vec::new();
            for i in 0..120u64 {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !encoder.ready() {
                    assert!(Instant::now() < deadline, "the encoder wants no input");
                    std::thread::yield_now();
                }
                let started = Instant::now();
                encoder.encode(i * 6944, i == 60).unwrap();
                let frame = rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
                times.push(started.elapsed());
                assert_eq!(frame.keyframe, i == 0 || i == 60, "frame {i}");
                assert!(
                    !frame.keyframe || crate::remote::host::has_parameter_sets(codec, &frame.data)
                );
            }
            times.sort();
            println!(
                "{codec:?} {width}x{height}: median {:?}, worst {:?}",
                times[60], times[119]
            );
        }
    }
}
