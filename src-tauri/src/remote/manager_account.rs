//! Signing in with an account, for finding one's other computers. The rules
//! and the exchange are in `account` and `devices_net`; this file keeps the
//! sign-in, and never lets the token leave the backend.
//!
//! Signing out, or losing the server, never removes a device that is already
//! in the group: the group lives on the computers.

use super::devices_api::COMPARE_TIMEOUT;
use super::*;
use crate::remote::account::{Asker, Peer, Polled, Server, Started};
use crate::remote::devices_net::{self, Compare};
use futures_util::FutureExt;
use iroh::EndpointAddr;

const SAVED_KEY: &str = "remote_account";
const POLL_EVERY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub endpoint: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountView {
    /// A login server is set up; otherwise nothing of this is shown.
    pub available: bool,
    pub signed_in: bool,
    /// The browser is open and this computer waits for the sign-in.
    pub waiting: bool,
    pub guarded: bool,
    pub in_group: bool,
    /// Computers of the account that are not in the group, as the server says.
    pub candidates: Vec<PeerView>,
    /// The code to compare, while a request to join waits for the answer.
    pub compare: Option<String>,
    /// The last thing that went wrong, as a code.
    pub error: String,
}

/// What is stored: the token is sealed, and bound to one server.
#[derive(Serialize, Deserialize)]
struct Saved {
    server: String,
    token: String,
}

struct Comparing {
    code: String,
    answer: oneshot::Sender<bool>,
}

#[derive(Default)]
pub(super) struct AccountState {
    /// Server and token. Never sent to the window.
    token: Mutex<Option<(String, String)>>,
    loaded: AtomicBool,
    waiting: Mutex<Option<tokio::task::JoinHandle<()>>>,
    candidates: Mutex<Vec<Peer>>,
    comparing: Mutex<Option<Comparing>>,
    error: Mutex<String>,
}

impl RemoteManager {
    /// The login server, if one is set up.
    async fn login_server(&self, state: &Arc<AppState>) -> Result<(Server, Servers), String> {
        let servers = self.servers(state).await?;
        if servers.login.is_empty() {
            return Err("login_not_configured".into());
        }
        let server = Server::new(&servers.login, servers.http_proxy()?)?;
        Ok((server, servers))
    }

    /// The token, for the server in use only: a token never goes to another.
    async fn account_token(&self, state: &Arc<AppState>, servers: &Servers) -> Option<String> {
        if !self.account.loaded.swap(true, Ordering::AcqRel) {
            let saved = blocking(state, |db| db.load_app_setting_key(SAVED_KEY)).await;
            let saved = saved.ok().flatten();
            let saved: Option<Saved> = saved.and_then(|json| serde_json::from_str(&json).ok());
            if let Some(saved) = saved {
                let token = decrypt_secret(&saved.token);
                if !token.is_empty() {
                    *self.account.token.lock() = Some((saved.server, token));
                }
            }
        }
        let held = self.account.token.lock().clone();
        held.filter(|(server, _)| *server == servers.login)
            .map(|(_, token)| token)
    }

    async fn account_keep(&self, state: &Arc<AppState>, servers: &Servers, token: &str) {
        *self.account.token.lock() = Some((servers.login.clone(), token.to_string()));
        self.account.loaded.store(true, Ordering::Release);
        let saved = Saved {
            server: servers.login.clone(),
            // Without a keyring this is empty: the sign-in lasts for this run.
            token: encrypt_secret(token),
        };
        let json = serde_json::to_string(&saved).unwrap_or_default();
        let _ = blocking(state, move |db| db.save_app_setting_key(SAVED_KEY, &json)).await;
    }

    /// Forget the sign-in here. The group is not touched.
    async fn account_forget(self: &Arc<Self>, state: &Arc<AppState>) {
        *self.account.token.lock() = None;
        self.account.loaded.store(true, Ordering::Release);
        self.account.candidates.lock().clear();
        if let Some(task) = self.account.waiting.lock().take() {
            task.abort();
        }
        self.devices.gate.set_open(false);
        let _ = blocking(state, |db| db.save_app_setting_key(SAVED_KEY, "")).await;
        self.refresh_door(state).await;
        self.tell(Tell::Account);
    }

    fn account_fail(&self, error: &str) {
        *self.account.error.lock() = error.to_string();
        self.tell(Tell::Account);
    }

    /// What shows the question of a computer that asks to join. Whoever
    /// controls this computer cannot answer for its owner, so nothing is shown.
    fn account_asker(self: &Arc<Self>) -> Asker {
        let weak = Arc::downgrade(self);
        Arc::new(move |name, code| {
            let manager = weak.upgrade();
            async move {
                let Some(manager) = manager else { return false };
                !manager.guarded().await && manager.ask_join_with(name, code).await
            }
            .boxed()
        })
    }

    /// Listen for the others of the account if this computer is signed in, and
    /// answer them. Called once at start.
    pub(super) async fn account_start(self: &Arc<Self>, state: &Arc<AppState>) {
        self.devices.gate.set_asker(self.account_asker());
        let (weak, owned) = (Arc::downgrade(self), state.clone());
        self.devices.gate.set_refresher(Arc::new(move || {
            let (manager, state) = (weak.upgrade(), owned.clone());
            async move {
                let manager = manager?;
                let (server, servers) = manager.login_server(&state).await.ok()?;
                let token = manager.account_token(&state, &servers).await?;
                let list = server.list(&token).await.ok()?;
                Some(list.into_iter().map(|p| p.endpoint).collect())
            }
            .boxed()
        }));
        self.account_resume(state).await;
    }

    /// Go on with the sign-in at the login server now set up, if there is one.
    /// Also called when the servers change: a sign-in belongs to one of them.
    pub(super) async fn account_resume(self: &Arc<Self>, state: &Arc<AppState>) {
        if let Some(task) = self.account.waiting.lock().take() {
            task.abort();
        }
        self.devices.gate.set_open(false);
        self.account.candidates.lock().clear();
        self.account.error.lock().clear();
        let signed_in = match self.login_server(state).await {
            Ok((_, servers)) => self.account_token(state, &servers).await.is_some(),
            Err(_) => false,
        };
        if signed_in {
            self.devices.gate.set_open(true);
            let _ = self.own(state).await;
            self.refresh_door(state).await;
            let (manager, state) = (self.clone(), state.clone());
            tokio::spawn(async move {
                let _ = manager.account_refresh_inner(&state).await;
            });
        } else {
            self.refresh_door(state).await;
        }
        self.tell(Tell::Account);
    }

    pub async fn account_view(&self, state: &Arc<AppState>) -> Result<AccountView, String> {
        let servers = self.servers(state).await?;
        let guarded = self.guarded().await;
        let signed_in =
            !servers.login.is_empty() && self.account_token(state, &servers).await.is_some();
        let in_group = self.devices.in_group();
        let candidates = if guarded || !signed_in {
            Vec::new()
        } else {
            let known = self.account.candidates.lock().clone();
            known
                .into_iter()
                .filter(|p| {
                    p.endpoint
                        .parse::<iroh::EndpointId>()
                        .is_ok_and(|id| !self.devices.is_member(&id))
                })
                .map(|p| PeerView {
                    endpoint: p.endpoint,
                    name: displayable(&p.name),
                })
                .collect()
        };
        let compare = self
            .account
            .comparing
            .lock()
            .as_ref()
            .map(|c| c.code.clone());
        Ok(AccountView {
            available: !servers.login.is_empty(),
            signed_in,
            waiting: self
                .account
                .waiting
                .lock()
                .as_ref()
                .is_some_and(|task| !task.is_finished()),
            guarded,
            in_group,
            candidates,
            compare: compare.filter(|_| !guarded),
            error: self.account.error.lock().clone(),
        })
    }

    /// Open the sign-in page in the browser and wait for the person.
    pub async fn account_login(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
    ) -> Result<(), String> {
        use tauri_plugin_opener::OpenerExt;
        self.check_unguarded().await?;
        let (server, servers) = self.login_server(state).await?;
        let (own, _, kept) = self.own(state).await?;
        if !kept {
            return Err("no_keyring".into());
        }
        let key = blocking(state, load_identity).await?;
        let started = server.start(&key, &own.name).await?;
        self.account.error.lock().clear();
        app.opener()
            .open_url(started.url.clone(), None::<&str>)
            .map_err(|e| format!("open_failed: {e}"))?;
        let (manager, owned) = (self.clone(), state.clone());
        let task = tokio::spawn(async move {
            let result = manager
                .await_login(&owned, &server, &servers, &key, &started)
                .await;
            if let Err(error) = result {
                manager.account_fail(&error);
            }
            manager.tell(Tell::Account);
        });
        if let Some(old) = self.account.waiting.lock().replace(task) {
            old.abort();
        }
        self.tell(Tell::Account);
        Ok(())
    }

    async fn await_login(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        server: &Server,
        servers: &Servers,
        key: &SecretKey,
        started: &Started,
    ) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(started.expires_in + 10);
        let mut failures = 0;
        while Instant::now() < until {
            tokio::time::sleep(POLL_EVERY).await;
            match server.poll(key, started).await {
                Ok(Polled::Wait) => failures = 0,
                Ok(Polled::Denied) => return Err("login_denied".into()),
                Ok(Polled::Ready { token }) => {
                    self.account_keep(state, servers, &token).await;
                    self.devices.gate.set_open(true);
                    self.refresh_door(state).await;
                    return self.account_refresh_inner(state).await;
                }
                Err(error) => {
                    failures += 1;
                    if failures >= 5 || error == "login_not_found" {
                        return Err(error);
                    }
                }
            }
        }
        Err("login_timeout".into())
    }

    /// Tell the server about this computer, and ask who else is there.
    pub async fn account_refresh(self: &Arc<Self>, state: &Arc<AppState>) -> Result<(), String> {
        self.check_unguarded().await?;
        self.account_refresh_inner(state).await
    }

    async fn account_refresh_inner(self: &Arc<Self>, state: &Arc<AppState>) -> Result<(), String> {
        let (server, servers) = self.login_server(state).await?;
        let token = self
            .account_token(state, &servers)
            .await
            .ok_or("login_signed_out")?;
        let (own, _, _) = self.own(state).await?;
        let key = blocking(state, load_identity).await?;
        let found = async {
            server.register(&token, &key, &own.name).await?;
            server.list(&token).await
        }
        .await;
        match found {
            Ok(list) => {
                let others: Vec<Peer> = list
                    .into_iter()
                    .filter(|p| p.endpoint != own.endpoint)
                    .collect();
                self.devices
                    .gate
                    .set_allowed(others.iter().map(|p| p.endpoint.clone()));
                *self.account.candidates.lock() = others;
                self.account.error.lock().clear();
                self.tell(Tell::Account);
                Ok(())
            }
            Err(error) => {
                // The token ran out or was revoked: the group stays as it is.
                if error == "login_expired" {
                    self.account_forget(state).await;
                }
                self.account_fail(&error);
                Err(error)
            }
        }
    }

    /// Ask the computer of the account to take this one in.
    pub async fn account_ask(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        endpoint: String,
    ) -> Result<(), String> {
        self.check_unguarded().await?;
        if self.devices.in_group() {
            return Err("already_in_group".into());
        }
        let (_, servers) = self.login_server(state).await?;
        self.account_token(state, &servers)
            .await
            .ok_or("login_signed_out")?;
        let listed = self
            .account
            .candidates
            .lock()
            .iter()
            .any(|p| p.endpoint == endpoint);
        let id: iroh::EndpointId = endpoint.parse().map_err(|_| "member_unknown".to_string())?;
        if !listed {
            return Err("member_unknown".into());
        }
        let (own, _, kept) = self.own(state).await?;
        if !kept {
            return Err("no_keyring".into());
        }
        let (net, _) = self.endpoint(state).await?;
        let manager = self.clone();
        let compare: Compare = Arc::new(move |code| {
            let manager = manager.clone();
            async move { manager.compare_code(code).await }.boxed()
        });
        let joined = devices_net::join_by_account(
            &net,
            EndpointAddr::from(id),
            &own,
            &self.devices,
            &compare,
        )
        .await;
        self.refresh_door(state).await;
        self.tell(Tell::Account);
        joined
    }

    /// Show the code and wait for the person: do both screens show it?
    async fn compare_code(&self, code: String) -> bool {
        let (answer, answered) = oneshot::channel();
        {
            let mut comparing = self.account.comparing.lock();
            if comparing.is_some() {
                return false;
            }
            *comparing = Some(Comparing { code, answer });
        }
        self.tell(Tell::Account);
        let verdict = tokio::time::timeout(COMPARE_TIMEOUT, answered).await;
        self.account.comparing.lock().take();
        self.tell(Tell::Account);
        matches!(verdict, Ok(Ok(true)))
    }

    pub async fn account_answer(&self, same: bool) -> Result<(), String> {
        // "Different" is always fine. "The same" is a right, and is refused
        // to whoever controls this computer.
        if same {
            self.check_unguarded().await?;
        }
        let comparing = self.account.comparing.lock().take();
        if let Some(comparing) = comparing {
            let _ = comparing.answer.send(same);
        }
        Ok(())
    }

    /// Sign out here. Computers already in the group stay in it.
    pub async fn account_logout(self: &Arc<Self>, state: &Arc<AppState>) -> Result<(), String> {
        self.check_unguarded().await?;
        if let Ok((server, servers)) = self.login_server(state).await {
            if let Some(token) = self.account_token(state, &servers).await {
                // Best effort: a server that is gone cannot hold us.
                let _ = server.logout(&token).await;
            }
        }
        self.account_forget(state).await;
        Ok(())
    }

    /// Ask the server to forget this account and every computer it lists.
    pub async fn account_delete(self: &Arc<Self>, state: &Arc<AppState>) -> Result<(), String> {
        self.check_unguarded().await?;
        let (server, servers) = self.login_server(state).await?;
        let token = self
            .account_token(state, &servers)
            .await
            .ok_or("login_signed_out")?;
        let key = blocking(state, load_identity).await?;
        server.delete_account(&token, &key).await?;
        self.account_forget(state).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whoever_controls_this_computer_cannot_sign_in_or_join() {
        let (_controller, host, _endpoints) = link::tests::connected_pair().await;
        let manager = Arc::new(RemoteManager::default());
        assert_eq!(manager.account_answer(true).await, Ok(()));
        manager.host.lock().controller = Some(("someone".into(), host.connection.clone()));
        // No question is shown to the controller, and none is answered yes.
        let asker = manager.account_asker();
        assert!(!asker("name".into(), "123 456".into()).await);
        assert!(manager.asking.lock().is_none());
        assert_eq!(
            manager.account_answer(true).await,
            Err("being_controlled".into())
        );
        assert_eq!(manager.account_answer(false).await, Ok(()));
    }

    #[tokio::test]
    async fn a_question_goes_away_with_the_computer_that_asked() {
        let manager = Arc::new(RemoteManager::default());
        let asker = manager.account_asker();
        let question = tokio::spawn(asker("name".into(), "123 456".into()));
        while manager.asking.lock().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        question.abort();
        let _ = question.await;
        assert!(manager.asking.lock().is_none());
    }

    #[tokio::test]
    async fn the_answer_of_the_person_reaches_the_exchange() {
        let manager = Arc::new(RemoteManager::default());
        let (asking, waiting) = (manager.clone(), manager.clone());
        let compared = tokio::spawn(async move { asking.compare_code("123 456".into()).await });
        loop {
            if waiting.account.comparing.lock().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A second question waits for nobody: it counts as a no.
        assert!(!manager.compare_code("999 999".into()).await);
        manager.account_answer(true).await.unwrap();
        assert!(compared.await.unwrap());
    }
}
