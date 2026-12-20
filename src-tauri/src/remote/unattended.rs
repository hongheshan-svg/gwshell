//! Control without anyone signed in: a Windows service that keeps a host
//! running in whichever session owns the screen.
//!
//! The service runs as LocalSystem, because only that account may open the
//! sign-in and UAC desktops. What keeps it from being a way up for others:
//! - it runs its own copy of the program from Program Files, which only
//!   administrators can change;
//! - its settings live in a folder only administrators and the system can read;
//! - it never serves files (see `serve`), which would be everyone's files.
//!
//! The app itself is not elevated. It starts this program again with
//! administrator rights to install or remove the service.

use super::servers::Servers;
use serde::{Deserialize, Serialize};

/// Everything the service needs to know, handed over on installation.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Setup {
    pub code: String,
    pub password: String,
    pub sync_clipboard: bool,
    pub servers: Servers,
    #[serde(default)]
    pub keep_awake: bool,
    #[serde(default)]
    pub lock_at_end: bool,
    /// Missing from older versions, which did not have it.
    #[serde(default)]
    pub nearby: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ServiceState {
    pub supported: bool,
    pub installed: bool,
    pub running: bool,
    /// Installed by another version of the app.
    pub outdated: bool,
    /// Somebody controls this computer through it.
    pub controlled: bool,
}

#[cfg(windows)]
pub use service::{elevated_install, elevated_remove, run_from_args, state};

#[cfg(not(windows))]
mod unsupported {
    use super::{ServiceState, Setup};

    pub fn state() -> ServiceState {
        ServiceState::default()
    }
    pub fn elevated_install(_setup: &Setup) -> Result<(), String> {
        Err("this system has no unattended mode".into())
    }
    pub fn elevated_remove() -> Result<(), String> {
        Ok(())
    }
    pub fn run_from_args() -> bool {
        false
    }
}
#[cfg(not(windows))]
pub use unsupported::{elevated_install, elevated_remove, run_from_args, state};

#[cfg(windows)]
mod service {
    use super::{ServiceState, Setup};
    use crate::remote::host::{windows_sas, UNATTENDED};
    use crate::remote::manager::RemoteManager;
    use crate::remote::nearby;
    use std::ffi::{OsStr, OsString};
    use std::io::Write;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_CANCELLED, HANDLE, HLOCAL, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE,
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS,
    };
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken,
        TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION,
        PROCESS_SYNCHRONIZE, STARTUPINFOW,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramFiles, SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DEFAULT,
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
        ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
        ServiceInfo, ServiceStartType, ServiceState as Phase, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    const NAME: &str = "GWShellRemote";
    const ARG_INSTALL: &str = "--remote-service-install";
    const ARG_REMOVE: &str = "--remote-service-remove";
    /// From the uninstaller, which may not be elevated itself.
    const ARG_UNINSTALL: &str = "--remote-service-uninstall";
    const ARG_SERVICE: &str = "--remote-service";
    const ARG_HOST: &str = "--remote-service-host";
    const NO_SESSION: u32 = u32::MAX;
    /// There while somebody controls this computer. Everyone may see it, but
    /// only administrators can make or remove it.
    const CONTROLLED: &str = "controlled";

    fn text(error: impl std::fmt::Display) -> String {
        error.to_string()
    }

    fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
        value.as_ref().encode_wide().chain([0]).collect()
    }

    /// Asked from Windows: a caller chooses our environment variables.
    fn home() -> Result<PathBuf, String> {
        // SAFETY: the returned string is valid until freed right after copying.
        unsafe {
            let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
                .map_err(text)?;
            let folder = OsString::from_wide(path.as_wide());
            CoTaskMemFree(Some(path.0.cast()));
            Ok(PathBuf::from(folder).join("GWShell Remote Service"))
        }
    }

    fn program() -> Result<PathBuf, String> {
        Ok(home()?.join("gwshell-remote.exe"))
    }

    fn private_dir() -> Result<PathBuf, String> {
        Ok(home()?.join("data"))
    }

    /// Create a folder open to the system and administrators only.
    fn create_private_dir(path: &Path) -> Result<(), String> {
        if path.is_dir() {
            return Ok(());
        }
        let path = wide(path);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: all pointers outlive the calls; the descriptor is freed once.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .map_err(text)?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let created = CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes));
            LocalFree(Some(HLOCAL(descriptor.0)));
            created.map_err(text)
        }
    }

    /// Encrypt with, or decrypt by, this computer's own key.
    fn convert(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let flags = CRYPTPROTECT_UI_FORBIDDEN;
        // SAFETY: the input is only read; the output is copied, then freed.
        unsafe {
            if protect {
                let flags = flags | CRYPTPROTECT_LOCAL_MACHINE;
                CryptProtectData(&input, None, None, None, None, flags, &mut output)
            } else {
                CryptUnprotectData(&input, None, None, None, None, flags, &mut output)
            }
            .map_err(text)?;
            let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(output.pbData.cast())));
            Ok(result)
        }
    }

    fn write_sealed(name: &str, data: &[u8]) -> Result<(), String> {
        std::fs::write(private_dir()?.join(name), convert(data, true)?).map_err(text)
    }

    fn read_sealed(name: &str) -> Result<Vec<u8>, String> {
        let sealed = std::fs::read(private_dir()?.join(name)).map_err(text)?;
        convert(&sealed, false)
    }

    fn digest(data: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, data)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    // ---- In the app ----

    pub fn state() -> ServiceState {
        let mut state = ServiceState {
            supported: true,
            ..Default::default()
        };
        let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|manager| manager.open_service(NAME, ServiceAccess::QUERY_STATUS));
        if let Ok(service) = service {
            state.installed = true;
            state.running = service
                .query_status()
                .is_ok_and(|status| status.current_state == Phase::Running);
            let version =
                home().and_then(|h| std::fs::read_to_string(h.join("version")).map_err(text));
            // It stays behind if the service was stopped in the middle.
            state.controlled = state.running && home().is_ok_and(|h| h.join(CONTROLLED).exists());
            state.outdated = version.as_deref() != Ok(env!("CARGO_PKG_VERSION"));
        }
        state
    }

    /// Run this program as administrator, after Windows has asked the user.
    fn run_elevated(arguments: &str) -> Result<(), String> {
        let program = wide(std::env::current_exe().map_err(text)?);
        let arguments = wide(arguments);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(program.as_ptr()),
            lpParameters: PCWSTR(arguments.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: the strings outlive the call; the process handle is ours.
        unsafe {
            if let Err(error) = ShellExecuteExW(&mut info) {
                return Err(if error.code() == ERROR_CANCELLED.to_hresult() {
                    "elevation_declined".into()
                } else {
                    error.to_string()
                });
            }
            let finished = WaitForSingleObject(info.hProcess, 120_000) == WAIT_OBJECT_0;
            let mut code = 1;
            let known = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            if finished && known.is_ok() && code == 0 {
                Ok(())
            } else {
                Err("service_setup_failed".into())
            }
        }
    }

    /// Blocks until the user has answered and the service is set up.
    pub fn elevated_install(setup: &Setup) -> Result<(), String> {
        let json = serde_json::to_vec(setup).map_err(text)?;
        // The user's own temporary folder. The checksum on the command line
        // makes sure that what was approved is what gets installed.
        let file = std::env::temp_dir().join(format!(".gwshell-{}.setup", uuid::Uuid::new_v4()));
        // Sealed, as secrets never reach the disk in the clear.
        let sealed = convert(&json, true)?;
        std::fs::write(&file, &sealed).map_err(text)?;
        let result = run_elevated(&format!(
            "{ARG_INSTALL} \"{}\" {}",
            file.display(),
            digest(&sealed)
        ));
        let _ = std::fs::remove_file(&file);
        result
    }

    pub fn elevated_remove() -> Result<(), String> {
        if state().installed {
            run_elevated(ARG_REMOVE)
        } else {
            Ok(())
        }
    }

    // ---- As administrator ----

    /// Stop the service if it exists, and wait until its files are free.
    fn stop(manager: &ServiceManager) -> Result<Option<windows_service::service::Service>, String> {
        let access = ServiceAccess::QUERY_STATUS
            | ServiceAccess::STOP
            | ServiceAccess::START
            | ServiceAccess::CHANGE_CONFIG
            | ServiceAccess::DELETE;
        let Ok(service) = manager.open_service(NAME, access) else {
            return Ok(None);
        };
        let _ = service.stop();
        let deadline = Instant::now() + Duration::from_secs(20);
        while service.query_status().map_err(text)?.current_state != Phase::Stopped {
            if Instant::now() > deadline {
                return Err("the service does not stop".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(Some(service))
    }

    /// A file stays locked for a moment after the program using it ended.
    fn patiently<T>(mut work: impl FnMut() -> std::io::Result<T>) -> Result<T, String> {
        let mut tries = 0;
        loop {
            match work() {
                Ok(value) => return Ok(value),
                Err(error) if tries >= 50 => return Err(error.to_string()),
                Err(_) => tries += 1,
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Let questions and connections for this one program in, or no longer.
    /// Windows asks the user about the app itself, but never about a service.
    /// Without this the service is still found through the lookup server.
    fn open_firewall(program: Option<&Path>) {
        const RULE: &str = "name=GWShell Remote";
        let Some(netsh) = system_dir().map(|dir| dir.join("netsh.exe")) else {
            return;
        };
        let run = |arguments: &[&str]| {
            let _ = std::process::Command::new(&netsh)
                .args(["advfirewall", "firewall"])
                .args(arguments)
                .creation_flags(CREATE_NO_WINDOW.0)
                .output();
        };
        run(&["delete", "rule", RULE]);
        if let Some(program) = program {
            let program = format!("program={}", program.display());
            let ports = format!("localport={},{}", nearby::PORT, nearby::QUIC_PORT);
            let rest = ["dir=in", "action=allow", "protocol=UDP"];
            run(&[&["add", "rule", RULE, &program, &ports], &rest[..]].concat());
        }
    }

    /// Asked from Windows, as this runs as administrator.
    fn system_dir() -> Option<PathBuf> {
        let mut buffer = [0u16; 260];
        // SAFETY: the buffer is valid for its whole length.
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
        let path = buffer.get(..length).filter(|p| !p.is_empty())?;
        Some(PathBuf::from(OsString::from_wide(path)))
    }

    pub(super) fn install(source: &Path, setup: &Setup) -> Result<(), String> {
        let access = ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE;
        let manager = ServiceManager::local_computer(None::<&str>, access).map_err(text)?;
        let existing = stop(&manager)?;
        let (home, program) = (home()?, program()?);
        std::fs::create_dir_all(&home).map_err(text)?;
        create_private_dir(&private_dir()?)?;
        patiently(|| std::fs::copy(source, &program))?;
        write_sealed("setup", &serde_json::to_vec(setup).map_err(text)?)?;
        std::fs::write(home.join("version"), env!("CARGO_PKG_VERSION")).map_err(text)?;

        open_firewall(setup.nearby.then_some(&program));

        let info = ServiceInfo {
            name: NAME.into(),
            display_name: "GWShell Remote".into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: program,
            launch_arguments: vec![ARG_SERVICE.into()],
            dependencies: vec![],
            // LocalSystem
            account_name: None,
            account_password: None,
        };
        let service = match existing {
            Some(service) => {
                service.change_config(&info).map_err(text)?;
                service
            }
            None => {
                let access = ServiceAccess::START | ServiceAccess::CHANGE_CONFIG;
                manager.create_service(&info, access).map_err(text)?
            }
        };
        let restart = ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: Duration::from_secs(5),
        };
        let _ = service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart.clone(), restart.clone(), restart]),
        });
        let _ = service.set_description(
            "Lets the owner of the GWShell password control this computer, also while nobody is signed in.",
        );
        service.start::<&str>(&[]).map_err(text)
    }

    pub(super) fn remove() -> Result<(), String> {
        let access = ServiceManagerAccess::CONNECT;
        let manager = ServiceManager::local_computer(None::<&str>, access).map_err(text)?;
        if let Some(service) = stop(&manager)? {
            service.delete().map_err(text)?;
        }
        open_firewall(None);
        let home = home()?;
        if home.is_dir() {
            patiently(|| std::fs::remove_dir_all(&home))?;
        }
        Ok(())
    }

    fn install_from(file: &str, expected: &str) -> Result<(), String> {
        let sealed = std::fs::read(file).map_err(text)?;
        if digest(&sealed) != expected {
            return Err("the settings were changed on the way".into());
        }
        let setup = serde_json::from_slice(&convert(&sealed, false)?).map_err(text)?;
        install(&std::env::current_exe().map_err(text)?, &setup)
    }

    /// Handle the jobs this program is started for besides being the app.
    pub fn run_from_args() -> bool {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let result = match arguments[..] {
            [ARG_INSTALL, file, digest] => install_from(file, digest),
            [ARG_REMOVE] => remove(),
            [ARG_UNINSTALL] => elevated_remove(),
            [ARG_SERVICE] => service_dispatcher::start(NAME, ffi_service_main).map_err(text),
            [ARG_HOST, service, event] => end_with(service)
                .map(|()| {
                    if let Err(error) = windows_sas::connect(event) {
                        log(&format!("no Ctrl+Alt+Del: {error}"));
                    }
                })
                .and_then(|()| serve())
                .inspect_err(|error| log(&format!("host failed: {error}"))),
            _ => return false,
        };
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(1);
        }
        true
    }

    // ---- As the service ----

    define_windows_service!(ffi_service_main, service_main);

    fn service_main(_arguments: Vec<OsString>) {
        let (stop, stopped) = mpsc::channel();
        let handler = move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        };
        let Ok(handle) = service_control_handler::register(NAME, handler) else {
            return;
        };
        let report = |current_state, controls_accepted| {
            let _ = handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state,
                controls_accepted,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });
        };
        report(
            Phase::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        );
        supervise(&stopped);
        report(Phase::Stopped, ServiceControlAccept::empty());
    }

    /// A host process in one user session. Dropping it ends the process.
    struct HostProcess {
        handle: HANDLE,
        session: u32,
    }

    impl HostProcess {
        /// `event` asks the service for Ctrl+Alt+Del.
        fn start(session: u32, event: &str) -> Result<Self, String> {
            let command = format!(
                "\"{}\" {ARG_HOST} {} {event}",
                program()?.display(),
                std::process::id()
            );
            let mut command = wide(command);
            let mut desktop = wide("winsta0\\default");
            // SAFETY: every handle opened here is closed here, except for the
            // process, which the result owns. The buffers outlive the calls.
            unsafe {
                let mut own = HANDLE::default();
                OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own).map_err(text)?;
                let mut token = HANDLE::default();
                let copied = DuplicateTokenEx(
                    own,
                    TOKEN_ALL_ACCESS,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut token,
                );
                let _ = CloseHandle(own);
                copied.map_err(text)?;
                let startup = STARTUPINFOW {
                    cb: size_of::<STARTUPINFOW>() as u32,
                    lpDesktop: PWSTR(desktop.as_mut_ptr()),
                    ..Default::default()
                };
                let mut process = PROCESS_INFORMATION::default();
                let started = SetTokenInformation(
                    token,
                    TokenSessionId,
                    (&raw const session).cast(),
                    size_of::<u32>() as u32,
                )
                .and_then(|()| {
                    CreateProcessAsUserW(
                        Some(token),
                        None,
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        false,
                        CREATE_NO_WINDOW,
                        None,
                        None,
                        &startup,
                        &mut process,
                    )
                });
                let _ = CloseHandle(token);
                started.map_err(text)?;
                let _ = CloseHandle(process.hThread);
                Ok(Self {
                    handle: process.hProcess,
                    session,
                })
            }
        }

        fn running(&self) -> bool {
            // SAFETY: the handle is open for as long as `self` lives.
            unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
        }
    }

    impl Drop for HostProcess {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and not used afterwards.
            unsafe {
                let _ = TerminateProcess(self.handle, 0);
                let _ = WaitForSingleObject(self.handle, 5_000);
                let _ = CloseHandle(self.handle);
            }
        }
    }

    /// Should the service itself die, the host must not live on. A job object
    /// cannot see to that: its processes all have to be in one session.
    fn end_with(service: &str) -> Result<(), String> {
        let id = service.parse().map_err(text)?;
        // SAFETY: the handle stays open for as long as this process lives.
        let service = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, id) }.map_err(text)?;
        let service = service.0 as isize;
        std::thread::spawn(move || {
            // SAFETY: as above.
            unsafe { WaitForSingleObject(HANDLE(service as *mut _), INFINITE) };
            std::process::exit(0);
        });
        Ok(())
    }

    /// Nobody sees what the service prints. Holds no secrets.
    fn log(line: &str) {
        let Ok(path) = log_file() else { return };
        let options = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path);
        if let Ok(mut file) = options {
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_secs());
            let _ = writeln!(file, "{time} {line}");
        }
    }

    fn log_file() -> Result<PathBuf, String> {
        Ok(private_dir()?.join("log.txt"))
    }

    /// Keep one host running in the session that owns the screen.
    fn supervise(stopped: &mpsc::Receiver<()>) {
        let _ = log_file().map(std::fs::remove_file);
        let event = windows_sas::listen(log).unwrap_or_else(|error| {
            log(&format!("no Ctrl+Alt+Del: {error}"));
            "none".into()
        });
        let mut failure = String::new();
        let mut host: Option<HostProcess> = None;
        let mut next_start = Instant::now();
        loop {
            // SAFETY: takes no arguments and cannot fail.
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            host = host.filter(|h| h.session == session && h.running());
            if host.is_none() && session != NO_SESSION && Instant::now() >= next_start {
                match HostProcess::start(session, &event) {
                    Ok(started) => {
                        log(&format!("host started in session {session}"));
                        host = Some(started);
                    }
                    // Once is enough: it is tried every few seconds.
                    Err(error) if error != failure => {
                        log(&format!("host not started in session {session}: {error}"));
                        failure = error;
                    }
                    Err(_) => {}
                }
                next_start = Instant::now() + Duration::from_secs(3);
            }
            match stopped.recv_timeout(Duration::from_secs(1)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                _ => return,
            }
        }
    }

    // ---- As the host in a session ----

    /// The service keeps an identity of its own, apart from the user's.
    fn identity() -> Result<iroh::SecretKey, String> {
        if let Ok(bytes) = read_sealed("identity") {
            if let Ok(bytes) = <[u8; 32]>::try_from(bytes) {
                return Ok(iroh::SecretKey::from_bytes(&bytes));
            }
        }
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).map_err(text)?;
        write_sealed("identity", &bytes)?;
        Ok(iroh::SecretKey::from_bytes(&bytes))
    }

    fn mark_controlled(on: bool) {
        let Ok(mark) = home().map(|h| h.join(CONTROLLED)) else {
            return;
        };
        let result = if on {
            std::fs::write(mark, "")
        } else {
            std::fs::remove_file(mark)
        };
        match result {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => log(&format!("mark: {e}")),
            _ => {}
        }
    }

    fn serve() -> Result<(), String> {
        // Anyone else who starts this fails here: they cannot read the folder.
        let setup: Setup = serde_json::from_slice(&read_sealed("setup")?).map_err(text)?;
        let identity = identity()?;
        UNATTENDED.store(true, Ordering::Release);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(text)?;
        runtime.block_on(async {
            let manager = Arc::new(RemoteManager::default());
            mark_controlled(false);
            manager
                .host_unattended(setup, identity, log, mark_controlled)
                .await?;
            log("host ready");
            std::future::pending::<Result<(), String>>().await
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::remote::protocol::{
            read_message, write_message, Control, Secret, VideoHeader, MAX_CONTROL_LEN,
        };
        use crate::remote::{link, rendezvous};

        #[test]
        fn sealed_data_opens_again() {
            let sealed = convert(b"secret", true).unwrap();
            assert!(!sealed.windows(6).any(|w| w == b"secret"));
            assert_eq!(convert(&sealed, false).unwrap(), b"secret");
        }

        /// Needs administrator rights and `GWSHELL_EXE`. Installs the real
        /// service, controls this computer through it, locks the screen and
        /// checks that the sign-in screen can be seen. Leaves it locked, unless
        /// `GWSHELL_TEST_PASSWORD` has the user's password to unlock it with.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "installs a service and locks the screen"]
        async fn controls_the_lock_screen() {
            let program = PathBuf::from(std::env::var("GWSHELL_EXE").unwrap());
            let setup = Setup {
                lock_at_end: false,
                code: rendezvous::new_code().unwrap(),
                password: uuid::Uuid::new_v4().to_string(),
                ..Default::default()
            };
            install(&program, &setup).unwrap();
            println!("installed: {:?}", state());
            let private = std::process::Command::new("icacls")
                .arg(private_dir().unwrap())
                .output()
                .unwrap();
            println!("{}", String::from_utf8_lossy(&private.stdout));

            let endpoint = setup.servers.endpoint().unwrap().bind().await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut session = loop {
                let attempt = async {
                    let host = rendezvous::resolve(&setup.servers, &setup.code).await?;
                    link::connect(
                        &endpoint,
                        host.into(),
                        &setup.password,
                        "test",
                        Default::default(),
                    )
                    .await
                    .map_err(|e| format!("{e:?}"))
                };
                match attempt.await {
                    Ok(session) => break session,
                    Err(error) if Instant::now() > deadline => {
                        let log = std::fs::read_to_string(log_file().unwrap());
                        panic!("{error}\n{}", log.unwrap_or_default());
                    }
                    Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            };
            println!("relayed: {}", link::is_relayed(&session.connection));
            let first = read_message(&mut session.control_rx, MAX_CONTROL_LEN).await;
            let Ok(Control::Displays {
                displays,
                unattended,
                ..
            }) = first
            else {
                panic!("{first:?}");
            };
            assert!(unattended);
            assert!(state().controlled, "the app has to know");
            let start = Control::StartVideo {
                view: 0,
                display: displays[0].id,
                max_fps: 60,
                max_bitrate_kbps: 10_000,
                max_edge: 0,
                hevc: false,
                colour: false,
                halves: false,
            };
            write_message(&mut session.control_tx, &start)
                .await
                .unwrap();
            let (lock_seen, mut lock_changes) = tokio::sync::mpsc::unbounded_channel();
            let mut replies = session.control_rx;
            tokio::spawn(async move {
                while let Ok(message) =
                    read_message::<_, Control>(&mut replies, MAX_CONTROL_LEN).await
                {
                    if let Control::Locked { on } = message {
                        let _ = lock_seen.send(on);
                    }
                    println!("host: {message:?}");
                }
            });
            let connection = session.connection.clone();
            let keyframe = |label: &'static str| {
                let connection = connection.clone();
                async move {
                    let wait = async {
                        loop {
                            let frame = link::receive_frame(&connection).await.unwrap();
                            // The second header byte marks keyframes.
                            if frame[1] & 1 == 1 {
                                return frame;
                            }
                        }
                    };
                    let frame = tokio::time::timeout(Duration::from_secs(20), wait).await;
                    println!("{label}: {:?}", frame.as_ref().map(Vec::len));
                    let frame = frame.unwrap();
                    if let Ok(folder) = std::env::var("GWSHELL_DUMP") {
                        let picture = &frame[VideoHeader::LEN..];
                        let file = format!("{}.h264", label.replace(' ', "-"));
                        std::fs::write(Path::new(&folder).join(file), picture).unwrap();
                    }
                }
            };
            keyframe("desktop").await;
            write_message(&mut session.control_tx, &Control::Lock)
                .await
                .unwrap();
            // Losing the old desktop makes the capture start over.
            keyframe("after locking").await;
            let locked = std::process::Command::new("tasklist")
                .args(["/fi", "imagename eq LogonUI.exe", "/nh"])
                .output()
                .unwrap();
            println!("{}", String::from_utf8_lossy(&locked.stdout).trim());
            // The workflow gives its throwaway account a known password.
            if let Ok(password) = std::env::var("GWSHELL_TEST_PASSWORD") {
                // Whether the sign-in screen first wants Ctrl+Alt+Del.
                let policy = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
                let policy = std::process::Command::new("reg")
                    .args(["query", policy, "/v", "DisableCAD"])
                    .output()
                    .unwrap();
                println!("{}", String::from_utf8_lossy(&policy.stdout).trim());
                let mut wait_for = async |wanted: bool, seconds| {
                    let wait = async { while lock_changes.recv().await != Some(wanted) {} };
                    let wait = tokio::time::timeout(Duration::from_secs(seconds), wait);
                    wait.await.is_ok()
                };
                assert!(wait_for(true, 30).await, "the lock was not reported");
                // The second one comes when the sign-in screen is surely there.
                let mut opened = None;
                for (attempt, label) in [(1, "after one attempt"), (2, "after two attempts")] {
                    let password = Secret(password.clone());
                    write_message(&mut session.control_tx, &Control::Unlock { password })
                        .await
                        .unwrap();
                    if wait_for(false, 15).await {
                        opened = Some(attempt);
                        break;
                    }
                    write_message(
                        &mut session.control_tx,
                        &Control::RequestKeyframe { view: 0 },
                    )
                    .await
                    .unwrap();
                    keyframe(label).await;
                }
                println!("attempts needed: {opened:?}");
                assert_eq!(opened, Some(1), "unlocking has to work at once");
                println!("unlocked");
                // Opens a screen of its own over the desktop.
                for (code, down) in [
                    ("ControlLeft", true),
                    ("AltLeft", true),
                    ("Delete", true),
                    ("Delete", false),
                    ("AltLeft", false),
                    ("ControlLeft", false),
                ] {
                    let code = code.to_string();
                    write_message(&mut session.control_tx, &Control::Key { code, down })
                        .await
                        .unwrap();
                }
                let sent = || {
                    let log = std::fs::read_to_string(log_file().unwrap()).unwrap();
                    log.matches("sent Ctrl+Alt+Del").count()
                };
                let wanted = 1 + usize::from(windows_sas::required());
                for _ in 0..50 {
                    if sent() >= wanted {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                println!("Ctrl+Alt+Del sent {} times", sent());
                assert_eq!(sent(), wanted);
            }
            session.connection.close(0u32.into(), b"done");
            remove().unwrap();
            assert!(!state().installed && !home().unwrap().exists());
        }
    }
}
