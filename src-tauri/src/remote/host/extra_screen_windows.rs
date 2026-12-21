//! A screen that is not there, for the controller to use as a second one:
//! made by the Parsec Virtual Display driver when it is installed already
//! (github.com/nomi-san/parsec-vdd, also part of the Parsec app). Windows
//! only takes signed display drivers, so nothing is installed here.
//!
//! The driver drops its screens unless it hears from us every 100 ms, so a
//! screen goes away by itself should the app die.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResultEx, OVERLAPPED};

/// The driver's adapter, {00b41627-04c4-429e-a26e-0265cf50c8fa}.
const ADAPTER: GUID = GUID::from_u128(0x00b41627_04c4_429e_a26e_0265cf50c8fa);
const ADD: u32 = 0x0022_e004;
const REMOVE: u32 = 0x0022_a008;
const UPDATE: u32 = 0x0022_a00c;
/// Well below the driver's 100 ms.
const KEEP_ALIVE: Duration = Duration::from_millis(50);

/// Whether the driver is there to make a screen.
pub fn available() -> bool {
    Device::open().is_some()
}

struct Device(HANDLE);

// SAFETY: a device handle may be used from any thread; the driver gets one
// request at a time, each waited for.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    fn open() -> Option<Self> {
        // SAFETY: plain SetupAPI calls on buffers sized as the API says; the
        // list is destroyed on every way out.
        unsafe {
            let list = SetupDiGetClassDevsW(
                Some(&ADAPTER),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
            .ok()?;
            let mut found = None;
            let mut at = 0;
            loop {
                let mut interface = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInterfaces(list, None, &ADAPTER, at, &mut interface).is_err() {
                    break;
                }
                at += 1;
                let mut size = 0;
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    list,
                    &interface,
                    None,
                    0,
                    Some(&mut size),
                    None,
                );
                // u64 for the alignment the structure needs.
                let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
                let detail = buffer
                    .as_mut_ptr()
                    .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    list,
                    &interface,
                    Some(detail),
                    size,
                    None,
                    None,
                )
                .is_err()
                {
                    continue;
                }
                let path = PCWSTR((*detail).DevicePath.as_ptr());
                let opened = CreateFileW(
                    path,
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED | FILE_FLAG_WRITE_THROUGH,
                    None,
                );
                if let Ok(handle) = opened {
                    if !handle.is_invalid() {
                        found = Some(Device(handle));
                        break;
                    }
                }
            }
            let _ = SetupDiDestroyDeviceInfoList(list);
            found
        }
    }

    /// One request, waited for up to five seconds; the driver's answer.
    fn ask(&self, code: u32, data: &[u8]) -> Option<u32> {
        let mut input = [0u8; 32];
        input[..data.len()].copy_from_slice(data);
        let mut output = 0u32;
        // SAFETY: the event and buffers outlive the request, which is waited
        // for (or the handle closed) before they go.
        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR::null()).ok()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let _ = DeviceIoControl(
                self.0,
                code,
                Some(input.as_ptr().cast()),
                input.len() as u32,
                Some((&mut output as *mut u32).cast()),
                size_of::<u32>() as u32,
                None,
                Some(&mut overlapped),
            );
            let mut moved = 0;
            let done = GetOverlappedResultEx(self.0, &overlapped, &mut moved, 5000, false);
            let _ = CloseHandle(event);
            done.ok().map(|_| output)
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: opened by us and closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// A screen made for this session; gone when dropped.
pub struct ExtraScreen {
    device: Arc<Device>,
    index: u16,
    running: Arc<AtomicBool>,
    keeper: Option<JoinHandle<()>>,
}

impl ExtraScreen {
    pub fn add() -> Result<Self, String> {
        let device = Arc::new(Device::open().ok_or("no_extra_screen_driver")?);
        let index = device.ask(ADD, &[]).ok_or("extra_screen_failed")?;
        let index = u16::try_from(index).map_err(|_| "extra_screen_failed")?;
        device.ask(UPDATE, &[]);
        let running = Arc::new(AtomicBool::new(true));
        let (alive, keeping) = (device.clone(), running.clone());
        let keeper = std::thread::Builder::new()
            .name("remote-extra-screen".into())
            .spawn(move || {
                while keeping.load(Ordering::Acquire) {
                    alive.ask(UPDATE, &[]);
                    std::thread::sleep(KEEP_ALIVE);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            device,
            index,
            running,
            keeper: Some(keeper),
        })
    }
}

impl Drop for ExtraScreen {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
        // The driver wants the number big-endian.
        self.device.ask(REMOVE, &self.index.to_be_bytes());
        self.device.ask(UPDATE, &[]);
    }
}
