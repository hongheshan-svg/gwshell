//! The controller's microphone on Windows: played into a virtual audio cable
//! that is already installed, such as VB-CABLE. Programs pick the other end
//! of it as their microphone. Nothing is installed or downloaded here, and
//! the cable is no default device, so the sound capture never hears it.

use crate::remote::mic::{find_cable, suggestion, Speaker, Support, WINDOWS_CABLES};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

/// 40 ms of both channels: more waiting than this is too late to be heard.
const MOST_WAITING: usize = 48 * 40 * 2;

/// The active output devices with their names.
///
/// # Safety
/// COM must be initialised on the calling thread.
unsafe fn outputs() -> windows::core::Result<Vec<(IMMDevice, String)>> {
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let list = unsafe { devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
    let mut found = Vec::new();
    for at in 0..unsafe { list.GetCount()? } {
        let device = unsafe { list.Item(at)? };
        let name = unsafe {
            let properties = device.OpenPropertyStore(STGM_READ)?;
            properties.GetValue(&PKEY_Device_FriendlyName)?.to_string()
        };
        found.push((device, name));
    }
    Ok(found)
}

pub fn support() -> Support {
    // SAFETY: COM is initialised for this call and the devices are released
    // before it is torn down.
    let names = unsafe {
        let initialised = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let names: Vec<String> = outputs()
            .map(|found| found.into_iter().map(|(_, name)| name).collect())
            .unwrap_or_default();
        if initialised {
            CoUninitialize();
        }
        names
    };
    match find_cable(WINDOWS_CABLES, &names) {
        Some((_, name)) => Support {
            available: true,
            name,
        },
        None => Support {
            available: false,
            name: suggestion(WINDOWS_CABLES).into(),
        },
    }
}

pub struct CableMic {
    pieces: mpsc::SyncSender<Vec<i16>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CableMic {
    pub fn start() -> Result<Self, String> {
        let (pieces, queue) = mpsc::sync_channel(16);
        let (ready, started) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("remote-mic".into())
            .spawn(move || {
                // SAFETY: COM is initialised for this thread, and every COM
                // object is released in `render` before it is torn down.
                unsafe {
                    let initialised = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    if let Err(error) = render(&flag, &queue, &ready) {
                        let _ = ready.send(Err(error.to_string()));
                    }
                    if initialised {
                        CoUninitialize();
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        // Built first, so that a failed start still joins the thread.
        let mic = Self {
            pieces,
            stop,
            thread: Some(thread),
        };
        started
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "starting the microphone timed out".to_string())??;
        Ok(mic)
    }
}

impl Speaker for CableMic {
    fn play(&mut self, samples: &[i16]) {
        // Full means the cable is behind: this piece is late already.
        let _ = self.pieces.try_send(samples.to_vec());
    }
}

impl Drop for CableMic {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Play what comes in into the cable until told to stop.
///
/// # Safety
/// COM must be initialised on the calling thread.
unsafe fn render(
    stop: &AtomicBool,
    queue: &mpsc::Receiver<Vec<i16>>,
    ready: &mpsc::Sender<Result<(), String>>,
) -> windows::core::Result<()> {
    let names: Vec<String> = unsafe { outputs()? }
        .iter()
        .map(|(_, n)| n.clone())
        .collect();
    let Some((at, _)) = find_cable(WINDOWS_CABLES, &names) else {
        let _ = ready.send(Err("no virtual audio cable".into()));
        return Ok(());
    };
    let device = unsafe { outputs()? }.swap_remove(at).0;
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
    // Windows converts to whatever the cable really runs at.
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &format, None)?;
    }
    let out: IAudioRenderClient = unsafe { client.GetService()? };
    let room = unsafe { client.GetBufferSize()? };
    unsafe { client.Start()? };
    let _ = ready.send(Ok(()));
    let mut waiting: VecDeque<i16> = VecDeque::new();
    while !stop.load(Ordering::Acquire) {
        if let Ok(piece) = queue.recv_timeout(Duration::from_millis(5)) {
            waiting.extend(piece);
        }
        while let Ok(piece) = queue.try_recv() {
            waiting.extend(piece);
        }
        // Old sound is dropped, never queued up.
        if waiting.len() > MOST_WAITING {
            waiting.drain(..waiting.len() - MOST_WAITING);
        }
        let used = unsafe { client.GetCurrentPadding()? };
        let frames = (room.saturating_sub(used) as usize).min(waiting.len() / 2);
        if frames == 0 {
            continue;
        }
        let data = unsafe { out.GetBuffer(frames as u32)? };
        // SAFETY: the buffer holds `frames` frames of the 16-bit stereo
        // format asked for, until ReleaseBuffer.
        let target = unsafe { std::slice::from_raw_parts_mut(data.cast::<i16>(), frames * 2) };
        for (to, from) in target.iter_mut().zip(waiting.drain(..frames * 2)) {
            *to = from;
        }
        unsafe { out.ReleaseBuffer(frames as u32, 0)? };
    }
    unsafe { client.Stop() }
}
