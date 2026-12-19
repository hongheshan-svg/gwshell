//! Ctrl+Alt+Del. Windows ignores it when a program types it, so that nobody can
//! fake a sign-in screen. Only a service may ask for it, with `SendSAS`.
//!
//! The host process is not the service itself: it sets an event that only the
//! system and administrators can open, and the service does the rest.

use std::sync::OnceLock;
use std::time::Duration;
use windows::core::{s, w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_DWORD,
    RRF_RT_REG_DWORD,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
};

const POLICIES: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
const WINLOGON: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon");
/// Who may ask for Ctrl+Alt+Del: 0 nobody, 1 services, 2 accessibility
/// programs, 3 both. Nobody, if it is not there.
const GENERATION: PCWSTR = w!("SoftwareSASGeneration");
static SERVICES: u32 = 1;

/// The event, as a number: handles are not `Sync`.
static REQUEST: OnceLock<isize> = OnceLock::new();

fn number(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let (mut value, mut size) = (0u32, size_of::<u32>() as u32);
    // SAFETY: the buffer is as long as stated, and only a DWORD is accepted.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    read.is_ok().then_some(value)
}

/// Whether the sign-in screen waits for Ctrl+Alt+Del before anything else.
pub fn required() -> bool {
    let name = w!("DisableCAD");
    number(POLICIES, name).or_else(|| number(WINLOGON, name)) == Some(0)
}

/// Whether the administrator has ruled it out, rather than never decided.
fn forbidden(policy: Option<u32>) -> bool {
    policy.is_some_and(|who| who & SERVICES == 0)
}

/// In the host: ask the service for it.
pub fn press() -> Result<(), String> {
    let request = REQUEST.get().ok_or("sas_unattended")?;
    if forbidden(number(POLICIES, GENERATION)) {
        return Err("sas_forbidden".into());
    }
    // SAFETY: the event stays open for as long as this process lives.
    unsafe { SetEvent(HANDLE(*request as *mut _)) }.map_err(|e| format!("sas_failed: {e}"))
}

/// In the host: use the event the service has made.
pub fn connect(event: &str) -> Result<(), String> {
    // SAFETY: the name outlives the call.
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(event)) };
    let _ = REQUEST.set(event.map_err(|e| e.to_string())?.0 as isize);
    Ok(())
}

/// In the service: answer requests from now on. Returns the event's name.
pub fn listen(log: fn(&str)) -> Result<String, String> {
    let name = format!("Global\\GWShellRemote-{}", uuid::Uuid::new_v4());
    // SAFETY: the name outlives the call. Made by LocalSystem, the event is
    // closed to normal users.
    let event = unsafe {
        let event = CreateEventW(None, false, false, &HSTRING::from(&name));
        let event = event.map_err(|e| e.to_string())?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err("the event is somebody else's".into());
        }
        event.0 as isize
    };
    std::thread::spawn(move || loop {
        // SAFETY: the event is never closed.
        if unsafe { WaitForSingleObject(HANDLE(event as *mut _), INFINITE) } != WAIT_OBJECT_0 {
            return;
        }
        match send() {
            Ok(()) => log("sent Ctrl+Alt+Del"),
            Err(error) => log(&format!("Ctrl+Alt+Del: {error}")),
        }
    });
    Ok(name)
}

/// Allows it for the moment, where nobody has decided on that.
struct Permit;

impl Permit {
    fn get() -> Result<Option<Self>, String> {
        match number(POLICIES, GENERATION) {
            policy if forbidden(policy) => Err("not allowed by the administrator".into()),
            Some(_) => Ok(None),
            None => {
                // SAFETY: the value is a DWORD of the stated size.
                let written = unsafe {
                    RegSetKeyValueW(
                        HKEY_LOCAL_MACHINE,
                        POLICIES,
                        GENERATION,
                        REG_DWORD.0,
                        Some((&raw const SERVICES).cast()),
                        size_of::<u32>() as u32,
                    )
                };
                written.ok().map_err(|e| e.to_string())?;
                Ok(Some(Self))
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // SAFETY: constant, NUL-terminated names.
        let _ = unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, POLICIES, GENERATION) };
    }
}

fn send() -> Result<(), String> {
    // Not linked to: some editions lack it, and the app has to start there.
    // SAFETY: only a library of the system itself is loaded, and the function
    // has this signature, with a BOOL that is true for a program of the user.
    let send_sas = unsafe {
        let library = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|e| e.to_string())?;
        let address = GetProcAddress(library, s!("SendSAS")).ok_or("no SendSAS")?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(i32)>(
            address,
        )
    };
    let _permit = Permit::get()?;
    // SAFETY: as above.
    unsafe { send_sas(0) };
    // Windows looks at the policy a little later.
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_decision_against_it_counts_as_one() {
        let policies = [None, Some(0), Some(1), Some(2), Some(3)];
        let forbidden = policies.map(forbidden);
        assert_eq!(forbidden, [false, true, false, true, false]);
    }

    #[test]
    fn without_the_service_there_is_none() {
        assert_eq!(press(), Err("sas_unattended".into()));
    }
}
