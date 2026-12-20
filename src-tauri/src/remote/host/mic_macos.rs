//! The controller's microphone on macOS: played into a virtual audio device
//! that is already installed, such as BlackHole, which programs then pick as
//! their microphone. Nothing is installed or downloaded here. Playing needs
//! no permission, and the sound capture leaves this app's own sound out, so
//! it never comes back to the controller.

use crate::remote::mic::{find_cable, suggestion, Speaker, Support, MACOS_CABLES};
use objc2_core_audio::{
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreams,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectPropertyAddress,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::{CFRetained, CFString};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

/// 40 ms of both channels: more waiting than this is too late to be heard.
const MOST_WAITING: usize = 48 * 40 * 2;

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Size in bytes of a property, 0 if it is not there.
fn size_of_property(object: u32, mut at: AudioObjectPropertyAddress) -> u32 {
    let mut size = 0u32;
    // SAFETY: both pointers are to live locals.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&mut at),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if status == 0 {
        size
    } else {
        0
    }
}

/// A property of a fixed size.
fn property<T: Copy + Default>(object: u32, mut at: AudioObjectPropertyAddress) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: `value` has room for `size` bytes, which is what is passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut at),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    (status == 0).then_some(value)
}

/// Every device that can play something, with its name.
fn outputs() -> Vec<(u32, String)> {
    let at = address(
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    );
    let system = kAudioObjectSystemObject as u32;
    let mut ids = vec![0u32; size_of_property(system, at) as usize / size_of::<u32>()];
    let mut size = (ids.len() * size_of::<u32>()) as u32;
    let mut query = at;
    // SAFETY: `ids` has room for `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            system,
            NonNull::from(&mut query),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(ids.as_mut_ptr().cast()).unwrap_or(NonNull::dangling()),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    ids.truncate(size as usize / size_of::<u32>());
    ids.into_iter()
        .filter(|id| {
            let streams = address(kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput);
            size_of_property(*id, streams) > 0
        })
        .filter_map(|id| {
            let name = address(kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal);
            let raw: *const CFString = property(id, name).unwrap_or(std::ptr::null());
            // SAFETY: the property is returned retained, which `CFRetained`
            // releases.
            let name = unsafe { CFRetained::from_raw(NonNull::new(raw.cast_mut())?) };
            Some((id, name.to_string()))
        })
        .collect()
}

pub fn support() -> Support {
    let names: Vec<String> = outputs().into_iter().map(|(_, name)| name).collect();
    match find_cable(MACOS_CABLES, &names) {
        Some((_, name)) => Support {
            available: true,
            name,
        },
        None => Support {
            available: false,
            name: suggestion(MACOS_CABLES).into(),
        },
    }
}

/// Resample 48 kHz stereo to the device's rate and channels. Returns nothing
/// but zeros while there is too little, which is what an underrun sounds like.
fn fill(
    queue: &mut VecDeque<i16>,
    position: &mut f64,
    step: f64,
    out: &mut [f32],
    channels: usize,
) {
    for frame in out.chunks_mut(channels.max(1)) {
        if queue.len() < 4 {
            frame.fill(0.0);
            *position = 0.0;
            continue;
        }
        let part = *position as f32;
        for (channel, sample) in frame.iter_mut().enumerate() {
            *sample = if channel < 2 {
                let (a, b) = (f32::from(queue[channel]), f32::from(queue[2 + channel]));
                (a + (b - a) * part) / 32768.0
            } else {
                0.0
            };
        }
        *position += step;
        while *position >= 1.0 && queue.len() >= 4 {
            queue.drain(..2);
            *position -= 1.0;
        }
    }
}

/// What the device's thread works with.
struct Playback {
    queue: Arc<Mutex<VecDeque<i16>>>,
    /// Source frames used per output frame.
    step: f64,
    position: f64,
}

/// Called by the device for each cycle, on its own thread.
unsafe extern "C-unwind" fn render(
    _device: u32,
    _now: NonNull<AudioTimeStamp>,
    _input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    data: *mut c_void,
) -> i32 {
    // SAFETY: `data` is the `Playback` that `CableMic` keeps alive until the
    // device is stopped, and only this thread uses it.
    let Some(playback) = (unsafe { data.cast::<Playback>().as_mut() }) else {
        return 0;
    };
    // SAFETY: the device gives a list of `mNumberBuffers` buffers.
    let buffers = unsafe {
        let list = output.as_ptr();
        let first = std::ptr::addr_of_mut!((*list).mBuffers).cast::<AudioBuffer>();
        std::slice::from_raw_parts(first, (*list).mNumberBuffers as usize)
    };
    for (at, buffer) in buffers.iter().enumerate() {
        if buffer.mData.is_null() {
            continue;
        }
        let samples = buffer.mDataByteSize as usize / size_of::<f32>();
        // SAFETY: the buffer holds `mDataByteSize` bytes of 32-bit floats.
        let out = unsafe { std::slice::from_raw_parts_mut(buffer.mData.cast::<f32>(), samples) };
        match playback.queue.try_lock() {
            Some(mut queue) if at == 0 => fill(
                &mut queue,
                &mut playback.position,
                playback.step,
                out,
                buffer.mNumberChannels as usize,
            ),
            _ => out.fill(0.0),
        }
    }
    0
}

pub struct CableMic {
    device: u32,
    id: AudioDeviceIOProcID,
    queue: Arc<Mutex<VecDeque<i16>>>,
    playback: *mut Playback,
}

// SAFETY: the raw pointer is only used by the device's thread until `Drop`
// has stopped it, and then freed once.
unsafe impl Send for CableMic {}

impl CableMic {
    pub fn start() -> Result<Self, String> {
        let found = outputs();
        let names: Vec<String> = found.iter().map(|(_, name)| name.clone()).collect();
        let (at, _) = find_cable(MACOS_CABLES, &names).ok_or("no virtual audio cable")?;
        let device = found[at].0;
        let rate = property::<f64>(
            device,
            address(
                kAudioDevicePropertyNominalSampleRate,
                kAudioObjectPropertyScopeGlobal,
            ),
        )
        .filter(|rate| *rate >= 8000.0)
        .unwrap_or(48_000.0);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let playback = Box::into_raw(Box::new(Playback {
            queue: queue.clone(),
            step: 48_000.0 / rate,
            position: 0.0,
        }));
        let mut id: AudioDeviceIOProcID = None;
        // SAFETY: `playback` stays valid until `Drop` has stopped the device.
        let created = unsafe {
            AudioDeviceCreateIOProcID(
                device,
                Some(render),
                playback.cast(),
                NonNull::from(&mut id),
            )
        };
        // SAFETY: as above; started only once created.
        let started = if created == 0 {
            unsafe { AudioDeviceStart(device, id) }
        } else {
            created
        };
        let mic = Self {
            device,
            id,
            queue,
            playback,
        };
        if started != 0 {
            // Dropping tells the device to stop only what was created.
            return Err(format!(
                "the virtual audio cable would not start: {started}"
            ));
        }
        Ok(mic)
    }
}

impl Speaker for CableMic {
    fn play(&mut self, samples: &[i16]) {
        let mut queue = self.queue.lock();
        queue.extend(samples);
        // Old sound is dropped, never queued up.
        if queue.len() > MOST_WAITING {
            let extra = queue.len() - MOST_WAITING;
            queue.drain(..extra & !1);
        }
    }
}

impl Drop for CableMic {
    fn drop(&mut self) {
        // SAFETY: the device and procedure are the ones made in `start`; after
        // stopping, nothing uses `playback` any more.
        unsafe {
            if self.id.is_some() {
                AudioDeviceStop(self.device, self.id);
                AudioDeviceDestroyIOProcID(self.device, self.id);
            }
            drop(Box::from_raw(self.playback));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(frames: usize) -> VecDeque<i16> {
        (0..frames as i16)
            .flat_map(|i| [i * 100, -i * 100])
            .collect()
    }

    #[test]
    fn the_same_rate_passes_samples_on() {
        let mut waiting = queue(10);
        let (mut position, mut out) = (0.0, [0.0f32; 8]);
        fill(&mut waiting, &mut position, 1.0, &mut out, 2);
        assert!((out[2] - 100.0 / 32768.0).abs() < 1e-6);
        assert!((out[3] + 100.0 / 32768.0).abs() < 1e-6);
        assert_eq!(waiting.len(), 12);
    }

    #[test]
    fn a_lower_rate_uses_more_of_the_source_and_more_channels_stay_silent() {
        let mut waiting = queue(100);
        let (mut position, mut out) = (0.0, [1.0f32; 4 * 44]);
        fill(&mut waiting, &mut position, 48.0 / 44.1, &mut out, 4);
        // 44 frames out took about 48 in.
        let used = 100 - waiting.len() / 2;
        assert!((47..=48).contains(&used), "{used}");
        assert!(out.chunks(4).all(|f| f[2] == 0.0 && f[3] == 0.0));
    }

    #[test]
    fn nothing_waiting_is_silence() {
        let mut waiting = VecDeque::new();
        let (mut position, mut out) = (0.5, [1.0f32; 6]);
        fill(&mut waiting, &mut position, 1.0, &mut out, 2);
        assert_eq!(out, [0.0; 6]);
        assert_eq!(position, 0.0);
    }
}
