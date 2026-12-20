//! "My devices" in the manager: what to listen for, pairing, removing, and
//! the task that keeps the lists in step. The rules are in `devices`, the
//! exchanges in `devices_net`.

use super::*;
use crate::remote::devices::{parse_pairing, Member};
use crate::remote::devices_net::{self, parse_stored, Confirm, Own, Update};
use crate::remote::member_sessions;
use crate::remote::protocol::{DEVICES_ALPN, MEMBER_ALPN};
use futures_util::FutureExt;

const DEVICES_EVENT: &str = "remote-devices-changed";
const ACCOUNT_EVENT: &str = "remote-account-changed";
/// How long a person has to read the code on both screens.
pub(super) const COMPARE_TIMEOUT: Duration = Duration::from_secs(90);
/// After the app has started, so that starting it is not a burst of traffic.
const FIRST_SYNC: Duration = Duration::from_secs(15);
const SYNC_EVERY: Duration = Duration::from_secs(30 * 60);
const LEAVE_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub member: String,
    pub name: String,
    pub code: String,
    pub added_at: u64,
    /// The name of the device that took it in.
    pub added_by: String,
    pub me: bool,
    /// Seconds since the epoch when it last answered.
    pub last_seen: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairingView {
    pub code: String,
    /// Seconds left.
    pub left: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevicesView {
    pub in_group: bool,
    pub name: String,
    pub devices: Vec<DeviceView>,
    pub pairing: Option<PairingView>,
    /// Devices of the list may open sessions here without a password.
    pub allow: bool,
    /// Somebody controls this computer: nothing can be changed or shown.
    pub guarded: bool,
    /// The Windows service hosts this computer, and cannot know the list.
    pub service: bool,
    /// The keys are stored, so that the others can know this computer later.
    pub keys_kept: bool,
}

#[derive(Clone, Serialize)]
struct Named {
    name: String,
    by: String,
}

#[derive(Clone, Serialize)]
struct DevicesEvent {
    added: Vec<Named>,
    removed: Vec<String>,
    left: bool,
    sync: bool,
}

/// Whether a stored key can be read back, without making one.
fn key_kept(db: &Database, name: &str) -> bool {
    use base64::{engine::general_purpose::STANDARD, Engine};
    db.load_app_setting_key(name)
        .ok()
        .flatten()
        .is_some_and(|stored| {
            STANDARD
                .decode(decrypt_secret(&stored))
                .is_ok_and(|bytes| bytes.len() == 32)
        })
}

/// A question on the screen; dropping it takes it away.
struct Question<'a> {
    manager: &'a RemoteManager,
    id: u64,
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        let mut asking = self.manager.asking.lock();
        asking.take_if(|a| a.request.id == self.id);
        drop(asking);
        self.manager.tell_the_user();
    }
}

impl RemoteManager {
    /// What this computer is to the others, and whether its keys last.
    pub(super) async fn own(
        &self,
        state: &Arc<AppState>,
    ) -> Result<(Own, HostConfig, bool), String> {
        let found = blocking(state, |db| {
            let (identity, kept) = load_key(db, IDENTITY_KEY)?;
            let (relay, relay_kept) = load_key(db, RELAY_KEY)?;
            let config = load_config(db)?;
            let own = Own {
                endpoint: identity.public().to_string(),
                relay: relay.public().to_string(),
                name: displayable(&device_name()),
                code: config.code.clone(),
            };
            Ok((own, config, kept && relay_kept))
        })
        .await?;
        self.devices.set_own(found.0.clone());
        Ok(found)
    }

    /// What to listen for now.
    pub(super) fn wanted_alpns(&self) -> Vec<Vec<u8>> {
        let serving = self.host.lock().serving;
        let mut alpns = Vec::new();
        if let Some(wake) = serving {
            alpns.push(ALPN.to_vec());
            if wake {
                alpns.push(WAKE_ALPN.to_vec());
            }
            if self.devices.allow() && self.devices.has_peers() {
                alpns.push(MEMBER_ALPN.to_vec());
            }
        }
        if self.devices.has_peers() || self.devices.pairing_active() || self.devices.gate.is_open()
        {
            alpns.push(DEVICES_ALPN.to_vec());
        }
        alpns
    }

    /// Listen for what is wanted, and while hosting is off take the
    /// connections of the devices protocol; hosting takes everything itself.
    pub(super) async fn refresh_door(self: &Arc<Self>, state: &Arc<AppState>) {
        let wanted = self.wanted_alpns();
        let serving = self.host.lock().serving.is_some();
        let open = self.endpoint.lock().await.clone();
        let endpoint = match open {
            Some((endpoint, _)) if !endpoint.is_closed() => endpoint,
            // Nothing to listen for, and no network for nothing.
            _ if wanted.is_empty() => return,
            _ => match self.endpoint(state).await {
                Ok((endpoint, _)) => endpoint,
                Err(_) => return,
            },
        };
        endpoint.set_alpns(wanted.clone());
        let mut door = self.door.lock();
        let running = door.as_ref().is_some_and(|task| !task.is_finished());
        if serving || wanted.is_empty() {
            if let Some(task) = door.take() {
                task.abort();
            }
        } else if !running {
            let manager = self.clone();
            *door = Some(tokio::spawn(async move {
                // Strangers may open connections; bound the unauthenticated ones.
                let slots = Arc::new(tokio::sync::Semaphore::new(8));
                while let Some(incoming) = endpoint.accept().await {
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    let (manager, endpoint) = (manager.clone(), endpoint.clone());
                    tokio::spawn(async move {
                        let accepted =
                            tokio::time::timeout(Duration::from_secs(10), incoming).await;
                        let Ok(Ok(connection)) = accepted else {
                            return;
                        };
                        if connection.alpn() == DEVICES_ALPN {
                            manager.serve_devices(&endpoint, connection).await;
                        } else {
                            connection.close(2u32.into(), b"not offered");
                        }
                        drop(slot);
                    });
                }
            }));
        }
    }

    /// Take one connection of the devices protocol.
    pub(super) async fn serve_devices(
        self: &Arc<Self>,
        endpoint: &Endpoint,
        connection: Connection,
    ) {
        let manager = self.clone();
        let confirm: Confirm = Arc::new(move |name| {
            let manager = manager.clone();
            async move { manager.ask_join(name).await }.boxed()
        });
        let _ = devices_net::serve(endpoint, connection, &self.devices, &confirm).await;
    }

    pub(super) fn tell(&self, what: Tell) {
        let tell = self.tell.lock().clone();
        if let Some(tell) = tell {
            tell(what);
        }
    }

    fn tell_the_user(&self) {
        self.tell(Tell::Asked);
    }

    /// Let the user decide whether a computer that knew the pairing code may
    /// join. Anything but a yes in time is a no.
    async fn ask_join(&self, name: String) -> bool {
        self.ask_join_with(name, String::new()).await
    }

    /// The same, with a code that both people compare.
    pub(super) async fn ask_join_with(&self, name: String, compare: String) -> bool {
        // Comparing takes a walk to the other computer.
        let patience = if compare.is_empty() {
            ASK_TIMEOUT
        } else {
            COMPARE_TIMEOUT
        };
        let (answer, answered) = oneshot::channel();
        let id = self.asked.fetch_add(1, Ordering::Relaxed);
        {
            let mut asking = self.asking.lock();
            // One question at a time: a second would count as a no to the first.
            if asking.is_some() {
                return false;
            }
            *asking = Some(Asking {
                request: Request {
                    id,
                    name: displayable(&name),
                    temporary: false,
                    watch: false,
                    left: 0,
                    join: true,
                    member: false,
                    compare,
                },
                until: Instant::now() + patience,
                answer,
            });
        }
        // Also when the other computer gives up and this is dropped.
        let _question = Question { manager: self, id };
        self.tell_the_user();
        let verdict = tokio::time::timeout(patience, answered).await;
        matches!(verdict, Ok(Ok(true)))
    }

    /// Open a session on a device of the list, which needs no password: iroh
    /// proves who the host is, and the host checks us against its list.
    pub(super) async fn connect_member(
        &self,
        endpoint: &Endpoint,
        member: &str,
        typed: Option<&(String, u16)>,
        name: &str,
        how: Connecting,
    ) -> Result<Link, String> {
        // Whoever controls this computer, perhaps let in only once, must not
        // go on from here to all the others.
        self.check_unguarded().await?;
        if member == self.devices.me() {
            return Err("member_unknown".into());
        }
        let record = self.devices.member(member).ok_or("member_unknown")?;
        let target: iroh::EndpointId = record
            .endpoint
            .parse()
            .map_err(|_| "member_unknown".to_string())?;
        let connection = link::keep_trying(|| async {
            let typed = match typed {
                Some(address) => nearby::look_up(address).await,
                None => Vec::new(),
            };
            let dial = |host| async {
                link::dial_with(endpoint, host, MEMBER_ALPN)
                    .await
                    .map_err(describe)
            };
            if how.relay_only {
                return dial(target.into()).await;
            }
            let near = async {
                let host = nearby::find(target, typed.clone())
                    .await
                    .ok_or("not near")?;
                // Nobody else needs no password.
                if host.id != target {
                    return Err("not near".into());
                }
                dial(host).await
            };
            let far = dial(nearby::expected(target, &typed));
            either(near, far).await
        })
        .await?;
        how.check(&connection).await?;
        // Whoever answered is the endpoint id we asked for: iroh checks that.
        link::introduce_member(connection, name, how.wish())
            .await
            .map_err(describe)
    }

    /// End the sessions of these devices, in either direction.
    fn kick(&self, gone: &[Member]) {
        let ids: Vec<String> = gone
            .iter()
            .flat_map(|m| m.ids().map(str::to_string))
            .collect();
        self.close_where(|id| ids.contains(&id.to_string()));
    }

    fn kick_members(&self) {
        let devices = self.devices.clone();
        self.close_where(|id| devices.is_member(id));
    }

    fn close_where(&self, doomed: impl Fn(&iroh::EndpointId) -> bool) {
        let mut ours: Vec<Connection> = self
            .controllers
            .lock()
            .values()
            .map(|c| c.connection.clone())
            .collect();
        {
            let runtime = self.host.lock();
            let visitors = runtime.controller.iter().chain(runtime.watchers.iter());
            ours.extend(visitors.map(|(_, connection)| connection.clone()));
        }
        for connection in ours {
            if doomed(&connection.remote_id()) {
                connection.close(0u32.into(), b"removed");
            }
        }
    }

    // ---- start, store, tell ----

    /// Load the list. Only a computer that is in a group starts anything.
    pub(super) async fn devices_start(self: &Arc<Self>, state: &Arc<AppState>, app: &AppHandle) {
        let window = app.clone();
        *self.tell.lock() = Some(Arc::new(move |what| match what {
            Tell::Asked => {
                let _ = window.emit(HOST_EVENT, ());
                crate::tray::show(&window);
            }
            Tell::Pairing => {
                let _ = window.emit(DEVICES_EVENT, ());
            }
            Tell::Account => {
                let _ = window.emit(ACCOUNT_EVENT, ());
            }
        }));
        let saved = blocking(state, |db| {
            Ok((
                db.load_app_setting_key(DEVICES_KEY)?,
                db.load_app_setting_key(HOST_KEY)?,
            ))
        })
        .await
        .unwrap_or_default();
        let allow = saved
            .1
            .and_then(|json| serde_json::from_str::<HostConfig>(&json).ok())
            .map(|config| config.devices)
            .unwrap_or(true);
        self.devices.set_allow(allow);
        if let Some(json) = saved.0 {
            self.devices.load(parse_stored(&json));
        }
        let (weak, owned, handle) = (Arc::downgrade(self), state.clone(), app.clone());
        self.devices.set_hook(Arc::new(move |update| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            let (state, app) = (owned.clone(), handle.clone());
            tokio::spawn(async move { manager.devices_changed(&state, &app, update).await });
        }));
        // Sessions of a group that is gone, or of one that was left.
        let (members, me) = (self.devices.members(), self.devices.me());
        let stored = state.clone();
        let healed = tokio::task::spawn_blocking(move || {
            member_sessions::sync(&stored.db, &stored.sessions, &members, &me)
        })
        .await;
        if matches!(healed, Ok(Ok(true))) {
            let _ = app.emit(DEVICES_EVENT, ());
        }
        if self.devices.has_peers() {
            let _ = self.own(state).await;
            self.refresh_door(state).await;
            self.ensure_syncer(state, FIRST_SYNC);
        }
        self.account_start(state).await;
    }

    /// After every change: store it, bring the saved sessions in line, end
    /// what must end, and tell the user.
    async fn devices_changed(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        app: &AppHandle,
        update: Update,
    ) {
        let Update {
            change,
            stored,
            version,
        } = update;
        let (members, me) = (stored.wire.members.clone(), stored.me.clone());
        let (devices, owned) = (self.devices.clone(), state.clone());
        let written = tokio::task::spawn_blocking(move || -> Result<(), String> {
            // An older list that arrives late is not stored over a newer one.
            let Some(mut written) = devices.claim_write(version) else {
                return Ok(());
            };
            let json = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
            owned.db.save_app_setting_key(DEVICES_KEY, &json)?;
            *written = version;
            member_sessions::sync(&owned.db, &owned.sessions, &members, &me).map(|_| ())
        })
        .await;
        let written = written.unwrap_or_else(|e| Err(e.to_string()));
        if let Err(error) = written {
            eprintln!("[remote] the devices list was not stored: {error}");
        }
        self.kick(&change.removed);
        let names: HashMap<String, String> = self
            .devices
            .members()
            .into_iter()
            .map(|m| (m.member, m.name))
            .collect();
        let event = DevicesEvent {
            added: change
                .added
                .iter()
                .map(|m| Named {
                    name: m.name.clone(),
                    by: names.get(&m.added_by).cloned().unwrap_or_default(),
                })
                .collect(),
            removed: change.removed.iter().map(|m| m.name.clone()).collect(),
            left: change.left,
            sync: change.sync,
        };
        let _ = app.emit(DEVICES_EVENT, event);
        self.refresh_door(state).await;
        if self.devices.has_peers() || !self.devices.sync_targets().is_empty() {
            self.ensure_syncer(state, Duration::ZERO);
            // Whoever else must hear of it, hears of it now.
            self.devices.nudge.notify_one();
        }
    }

    /// Syncing: soon after start, after changes, and every half hour.
    fn ensure_syncer(self: &Arc<Self>, state: &Arc<AppState>, first: Duration) {
        let mut slot = self.syncer.lock();
        if slot.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let (manager, state) = (self.clone(), state.clone());
        *slot = Some(tokio::spawn(async move {
            tokio::time::sleep(first).await;
            while !manager.devices.sync_targets().is_empty() {
                manager.sync_round(&state).await;
                tokio::select! {
                    () = tokio::time::sleep(SYNC_EVERY) => {}
                    () = manager.devices.nudge.notified() => {}
                }
            }
        }));
    }

    async fn sync_round(&self, state: &Arc<AppState>) {
        let Ok((own, _, _)) = self.own(state).await else {
            return;
        };
        let Ok((endpoint, _)) = self.endpoint(state).await else {
            return;
        };
        devices_net::sync_all(&endpoint, &self.devices, &own, &|id| id.into()).await;
    }

    // ---- for the user ----

    pub async fn devices_view(&self, state: &Arc<AppState>) -> Result<DevicesView, String> {
        let (config, keys_kept) = blocking(state, |db| {
            let kept = key_kept(db, IDENTITY_KEY) && key_kept(db, RELAY_KEY);
            Ok((load_config(db)?, kept))
        })
        .await?;
        let guarded = self.guarded().await;
        let me = self.devices.me();
        let members = self.devices.members();
        let names: HashMap<&str, &str> = members
            .iter()
            .map(|m| (m.member.as_str(), m.name.as_str()))
            .collect();
        let mut devices: Vec<DeviceView> = members
            .iter()
            .map(|m| DeviceView {
                member: m.member.clone(),
                name: m.name.clone(),
                code: m.code.clone(),
                added_at: m.added_at,
                added_by: names
                    .get(m.added_by.as_str())
                    .copied()
                    .unwrap_or("")
                    .to_string(),
                me: m.member == me,
                last_seen: self.devices.last_seen(&m.member),
            })
            .collect();
        devices.sort_by(|a, b| b.me.cmp(&a.me).then_with(|| a.name.cmp(&b.name)));
        // Whoever controls this computer must not see the code.
        let pairing = if guarded {
            None
        } else {
            self.devices
                .pairing_shown()
                .map(|(code, left)| PairingView { code, left })
        };
        Ok(DevicesView {
            in_group: !me.is_empty(),
            name: displayable(&device_name()),
            devices,
            pairing,
            allow: self.devices.allow(),
            guarded,
            service: config.enabled && config.unattended,
            keys_kept,
        })
    }

    /// Show a pairing code, for a few minutes and for one device.
    pub async fn start_pairing(
        self: &Arc<Self>,
        state: &Arc<AppState>,
    ) -> Result<PairingView, String> {
        self.check_unguarded().await?;
        let (own, config, kept) = self.own(state).await?;
        if !kept {
            return Err("no_keyring".into());
        }
        // The service has its own identity, and answers for the device code.
        if config.enabled && config.unattended {
            return Err("pairing_service".into());
        }
        let (endpoint, servers) = self.endpoint(state).await?;
        self.devices.start_pairing(own.code.clone())?;
        self.refresh_door(state).await;
        let (manager, owned, id) = (self.clone(), state.clone(), endpoint.id());
        let task = tokio::spawn(async move {
            let mut published: Option<Instant> = None;
            while manager.devices.pairing_active() {
                // While hosting, the host announces the code already.
                let serving = manager.host.lock().serving.is_some();
                let due = match published {
                    Some(at) => at.elapsed() > Duration::from_secs(200),
                    None => true,
                };
                if !serving && due {
                    let _ = rendezvous::publish(&servers, id, &own.code).await;
                    published = Some(Instant::now());
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            // Used, void or run out: stop listening for it.
            manager.refresh_door(&owned).await;
            manager.tell_the_user_quietly();
        });
        if let Some(old) = self.pairing_task.lock().replace(task) {
            old.abort();
        }
        self.devices
            .pairing_shown()
            .map(|(code, left)| PairingView { code, left })
            .ok_or_else(|| "pairing_void".into())
    }

    fn tell_the_user_quietly(&self) {
        self.tell(Tell::Pairing);
    }

    pub async fn stop_pairing(self: &Arc<Self>, state: &Arc<AppState>) {
        self.devices.cancel_pairing();
        if let Some(task) = self.pairing_task.lock().take() {
            task.abort();
        }
        self.refresh_door(state).await;
    }

    /// Join the group of the computer that shows this pairing code.
    pub async fn pair_device(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        input: String,
    ) -> Result<(), String> {
        self.check_unguarded().await?;
        let (code, _) = parse_pairing(&input)?;
        let (own, _, kept) = self.own(state).await?;
        if !kept {
            return Err("no_keyring".into());
        }
        if self.devices.in_group() {
            return Err("already_in_group".into());
        }
        let (endpoint, servers) = self.endpoint(state).await?;
        let host = rendezvous::resolve(&servers, &code).await?;
        devices_net::pair(&endpoint, host.into(), &input, &own, &self.devices).await?;
        self.refresh_door(state).await;
        Ok(())
    }

    /// Take a device out of the list, here and, as the others come online,
    /// everywhere.
    pub async fn remove_device(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        member: String,
    ) -> Result<(), String> {
        self.check_unguarded().await?;
        if member == self.devices.me() {
            return self.leave_devices(state).await;
        }
        self.devices.remove(&member).map(|_| ())
    }

    /// Leave the group: the others are told, as far as they can be reached.
    pub async fn leave_devices(self: &Arc<Self>, state: &Arc<AppState>) -> Result<(), String> {
        self.check_unguarded().await?;
        self.devices.begin_leave()?;
        let told = async {
            let (own, _, _) = self.own(state).await?;
            let (endpoint, _) = self.endpoint(state).await?;
            devices_net::sync_all(&endpoint, &self.devices, &own, &|id| id.into()).await;
            Ok::<_, String>(())
        };
        let _ = tokio::time::timeout(LEAVE_LIMIT, told).await;
        self.devices.clear();
        Ok(())
    }

    /// Whether devices of the list may open sessions here without a password.
    pub async fn allow_devices(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        allow: bool,
    ) -> Result<(), String> {
        self.check_unguarded().await?;
        let _change = self.host_change.lock().await;
        blocking(state, move |db| {
            let mut config = load_config(db)?;
            config.devices = allow;
            save_config(db, &config)
        })
        .await?;
        self.devices.set_allow(allow);
        if !allow {
            self.kick_members();
        }
        self.refresh_door(state).await;
        Ok(())
    }

    /// Ask the other devices now.
    pub async fn sync_devices_now(self: &Arc<Self>, state: &Arc<AppState>) {
        if self.devices.has_peers() {
            self.ensure_syncer(state, Duration::ZERO);
            self.devices.nudge.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nothing_is_listened_for_without_a_group_or_a_code() {
        let manager = RemoteManager::default();
        assert!(manager.wanted_alpns().is_empty());
        manager
            .devices
            .start_pairing("123456789012".into())
            .unwrap();
        assert_eq!(manager.wanted_alpns(), [DEVICES_ALPN.to_vec()]);
        manager.devices.cancel_pairing();
        assert!(manager.wanted_alpns().is_empty());
        // Hosting alone does not listen for devices.
        manager.host.lock().serving = Some(true);
        assert_eq!(manager.wanted_alpns(), [ALPN.to_vec(), WAKE_ALPN.to_vec()]);
    }

    #[tokio::test]
    async fn whoever_controls_this_computer_cannot_change_the_devices() {
        let (_controller, host, _endpoints) = link::tests::connected_pair().await;
        let manager = RemoteManager::default();
        assert_eq!(manager.check_unguarded().await, Ok(()));
        manager.host.lock().controller = Some(("someone".into(), host.connection.clone()));
        // Every command about devices starts with this check.
        assert_eq!(
            manager.check_unguarded().await,
            Err("being_controlled".into())
        );
    }
}
