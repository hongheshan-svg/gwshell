//! Waking a computer from afar: another computer of the user, in the sleeping
//! one's local network, sends the Wake-on-LAN packet on request.
//!
//! This runs on a protocol of its own (`WAKE_ALPN`) and is told apart from a
//! session before anything is set up, so it never disturbs one. A host without
//! it refuses the connection outright. The request follows the same password
//! exchange as any link, but one-time passwords never open it.

use super::auth::AttemptLimiter;
use super::link::{self, LinkError};
use super::protocol::{read_message, write_message, MAX_HANDSHAKE_LEN, WAKE_ALPN};
use super::servers::Servers;
use super::visitors::is_temporary;
use super::{rendezvous, wake};
use futures_util::stream::{self, StreamExt};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// As many as a computer names of its own, see `wake::own_addresses`.
pub const MAX_ADDRESSES: usize = 4;
/// Requests a helper takes per minute, from everybody together.
const MAX_PER_MINUTE: usize = 6;
/// How long a helper waits for the request after authentication.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// For each helper asked, everything included.
const PER_HELPER: Duration = Duration::from_secs(6);
const AT_ONCE: usize = 6;
const MAX_HELPERS: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Message {
    /// Controller to helper.
    Wake {
        addresses: Vec<String>,
    },
    Sent,
    /// The packets could not be sent from there.
    Failed,
    /// Malformed, or too many requests lately.
    Refused,
}

/// What a helper sends; injected so that tests send nothing.
pub type Sender = Arc<dyn Fn(&[String]) -> Result<(), String> + Send + Sync>;

/// The real thing.
pub fn send_for_real() -> Sender {
    Arc::new(wake::wake)
}

#[derive(Default)]
pub struct Throttle {
    times: Mutex<Vec<Instant>>,
}

impl Throttle {
    fn allow(&self, now: Instant) -> bool {
        let mut times = self.times.lock();
        times.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(60));
        if times.len() >= MAX_PER_MINUTE {
            return false;
        }
        times.push(now);
        true
    }
}

fn acceptable(addresses: &[String]) -> bool {
    (1..=MAX_ADDRESSES).contains(&addresses.len())
        && addresses.iter().all(|a| wake::is_hardware_address(a))
}

/// Helper side: take one request on a connection made with `WAKE_ALPN`.
/// `permanent` is the password; `enabled` the host setting.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    endpoint: &Endpoint,
    connection: Connection,
    enabled: bool,
    permanent: &str,
    name: &str,
    limiter: &AttemptLimiter,
    throttle: &Throttle,
    send: Sender,
) -> Result<(), String> {
    if !enabled || connection.alpn() != WAKE_ALPN {
        connection.close(2u32.into(), b"not offered");
        return Err("not offered".into());
    }
    // A one-time password is never enough: it stays unasked, and unused.
    let password = |_: &[u8; 32], temporary: bool| {
        if temporary {
            String::new()
        } else {
            permanent.to_string()
        }
    };
    let mut link = link::accept(endpoint, connection.clone(), password, name, limiter)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let work = async {
        let message = read_message(&mut link.control_rx, MAX_HANDSHAKE_LEN).await?;
        let Message::Wake { addresses } = message else {
            return Err("expected a request".to_string());
        };
        let reply = if link.temporary || !acceptable(&addresses) || !throttle.allow(Instant::now())
        {
            Message::Refused
        } else {
            match tokio::task::spawn_blocking(move || send(&addresses)).await {
                Ok(Ok(())) => Message::Sent,
                _ => Message::Failed,
            }
        };
        write_message(&mut link.control_tx, &reply).await?;
        let _ = link.control_tx.finish();
        Ok(())
    };
    let done = timeout(REQUEST_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err("request timed out".into()));
    // Closing at once would discard the reply still in flight.
    let _ = timeout(Duration::from_secs(2), connection.closed()).await;
    connection.close(0u32.into(), b"done");
    done
}

/// Controller side: ask one helper; whether it sent the packets.
async fn ask(
    endpoint: &Endpoint,
    host: EndpointAddr,
    password: &str,
    name: &str,
    addresses: &[String],
) -> Result<bool, String> {
    let connection = endpoint
        .connect(host, WAKE_ALPN)
        .await
        .map_err(|e| e.to_string())?;
    let result = async {
        let mut link = link::introduce(
            endpoint,
            connection.clone(),
            password,
            name,
            Default::default(),
        )
        .await
        .map_err(|e: LinkError| format!("{e:?}"))?;
        let request = Message::Wake {
            addresses: addresses.to_vec(),
        };
        write_message(&mut link.control_tx, &request).await?;
        let reply: Message = read_message(&mut link.control_rx, MAX_HANDSHAKE_LEN).await?;
        Ok(reply == Message::Sent)
    }
    .await;
    connection.close(0u32.into(), b"done");
    result
}

/// A saved computer that may be able to help: its device code and password.
pub struct Helper {
    pub code: String,
    pub password: String,
}

/// Ask the helpers at the same time, a few at once, none for long. How many
/// of them sent the packets.
pub async fn ask_all(
    endpoint: &Endpoint,
    servers: &Servers,
    helpers: Vec<Helper>,
    name: &str,
    addresses: &[String],
) -> usize {
    // One address too many, or an odd one, would have all of them refused.
    let usable = addresses.iter().filter(|a| wake::is_hardware_address(a));
    let addresses: &[String] = &usable.take(MAX_ADDRESSES).cloned().collect::<Vec<_>>();
    if addresses.is_empty() {
        return 0;
    }
    stream::iter(
        helpers
            .into_iter()
            .filter(|h| !is_temporary(&h.password))
            .take(MAX_HELPERS),
    )
    .map(|helper| async move {
        let work = async {
            let code = rendezvous::normalize_code(&helper.code)?;
            let host = rendezvous::resolve(servers, &code).await?;
            ask(endpoint, host.into(), &helper.password, name, addresses).await
        };
        matches!(timeout(PER_HELPER, work).await, Ok(Ok(true)))
    })
    .buffer_unordered(AT_ONCE)
    .filter(|sent| std::future::ready(*sent))
    .count()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::protocol::ALPN;
    use iroh::endpoint::presets;
    use iroh::{RelayMode, TransportAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec(), WAKE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap()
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

    const GOOD: [&str; 2] = ["01:23:45:67:89:ab", "cc:dd:ee:ff:00:11"];

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    /// One request against a helper that records what it was asked to send.
    async fn attempt(
        password: &str,
        enabled: bool,
        addresses: &[&str],
    ) -> (Result<bool, String>, Vec<Vec<String>>) {
        let (helper, controller) = (endpoint().await, endpoint().await);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let send: Sender = Arc::new(move |a| {
            recorder.lock().push(a.to_vec());
            Ok(())
        });
        let (limiter, throttle) = (AttemptLimiter::default(), Throttle::default());
        let target = address(&helper);
        let wanted = strings(addresses);
        let (result, _) = tokio::join!(
            ask(&controller, target, password, "controller", &wanted),
            async {
                let connection = helper.accept().await.unwrap().await.unwrap();
                serve(
                    &helper,
                    connection,
                    enabled,
                    "secret-pass",
                    "helper",
                    &limiter,
                    &throttle,
                    send,
                )
                .await
            }
        );
        let seen = seen.lock().clone();
        (result, seen)
    }

    #[tokio::test]
    async fn helper_sends_exactly_what_was_asked() {
        let (result, seen) = attempt("secret-pass", true, &GOOD).await;
        assert_eq!(result, Ok(true));
        assert_eq!(seen, vec![strings(&GOOD)]);
    }

    #[tokio::test]
    async fn helper_refuses_what_it_must_not_send() {
        let (result, seen) = attempt("wrong-pass!", true, &GOOD).await;
        assert!(result.is_err());
        // A one-time code is not enough either, even a right-looking one.
        let (code, seen_code) = attempt("12345678", true, &GOOD).await;
        assert!(code.is_err());
        let (off, seen_off) = attempt("secret-pass", false, &GOOD).await;
        assert!(off.is_err());
        let too_many = ["01:23:45:67:89:ab"; MAX_ADDRESSES + 1];
        let bad: [&[&str]; 6] = [
            &[],
            &["not an address"],
            &["ff:ff:ff:ff:ff:ff"],
            &["01:23:45:67:89:ab", "1:2:3:4:5:6"],
            &["01:23:45:67:89:ab:cd"],
            &too_many,
        ];
        let mut seen_bad = Vec::new();
        for addresses in bad {
            let (result, seen) = attempt("secret-pass", true, addresses).await;
            assert_eq!(result, Ok(false), "{addresses:?}");
            seen_bad.extend(seen);
        }
        for seen in [seen, seen_code, seen_off, seen_bad] {
            assert!(seen.is_empty());
        }
    }

    #[tokio::test]
    async fn requests_are_rate_limited() {
        let throttle = Throttle::default();
        let now = Instant::now();
        assert!((0..MAX_PER_MINUTE).all(|_| throttle.allow(now)));
        assert!(!throttle.allow(now));
        assert!(throttle.allow(now + Duration::from_secs(61)));
    }

    #[tokio::test]
    async fn a_session_on_the_helper_is_left_alone() {
        use crate::remote::protocol::Control;
        let (helper, user, requester) = (endpoint().await, endpoint().await, endpoint().await);
        let target = address(&helper);
        let limiter = Arc::new(AttemptLimiter::default());
        // A session is going on.
        let (session, accepted) = tokio::join!(
            link::connect(
                &user,
                target.clone(),
                "secret-pass",
                "user",
                Default::default()
            ),
            async {
                let connection = helper.accept().await.unwrap().await.unwrap();
                link::accept(
                    &helper,
                    connection,
                    |_, _| "secret-pass".into(),
                    "helper",
                    &limiter,
                )
                .await
            }
        );
        let (mut session, mut accepted) = (session.unwrap(), accepted.unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let send: Sender = Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });
        let throttle = Throttle::default();
        let wanted = strings(&GOOD);
        let (result, served) = tokio::join!(
            ask(&requester, target, "secret-pass", "requester", &wanted),
            async {
                let connection = helper.accept().await.unwrap().await.unwrap();
                serve(
                    &helper,
                    connection,
                    true,
                    "secret-pass",
                    "helper",
                    &limiter,
                    &throttle,
                    send,
                )
                .await
            }
        );
        assert_eq!((result, served), (Ok(true), Ok(())));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // Still connected, and still talking.
        assert!(session.connection.close_reason().is_none());
        write_message(
            &mut session.control_tx,
            &Control::RequestKeyframe { view: 0 },
        )
        .await
        .unwrap();
        let got: Control = read_message(&mut accepted.control_rx, 1024).await.unwrap();
        assert_eq!(got, Control::RequestKeyframe { view: 0 });
    }

    #[tokio::test]
    async fn a_host_without_the_protocol_refuses_before_any_session() {
        let old = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let controller = endpoint().await;
        let old_host = async {
            let incoming = old.accept().await.unwrap();
            assert!(incoming.await.is_err());
        };
        let (found, ()) = tokio::join!(
            async {
                timeout(
                    Duration::from_secs(10),
                    controller.connect(address(&old), WAKE_ALPN),
                )
                .await
                .unwrap()
            },
            old_host
        );
        assert!(found.is_err());
    }

    /// The whole way: look the helper up, reach it, and pass over one that is
    /// not online.
    #[tokio::test]
    #[ignore = "uses the public servers"]
    async fn helpers_are_found_by_their_code() {
        let servers = Servers::default();
        let alpns = vec![ALPN.to_vec(), WAKE_ALPN.to_vec()];
        let helper = servers.endpoint().unwrap().alpns(alpns).bind().await;
        let helper = helper.unwrap();
        timeout(Duration::from_secs(20), helper.online())
            .await
            .unwrap();
        let code = rendezvous::new_code().unwrap();
        rendezvous::publish(&servers, helper.id(), &code)
            .await
            .unwrap();
        let controller = servers.endpoint().unwrap().bind().await.unwrap();
        let of = |code: String| Helper {
            code,
            password: "secret-pass".into(),
        };
        let helpers = vec![of(rendezvous::new_code().unwrap()), of(code)];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let send: Sender = Arc::new(move |a| {
            recorder.lock().push(a.to_vec());
            Ok(())
        });
        let (limiter, throttle) = (AttemptLimiter::default(), Throttle::default());
        let wanted = strings(&GOOD);
        let started = Instant::now();
        let (count, _) = tokio::join!(
            ask_all(&controller, &servers, helpers, "controller", &wanted),
            async {
                let connection = helper.accept().await.unwrap().await.unwrap();
                let pw = "secret-pass";
                serve(
                    &helper, connection, true, pw, "helper", &limiter, &throttle, send,
                )
                .await
            }
        );
        println!("asked within {:?}", started.elapsed());
        assert_eq!(count, 1);
        assert_eq!(*seen.lock(), [wanted]);
    }
}
