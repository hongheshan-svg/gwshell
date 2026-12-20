//! Joining the group by being signed in to the same account.
//!
//! Nothing here trusts the login server: it only said which endpoint ids to
//! try. Both sides learn the other's endpoint id from iroh, exchange values
//! with commitments (so nobody picks a value after seeing the other's), and
//! both people read the same short code off their screens. The computer in the
//! group answers only after its user has said yes to that code, and the new
//! computer takes the list only after its own user has said the codes match.

use super::*;
use crate::remote::account::{commit, comparison_code, new_nonce, opens, Role};
use std::pin::pin;

/// Two people have to answer, one after the other.
pub(super) const LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long the computer in the group waits for the other person's yes.
const JOINER_ANSWERS: Duration = Duration::from_secs(120);

/// Shows the comparison code to the user and returns whether it matched what
/// the other computer shows.
pub type Compare = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

fn refuse(reason: &str) -> Msg {
    Msg::Refused {
        reason: reason.into(),
    }
}

/// The computer in the group, after the first message of a stranger.
pub(super) async fn host(
    host: &mut Host<'_>,
    name: String,
    joiner_commit: Vec<u8>,
) -> Result<(), String> {
    let (joiner, me) = (host.peer, host.endpoint.id());
    // Nothing is said to a computer that is not on the account's list.
    if joiner_commit.len() != 32 || !host.devices.gate.admit(&joiner.to_string()).await {
        return Err(NOT_A_MEMBER.into());
    }
    let nonce = new_nonce()?;
    let mine = Msg::AccountCommit {
        commit: commit(Role::Host, &nonce, &joiner, &me),
    };
    put(host.tx, &mine).await?;
    let Msg::AccountReveal { nonce: theirs } = next(host.rx, MAX_HANDSHAKE_LEN).await? else {
        return Err("expected reveal".into());
    };
    if !opens(Role::Joiner, &joiner_commit, &theirs, &joiner, &me) {
        let _ = put(host.tx, &refuse("bad_reveal")).await;
        return Err("bad reveal".into());
    }
    put(
        host.tx,
        &Msg::AccountReveal {
            nonce: nonce.to_vec(),
        },
    )
    .await?;
    let code = comparison_code(&joiner, &me, &theirs, &nonce);
    let name = clean_name(&name);
    // The question appears now, while the other person reads the same code on
    // their screen: both compare at once.
    let joined = {
        let mut asked = pin!(host.devices.gate.ask(name.clone(), code));
        let mut waiting = pin!(timeout(
            JOINER_ANSWERS,
            read_message(host.rx, MAX_HANDSHAKE_LEN)
        ));
        let (mut yes, mut joined) = (false, None);
        while !yes || joined.is_none() {
            tokio::select! {
                answer = &mut asked, if !yes => {
                    if !answer {
                        let _ = put(host.tx, &Msg::PairVerdict { accepted: false }).await;
                        let _ = host.tx.finish();
                        return Err("declined".into());
                    }
                    yes = true;
                }
                message = &mut waiting, if joined.is_none() => {
                    let message = message.map_err(|_| "timed out".to_string())??;
                    // The other person said no, or something else came.
                    if !matches!(message, Msg::PairJoin(_)) {
                        return Err("declined".into());
                    }
                    joined = Some(message);
                }
            }
        }
        joined
    };
    let Some(Msg::PairJoin(join)) = joined else {
        return Err("declined".into());
    };
    // The name the user was asked about is the name that is stored.
    host.complete(Join { name, ..join }).await
}

/// The computer that wants in: `host` is the address of the endpoint id the
/// server listed. It need not be that computer; the codes tell.
pub async fn join_by_account(
    endpoint: &Endpoint,
    host: EndpointAddr,
    own: &Own,
    devices: &Devices,
    compare: &Compare,
) -> Result<(), String> {
    if devices.in_group() {
        return Err("already_in_group".into());
    }
    if host.id == endpoint.id() {
        return Err("pairing_self".into());
    }
    let connection = link::dial_with(endpoint, host, DEVICES_ALPN)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let result = timeout(LIMIT, join_on(endpoint, &connection, own, devices, compare))
        .await
        .unwrap_or_else(|_| Err("timed out".into()));
    let _ = timeout(Duration::from_secs(1), connection.closed()).await;
    connection.close(0u32.into(), b"done");
    result
}

async fn join_on(
    endpoint: &Endpoint,
    connection: &Connection,
    own: &Own,
    devices: &Devices,
    compare: &Compare,
) -> Result<(), String> {
    // iroh checked that this is the endpoint id we dialed.
    let (me, host) = (endpoint.id(), connection.remote_id());
    let (mut tx, mut rx) = connection.open_bi().await.map_err(|e| e.to_string())?;
    let nonce = new_nonce()?;
    let hello = Msg::AccountHello {
        name: own.name.clone(),
        commit: commit(Role::Joiner, &nonce, &me, &host),
    };
    put(&mut tx, &hello).await?;
    // The other side may first ask the server whether it knows this computer.
    let first = timeout(
        Duration::from_secs(20),
        read_message(&mut rx, MAX_HANDSHAKE_LEN),
    )
    .await
    .map_err(|_| "timed out".to_string())??;
    let host_commit = match first {
        Msg::AccountCommit { commit } => commit,
        Msg::Refused { reason } => return Err(reason),
        _ => return Err("unexpected message".into()),
    };
    put(
        &mut tx,
        &Msg::AccountReveal {
            nonce: nonce.to_vec(),
        },
    )
    .await?;
    let Msg::AccountReveal { nonce: theirs } = next(&mut rx, MAX_HANDSHAKE_LEN).await? else {
        return Err("expected reveal".into());
    };
    if !opens(Role::Host, &host_commit, &theirs, &me, &host) {
        return Err("bad reveal".into());
    }
    let code = comparison_code(&me, &host, &nonce, &theirs);
    if !compare(code).await {
        let _ = put(&mut tx, &refuse("declined")).await;
        return Err("codes_differ".into());
    }
    let join = Msg::PairJoin(Join {
        name: own.name.clone(),
        relay: own.relay.clone(),
        code: own.code.clone(),
    });
    // If the other person already said no, the answer is still on its way.
    let _ = put(&mut tx, &join).await;
    finish_pair(&mut tx, &mut rx, own, devices, &host).await
}
