//! Monitor brightness through DDC/CI (VESA MCCS, feature 0x10). Only the
//! brightness is touched, never the power: monitors switched off that way
//! may not wake again by software, and some leave the system, which would
//! end the capture. Laptop panels do not speak DDC/CI and are left alone
//! (no WMI path here).

use super::dimming::{FileJournal, Panels};
use parking_lot::{Condvar, Mutex};
use windows::core::BOOL;
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
    PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{HANDLE, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};

/// Whether somebody works with the monitors and the journal. A restore that
/// hangs may still be at it when the next privacy screen starts, and would
/// then overwrite the values that one saved.
static BUSY: Mutex<bool> = Mutex::new(false);
static FREE: Condvar = Condvar::new();

/// VCP code of the backlight brightness.
const BRIGHTNESS: u8 = 0x10;

pub struct Ddc {
    /// The handles as numbers, which may cross threads, unlike pointers.
    open: Vec<(String, isize)>,
}

impl Ddc {
    /// Waits until no other one is left.
    pub fn new() -> Self {
        let mut busy = BUSY.lock();
        while *busy {
            FREE.wait(&mut busy);
        }
        *busy = true;
        Self { open: Vec::new() }
    }

    fn close(&mut self) {
        for (_, raw) in self.open.drain(..) {
            let monitor = PHYSICAL_MONITOR {
                hPhysicalMonitor: HANDLE(raw as *mut _),
                ..Default::default()
            };
            // SAFETY: the handle came from GetPhysicalMonitorsFromHMONITOR.
            let _ = unsafe { DestroyPhysicalMonitors(&[monitor]) };
        }
    }

    fn handle(&self, id: &str) -> Option<HANDLE> {
        self.open
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, raw)| HANDLE(*raw as *mut _))
    }
}

impl Drop for Ddc {
    fn drop(&mut self) {
        self.close();
        *BUSY.lock() = false;
        FREE.notify_one();
    }
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, into: LPARAM) -> BOOL {
    // SAFETY: `into` is the Vec passed by `monitors`, alive during the call.
    let found = unsafe { &mut *(into.0 as *mut Vec<HMONITOR>) };
    found.push(monitor);
    BOOL::from(true)
}

fn monitors() -> Vec<HMONITOR> {
    let mut found: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes to `found`, which outlives the call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut found as *mut Vec<HMONITOR> as isize),
        );
    }
    found
}

fn name_of(monitor: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: a correctly sized MONITORINFOEXW that outlives the call.
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) };
    ok.as_bool().then(|| {
        String::from_utf16_lossy(&info.szDevice)
            .trim_end_matches('\0')
            .to_string()
    })
}

impl Panels for Ddc {
    fn list(&mut self) -> Vec<String> {
        // Handles of a changed setup may be stale, so start over.
        self.close();
        for monitor in monitors() {
            let Some(device) = name_of(monitor) else {
                continue;
            };
            let mut count = 0;
            // SAFETY: plain calls with a buffer of the size Windows asked for.
            let physical = unsafe {
                if GetNumberOfPhysicalMonitorsFromHMONITOR(monitor, &mut count).is_err()
                    || count == 0
                {
                    continue;
                }
                let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
                if GetPhysicalMonitorsFromHMONITOR(monitor, &mut physical).is_err() {
                    continue;
                }
                physical
            };
            for (index, one) in physical.into_iter().enumerate() {
                // A copy: the struct is packed.
                let description = one.szPhysicalMonitorDescription;
                let text = String::from_utf16_lossy(&description);
                let raw = one.hPhysicalMonitor.0 as isize;
                let id = format!("{device}#{index}:{}", text.trim_end_matches('\0'));
                self.open.push((id, raw));
            }
        }
        self.open.iter().map(|(id, _)| id.clone()).collect()
    }

    fn brightness(&mut self, id: &str) -> Option<u32> {
        let handle = self.handle(id)?;
        let (mut current, mut most) = (0u32, 0u32);
        // SAFETY: both outputs are valid for the call.
        let ok = unsafe {
            GetVCPFeatureAndVCPFeatureReply(handle, BRIGHTNESS, None, &mut current, Some(&mut most))
        };
        // A monitor without DDC/CI says no, or a maximum of 0.
        (ok != 0 && most > 0).then_some(current)
    }

    fn set_brightness(&mut self, id: &str, value: u32) -> Result<(), String> {
        let handle = self.handle(id).ok_or("monitor gone")?;
        // SAFETY: a plain call on a handle that is still open.
        let ok = unsafe { SetVCPFeature(handle, BRIGHTNESS, value) };
        if ok == 0 {
            return Err("the monitor refused".into());
        }
        Ok(())
    }
}

pub fn journal() -> Option<FileJournal> {
    FileJournal::new()
}

/// Dim the monitors until dropped; None when no journal can be kept, as
/// nothing may change without a way back.
pub fn dim() -> Option<super::dimming::Dimming> {
    super::dimming::Dimming::start(Ddc::new, journal()?)
}

/// After a crash: put back what an earlier run left dim.
pub fn recover() {
    let Some(journal) = journal() else { return };
    let _ = std::thread::Builder::new()
        .name("remote-dim-recover".into())
        .spawn(move || {
            super::dimming::restore_all(&mut Ddc::new(), &journal, super::dimming::unix_now());
        });
}
