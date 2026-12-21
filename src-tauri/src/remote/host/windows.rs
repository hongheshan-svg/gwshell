//! Windows host: DXGI desktop duplication plus software encoding.

use super::input::{DisplayArea, Injector};
use super::resolution::{self, Resizer};
use super::software::{self, Controls, Grabber, Picture};
use super::stills::Stills;
use super::windows_desktop::follow;
use super::windows_encoder::{self, Encoder, Source};
use super::windows_hdr::{self, Change, Watch};
use super::windows_sas;
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, Size, VideoEvent, VideoSink,
    VideoStream, UNATTENDED,
};
use crate::remote::protocol::{Control, Cursor, Display};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SESSION,
    WTS_SESSIONSTATE_LOCK,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemServices::SS_BLACKRECT;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorInfo, GetMessageW, GetSystemMetrics,
    LoadCursorW, PostThreadMessageW, SetLayeredWindowAttributes, SetWindowDisplayAffinity,
    ShowWindow, CURSORINFO, CURSOR_SHOWING, IDC_APPSTARTING, IDC_CROSS, IDC_HAND, IDC_HELP,
    IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
    LWA_ALPHA, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WINDOW_STYLE, WM_QUIT, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_capture::dxgi_duplication_api::{DxgiDuplicationApi, DxgiDuplicationFormat, Error};
use windows_capture::monitor::Monitor;

pub struct WindowsPlatform;

/// Displays are numbered by enumeration order, starting at 1.
fn monitor(id: u32) -> Result<Monitor, String> {
    Monitor::from_index(id as usize).map_err(|e| e.to_string())
}

fn area(monitor: Monitor) -> Result<DisplayArea, String> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a correctly sized MONITORINFO that outlives the call.
    let ok = unsafe { GetMonitorInfoW(HMONITOR(monitor.as_raw_hmonitor()), &mut info) };
    if !ok.as_bool() {
        return Err("that display is no longer connected".into());
    }
    let rect = info.rcMonitor;
    Ok(DisplayArea {
        x: f64::from(rect.left),
        y: f64::from(rect.top),
        width: f64::from(rect.right - rect.left),
        height: f64::from(rect.bottom - rect.top),
    })
}

struct DxgiGrabber {
    id: u32,
    duplication: Option<DxgiDuplicationApi>,
}

impl DxgiGrabber {
    fn open(id: u32) -> Result<DxgiDuplicationApi, String> {
        follow();
        DxgiDuplicationApi::new_options(monitor(id)?, &[DxgiDuplicationFormat::Bgra8])
            .map_err(|e| e.to_string())
    }
}

impl Grabber for DxgiGrabber {
    fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
        let Some(duplication) = &mut self.duplication else {
            // Access stays lost while the UAC or lock screen is up: keep trying.
            match Self::open(self.id) {
                Ok(duplication) => self.duplication = Some(duplication),
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
            return Ok(false);
        };
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match duplication.acquire_next_frame(left.as_millis().max(1) as u32) {
                Ok(mut frame) => {
                    // Pointer-only updates leave the desktop image untouched.
                    if frame.frame_info().LastPresentTime == 0 {
                        if Instant::now() >= until {
                            return Ok(false);
                        }
                        continue;
                    }
                    let (width, height) = (frame.width() as usize, frame.height() as usize);
                    let mut buffer = frame.buffer().map_err(|e| e.to_string())?;
                    picture.width = width;
                    picture.height = height;
                    picture.stride = buffer.row_pitch() as usize;
                    picture.pixels.clear();
                    picture.pixels.extend_from_slice(buffer.as_raw_buffer());
                    return Ok(true);
                }
                Err(Error::Timeout) => return Ok(false),
                Err(Error::AccessLost) => break,
                Err(error) => return Err(error.to_string()),
            }
        }
        self.duplication = None;
        Ok(false)
    }
}

/// The factor for the white of SDR programs if this display is in HDR now.
fn hdr_scale(id: u32) -> Option<f32> {
    windows_hdr::hdr_scale(monitor(id).ok()?.as_raw_hmonitor())
}

/// A display in HDR, captured as FP16 and made SDR on the card. None for an
/// SDR display, so that it keeps its plain 8-bit capture, and when this
/// cannot be set up, as that is still better than no picture.
fn open_hdr(
    id: u32,
    config: EncoderConfig,
    stills: &Arc<Stills>,
) -> Option<(DxgiDuplicationApi, Encoder)> {
    let scale = hdr_scale(id)?;
    follow();
    let formats = [DxgiDuplicationFormat::Rgba16F, DxgiDuplicationFormat::Bgra8];
    let duplication = DxgiDuplicationApi::new_options(monitor(id).ok()?, &formats).ok()?;
    let encoder = open_encoder(&duplication, config, stills, Some(scale)).ok()?;
    Some((duplication, encoder))
}

fn open_encoder(
    duplication: &DxgiDuplicationApi,
    config: EncoderConfig,
    stills: &Arc<Stills>,
    hdr: Option<f32>,
) -> Result<Encoder, String> {
    let desc = duplication.duplication_desc();
    // The mode is the upright desktop; the image comes as the panel scans it.
    let quarter_turns = (desc.Rotation.0.max(1) - 1) as u32;
    let (mut width, mut height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
    if quarter_turns % 2 == 1 {
        std::mem::swap(&mut width, &mut height);
    }
    let source = Source {
        width,
        height,
        quarter_turns,
        hdr,
    };
    let events = stills.clone();
    Encoder::new(duplication.device(), source, config, move |frame| {
        events.emit(match frame {
            Ok(frame) => VideoEvent::Frame(frame),
            Err(error) => VideoEvent::Stopped(error),
        });
    })
}

/// Capture and encode on the graphics card until told to stop.
fn run_hardware(
    id: u32,
    first: (DxgiDuplicationApi, Encoder),
    config: EncoderConfig,
    controls: &Controls,
    gate: &Gate,
    stills: &Arc<Stills>,
) -> Result<(), String> {
    let interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));
    let started = Instant::now();
    let mut current = Some(first);
    while !controls.stopped() {
        let reopen = || {
            if let Some(pair) = open_hdr(id, config, stills) {
                return Ok(pair);
            }
            let duplication = DxgiGrabber::open(id)?;
            let encoder = open_encoder(&duplication, config, stills, None)?;
            Ok::<_, String>((duplication, encoder))
        };
        let Some((mut duplication, mut encoder)) = current.take().or_else(|| reopen().ok()) else {
            // Access stays lost while the UAC or lock screen is up.
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        // A new encoder starts over, so its first picture must be a keyframe.
        controls.set_keyframe_due(true);
        let (mut loaded, mut pending) = (false, false);
        // HDR can be switched while this runs.
        let mut watch =
            Watch::new(monitor(id).map_or(std::ptr::null_mut(), |m| m.as_raw_hmonitor()));
        let mut next = Instant::now();
        while !controls.stopped() {
            // Wake early for a picture that is only waiting for its turn.
            let wait = match next.checked_duration_since(Instant::now()) {
                Some(left) => left.min(interval),
                None if pending => Duration::from_millis(1),
                None => Duration::from_millis(10),
            };
            match duplication.acquire_next_frame(wait.as_millis() as u32) {
                Ok(frame) => {
                    // Pointer-only updates leave the desktop image untouched.
                    if frame.frame_info().LastPresentTime != 0 && encoder.load(frame.texture()) {
                        stills.changed();
                        (loaded, pending) = (true, true);
                    }
                }
                Err(Error::Timeout) => {}
                Err(Error::AccessLost) => break,
                Err(error) => return Err(error.to_string()),
            }
            match watch.poll() {
                Change::Same => {}
                Change::Scale(scale) => encoder.set_hdr_scale(scale),
                // Open again, as for a lost duplication.
                Change::Mode => break,
            }
            let keyframe = controls.keyframe_due();
            let now = Instant::now();
            // Held still: the colour of the picture the encoder last had.
            if loaded && !pending && !keyframe && stills.ready() {
                stills.offer(|| encoder.still().ok());
            }
            if !loaded || !(pending || keyframe) || now < next || !encoder.ready() {
                continue;
            }
            if !gate() {
                next = now + software::RETRY;
                continue;
            }
            // Keep the beat after a slightly late frame, but never catch up.
            next = (next + interval).max(now);
            if let Some(bitrate) = controls.take_bitrate() {
                encoder.set_bitrate(bitrate);
                stills.set_bitrate(bitrate);
            }
            if keyframe {
                controls.set_keyframe_due(false);
            }
            pending = false;
            encoder.encode(started.elapsed().as_micros() as u64, keyframe)?;
            stills.encoded();
        }
    }
    Ok(())
}

struct Loopback {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    fn start(sink: AudioSink) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::channel();
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("remote-audio".into())
            .spawn(move || {
                // SAFETY: COM is initialised for this thread, and every COM
                // object is released in `record` before it is torn down.
                unsafe {
                    let initialised = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    if let Err(error) = record(&flag, sink, &ready) {
                        let _ = ready.send(Err(error.to_string()));
                    }
                    if initialised {
                        CoUninitialize();
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        // Built first, so that a failed start still joins the thread.
        let loopback = Self {
            stop,
            thread: Some(thread),
        };
        started
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "starting the sound capture timed out".to_string())??;
        Ok(loopback)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Record the default output device until told to stop.
///
/// # Safety
/// COM must be initialised on the calling thread.
unsafe fn record(
    stop: &AtomicBool,
    mut sink: AudioSink,
    ready: &mpsc::Sender<Result<(), String>>,
) -> windows::core::Result<()> {
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device = unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole)? };
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // Windows converts from whatever the device really runs at.
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let buffer_100ns = 2_000_000;
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buffer_100ns,
            0,
            &format,
            None,
        )?;
    }
    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
    unsafe { client.Start()? };
    let _ = ready.send(Ok(()));
    while !stop.load(Ordering::Acquire) {
        while unsafe { capture.GetNextPacketSize()? } > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
            let len = frames as usize * 2;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                sink(&vec![0; len]);
            } else {
                // SAFETY: the buffer holds `frames` frames of the 16-bit
                // stereo format asked for, until ReleaseBuffer.
                sink(unsafe { std::slice::from_raw_parts(data.cast::<i16>(), len) });
            }
            unsafe { capture.ReleaseBuffer(frames)? };
        }
        // Loopback capture cannot signal events, so poll.
        std::thread::sleep(Duration::from_millis(5));
    }
    unsafe { client.Stop() }
}

fn system_cursor() -> Option<Cursor> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is correctly sized; system cursors are shared handles
    // that are never freed.
    unsafe {
        GetCursorInfo(&mut info).ok()?;
        if info.flags.0 & CURSOR_SHOWING.0 == 0 {
            return Some(Cursor::Name("none".into()));
        }
        let name = [
            (IDC_IBEAM, "text"),
            (IDC_HAND, "pointer"),
            (IDC_WAIT, "wait"),
            (IDC_APPSTARTING, "progress"),
            (IDC_CROSS, "crosshair"),
            (IDC_SIZEALL, "move"),
            (IDC_SIZEWE, "ew-resize"),
            (IDC_SIZENS, "ns-resize"),
            (IDC_SIZENWSE, "nwse-resize"),
            (IDC_SIZENESW, "nesw-resize"),
            (IDC_NO, "not-allowed"),
            (IDC_HELP, "help"),
        ]
        .into_iter()
        .find(|(id, _)| LoadCursorW(None, *id).is_ok_and(|c| c == info.hCursor))
        .map_or("default", |(_, name)| name);
        Some(Cursor::Name(name.into()))
    }
}

/// A black window over every screen that captures leave out and clicks pass
/// through. Windows ties a window to its thread, so it gets one.
struct Curtain {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Curtain {
    fn start() -> Result<Self, String> {
        let (ready, started) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("remote-privacy".into())
            .spawn(move || {
                // SAFETY: the window is created, pumped and destroyed here.
                unsafe {
                    let window = match draw_curtain() {
                        Ok(window) => window,
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let _ = ready.send(Ok(GetCurrentThreadId()));
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        DispatchMessageW(&message);
                    }
                    let _ = DestroyWindow(window);
                }
            })
            .map_err(|e| e.to_string())?;
        let thread_id = started.recv().map_err(|e| e.to_string())??;
        Ok(Self {
            thread_id,
            thread: Some(thread),
        })
    }
}

impl Drop for Curtain {
    fn drop(&mut self) {
        // SAFETY: the thread has a message queue, as it created a window.
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let (Ok(()), Some(thread)) = (posted, self.thread.take()) {
            let _ = thread.join();
        }
    }
}

/// # Safety
/// The calling thread must pump messages for the window afterwards.
unsafe fn draw_curtain() -> windows::core::Result<HWND> {
    unsafe {
        // The built-in static control with this style paints itself black.
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            None,
            WS_POPUP | WINDOW_STYLE(SS_BLACKRECT.0),
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            None,
            None,
            None,
            None,
        )?;
        // Excluded before it is shown: otherwise the controller goes dark too,
        // as on Windows versions before 10 2004, which refuse this.
        let hidden = SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)
            .and_then(|()| SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE));
        if let Err(error) = hidden {
            let _ = DestroyWindow(window);
            return Err(error);
        }
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        Ok(window)
    }
}

/// The mute switch of the default speakers, put back as it was.
struct Muted {
    /// The device, as the default may change meanwhile.
    device: String,
}

fn volume_of(device: Option<&str>) -> windows::core::Result<(IAudioEndpointVolume, String)> {
    // SAFETY: COM is initialised by `with_com`; every pointer is checked by
    // the bindings, and the id string is freed after being copied.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = match device {
            Some(id) => devices.GetDevice(&HSTRING::from(id))?,
            None => devices.GetDefaultAudioEndpoint(eRender, eConsole)?,
        };
        let raw = device.GetId()?;
        let id = raw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(raw.as_ptr().cast()));
        Ok((device.Activate(CLSCTX_ALL, None)?, id))
    }
}

/// COM on a thread of its own, so nothing has to outlive it.
fn with_com<T: Send>(work: impl FnOnce() -> windows::core::Result<T> + Send) -> Result<T, String> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: balanced on this short-lived thread; all interfaces
                // are released when `work` returns.
                unsafe {
                    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                    let result = work();
                    CoUninitialize();
                    result
                }
            })
            .join()
            .map_err(|_| "no_silence".to_string())?
            .map_err(|_| "no_silence".to_string())
    })
}

impl Muted {
    /// None if the user had already muted the sound.
    fn start() -> Result<Option<Self>, String> {
        with_com(|| {
            let (volume, device) = volume_of(None)?;
            // SAFETY: plain calls on a live interface.
            unsafe {
                if volume.GetMute()?.as_bool() {
                    return Ok(None);
                }
                volume.SetMute(true, std::ptr::null())?;
            }
            Ok(Some(Self { device }))
        })
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        let _ = with_com(|| {
            let (volume, _) = volume_of(Some(&self.device))?;
            // SAFETY: a plain call on a live interface.
            unsafe { volume.SetMute(false, std::ptr::null()) }
        });
    }
}

impl Platform for WindowsPlatform {
    fn silence(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(Muted::start()?))
    }

    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        // Dropped first: the cover still hides the picture meanwhile.
        let dim = super::dimming::enabled()
            .then(super::windows_dim::dim)
            .flatten();
        Ok(Box::new((dim, Curtain::start()?)))
    }

    fn cursor(&self) -> Option<Cursor> {
        follow();
        system_cursor()
    }

    fn locked(&self) -> Option<bool> {
        let mut info = PWSTR::null();
        let mut size = 0;
        // SAFETY: on success `info` points to a WTSINFOEXW, checked by size,
        // which is read before it is freed.
        unsafe {
            WTSQuerySessionInformationW(
                None,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut info,
                &mut size,
            )
            .ok()?;
            let found = (size as usize >= size_of::<WTSINFOEXW>()).then(|| {
                let info = &*info.0.cast::<WTSINFOEXW>();
                let session = &info.Data.WTSInfoExLevel1;
                // Nobody signed in yet: that screen wants a password as well.
                session.UserName[0] == 0 || session.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
            });
            WTSFreeMemory(info.0.cast());
            found
        }
    }

    fn unlock(&self, password: &str) -> Result<(), String> {
        // Windows keeps programs of the user away from its sign-in screen.
        if !UNATTENDED.load(Ordering::Acquire) {
            return Err("needs_unattended".into());
        }
        if self.locked() != Some(true) {
            return Err("not_locked".into());
        }
        let settle = Duration::from_millis(1500);
        if windows_sas::required() {
            windows_sas::press()?;
            std::thread::sleep(settle);
        }
        super::type_password(self, password, settle)
    }

    fn lock(&self) -> Result<(), String> {
        // SAFETY: takes no arguments and has no preconditions.
        unsafe { LockWorkStation() }.map_err(|e| e.to_string())
    }

    fn supports_colour(&self) -> bool {
        true
    }

    fn supports_hevc(&self) -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(windows_encoder::supports_hevc)
    }

    fn sizes(&self, display: u32) -> Vec<Size> {
        resolution::sizes(display)
    }

    fn resizer(&self, display: u32) -> Result<Box<dyn Resizer>, String> {
        resolution::open(display)
    }

    fn displays(&self) -> Result<Vec<Display>, String> {
        let primary = Monitor::primary().map_err(|e| e.to_string())?;
        let monitors = Monitor::enumerate().map_err(|e| e.to_string())?;
        monitors
            .into_iter()
            .enumerate()
            .map(|(index, monitor)| {
                let area = area(monitor)?;
                Ok(Display {
                    id: index as u32 + 1,
                    name: monitor
                        .name()
                        .unwrap_or_else(|_| format!("Display {}", index + 1)),
                    width: area.width as u32,
                    height: area.height as u32,
                    primary: monitor == primary,
                })
            })
            .collect()
    }

    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        let events = sink.clone();
        let stills = Arc::new(Stills::new(config, gate.clone(), sink.clone()));
        let stream = software::spawn(sink, move |controls| {
            if let Some(first) = open_hdr(display, config, &stills) {
                return run_hardware(display, first, config, controls, &gate, &stills);
            }
            let duplication = DxgiGrabber::open(display)?;
            match open_encoder(&duplication, config, &stills, None) {
                Ok(encoder) => {
                    let first = (duplication, encoder);
                    run_hardware(display, first, config, controls, &gate, &stills)
                }
                // No encoder on the card driving this display.
                Err(_) => {
                    let grabber = DxgiGrabber {
                        id: display,
                        duplication: Some(duplication),
                    };
                    software::run(grabber, config, controls, &gate, &events)
                }
            }
        })?;
        Ok(Box::new(stream))
    }

    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
        Ok(Box::new(Injector::new(area(monitor(display)?)?)?))
    }

    fn area(&self, display: u32) -> Result<DisplayArea, String> {
        area(monitor(display)?)
    }

    fn start_audio(&self, sink: AudioSink) -> Result<AudioStream, String> {
        Ok(Box::new(Loopback::start(sink)?))
    }

    fn mic_support(&self) -> crate::remote::mic::Support {
        super::mic_windows::support()
    }

    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        Ok(Box::new(super::mic_windows::CableMic::start()?))
    }

    fn extra_screen_support(&self) -> bool {
        super::extra_screen_windows::available()
    }

    fn add_extra_screen(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(super::extra_screen_windows::ExtraScreen::add()?))
    }
}

impl InputSink for Injector {
    fn apply(&mut self, message: &Control) -> Result<(), String> {
        follow();
        if let Control::Key { code, down: true } = message {
            // Windows would ignore the keys.
            if code == "Delete" && self.holds_ctrl_alt() {
                return windows_sas::press();
            }
        }
        Injector::apply(self, message)
    }
}
