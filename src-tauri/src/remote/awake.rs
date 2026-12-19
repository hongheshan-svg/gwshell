//! Keeps this computer from falling asleep while it has to be reachable.

/// Ends the request when dropped, or when the app dies.
pub struct Awake {
    #[cfg(unix)]
    _helper: Helper,
    #[cfg(windows)]
    _request: Request,
}

#[cfg(unix)]
struct Helper(std::process::Child);

#[cfg(unix)]
impl Drop for Helper {
    fn drop(&mut self) {
        // Closing its input ends the Linux helper; `caffeinate` needs a push.
        drop(self.0.stdin.take());
        #[cfg(target_os = "macos")]
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Awake {
    /// With `screen`, the picture stays on as well and is woken up now.
    #[cfg(target_os = "macos")]
    pub fn start(screen: bool) -> Option<Self> {
        use std::process::Command;
        let tool = "/usr/bin/caffeinate";
        if screen {
            if let Ok(mut nudge) = Command::new(tool).args(["-u", "-t", "1"]).spawn() {
                std::thread::spawn(move || nudge.wait());
            }
        }
        let helper = Command::new(tool)
            .arg(if screen { "-di" } else { "-i" })
            .args(["-w", &std::process::id().to_string()])
            .spawn()
            .ok()?;
        Some(Self {
            _helper: Helper(helper),
        })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn start(_screen: bool) -> Option<Self> {
        // `cat` ends with us: its input closes.
        let helper = std::process::Command::new("systemd-inhibit")
            .args(["--what=idle:sleep", "--who=GWShell", "--why=Remote control"])
            .arg("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        Some(Self {
            _helper: Helper(helper),
        })
    }

    #[cfg(windows)]
    pub fn start(screen: bool) -> Option<Self> {
        Some(Self {
            _request: Request::new(screen).ok()?,
        })
    }
}

#[cfg(windows)]
struct Request(windows::Win32::Foundation::HANDLE);

// SAFETY: a power request handle may be used and closed from any thread.
#[cfg(windows)]
unsafe impl Send for Request {}

#[cfg(windows)]
impl Request {
    fn new(screen: bool) -> windows::core::Result<Self> {
        use windows::core::{w, PWSTR};
        use windows::Win32::System::Power::{
            PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
            PowerSetRequest,
        };
        use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
        use windows::Win32::System::Threading::{
            POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
        };
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(w!("GWShell remote control").as_ptr().cast_mut()),
            },
        };
        // SAFETY: `context` and its constant string outlive the call, which
        // copies them; the handle is owned by the result.
        unsafe {
            let request = Self(PowerCreateRequest(&context)?);
            PowerSetRequest(request.0, PowerRequestSystemRequired)?;
            if screen {
                PowerSetRequest(request.0, PowerRequestDisplayRequired)?;
            }
            Ok(request)
        }
    }
}

#[cfg(windows)]
impl Drop for Request {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and closed only here.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn the_system_is_asked_to_stay_awake_until_the_end() {
        let awake = Awake::start(false).unwrap();
        let pid = awake._helper.0.id().to_string();
        let mine = || {
            let list = std::process::Command::new("/usr/bin/pmset")
                .args(["-g", "assertions"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&list.stdout).contains(&format!("pid {pid}(caffeinate)"))
        };
        let started = std::time::Instant::now();
        while !mine() {
            assert!(started.elapsed().as_secs() < 10, "no assertion appeared");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(awake);
        assert!(!mine());
    }
}
