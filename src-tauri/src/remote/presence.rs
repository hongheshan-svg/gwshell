//! Proof that somebody is at this computer before it types the saved system
//! password of a remote computer into that computer's lock screen: Touch ID or
//! the login password on a Mac, Windows Hello or its PIN on Windows. Enforced
//! here, so the page cannot skip it.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

/// App setting that turns the check on. Absent means off.
pub const SETTING_KEY: &str = "remote_unlock_confirm";
/// How long to wait for the person.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
/// A confirmed computer needs no new one for this long, so a reconnection does
/// not ask again. Kept in memory only.
const GRACE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // each platform builds only one
pub enum Kind {
    /// Touch ID, Apple Watch or the login password.
    Mac,
    /// Windows Hello or its PIN.
    Windows,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::Mac => "touch_id",
            Kind::Windows => "hello",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", allow(dead_code))] // it has nothing to ask with
pub enum PresenceError {
    Cancelled,
    /// Nothing to confirm with (no password or finger set up, device gone).
    Unavailable,
    Failed,
    TimedOut,
}

impl PresenceError {
    pub fn code(self) -> &'static str {
        match self {
            PresenceError::Cancelled => "presence_cancelled",
            PresenceError::Unavailable => "presence_unavailable",
            PresenceError::Failed => "presence_failed",
            PresenceError::TimedOut => "presence_timeout",
        }
    }
}

/// The way to ask. A fake stands in for it in tests.
pub trait Presence {
    /// What this computer can confirm with, if anything, right now.
    fn kind(&self) -> Option<Kind>;
    fn confirm(&self, reason: &str) -> impl Future<Output = Result<(), PresenceError>> + Send;
}

/// The real one.
pub struct System;

impl Presence for System {
    fn kind(&self) -> Option<Kind> {
        system::kind()
    }

    async fn confirm(&self, reason: &str) -> Result<(), PresenceError> {
        match tokio::time::timeout(
            PROMPT_TIMEOUT + Duration::from_secs(5),
            system::confirm(reason, PROMPT_TIMEOUT),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(PresenceError::TimedOut),
        }
    }
}

/// Decides when a confirmation is needed, and remembers recent ones.
#[derive(Default)]
pub struct Gate {
    confirmed: Mutex<HashMap<String, Instant>>,
}

impl Gate {
    /// Whether the saved password of `target` may be used now.
    pub async fn allow_saved<P: Presence>(
        &self,
        presence: &P,
        enabled: bool,
        guarded: bool,
        target: &str,
        reason: &str,
    ) -> Result<(), String> {
        self.allow_saved_at(presence, enabled, guarded, target, reason, Instant::now())
            .await
    }

    async fn allow_saved_at<P: Presence>(
        &self,
        presence: &P,
        enabled: bool,
        guarded: bool,
        target: &str,
        reason: &str,
        now: Instant,
    ) -> Result<(), String> {
        // Whoever controls this computer must not go on to others with what is
        // saved here, and can type into the prompt, so it proves nothing. They
        // can still type the password themselves.
        if guarded {
            return Err("being_controlled".into());
        }
        if !enabled {
            return Ok(());
        }
        let recent = self
            .confirmed
            .lock()
            .get(target)
            .is_some_and(|at| now.saturating_duration_since(*at) < GRACE);
        if recent {
            return Ok(());
        }
        // Never fall back to using the password without proof.
        if presence.kind().is_none() {
            return Err(PresenceError::Unavailable.code().into());
        }
        presence
            .confirm(reason)
            .await
            .map_err(|e| e.code().to_string())?;
        self.confirmed.lock().insert(target.to_string(), now);
        Ok(())
    }

    /// Whether the setting may change from `current` to `wanted`. Turning it
    /// off needs a confirmation too, or it would protect nothing.
    pub async fn allow_change<P: Presence>(
        &self,
        presence: &P,
        current: bool,
        wanted: bool,
        guarded: bool,
        reason: &str,
    ) -> Result<(), String> {
        if current == wanted {
            return Ok(());
        }
        if guarded {
            return Err("being_controlled".into());
        }
        if presence.kind().is_none() {
            return Err(PresenceError::Unavailable.code().into());
        }
        if !wanted {
            presence
                .confirm(reason)
                .await
                .map_err(|e| e.code().to_string())?;
        }
        self.confirmed.lock().clear();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod system {
    use super::{Kind, PresenceError};
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::NSString;
    use std::sync::Mutex;
    use std::time::Duration;

    #[link(name = "LocalAuthentication", kind = "framework")]
    extern "C" {}

    /// Login password allowed as a fallback (and Apple Watch where offered).
    const POLICY_DEVICE_OWNER: isize = 2;

    /// An LAContext. Apple documents it as usable from any thread.
    struct Context(Retained<AnyObject>);
    // SAFETY: see above.
    unsafe impl Send for Context {}
    unsafe impl Sync for Context {}

    impl Context {
        fn new() -> Option<Self> {
            let class = AnyClass::get(c"LAContext")?;
            // SAFETY: plain `new` of an Objective-C class without arguments.
            let context: Option<Retained<AnyObject>> = unsafe { msg_send![class, new] };
            context.map(Context)
        }

        fn can_evaluate(&self) -> bool {
            let error: *mut *mut AnyObject = std::ptr::null_mut();
            // SAFETY: documented selector; a null error pointer is allowed.
            let ok: Bool = unsafe {
                msg_send![&*self.0, canEvaluatePolicy: POLICY_DEVICE_OWNER, error: error]
            };
            ok.as_bool()
        }

        fn invalidate(&self) {
            // SAFETY: documented selector; it dismisses a pending prompt.
            let _: () = unsafe { msg_send![&*self.0, invalidate] };
        }
    }

    pub fn kind() -> Option<Kind> {
        Context::new()
            .filter(Context::can_evaluate)
            .map(|_| Kind::Mac)
    }

    /// Starts the prompt and returns at once; the answer comes on the channel.
    /// Apart from the context nothing here lives across an await, which keeps
    /// the future `Send`.
    fn start(
        reason: &str,
    ) -> Result<
        (
            Context,
            tokio::sync::oneshot::Receiver<Result<(), PresenceError>>,
        ),
        PresenceError,
    > {
        let context = Context::new().ok_or(PresenceError::Unavailable)?;
        if !context.can_evaluate() {
            return Err(PresenceError::Unavailable);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Mutex::new(Some(tx));
        let text = NSString::from_str(reason);
        let reply = RcBlock::new(move |ok: Bool, error: *mut AnyObject| {
            let result = if ok.as_bool() {
                Ok(())
            } else {
                // SAFETY: LocalAuthentication passes a live NSError on failure.
                let code: isize = unsafe {
                    match error.as_ref() {
                        Some(error) => msg_send![error, code],
                        None => 0,
                    }
                };
                Err(match code {
                    // user, user fallback, system and app cancel
                    -2 | -3 | -4 | -9 => PresenceError::Cancelled,
                    // no passcode, no biometry hardware, not enrolled
                    -7..=-5 => PresenceError::Unavailable,
                    _ => PresenceError::Failed,
                })
            };
            if let Some(tx) = tx.lock().ok().and_then(|mut tx| tx.take()) {
                let _ = tx.send(result);
            }
        });
        // SAFETY: documented selector; the framework copies the block and
        // calls it once, on a queue of its own, so nothing blocks here.
        let _: () = unsafe {
            msg_send![&*context.0, evaluatePolicy: POLICY_DEVICE_OWNER, localizedReason: &*text, reply: &*reply]
        };
        Ok((context, rx))
    }

    pub async fn confirm(reason: &str, wait: Duration) -> Result<(), PresenceError> {
        let (context, rx) = start(reason)?;
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(PresenceError::Failed),
            Err(_) => {
                context.invalidate();
                Err(PresenceError::TimedOut)
            }
        }
    }
}

#[cfg(windows)]
mod system {
    use super::{Kind, PresenceError};
    use std::time::Duration;
    use windows::core::{factory, HSTRING};
    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    fn init() {
        // Already set up differently on this thread is fine.
        // SAFETY: plain COM initialisation of a pool thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    fn available() -> bool {
        init();
        UserConsentVerifier::CheckAvailabilityAsync()
            .and_then(|op| op.join())
            .is_ok_and(|a| a == UserConsentVerifierAvailability::Available)
    }

    pub fn kind() -> Option<Kind> {
        // The first answer can take a moment; callers are not on a UI thread.
        available().then_some(Kind::Windows)
    }

    fn ask(reason: &str) -> Result<(), PresenceError> {
        init();
        let message = HSTRING::from(reason);
        // The window in front, if it is ours, so the dialog opens over GWShell.
        // SAFETY: plain queries of the foreground window.
        let window = unsafe {
            let hwnd = GetForegroundWindow();
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            (pid == std::process::id() && !hwnd.0.is_null()).then_some(hwnd)
        };
        let result = match window {
            Some(hwnd) => {
                factory::<UserConsentVerifier, IUserConsentVerifierInterop>().and_then(|interop| {
                    // SAFETY: valid window of this process and a live string.
                    let op: windows_future::IAsyncOperation<UserConsentVerificationResult> =
                        unsafe { interop.RequestVerificationForWindowAsync(hwnd, &message)? };
                    op.join()
                })
            }
            None => {
                UserConsentVerifier::RequestVerificationAsync(&message).and_then(|op| op.join())
            }
        };
        match result {
            Ok(UserConsentVerificationResult::Verified) => Ok(()),
            Ok(UserConsentVerificationResult::Canceled) => Err(PresenceError::Cancelled),
            Ok(
                UserConsentVerificationResult::DeviceNotPresent
                | UserConsentVerificationResult::NotConfiguredForUser
                | UserConsentVerificationResult::DisabledByPolicy,
            ) => Err(PresenceError::Unavailable),
            _ => Err(PresenceError::Failed),
        }
    }

    pub async fn confirm(reason: &str, wait: Duration) -> Result<(), PresenceError> {
        let reason = reason.to_string();
        // The call waits for the person, so it must not hold a worker. After
        // the timeout its thread stays until the dialog is closed.
        let task = tokio::task::spawn_blocking(move || ask(&reason));
        match tokio::time::timeout(wait, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(PresenceError::Failed),
            Err(_) => Err(PresenceError::TimedOut),
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    use super::{Kind, PresenceError};
    use std::time::Duration;

    pub fn kind() -> Option<Kind> {
        None
    }

    pub async fn confirm(_reason: &str, _wait: Duration) -> Result<(), PresenceError> {
        Err(PresenceError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        kind: Option<Kind>,
        answer: Result<(), PresenceError>,
        asked: AtomicUsize,
    }

    impl Fake {
        fn new(kind: Option<Kind>, answer: Result<(), PresenceError>) -> Self {
            Fake {
                kind,
                answer,
                asked: AtomicUsize::new(0),
            }
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    impl Presence for Fake {
        fn kind(&self) -> Option<Kind> {
            self.kind
        }
        async fn confirm(&self, _reason: &str) -> Result<(), PresenceError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answer
        }
    }

    fn ok() -> Fake {
        Fake::new(Some(Kind::Mac), Ok(()))
    }

    #[tokio::test]
    async fn off_never_asks() {
        let fake = ok();
        let gate = Gate::default();
        assert!(gate
            .allow_saved(&fake, false, false, "a", "x")
            .await
            .is_ok());
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn on_asks_and_remembers_for_a_while() {
        let fake = ok();
        let gate = Gate::default();
        let t0 = Instant::now();
        assert!(gate
            .allow_saved_at(&fake, true, false, "a", "x", t0)
            .await
            .is_ok());
        assert_eq!(fake.asked(), 1);
        let soon = t0 + Duration::from_secs(60);
        assert!(gate
            .allow_saved_at(&fake, true, false, "a", "x", soon)
            .await
            .is_ok());
        assert_eq!(fake.asked(), 1);
        // Another computer, and later, ask again.
        assert!(gate
            .allow_saved_at(&fake, true, false, "b", "x", soon)
            .await
            .is_ok());
        let late = t0 + GRACE + Duration::from_secs(1);
        assert!(gate
            .allow_saved_at(&fake, true, false, "a", "x", late)
            .await
            .is_ok());
        assert_eq!(fake.asked(), 3);
    }

    #[tokio::test]
    async fn failures_are_reported_and_not_remembered() {
        let gate = Gate::default();
        for (err, code) in [
            (PresenceError::Cancelled, "presence_cancelled"),
            (PresenceError::Failed, "presence_failed"),
            (PresenceError::TimedOut, "presence_timeout"),
        ] {
            let fake = Fake::new(Some(Kind::Mac), Err(err));
            assert_eq!(
                gate.allow_saved(&fake, true, false, "a", "x").await,
                Err(code.into())
            );
        }
        let good = ok();
        assert!(gate.allow_saved(&good, true, false, "a", "x").await.is_ok());
        assert_eq!(good.asked(), 1);
    }

    #[tokio::test]
    async fn unavailable_device_never_releases_the_password() {
        let fake = Fake::new(None, Ok(()));
        let gate = Gate::default();
        let result = gate.allow_saved(&fake, true, false, "a", "x").await;
        assert_eq!(result, Err("presence_unavailable".into()));
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn controlled_computer_refuses_even_after_a_confirmation() {
        let fake = ok();
        let gate = Gate::default();
        assert!(gate.allow_saved(&fake, true, false, "a", "x").await.is_ok());
        let result = gate.allow_saved(&fake, true, true, "a", "x").await;
        assert_eq!(result, Err("being_controlled".into()));
        // Also when nothing has to be confirmed.
        let result = gate.allow_saved(&fake, false, true, "a", "x").await;
        assert_eq!(result, Err("being_controlled".into()));
    }

    #[tokio::test]
    async fn switching_off_needs_a_confirmation() {
        let gate = Gate::default();
        let fake = ok();
        assert!(gate
            .allow_change(&fake, true, false, false, "why")
            .await
            .is_ok());
        assert_eq!(fake.asked(), 1);
        let cancelled = Fake::new(Some(Kind::Mac), Err(PresenceError::Cancelled));
        let result = gate
            .allow_change(&cancelled, true, false, false, "why")
            .await;
        assert_eq!(result, Err("presence_cancelled".into()));
        let gone = Fake::new(None, Ok(()));
        assert!(gate
            .allow_change(&gone, true, false, false, "why")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn switching_on_needs_a_device_but_no_prompt() {
        let gate = Gate::default();
        let fake = ok();
        assert!(gate
            .allow_change(&fake, false, true, false, "why")
            .await
            .is_ok());
        assert_eq!(fake.asked(), 0);
        let gone = Fake::new(None, Ok(()));
        assert!(gate
            .allow_change(&gone, false, true, false, "why")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_setting_does_not_change_while_controlled() {
        let gate = Gate::default();
        let fake = ok();
        assert_eq!(
            gate.allow_change(&fake, true, false, true, "why").await,
            Err("being_controlled".into())
        );
        assert_eq!(
            gate.allow_change(&fake, false, true, true, "why").await,
            Err("being_controlled".into())
        );
        assert_eq!(fake.asked(), 0);
    }

    #[tokio::test]
    async fn changing_the_setting_forgets_confirmations() {
        let gate = Gate::default();
        let fake = ok();
        assert!(gate.allow_saved(&fake, true, false, "a", "x").await.is_ok());
        assert!(gate
            .allow_change(&fake, true, false, false, "why")
            .await
            .is_ok());
        assert!(gate.allow_saved(&fake, true, false, "a", "x").await.is_ok());
        assert_eq!(fake.asked(), 3);
    }
}
