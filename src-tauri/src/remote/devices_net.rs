//! "My devices" on the network: pairing a new computer, and keeping the lists
//! of the computers in step. Both run on `DEVICES_ALPN`, which is told apart
//! from a session before anything is set up, so neither can be mistaken for a
//! password login or the other way round.
//!
//! Pairing is a SPAKE2 exchange on the one-time secret of the pairing code,
//! with labels of its own and both endpoint ids bound in, then the user of the
//! computer showing the code says yes. Syncing is for members only: anybody
//! else is turned away before a byte is read from them.

use super::account::Gate;
use super::auth::{Confirmation, Exchange};
use super::devices::{
    clean_name, new_member_id, new_secret, parse_pairing, Group, Member, Outcome, Pairing, Wire,
};
use super::link;
use super::protocol::{read_message, write_message, DEVICES_ALPN, MAX_HANDSHAKE_LEN};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::time::timeout;

/// A list of 64 members and 512 tombstones, with room to spare.
const MAX_MSG: usize = 160 * 1024;
/// For one step of an exchange with another computer.
const STEP: Duration = Duration::from_secs(10);
/// Pairing waits for a person; the rest is quick.
const PAIRING_LIMIT: Duration = Duration::from_secs(90);
const SYNC_LIMIT: Duration = Duration::from_secs(20);
/// Everything for one computer in a round of syncing, dialling included.
const PER_DEVICE: Duration = Duration::from_secs(15);
const AT_ONCE: usize = 4;
/// How long and how many removed computers are still told about it.
const NOTICE_WINDOW: u64 = 3 * 24 * 3600;
const MAX_NOTICES: usize = 8;

/// What this computer is, as the others will know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub endpoint: String,
    pub relay: String,
    pub name: String,
    pub code: String,
}

/// What is stored: no secrets in it, only ids and names.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stored {
    pub me: String,
    #[serde(flatten)]
    pub wire: Wire,
}

/// What a change of the list was about.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Change {
    pub added: Vec<Member>,
    pub removed: Vec<Member>,
    /// This computer was removed: its list is gone.
    pub left: bool,
    /// It came from another computer, not from the user.
    pub sync: bool,
}

pub struct Update {
    pub change: Change,
    pub stored: Stored,
    pub version: u64,
}

/// Told after every change, with what to store.
pub type Hook = Arc<dyn Fn(Update) + Send + Sync>;

/// Asks the user whether a computer may join; given its name.
pub type Confirm = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

/// A computer to sync with: a member, or a removed one to tell about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub member: String,
    pub removed: bool,
}

#[derive(Default)]
struct Inner {
    version: u64,
    me: String,
    group: Group,
}

#[derive(Default)]
pub struct Devices {
    inner: Mutex<Inner>,
    pairing: Mutex<Option<Pairing>>,
    hook: Mutex<Option<Hook>>,
    own: Mutex<Option<Own>>,
    seen: Mutex<HashMap<String, u64>>,
    /// Whether members may open sessions here without a password.
    allow: AtomicBool,
    written: Mutex<u64>,
    /// This computer is leaving: nothing is taken in any more.
    leaving: AtomicBool,
    /// Asks the syncing task to go now.
    pub nudge: tokio::sync::Notify,
    /// Who may ask to join by being signed in to the same account.
    pub gate: Gate,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn diff(before: &Group, after: &Group, me: &str, left: bool, sync: bool) -> Change {
    let new = |from: &Group, other: &Group| -> Vec<Member> {
        from.members()
            .filter(|m| m.member != me && other.member(&m.member).is_none())
            .cloned()
            .collect()
    };
    Change {
        added: new(after, before),
        removed: if left {
            new(before, &Group::default())
        } else {
            new(before, after)
        },
        left,
        sync,
    }
}

impl Devices {
    pub fn set_hook(&self, hook: Hook) {
        *self.hook.lock() = Some(hook);
    }

    pub fn load(&self, stored: Stored) {
        let mut inner = self.inner.lock();
        let group = Group::from_wire(stored.wire);
        // A list without its own record is nobody's list.
        inner.me = if group.member(&stored.me).is_some() {
            stored.me
        } else {
            String::new()
        };
        inner.group = if inner.me.is_empty() {
            Group::default()
        } else {
            group
        };
    }

    pub fn set_own(&self, own: Own) {
        *self.own.lock() = Some(own);
    }

    pub fn own(&self) -> Option<Own> {
        self.own.lock().clone()
    }

    pub fn set_allow(&self, allow: bool) {
        self.allow.store(allow, Ordering::Relaxed);
    }

    pub fn allow(&self) -> bool {
        self.allow.load(Ordering::Relaxed)
    }

    fn seal(inner: &mut Inner, change: Change) -> Update {
        inner.version += 1;
        Update {
            change,
            stored: Stored {
                me: inner.me.clone(),
                wire: inner.group.to_wire(),
            },
            version: inner.version,
        }
    }

    fn publish(&self, update: Update) {
        let hook = self.hook.lock().clone();
        if let Some(hook) = hook {
            hook(update);
        }
    }

    /// Whether a write of this version is still the newest, so that updates
    /// stored by different threads cannot leave an old list behind.
    pub fn claim_write(&self, version: u64) -> Option<parking_lot::MutexGuard<'_, u64>> {
        let written = self.written.lock();
        (version > *written).then_some(written)
    }

    /// Whether anybody is in the group with this computer.
    pub fn has_peers(&self) -> bool {
        let inner = self.inner.lock();
        !inner.me.is_empty() && inner.group.members().any(|m| m.member != inner.me)
    }

    pub fn in_group(&self) -> bool {
        !self.inner.lock().me.is_empty()
    }

    pub fn me(&self) -> String {
        self.inner.lock().me.clone()
    }

    pub fn member_by_id(&self, id: &EndpointId) -> Option<Member> {
        self.inner.lock().group.by_id(&id.to_string()).cloned()
    }

    /// Whether this id belongs to a device of the list, which is not this one.
    pub fn is_member(&self, id: &EndpointId) -> bool {
        let inner = self.inner.lock();
        let id = id.to_string();
        inner.group.by_id(&id).is_some_and(|m| m.member != inner.me)
    }

    /// Whether the device may open a session here, as the host allows it.
    pub fn may_open_session(&self, id: &EndpointId) -> bool {
        self.allow() && self.is_member(id)
    }

    pub fn member(&self, member: &str) -> Option<Member> {
        self.inner.lock().group.member(member).cloned()
    }

    pub fn members(&self) -> Vec<Member> {
        self.inner.lock().group.members().cloned().collect()
    }

    pub fn saw(&self, member: &str) {
        self.seen.lock().insert(member.to_string(), now_secs());
    }

    pub fn last_seen(&self, member: &str) -> Option<u64> {
        self.seen.lock().get(member).copied()
    }

    // ---- pairing code ----

    /// Show a new pairing code; an older one stops working.
    pub fn start_pairing(&self, code: String) -> Result<String, String> {
        let pairing = Pairing::new(code, new_secret()?, Instant::now());
        let shown = pairing.shown();
        *self.pairing.lock() = Some(pairing);
        Ok(shown)
    }

    pub fn cancel_pairing(&self) {
        *self.pairing.lock() = None;
    }

    pub fn pairing_active(&self) -> bool {
        self.pairing
            .lock()
            .as_ref()
            .is_some_and(|p| p.active(Instant::now()))
    }

    /// The code and the seconds it has left.
    pub fn pairing_shown(&self) -> Option<(String, u64)> {
        let now = Instant::now();
        let pairing = self.pairing.lock();
        let pairing = pairing.as_ref().filter(|p| p.active(now))?;
        Some((pairing.shown(), pairing.left(now).as_secs()))
    }

    fn pairing_begin(&self) -> Result<(String, String), &'static str> {
        let mut pairing = self.pairing.lock();
        let pairing = pairing.as_mut().ok_or("pairing_void")?;
        let secret = pairing.begin(Instant::now())?;
        Ok((pairing.code.clone(), secret))
    }

    fn pairing_end(&self, outcome: Outcome) {
        if let Some(pairing) = self.pairing.lock().as_mut() {
            pairing.end(outcome);
        }
    }

    #[cfg(test)]
    fn expire_pairing(&self) {
        let mut pairing = self.pairing.lock();
        if let Some(pairing) = pairing.as_mut() {
            pairing.expire();
        }
    }

    // ---- changing the list ----

    /// Make this computer's own record match what it is now.
    pub fn refresh_own(&self, own: &Own) {
        let update = {
            let mut inner = self.inner.lock();
            let Some(mine) = inner.group.by_id(&own.endpoint).cloned() else {
                return;
            };
            inner.me = mine.member.clone();
            let name = clean_name(&own.name);
            if mine.name == name && mine.relay == own.relay && mine.code == own.code {
                return;
            }
            let record = Member {
                name,
                relay: own.relay.clone(),
                code: own.code.clone(),
                rev: mine.rev + 1,
                ..mine
            };
            inner.group.insert(record);
            Self::seal(&mut inner, Change::default())
        };
        self.publish(update);
    }

    /// Take in what another member knows. Returns nothing when this computer
    /// is in no group, so a list can never found one.
    pub fn merge_in(&self, wire: Wire, from_sync: bool) {
        if self.leaving.load(Ordering::Relaxed) {
            return;
        }
        let remote = Group::from_wire(wire);
        let update = {
            let mut inner = self.inner.lock();
            if inner.me.is_empty() {
                return;
            }
            let before = inner.group.clone();
            let mut merged = before.merge(&remote);
            let left = merged.is_removed(&inner.me);
            if left {
                merged = Group::default();
            }
            if merged == before && !left {
                return;
            }
            let change = diff(&before, &merged, &inner.me, left, from_sync);
            if left {
                inner.me.clear();
            }
            inner.group = merged;
            Self::seal(&mut inner, change)
        };
        self.publish(update);
    }

    /// Remove a device, this one included. The tombstone is what is spread.
    pub fn remove(&self, member: &str) -> Result<Member, String> {
        let (gone, update) = {
            let mut inner = self.inner.lock();
            let before = inner.group.clone();
            let gone = inner
                .group
                .remove(member, now_secs())
                .ok_or("member_unknown")?;
            let me = inner.me.clone();
            let change = diff(&before, &inner.group, &me, false, false);
            let update = Self::seal(&mut inner, change);
            (gone, update)
        };
        self.publish(update);
        Ok(gone)
    }

    /// Start leaving: the tombstone of this computer is made, to be spread
    /// before `clear`.
    pub fn begin_leave(&self) -> Result<(), String> {
        let me = self.me();
        if me.is_empty() {
            return Err("not_in_group".into());
        }
        self.leaving.store(true, Ordering::Relaxed);
        self.remove(&me).map(|_| ())
    }

    /// Forget the whole list. What others hold is none of this call's business.
    pub fn clear(&self) {
        self.leaving.store(false, Ordering::Relaxed);
        let update = {
            let mut inner = self.inner.lock();
            let before = std::mem::take(&mut inner.group);
            let me = std::mem::take(&mut inner.me);
            if me.is_empty() && before.is_empty() {
                return;
            }
            let change = Change {
                removed: before
                    .members()
                    .filter(|m| m.member != me)
                    .cloned()
                    .collect(),
                left: true,
                ..Default::default()
            };
            Self::seal(&mut inner, change)
        };
        self.publish(update);
    }

    /// The group as it would be with another computer in it; nothing changes
    /// until `commit_join`.
    fn prepare_join(&self, own: &Own, peer: &EndpointId, join: &Join) -> Result<Prepared, String> {
        let inner = self.inner.lock();
        let mut group = inner.group.clone();
        let me = if inner.me.is_empty() {
            new_member_id()?
        } else {
            inner.me.clone()
        };
        if group.member(&me).is_none() {
            let mine = Member {
                member: me.clone(),
                endpoint: own.endpoint.clone(),
                relay: own.relay.clone(),
                name: own.name.clone(),
                code: own.code.clone(),
                added_at: now_secs(),
                added_by: String::new(),
                rev: 0,
            };
            if !group.insert(mine) {
                return Err("group_invalid".into());
            }
        }
        // Pairing again with the same computer does not make it two.
        let you = match group.by_id(&peer.to_string()) {
            Some(known) => known.member.clone(),
            None => {
                let you = new_member_id()?;
                let record = Member {
                    member: you.clone(),
                    endpoint: peer.to_string(),
                    relay: join.relay.clone(),
                    name: join.name.clone(),
                    code: join.code.clone(),
                    added_at: now_secs(),
                    added_by: me.clone(),
                    rev: 0,
                };
                if !group.insert(record) {
                    return Err("group_invalid".into());
                }
                you
            }
        };
        if group.member(&you).is_none() || group.len() > super::devices::MAX_MEMBERS {
            return Err("group_full".into());
        }
        Ok(Prepared { me, you, group })
    }

    fn commit_join(&self, prepared: Prepared) {
        let update = {
            let mut inner = self.inner.lock();
            let before = inner.group.clone();
            if inner.me.is_empty() {
                inner.me = prepared.me.clone();
            }
            let merged = before.merge(&prepared.group);
            let me = inner.me.clone();
            let change = diff(&before, &merged, &me, false, false);
            inner.group = merged;
            Self::seal(&mut inner, change)
        };
        self.publish(update);
    }

    /// Joiner side: take the group the other computer made.
    fn join(&self, own: &Own, host: &EndpointId, wire: Wire, you: &str) -> Result<(), String> {
        let group = Group::from_wire(wire);
        let mine = group.member(you).ok_or("group_invalid")?;
        let fine = mine.endpoint == own.endpoint
            && mine.relay == own.relay
            && group.by_id(&host.to_string()).is_some()
            && !group.is_removed(you);
        if !fine {
            return Err("group_invalid".into());
        }
        let update = {
            let mut inner = self.inner.lock();
            // A computer in a group would drag the other group along.
            if !inner.me.is_empty() {
                return Err("already_in_group".into());
            }
            let me = you.to_string();
            let change = diff(&inner.group, &group, &me, false, false);
            inner.me = me;
            inner.group = group;
            Self::seal(&mut inner, change)
        };
        self.publish(update);
        Ok(())
    }

    // ---- syncing ----

    pub fn sync_targets(&self) -> Vec<Target> {
        let inner = self.inner.lock();
        let now = now_secs();
        let mut targets: Vec<Target> = inner
            .group
            .members()
            .filter(|m| m.member != inner.me)
            .map(|m| Target {
                id: m.endpoint.clone(),
                member: m.member.clone(),
                removed: false,
            })
            .collect();
        let mut gone: Vec<_> = inner
            .group
            .removed()
            .filter(|r| {
                !r.endpoint.is_empty()
                    && r.member != inner.me
                    && now.saturating_sub(r.at) < NOTICE_WINDOW
                    && inner.group.by_id(&r.endpoint).is_none()
            })
            .collect();
        gone.sort_by_key(|r| std::cmp::Reverse(r.at));
        targets.extend(gone.into_iter().take(MAX_NOTICES).map(|r| Target {
            id: r.endpoint.clone(),
            member: r.member.clone(),
            removed: true,
        }));
        targets
    }

    /// What to tell a computer. One that was removed hears nothing but that.
    fn outgoing_for(&self, peer: &str) -> Wire {
        let inner = self.inner.lock();
        if inner.group.by_id(peer).is_none() && inner.group.removed_by_id(peer).is_some() {
            inner.group.removals_only()
        } else {
            inner.group.to_wire()
        }
    }
}

struct Prepared {
    me: String,
    you: String,
    group: Group,
}

/// Read back from the database.
pub fn parse_stored(json: &str) -> Stored {
    serde_json::from_str(json).unwrap_or_default()
}

mod account_join;
pub use account_join::{join_by_account, Compare};

// ---- wire ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Msg {
    PairHello {
        name: String,
        pake: Vec<u8>,
    },
    PairChallenge {
        pake: Vec<u8>,
    },
    PairProof {
        tag: Vec<u8>,
    },
    PairAccepted {
        tag: Vec<u8>,
    },
    PairJoin(Join),
    PairVerdict {
        accepted: bool,
    },
    PairGroup {
        group: Wire,
        you: String,
    },
    PairDone,
    /// Joining by account: the commitment comes before either value is shown.
    AccountHello {
        name: String,
        commit: Vec<u8>,
    },
    AccountCommit {
        commit: Vec<u8>,
    },
    AccountReveal {
        nonce: Vec<u8>,
    },
    SyncHello {
        group: Wire,
    },
    SyncReply {
        group: Wire,
    },
    Refused {
        reason: String,
    },
}

/// What the joining computer says about itself, once it has the secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Join {
    name: String,
    #[serde(default)]
    relay: String,
    #[serde(default)]
    code: String,
}

async fn next(rx: &mut RecvStream, limit: usize) -> Result<Msg, String> {
    timeout(STEP, read_message(rx, limit))
        .await
        .map_err(|_| "timed out".to_string())?
}

async fn put(tx: &mut SendStream, message: &Msg) -> Result<(), String> {
    timeout(STEP, write_message(tx, message))
        .await
        .map_err(|_| "timed out".to_string())?
}

const NOT_A_MEMBER: &str = "not a member";

/// Pairing has its own labels: neither a pairing exchange nor a login can be
/// replayed as the other, even with the same digits.
const PAIR_CONTEXT: &[u8] = b"gwshell-pair-v1 ";

fn pair_password(code: &str, secret: &str) -> String {
    format!("gwshell-pair-v1 {code} {secret}")
}

fn pair_identity(id: &EndpointId) -> Vec<u8> {
    [PAIR_CONTEXT, id.as_bytes()].concat()
}

// ---- the computer that shows the code ----

/// Take one connection made with `DEVICES_ALPN`: a pairing, or a sync.
pub async fn serve(
    endpoint: &Endpoint,
    connection: Connection,
    devices: &Devices,
    confirm: &Confirm,
) -> Result<(), String> {
    let result = if connection.alpn() == DEVICES_ALPN {
        timeout(
            account_join::LIMIT,
            serve_inner(endpoint, &connection, devices, confirm),
        )
        .await
        .unwrap_or_else(|_| Err("timed out".into()))
    } else {
        Err("not offered".into())
    };
    // Nothing is said to a stranger. To everybody else the answer, a refusal
    // or a no, is still in flight, and closing now would discard it.
    if result != Err(NOT_A_MEMBER.to_string()) {
        let _ = timeout(Duration::from_secs(2), connection.closed()).await;
    }
    connection.close(if result.is_ok() { 0u32 } else { 2u32 }.into(), b"done");
    result
}

async fn serve_inner(
    endpoint: &Endpoint,
    connection: &Connection,
    devices: &Devices,
    confirm: &Confirm,
) -> Result<(), String> {
    let peer = connection.remote_id();
    let member = devices
        .member_by_id(&peer)
        .filter(|m| m.member != devices.me());
    // A stranger gets nothing, not even an answer, unless a code is shown or
    // this computer is signed in for others of the account to ask.
    if member.is_none() && !devices.pairing_active() && !devices.gate.is_open() {
        return Err(NOT_A_MEMBER.into());
    }
    let (mut tx, mut rx) = timeout(STEP, connection.accept_bi())
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let limit = if member.is_some() {
        MAX_MSG
    } else {
        MAX_HANDSHAKE_LEN
    };
    match (next(&mut rx, limit).await?, member) {
        (Msg::SyncHello { group }, Some(member)) => {
            devices.merge_in(group, true);
            devices.saw(&member.member);
            let reply = Msg::SyncReply {
                group: devices.outgoing_for(&peer.to_string()),
            };
            put(&mut tx, &reply).await?;
            let _ = tx.finish();
            Ok(())
        }
        (Msg::AccountHello { name, commit }, None) => {
            let own = devices.own().ok_or("not ready")?;
            let mut host = Host {
                endpoint,
                devices,
                own: &own,
                confirm,
                peer,
                tx: &mut tx,
                rx: &mut rx,
            };
            account_join::host(&mut host, name, commit).await
        }
        (Msg::PairHello { .. }, None) if !devices.pairing_active() => Err(NOT_A_MEMBER.into()),
        (Msg::PairHello { pake, .. }, None) => {
            let own = devices.own().ok_or("not ready")?;
            let (code, secret) = match devices.pairing_begin() {
                Ok(begun) => begun,
                Err(reason) => {
                    let _ = put(
                        &mut tx,
                        &Msg::Refused {
                            reason: reason.into(),
                        },
                    )
                    .await;
                    return Err(reason.into());
                }
            };
            let mut outcome = Outcome::Failed;
            let mut pairing = Host {
                endpoint,
                devices,
                own: &own,
                confirm,
                peer,
                tx: &mut tx,
                rx: &mut rx,
            };
            let result = timeout(
                PAIRING_LIMIT,
                pairing.run(pake, &code, &secret, &mut outcome),
            )
            .await
            .unwrap_or_else(|_| Err("timed out".into()));
            devices.pairing_end(outcome);
            result
        }
        _ => Err("unexpected message".into()),
    }
}

struct Host<'a> {
    endpoint: &'a Endpoint,
    devices: &'a Devices,
    own: &'a Own,
    confirm: &'a Confirm,
    peer: EndpointId,
    tx: &'a mut SendStream,
    rx: &'a mut RecvStream,
}

impl Host<'_> {
    async fn run(
        &mut self,
        pake: Vec<u8>,
        code: &str,
        secret: &str,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let exchange = Exchange::host(
            &pair_password(code, secret),
            &pair_identity(&self.peer),
            &pair_identity(&self.endpoint.id()),
        );
        let challenge = Msg::PairChallenge {
            pake: exchange.message().to_vec(),
        };
        let confirmation: Confirmation = exchange.finish(&pake)?;
        put(self.tx, &challenge).await?;
        let Msg::PairProof { tag } = next(self.rx, MAX_HANDSHAKE_LEN).await? else {
            return Err("expected proof".into());
        };
        if !confirmation.verify_controller(&tag) {
            let wrong = Msg::Refused {
                reason: "wrong_secret".into(),
            };
            let _ = put(self.tx, &wrong).await;
            return Err("wrong secret".into());
        }
        // From here the code is used up, whatever happens next.
        *outcome = Outcome::Used;
        put(
            self.tx,
            &Msg::PairAccepted {
                tag: confirmation.host_tag(),
            },
        )
        .await?;
        let Msg::PairJoin(join) = next(self.rx, MAX_HANDSHAKE_LEN).await? else {
            return Err("expected join".into());
        };
        let join = Join {
            name: clean_name(&join.name),
            ..join
        };
        if !(self.confirm)(join.name.clone()).await {
            let _ = put(self.tx, &Msg::PairVerdict { accepted: false }).await;
            let _ = self.tx.finish();
            return Err("declined".into());
        }
        self.complete(join).await
    }

    /// The user said yes: take the computer in and hand it the list.
    async fn complete(&mut self, join: Join) -> Result<(), String> {
        let prepared = match self.devices.prepare_join(self.own, &self.peer, &join) {
            Ok(prepared) => prepared,
            Err(reason) => {
                let _ = put(
                    self.tx,
                    &Msg::Refused {
                        reason: reason.clone(),
                    },
                )
                .await;
                return Err(reason);
            }
        };
        put(self.tx, &Msg::PairVerdict { accepted: true }).await?;
        let group = Msg::PairGroup {
            group: prepared.group.to_wire(),
            you: prepared.you.clone(),
        };
        put(self.tx, &group).await?;
        // The other side has the list only when it says so; until then this
        // computer does not trust it.
        let Msg::PairDone = next(self.rx, MAX_HANDSHAKE_LEN).await? else {
            return Err("expected done".into());
        };
        let you = prepared.you.clone();
        self.devices.commit_join(prepared);
        self.devices.saw(&you);
        let _ = self.tx.finish();
        Ok(())
    }
}

// ---- the computer that enters the code ----

/// Join the group of the computer showing `input`, which is at `host`.
pub async fn pair(
    endpoint: &Endpoint,
    host: EndpointAddr,
    input: &str,
    own: &Own,
    devices: &Devices,
) -> Result<(), String> {
    let (code, secret) = parse_pairing(input)?;
    if devices.in_group() {
        return Err("already_in_group".into());
    }
    let host_id = host.id;
    if host_id == endpoint.id() {
        return Err("pairing_self".into());
    }
    let connection = link::dial_with(endpoint, host, DEVICES_ALPN)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let result = timeout(
        PAIRING_LIMIT,
        pair_on(endpoint, &connection, &code, &secret, own, devices, host_id),
    )
    .await
    .unwrap_or_else(|_| Err("timed out".into()));
    // Closing at once would discard what is still in flight.
    let _ = timeout(Duration::from_secs(1), connection.closed()).await;
    connection.close(0u32.into(), b"done");
    result
}

async fn pair_on(
    endpoint: &Endpoint,
    connection: &Connection,
    code: &str,
    secret: &str,
    own: &Own,
    devices: &Devices,
    host: EndpointId,
) -> Result<(), String> {
    let (mut tx, mut rx) = connection.open_bi().await.map_err(|e| e.to_string())?;
    let exchange = Exchange::controller(
        &pair_password(code, secret),
        &pair_identity(&endpoint.id()),
        &pair_identity(&connection.remote_id()),
    );
    let hello = Msg::PairHello {
        name: own.name.clone(),
        pake: exchange.message().to_vec(),
    };
    put(&mut tx, &hello).await?;
    let confirmation = match next(&mut rx, MAX_HANDSHAKE_LEN).await? {
        Msg::PairChallenge { pake } => exchange.finish(&pake)?,
        Msg::Refused { reason } => return Err(reason),
        _ => return Err("unexpected message".into()),
    };
    let proof = Msg::PairProof {
        tag: confirmation.controller_tag(),
    };
    put(&mut tx, &proof).await?;
    match next(&mut rx, MAX_HANDSHAKE_LEN).await? {
        Msg::PairAccepted { tag } if confirmation.verify_host(&tag) => {}
        Msg::PairAccepted { .. } => return Err("host_unverified".into()),
        Msg::Refused { reason } => return Err(reason),
        _ => return Err("unexpected message".into()),
    }
    let join = Msg::PairJoin(Join {
        name: own.name.clone(),
        relay: own.relay.clone(),
        code: own.code.clone(),
    });
    put(&mut tx, &join).await?;
    finish_pair(&mut tx, &mut rx, own, devices, &host).await
}

/// After the join was sent: the other user answers, then the list comes.
async fn finish_pair(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    own: &Own,
    devices: &Devices,
    host: &EndpointId,
) -> Result<(), String> {
    // The other user has to answer first.
    let verdict = timeout(
        Duration::from_secs(100),
        read_message(rx, MAX_HANDSHAKE_LEN),
    )
    .await
    .map_err(|_| "timed out".to_string())??;
    match verdict {
        Msg::PairVerdict { accepted: true } => {}
        Msg::PairVerdict { accepted: false } => return Err("declined".into()),
        Msg::Refused { reason } => return Err(reason),
        _ => return Err("unexpected message".into()),
    }
    let Msg::PairGroup { group, you } = next(rx, MAX_MSG).await? else {
        return Err("expected the group".into());
    };
    devices.join(own, host, group, &you)?;
    put(tx, &Msg::PairDone).await?;
    let _ = tx.finish();
    Ok(())
}

// ---- keeping lists in step ----

/// Ask one computer for its list and give it ours.
async fn sync_with(
    endpoint: &Endpoint,
    address: EndpointAddr,
    devices: &Devices,
    target: &Target,
) -> Result<(), String> {
    let connection = link::dial_with(endpoint, address, DEVICES_ALPN)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let exchange = async {
        let (mut tx, mut rx) = connection.open_bi().await.map_err(|e| e.to_string())?;
        let hello = Msg::SyncHello {
            group: devices.outgoing_for(&target.id),
        };
        put(&mut tx, &hello).await?;
        let _ = tx.finish();
        match next(&mut rx, MAX_MSG).await? {
            // A computer that was removed is only told, never asked.
            Msg::SyncReply { group } if !target.removed => {
                devices.merge_in(group, true);
                devices.saw(&target.member);
                Ok(())
            }
            Msg::SyncReply { .. } => Ok(()),
            _ => Err("refused".to_string()),
        }
    };
    let result = timeout(SYNC_LIMIT, exchange)
        .await
        .unwrap_or_else(|_| Err("timed out".into()));
    connection.close(0u32.into(), b"done");
    result
}

/// One round with every other member, a few at a time, none for long. How
/// many answered.
pub async fn sync_all(
    endpoint: &Endpoint,
    devices: &Devices,
    own: &Own,
    address_of: &(dyn Fn(EndpointId) -> EndpointAddr + Sync),
) -> usize {
    devices.refresh_own(own);
    stream::iter(devices.sync_targets())
        .map(|target| async move {
            let Ok(id) = EndpointId::from_str(&target.id) else {
                return false;
            };
            let work = sync_with(endpoint, address_of(id), devices, &target);
            matches!(timeout(PER_DEVICE, work).await, Ok(Ok(())))
        })
        .buffer_unordered(AT_ONCE)
        .filter(|answered| std::future::ready(*answered))
        .count()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::auth::AttemptLimiter;
    use crate::remote::protocol::{Handshake, ALPN, MEMBER_ALPN};
    use iroh::endpoint::presets;
    use iroh::{RelayMode, SecretKey, TransportAddr};

    struct Node {
        endpoint: Endpoint,
        devices: Arc<Devices>,
        own: Own,
        /// The names it was asked about.
        asked: Arc<Mutex<Vec<String>>>,
        /// Connections that are not for the devices protocol.
        inbox: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Connection>>>,
        yes: Arc<AtomicBool>,
    }

    fn address(endpoint: &Endpoint) -> EndpointAddr {
        let port = endpoint
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .unwrap()
            .port();
        EndpointAddr::from_parts(
            endpoint.id(),
            [TransportAddr::Ip(([127, 0, 0, 1], port).into())],
        )
    }

    async fn node(name: &str, number: u8) -> Node {
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![
                ALPN.to_vec(),
                MEMBER_ALPN.to_vec(),
                DEVICES_ALPN.to_vec(),
            ])
            .bind()
            .await
            .unwrap();
        let own = Own {
            endpoint: endpoint.id().to_string(),
            relay: SecretKey::from_bytes(&[number; 32]).public().to_string(),
            name: name.into(),
            code: format!("{:012}", u64::from(number) * 1_000_003),
        };
        let devices = Arc::new(Devices::default());
        devices.set_own(own.clone());
        devices.set_allow(true);
        let (asked, yes) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(true)),
        );
        let confirm: Confirm = {
            let (asked, yes) = (asked.clone(), yes.clone());
            Arc::new(move |name| {
                let (asked, yes) = (asked.clone(), yes.clone());
                Box::pin(async move {
                    asked.lock().push(name);
                    yes.load(Ordering::Relaxed)
                })
            })
        };
        let door = (endpoint.clone(), devices.clone());
        let (forward, inbox) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(incoming) = door.0.accept().await {
                let (endpoint, devices, confirm) =
                    (door.0.clone(), door.1.clone(), confirm.clone());
                let forward = forward.clone();
                tokio::spawn(async move {
                    let Ok(connection) = incoming.await else {
                        return;
                    };
                    if connection.alpn() == DEVICES_ALPN {
                        let _ = serve(&endpoint, connection, &devices, &confirm).await;
                    } else {
                        let _ = forward.send(connection);
                    }
                });
            }
        });
        Node {
            endpoint,
            devices,
            own,
            asked,
            inbox: Arc::new(tokio::sync::Mutex::new(inbox)),
            yes,
        }
    }

    impl Node {
        fn code(&self) -> String {
            self.devices.start_pairing(self.own.code.clone()).unwrap()
        }

        async fn join(&self, shown: &str, to: &Node) -> Result<(), String> {
            pair(
                &self.endpoint,
                address(&to.endpoint),
                shown,
                &self.own,
                &self.devices,
            )
            .await
        }

        fn knows(&self, other: &Node) -> bool {
            self.devices.is_member(&other.endpoint.id())
        }

        async fn sync(&self, others: &[&Node]) -> usize {
            let book: HashMap<_, _> = others
                .iter()
                .map(|n| (n.endpoint.id(), address(&n.endpoint)))
                .collect();
            let address_of = move |id: EndpointId| {
                book.get(&id)
                    .cloned()
                    .unwrap_or_else(|| EndpointAddr::from(id))
            };
            sync_all(&self.endpoint, &self.devices, &self.own, &address_of).await
        }
    }

    /// Two computers in one group.
    async fn paired() -> (Node, Node) {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        let shown = a.code();
        b.join(&shown, &a).await.unwrap();
        (a, b)
    }

    fn names(node: &Node) -> Vec<String> {
        let mut names: Vec<_> = node.devices.members().into_iter().map(|m| m.name).collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn pairing_with_the_right_code_makes_one_group() {
        let (a, b) = paired().await;
        assert_eq!(names(&a), ["alpha", "beta"]);
        assert_eq!(names(&b), ["alpha", "beta"]);
        assert!(a.knows(&b) && b.knows(&a));
        assert_eq!(*a.asked.lock(), ["beta"]);
        let record = a.devices.member_by_id(&b.endpoint.id()).unwrap();
        assert_eq!(record.added_by, a.devices.me());
        assert_eq!(record.relay, b.own.relay);
        assert_eq!(b.devices.me(), record.member);
        // A code is good once.
        let third = node("gamma", 3).await;
        assert!(third.join(&a.code().replace(' ', "x"), &a).await.is_err());
    }

    #[tokio::test]
    async fn a_wrong_secret_never_gets_in_and_three_tries_void_the_code() {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        let shown = a.code();
        let (code, secret) = parse_pairing(&shown).unwrap();
        let wrong = format!("{code}{:08}", secret.parse::<u64>().unwrap() ^ 1);
        for _ in 0..3 {
            assert!(b.join(&wrong, &a).await.is_err());
        }
        assert!(a.asked.lock().is_empty());
        // Even the right one is void by now.
        assert!(b.join(&shown, &a).await.is_err());
        assert!(!a.devices.pairing_active());
        assert!(!a.knows(&b) && !b.knows(&a) && !b.devices.in_group());
    }

    #[tokio::test]
    async fn a_code_that_ran_out_does_not_work() {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        let shown = a.code();
        a.devices.expire_pairing();
        assert!(b.join(&shown, &a).await.is_err());
        assert!(!a.knows(&b) && !b.devices.in_group());
    }

    #[tokio::test]
    async fn without_a_code_shown_a_stranger_is_turned_away() {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        let shown = a.code();
        a.devices.cancel_pairing();
        assert!(b.join(&shown, &a).await.is_err());
    }

    #[tokio::test]
    async fn the_user_can_decline_and_the_code_is_gone() {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        a.yes.store(false, Ordering::Relaxed);
        let shown = a.code();
        assert_eq!(b.join(&shown, &a).await, Err("declined".into()));
        assert_eq!(*a.asked.lock(), ["beta"]);
        a.yes.store(true, Ordering::Relaxed);
        assert!(b.join(&shown, &a).await.is_err());
        assert!(!a.devices.in_group() && !b.devices.in_group());
    }

    #[tokio::test]
    async fn a_computer_in_a_group_does_not_join_another() {
        let (a, b) = paired().await;
        let c = node("gamma", 3).await;
        let shown = c.code();
        assert_eq!(b.join(&shown, &c).await, Err("already_in_group".into()));
        assert!(c.asked.lock().is_empty());
        assert!(!c.devices.in_group());
        drop(a);
    }

    #[tokio::test]
    async fn pairing_and_login_cannot_stand_in_for_each_other() {
        let (a, b) = (node("alpha", 1).await, node("beta", 2).await);
        a.code();
        // A login hello on the devices protocol.
        let connection = link::dial_with(&b.endpoint, address(&a.endpoint), DEVICES_ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = connection.open_bi().await.unwrap();
        let hello = Handshake::Hello {
            device_name: "beta".into(),
            pake: vec![1; 33],
            temporary: false,
            take_over: false,
            watch: false,
        };
        write_message(&mut tx, &hello).await.unwrap();
        assert!(read_message::<_, Msg>(&mut rx, MAX_MSG).await.is_err());
        assert!(!a.devices.in_group());

        // A pairing hello on the login protocol.
        let connection = link::dial(&b.endpoint, address(&a.endpoint)).await.unwrap();
        let (host, inbox) = (a.endpoint.clone(), a.inbox.clone());
        let login = tokio::spawn(async move {
            let connection = inbox.lock().await.recv().await.unwrap();
            let limiter = AttemptLimiter::default();
            link::accept(
                &host,
                connection,
                |_, _| "secret-pass".into(),
                "alpha",
                &limiter,
            )
            .await
        });
        let (mut tx, _rx) = connection.open_bi().await.unwrap();
        let pairing = Msg::PairHello {
            name: "beta".into(),
            pake: vec![1; 33],
        };
        write_message(&mut tx, &pairing).await.unwrap();
        assert!(login.await.unwrap().is_err());
        // And the SPAKE exchange of one is no key for the other.
        let secret = "12345678";
        let login = Exchange::controller(secret, b"x", b"y");
        let pairing = Exchange::host(&pair_password("123456789012", secret), b"x", b"y");
        let (l, p) = (login.message().to_vec(), pairing.message().to_vec());
        let (login, pairing) = (login.finish(&p).unwrap(), pairing.finish(&l).unwrap());
        assert!(!pairing.verify_controller(&login.controller_tag()));
    }

    #[tokio::test]
    async fn only_members_open_sessions_without_a_password() {
        let (a, b) = paired().await;
        let stranger = node("stranger", 9).await;
        let session = |from: &Node, to: &Node| {
            let (from_endpoint, inbox, devices) =
                (from.endpoint.clone(), to.inbox.clone(), to.devices.clone());
            let target = address(&to.endpoint);
            async move {
                let host = tokio::spawn(async move {
                    let connection = inbox.lock().await.recv().await.unwrap();
                    let link =
                        link::accept_member(connection, |id| devices.may_open_session(id), "host")
                            .await;
                    // Dropping the link would end the connection.
                    let ok = link.is_ok();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    ok
                });
                let connection = link::dial_with(&from_endpoint, target, MEMBER_ALPN)
                    .await
                    .unwrap();
                let controller = link::introduce_member(connection, "me", Default::default()).await;
                let accepted = host.await.unwrap();
                (controller.map(|l| l.member).unwrap_or(false), accepted)
            }
        };
        assert_eq!(session(&b, &a).await, (true, true));
        assert_eq!(session(&a, &b).await, (true, true));
        assert_eq!(session(&stranger, &a).await, (false, false));
        // The host option.
        a.devices.set_allow(false);
        assert_eq!(session(&b, &a).await, (false, false));
        a.devices.set_allow(true);
        // Removed: no more.
        let record = a.devices.member_by_id(&b.endpoint.id()).unwrap();
        a.devices.remove(&record.member).unwrap();
        assert_eq!(session(&b, &a).await, (false, false));
        assert!(!a.devices.is_member(&b.endpoint.id()));
    }

    #[tokio::test]
    async fn a_member_hello_is_no_login_and_a_login_is_no_member_hello() {
        let (a, b) = paired().await;
        let (host, inbox) = (a.endpoint.clone(), a.inbox.clone());
        let login = tokio::spawn(async move {
            let connection = inbox.lock().await.recv().await.unwrap();
            let limiter = AttemptLimiter::default();
            link::accept(
                &host,
                connection,
                |_, _| "secret-pass".into(),
                "alpha",
                &limiter,
            )
            .await
        });
        // The member hello on the password protocol.
        let connection = link::dial(&b.endpoint, address(&a.endpoint)).await.unwrap();
        let (mut tx, _rx) = connection.open_bi().await.unwrap();
        let hello = Handshake::Member {
            device_name: "beta".into(),
            take_over: false,
            watch: false,
        };
        write_message(&mut tx, &hello).await.unwrap();
        assert!(login.await.unwrap().is_err());
        // The password protocol on the member protocol.
        let (devices, inbox) = (a.devices.clone(), a.inbox.clone());
        let member = tokio::spawn(async move {
            let connection = inbox.lock().await.recv().await.unwrap();
            link::accept_member(connection, |id| devices.may_open_session(id), "alpha").await
        });
        let connection = link::dial_with(&b.endpoint, address(&a.endpoint), MEMBER_ALPN)
            .await
            .unwrap();
        let result = link::introduce(
            &b.endpoint,
            connection,
            "secret-pass",
            "beta",
            Default::default(),
        )
        .await;
        assert!(result.is_err());
        assert!(member.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_new_member_and_a_removal_spread_and_the_removed_one_is_told() {
        let (a, b) = paired().await;
        let c = node("gamma", 3).await;
        let shown = a.code();
        c.join(&shown, &a).await.unwrap();
        assert!(!b.knows(&c));
        // B hears of C from A.
        assert_eq!(b.sync(&[&a]).await, 1);
        assert!(b.knows(&c));
        assert_eq!(names(&b), ["alpha", "beta", "gamma"]);
        // And C of B.
        assert_eq!(c.sync(&[&a]).await, 1);
        assert!(c.knows(&a));
        assert_eq!(c.sync(&[&a, &b]).await, 2);
        assert!(c.knows(&b));

        // A removes C. B hears it, and C is told by A.
        let record = a.devices.member_by_id(&c.endpoint.id()).unwrap();
        a.devices.remove(&record.member).unwrap();
        assert!(!a.knows(&c));
        assert_eq!(a.sync(&[&b, &c]).await, 2);
        assert!(
            !c.devices.in_group(),
            "the removed computer clears its list"
        );
        assert_eq!(b.sync(&[&a]).await, 1);
        assert!(!b.knows(&c));
        assert_eq!(names(&b), ["alpha", "beta"]);
    }

    #[tokio::test]
    async fn the_removed_computer_learns_nothing_new_and_cannot_come_back() {
        let (a, b) = paired().await;
        let c = node("gamma", 3).await;
        let shown = a.code();
        c.join(&shown, &a).await.unwrap();
        b.sync(&[&a]).await;
        let d = node("delta", 4).await;
        let shown = a.code();
        d.join(&shown, &a).await.unwrap();
        // C is removed while B is away.
        let record = a.devices.member_by_id(&c.endpoint.id()).unwrap();
        a.devices.remove(&record.member).unwrap();
        // The notice carries the removal, and not a word about D.
        let notice = a.devices.outgoing_for(&c.endpoint.id().to_string());
        assert!(notice.members.is_empty());
        // B still trusts C, and C still trusts B. C tries to sync with A, who refuses.
        c.sync(&[&a]).await;
        assert!(c.devices.in_group());
        assert!(!a.knows(&c));
        // B, who has not heard yet, syncs with A and with C, whose list
        // still has C in it: C does not come back.
        b.sync(&[&a, &c]).await;
        assert!(!b.knows(&c));
        assert!(!a.knows(&c));
        // A tells C, which clears its list, and says so.
        a.sync(&[&b, &c, &d]).await;
        assert!(!c.devices.in_group());
        let stale = b.devices.members();
        assert!(stale.iter().all(|m| m.name != "gamma"));
        assert!(b.knows(&d));
        assert!(!a.knows(&c));
    }

    #[tokio::test]
    async fn a_stranger_cannot_sync() {
        let (a, _b) = paired().await;
        let stranger = node("stranger", 9).await;
        // Not even a group of its own gets it anywhere.
        stranger.devices.merge_in(a.devices.outgoing_for("x"), true);
        let before = names(&a);
        let connection = link::dial_with(&stranger.endpoint, address(&a.endpoint), DEVICES_ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = connection.open_bi().await.unwrap();
        let hello = Msg::SyncHello {
            group: Group::default().to_wire(),
        };
        let _ = write_message(&mut tx, &hello).await;
        assert!(read_message::<_, Msg>(&mut rx, MAX_MSG).await.is_err());
        assert_eq!(names(&a), before);
    }

    #[tokio::test]
    async fn pairing_works_while_the_host_is_not_serving() {
        // Nothing here accepts the login protocol: only the devices one.
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![DEVICES_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let other = node("beta", 2).await;
        let dial = link::dial(&other.endpoint, address(&endpoint)).await;
        assert!(dial.is_err());
    }

    #[test]
    fn what_is_stored_has_no_secret_and_loads_back() {
        let devices = Devices::default();
        let stored = Stored {
            me: "x".into(),
            wire: Wire::default(),
        };
        let json = serde_json::to_string(&stored).unwrap();
        assert!(!json.to_lowercase().contains("password"));
        // A list without its own record is nobody's.
        devices.load(parse_stored(&json));
        assert!(!devices.in_group());
        devices.load(parse_stored("garbage"));
        assert!(!devices.in_group());
    }

    mod account_tests {
        use super::*;
        include!("devices_net/account_tests.rs");
    }

    mod account_e2e {
        use super::account_tests::*;
        use super::*;
        include!("devices_net/account_e2e.rs");
    }
}
