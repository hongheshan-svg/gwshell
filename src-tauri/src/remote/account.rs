//! Signing in with an account, so that a person's computers find each other.
//!
//! The login server (see `server/`) and WeChat are NOT trusted to let a computer
//! in. A sign-in only says "this computer claims to belong to the same person"
//! and gives a list of endpoint ids to try. What lets one in is the same as for
//! a pairing code: iroh proves the endpoint ids of both sides, a person on the
//! computer that is already in the group says yes, and both screens show one
//! comparison code made from both ids and fresh random values of both sides.
//! Each side commits to its value before it sees the other's, so a computer in
//! the middle cannot search for a pair of values that make both codes equal.
//! A hostile server can refuse service, and nothing more.

use super::devices::clean_name;
use futures_util::future::BoxFuture;
use iroh::{EndpointId, SecretKey};
use parking_lot::Mutex;
use reqwest::Url;
use ring::digest;
use serde::Deserialize;
use std::collections::HashSet;
use std::time::{Duration, Instant};

// ---- the comparison code ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Joiner,
    Host,
}

fn sha256(parts: &[&[u8]]) -> Vec<u8> {
    let mut context = digest::Context::new(&digest::SHA256);
    for part in parts {
        context.update(part);
    }
    context.finish().as_ref().to_vec()
}

pub fn new_nonce() -> Result<[u8; 32], String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// What a side says first, before it knows the other's value.
pub fn commit(role: Role, nonce: &[u8], joiner: &EndpointId, host: &EndpointId) -> Vec<u8> {
    let role: &[u8] = if role == Role::Joiner {
        b"joiner"
    } else {
        b"host"
    };
    sha256(&[
        b"gwshell-account-commit-v1 ",
        role,
        nonce,
        joiner.as_bytes(),
        host.as_bytes(),
    ])
}

pub fn opens(
    role: Role,
    commitment: &[u8],
    nonce: &[u8],
    joiner: &EndpointId,
    host: &EndpointId,
) -> bool {
    nonce.len() == 32 && commit(role, nonce, joiner, host) == commitment
}

/// Six digits both people read off their screens.
pub fn comparison_code(
    joiner: &EndpointId,
    host: &EndpointId,
    joiner_nonce: &[u8],
    host_nonce: &[u8],
) -> String {
    let hash = sha256(&[
        b"gwshell-account-code-v1 ",
        joiner.as_bytes(),
        host.as_bytes(),
        joiner_nonce,
        host_nonce,
    ]);
    let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) % 1_000_000;
    format!("{:03} {:03}", number / 1000, number % 1000)
}

// ---- who may ask, on the computer that is already in the group ----

/// Shows the question with the comparison code to the user: name, code.
pub type Asker = std::sync::Arc<dyn Fn(String, String) -> BoxFuture<'static, bool> + Send + Sync>;
/// Asks the login server for the endpoint ids of the account right now.
pub type Refresher =
    std::sync::Arc<dyn Fn() -> BoxFuture<'static, Option<Vec<String>>> + Send + Sync>;

const TRIES: usize = 6;
const TRY_WINDOW: Duration = Duration::from_secs(10 * 60);
const REFRESH_EVERY: Duration = Duration::from_secs(10);

#[derive(Default)]
struct GateInner {
    open: bool,
    allowed: HashSet<String>,
    tries: Vec<Instant>,
    refreshed: Option<Instant>,
    asker: Option<Asker>,
    refresher: Option<Refresher>,
}

/// Whether this computer takes in requests of the account at all. It is open
/// while this computer is signed in. The list of the server only spares the
/// user questions from strangers: the server is not asked who may join.
#[derive(Default)]
pub struct Gate {
    inner: Mutex<GateInner>,
}

impl Gate {
    pub fn set_open(&self, open: bool) {
        let mut inner = self.inner.lock();
        inner.open = open;
        if !open {
            inner.allowed.clear();
        }
    }

    pub fn is_open(&self) -> bool {
        self.inner.lock().open
    }

    pub fn set_allowed(&self, ids: impl IntoIterator<Item = String>) {
        self.inner.lock().allowed = ids.into_iter().collect();
    }

    pub fn set_asker(&self, asker: Asker) {
        self.inner.lock().asker = Some(asker);
    }

    pub fn set_refresher(&self, refresher: Refresher) {
        self.inner.lock().refresher = Some(refresher);
    }

    /// Whether this computer listens to the peer at all. Strangers are told
    /// nothing, and a few tries only, so that nobody can fill the screen.
    pub async fn admit(&self, peer: &str) -> bool {
        let refresher = {
            let inner = self.inner.lock();
            if !inner.open {
                return false;
            }
            if inner.allowed.contains(peer) {
                None
            } else if inner
                .refreshed
                .is_some_and(|at| at.elapsed() < REFRESH_EVERY)
            {
                return false;
            } else {
                inner.refresher.clone()
            }
        };
        if let Some(refresher) = refresher {
            self.inner.lock().refreshed = Some(Instant::now());
            let fresh = tokio::time::timeout(Duration::from_secs(10), refresher()).await;
            if let Ok(Some(ids)) = fresh {
                self.set_allowed(ids);
            }
        }
        let mut inner = self.inner.lock();
        if !inner.open || !inner.allowed.contains(peer) {
            return false;
        }
        inner.tries.retain(|at| at.elapsed() < TRY_WINDOW);
        if inner.tries.len() >= TRIES {
            return false;
        }
        inner.tries.push(Instant::now());
        true
    }

    pub async fn ask(&self, name: String, code: String) -> bool {
        let asker = self.inner.lock().asker.clone();
        match asker {
            Some(asker) => asker(name, code).await,
            None => false,
        }
    }
}

// ---- the login server ----

const CALL_LIMIT: Duration = Duration::from_secs(10);
const MAX_REPLY: usize = 256 * 1024;
pub const MAX_PEERS: usize = 64;

/// https, or http to this very computer.
pub fn check_login_address(address: &str) -> Result<(), String> {
    let url = Url::parse(address).map_err(|_| "bad_server_address")?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.host_str().is_some();
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let fine = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if bare && fine {
        Ok(())
    } else {
        Err("bad_server_address".into())
    }
}

/// Where the system browser may be sent: a web page, nothing else.
fn is_web_address(address: &str) -> bool {
    let Ok(url) = Url::parse(address) else {
        return false;
    };
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let scheme = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    scheme && url.host_str().is_some() && url.username().is_empty() && url.password().is_none()
}

/// A computer the login server says belongs to the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub endpoint: String,
    pub name: String,
}

pub struct Started {
    pub login_id: String,
    pub poll_secret: String,
    /// Where the person scans the code, in the browser.
    pub url: String,
    pub expires_in: u64,
}

pub enum Polled {
    Wait,
    Denied,
    Ready { token: String },
}

#[derive(Clone)]
pub struct Server {
    base: String,
    http: reqwest::Client,
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a computer signs: purpose, endpoint, challenge and the thing it vouches for.
pub fn proof_message(purpose: &str, endpoint: &str, challenge: &str, extra: &str) -> Vec<u8> {
    format!("gwshell-login-v1\0{purpose}\0{endpoint}\0{challenge}\0{extra}").into_bytes()
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Server {
    pub fn new(base: &str, proxy: Option<Url>) -> Result<Self, String> {
        check_login_address(base)?;
        let mut builder = reqwest::Client::builder()
            .timeout(CALL_LIMIT)
            .connect_timeout(Duration::from_secs(5))
            // A server that sends us elsewhere is not followed.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy) = proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| e.to_string())?);
        }
        let http = builder.build().map_err(|e| e.to_string())?;
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            http,
        })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<serde_json::Value, String> {
        let mut response = tokio::time::timeout(CALL_LIMIT, request.send())
            .await
            .map_err(|_| "login_timeout".to_string())?
            .map_err(|e| format!("login_unreachable: {}", e.without_url()))?;
        let status = response.status();
        let mut body = Vec::new();
        // The client's own time limit covers this too.
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("login_unreachable: {}", e.without_url()))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_REPLY {
                return Err("login_bad_reply".into());
            }
        }
        match status.as_u16() {
            200..=299 => Ok(serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null)),
            401 => Err("login_expired".into()),
            404 => Err("login_not_found".into()),
            429 => Err("login_busy".into()),
            _ => Err(format!("login_error_{}", status.as_u16())),
        }
    }

    async fn challenge(&self) -> Result<String, String> {
        let reply = self
            .send(self.http.post(format!("{}/v1/challenge", self.base)))
            .await?;
        let challenge = reply["challenge"].as_str().unwrap_or_default();
        if is_hex(challenge, 32) {
            Ok(challenge.to_string())
        } else {
            Err("login_bad_reply".into())
        }
    }

    /// Challenge and signature, as the server wants them.
    async fn proof(
        &self,
        key: &SecretKey,
        purpose: &str,
        extra: &str,
    ) -> Result<serde_json::Value, String> {
        let challenge = self.challenge().await?;
        let endpoint = key.public().to_string();
        let signature = key.sign(&proof_message(purpose, &endpoint, &challenge, extra));
        Ok(
            serde_json::json!({ "challenge": challenge, "signature": to_hex(&signature.to_bytes()) }),
        )
    }

    pub async fn start(&self, key: &SecretKey, name: &str) -> Result<Started, String> {
        let mut body = self.proof(key, "start", name).await?;
        body["endpoint"] = key.public().to_string().into();
        body["name"] = name.into();
        let reply = self
            .send(
                self.http
                    .post(format!("{}/v1/login/start", self.base))
                    .json(&body),
            )
            .await?;
        let text = |name: &str| reply[name].as_str().unwrap_or_default().to_string();
        let started = Started {
            login_id: text("login_id"),
            poll_secret: text("poll_secret"),
            url: text("url"),
            expires_in: reply["expires_in"].as_u64().unwrap_or(300).clamp(30, 900),
        };
        // The address goes to the system browser: nothing but a web page.
        if !is_web_address(&started.url)
            || !is_hex(&started.login_id, 32)
            || !is_hex(&started.poll_secret, 64)
        {
            return Err("login_bad_reply".into());
        }
        Ok(started)
    }

    pub async fn poll(&self, key: &SecretKey, started: &Started) -> Result<Polled, String> {
        let mut body = self.proof(key, "poll", &started.login_id).await?;
        body["login_id"] = started.login_id.clone().into();
        body["poll_secret"] = started.poll_secret.clone().into();
        let reply = self
            .send(
                self.http
                    .post(format!("{}/v1/login/poll", self.base))
                    .json(&body),
            )
            .await?;
        match reply["status"].as_str() {
            Some("wait") => Ok(Polled::Wait),
            Some("denied") => Ok(Polled::Denied),
            Some("ready") => match reply["token"].as_str() {
                Some(token) if is_hex(token, 64) => Ok(Polled::Ready {
                    token: token.into(),
                }),
                _ => Err("login_bad_reply".into()),
            },
            _ => Err("login_bad_reply".into()),
        }
    }

    pub async fn register(&self, token: &str, key: &SecretKey, name: &str) -> Result<(), String> {
        let mut body = self.proof(key, "register", name).await?;
        body["name"] = name.into();
        let request = self
            .http
            .post(format!("{}/v1/devices", self.base))
            .bearer_auth(token);
        self.send(request.json(&body)).await.map(|_| ())
    }

    /// The computers of the account, cleaned: what a server says is only a hint.
    pub async fn list(&self, token: &str) -> Result<Vec<Peer>, String> {
        let request = self
            .http
            .get(format!("{}/v1/devices", self.base))
            .bearer_auth(token);
        let reply = self.send(request).await?;
        Ok(parse_peers(&reply))
    }

    pub async fn logout(&self, token: &str) -> Result<(), String> {
        let request = self
            .http
            .post(format!("{}/v1/logout", self.base))
            .bearer_auth(token);
        self.send(request).await.map(|_| ())
    }

    pub async fn delete_account(&self, token: &str, key: &SecretKey) -> Result<(), String> {
        let body = self.proof(key, "delete", "").await?;
        let request = self
            .http
            .post(format!("{}/v1/account/delete", self.base))
            .bearer_auth(token);
        self.send(request.json(&body)).await.map(|_| ())
    }
}

#[derive(Deserialize)]
struct Listed {
    #[serde(default)]
    devices: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    name: String,
}

pub fn parse_peers(reply: &serde_json::Value) -> Vec<Peer> {
    let listed: Listed = serde_json::from_value(reply.clone()).unwrap_or(Listed {
        devices: Vec::new(),
    });
    listed
        .devices
        .into_iter()
        .take(MAX_PEERS * 2)
        .filter(|row| is_hex(&row.endpoint, 64) && row.endpoint.parse::<EndpointId>().is_ok())
        .map(|row| Peer {
            endpoint: row.endpoint,
            name: clean_name(&row.name),
        })
        .take(MAX_PEERS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn the_code_depends_on_everything() {
        let (j, h, a, b) = (id(1), id(2), [1u8; 32], [2u8; 32]);
        let code = comparison_code(&j, &h, &a, &b);
        assert_eq!(code.len(), 7);
        assert_eq!(code, comparison_code(&j, &h, &a, &b));
        assert_ne!(code, comparison_code(&id(3), &h, &a, &b));
        assert_ne!(code, comparison_code(&j, &id(3), &a, &b));
        assert_ne!(code, comparison_code(&j, &h, &[9u8; 32], &b));
        assert_ne!(code, comparison_code(&j, &h, &a, &[9u8; 32]));
        assert_ne!(code, comparison_code(&h, &j, &a, &b));
    }

    #[test]
    fn a_commitment_opens_only_to_its_own_value_and_role_and_ids() {
        let (j, h, n) = (id(1), id(2), [5u8; 32]);
        let c = commit(Role::Joiner, &n, &j, &h);
        assert!(opens(Role::Joiner, &c, &n, &j, &h));
        assert!(!opens(Role::Host, &c, &n, &j, &h));
        assert!(!opens(Role::Joiner, &c, &[6u8; 32], &j, &h));
        assert!(!opens(Role::Joiner, &c, &n, &id(3), &h));
        assert!(!opens(Role::Joiner, &c, &n, &j, &id(3)));
        assert!(!opens(Role::Joiner, &c, &n[..16], &j, &h));
    }

    #[test]
    fn server_addresses_are_https_or_loopback() {
        for good in [
            "https://login.example.com",
            "https://login.example.com:8443/",
            "http://127.0.0.1:8787",
        ] {
            assert!(check_login_address(good).is_ok(), "{good}");
        }
        for bad in [
            "http://login.example.com",
            "login.example.com",
            "https://me:pw@login.example.com",
            "https://login.example.com/?x=1",
            "ftp://127.0.0.1",
            "file:///etc/passwd",
        ] {
            assert!(check_login_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_browser_is_sent_to_web_pages_only() {
        assert!(is_web_address(
            "https://open.example.test/connect?appid=x#a"
        ));
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://evil.example.test/",
            "https://u:p@x.test/",
            "x",
        ] {
            assert!(!is_web_address(bad), "{bad}");
        }
    }

    #[test]
    fn what_a_server_lists_is_cleaned() {
        let good = id(1).to_string();
        let reply = serde_json::json!({ "devices": [
            { "endpoint": good, "name": "  alpha\u{7} " },
            { "endpoint": "not an id", "name": "x" },
            { "endpoint": "g".repeat(64), "name": "x" },
            { "name": "no endpoint" },
        ]});
        let peers = parse_peers(&reply);
        assert_eq!(
            peers,
            vec![Peer {
                endpoint: good,
                name: "alpha".into()
            }]
        );
        assert!(parse_peers(&serde_json::json!("junk")).is_empty());
    }

    #[tokio::test]
    async fn the_gate_is_shut_to_strangers_and_counts_tries() {
        let gate = Gate::default();
        let peer = id(1).to_string();
        assert!(!gate.admit(&peer).await, "shut while signed out");
        gate.set_open(true);
        assert!(
            !gate.admit(&peer).await,
            "not on the list, and nobody to ask"
        );
        gate.set_allowed([peer.clone()]);
        for _ in 0..TRIES {
            assert!(gate.admit(&peer).await);
        }
        assert!(!gate.admit(&peer).await, "too many tries");
        gate.set_open(false);
        assert!(!gate.is_open());
    }

    #[tokio::test]
    async fn the_gate_asks_the_server_once_for_a_new_computer() {
        let gate = Gate::default();
        gate.set_open(true);
        let (known, calls) = (
            id(2).to_string(),
            std::sync::Arc::new(parking_lot::Mutex::new(0)),
        );
        let (list, counter) = (vec![known.clone()], calls.clone());
        gate.set_refresher(std::sync::Arc::new(move || {
            *counter.lock() += 1;
            let list = list.clone();
            Box::pin(async move { Some(list) })
        }));
        assert!(gate.admit(&known).await);
        // A stranger cannot make it ask again and again.
        assert!(!gate.admit(&id(9).to_string()).await);
        assert!(!gate.admit(&id(8).to_string()).await);
        assert_eq!(*calls.lock(), 1);
    }
}
