//! Following the screen to the sign-in and UAC desktops.
//!
//! Windows ties capturing and input to the desktop a thread belongs to. Only
//! the unattended service may switch; for the app all this does nothing.

use super::UNATTENDED;
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};

const GENERIC_ALL: u32 = 0x1000_0000;
const CHECK_EVERY: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Current {
    desktop: Option<HDESK>,
    name: Vec<u16>,
    checked: Option<Instant>,
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::default();
}

fn name_of(desktop: HDESK) -> Vec<u16> {
    let mut name = [0u16; 64];
    let mut used = 0;
    // SAFETY: the buffer is as long as stated, and the handle is open.
    let read = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            Some(&mut used),
        )
    };
    match read {
        Ok(()) => name[..(used as usize / 2).min(name.len())].to_vec(),
        Err(_) => Vec::new(),
    }
}

/// Move this thread to the desktop now on screen. The thread must not own
/// windows or hooks.
pub fn follow() {
    if !UNATTENDED.load(Ordering::Acquire) {
        return;
    }
    CURRENT.with_borrow_mut(|current| {
        if current.checked.is_some_and(|at| at.elapsed() < CHECK_EVERY) {
            return;
        }
        current.checked = Some(Instant::now());
        // SAFETY: each opened desktop is closed once: either right here, or
        // after the thread has moved on to the next one.
        unsafe {
            let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL);
            let Ok(shown) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) else {
                return;
            };
            let name = name_of(shown);
            if (current.desktop.is_some() && name == current.name)
                || SetThreadDesktop(shown).is_err()
            {
                let _ = CloseDesktop(shown);
                return;
            }
            current.name = name;
            if let Some(previous) = current.desktop.replace(shown) {
                let _ = CloseDesktop(previous);
            }
        }
    });
}
