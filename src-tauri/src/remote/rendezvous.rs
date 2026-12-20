//! Finding a host by its 12-digit device code, without a server of our own.
//!
//! The code is stretched into a signing key, and the host publishes its
//! endpoint id under that key on a pkarr relay (see `servers`). Whoever knows the code
//! can look the host up, or overwrite the record, but still cannot get in or
//! learn the password: the PAKE in `auth` is bound to both endpoint ids.
//! Argon2 makes walking the whole code space impractical.

use super::servers::Servers;
use argon2::{Algorithm, Argon2, Params, Version};
use iroh::endpoint_info::{EndpointData, EndpointInfo, UserData};
use iroh::{EndpointId, SecretKey};
use iroh_dns::pkarr::SignedPacket;
use reqwest::Method;
use std::str::FromStr;
use std::time::Duration;

const CODE_DIGITS: usize = 12;
const SALT: &[u8] = b"gwshell remote device code v1";
const RECORD_TTL_SECS: u32 = 300;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RECORD_LEN: usize = 16 * 1024;
pub const REPUBLISH_INTERVAL: Duration = Duration::from_secs(300);

pub fn new_code() -> Result<String, String> {
    random_digits(CODE_DIGITS as u32)
}

pub fn random_digits(count: u32) -> Result<String, String> {
    let space = 10u64.pow(count);
    // Reject the tail so every code is equally likely.
    let limit = u64::MAX - u64::MAX % space;
    loop {
        let mut bytes = [0u8; 8];
        getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
        let value = u64::from_le_bytes(bytes);
        if value < limit {
            return Ok(format!("{:0width$}", value % space, width = count as usize));
        }
    }
}

/// Accept the code however the user typed or pasted it.
pub fn normalize_code(input: &str) -> Result<String, String> {
    let code: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if code.len() == CODE_DIGITS && code.bytes().all(|b| b.is_ascii_digit()) {
        Ok(code)
    } else {
        Err(format!("a device code has {CODE_DIGITS} digits"))
    }
}

/// Takes tens of milliseconds by design: call it off the async threads.
fn derive_key(code: &str) -> Result<SecretKey, String> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|e| e.to_string())?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(code.as_bytes(), SALT, &mut key)
        .map_err(|e| e.to_string())?;
    Ok(SecretKey::from_bytes(&key))
}

pub async fn key_for(code: &str) -> Result<SecretKey, String> {
    let code = code.to_string();
    tokio::task::spawn_blocking(move || derive_key(&code))
        .await
        .map_err(|e| e.to_string())?
}

/// iroh's own pkarr client takes no proxy, so these requests are made here.
async fn request(
    servers: &Servers,
    method: Method,
    key: EndpointId,
    body: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let mut client = reqwest::Client::builder().timeout(LOOKUP_TIMEOUT);
    if let Some(proxy) = servers.http_proxy()? {
        let proxy = reqwest::Proxy::all(proxy).map_err(|_| "bad_proxy_address")?;
        client = client.proxy(proxy);
    }
    let client = client.build().map_err(|e| e.to_string())?;
    let base = servers.lookup_url().trim_end_matches('/');
    let url = format!("{base}/{}", key.to_z32());
    let fail = |e: reqwest::Error| {
        if e.is_timeout() {
            "lookup_timeout".to_string()
        } else {
            // The address says nothing to the user but names the device.
            let e = e.without_url();
            let cause = std::error::Error::source(&e).map(|c| format!(": {c}"));
            format!("lookup_failed: {e}{}", cause.unwrap_or_default())
        }
    };
    let mut answer = client
        .request(method, url)
        .body(body)
        .send()
        .await
        .map_err(fail)?;
    if answer.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("device_not_found".into());
    }
    if !answer.status().is_success() {
        return Err(format!("lookup_failed: {}", answer.status()));
    }
    let mut payload = Vec::new();
    while let Some(chunk) = answer.chunk().await.map_err(fail)? {
        payload.extend_from_slice(&chunk);
        if payload.len() > MAX_RECORD_LEN {
            return Err("the device record is malformed".into());
        }
    }
    Ok(payload)
}

fn record(key: &SecretKey, host: EndpointId) -> Result<EndpointInfo, String> {
    let host = UserData::from_str(&host.to_string()).map_err(|e| e.to_string())?;
    Ok(EndpointInfo::from_parts(
        key.public(),
        EndpointData::default().with_user_data(host),
    ))
}

fn host_in(info: &EndpointInfo) -> Result<EndpointId, String> {
    info.user_data()
        .and_then(|data| EndpointId::from_str(data.as_ref()).ok())
        .ok_or_else(|| "the device record is malformed".to_string())
}

/// Publish this endpoint under `code`. Repeat every `REPUBLISH_INTERVAL`.
pub async fn publish(servers: &Servers, host: EndpointId, code: &str) -> Result<(), String> {
    let key = key_for(code).await?;
    let packet = record(&key, host)?
        .to_pkarr_signed_packet(&key, RECORD_TTL_SECS)
        .map_err(|e| e.to_string())?;
    let payload = packet.to_relay_payload();
    request(servers, Method::PUT, key.public(), payload)
        .await
        .map(|_| ())
}

pub async fn resolve(servers: &Servers, code: &str) -> Result<EndpointId, String> {
    resolve_key(servers, key_for(code).await?.public()).await
}

/// The same for a code that has been stretched already.
pub async fn resolve_key(servers: &Servers, key: EndpointId) -> Result<EndpointId, String> {
    let payload = request(servers, Method::GET, key, Vec::new()).await?;
    // Checks the signature, so the server cannot make anything up.
    let packet = SignedPacket::from_relay_payload(&key, &payload)
        .map_err(|_| "the device record is malformed")?;
    let info = EndpointInfo::from_pkarr_signed_packet(&packet).map_err(|e| e.to_string())?;
    host_in(&info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    #[test]
    fn codes_are_accepted_however_they_are_typed() {
        assert_eq!(
            normalize_code(" 123 456-789 012\n").unwrap(),
            "123456789012"
        );
        assert!(normalize_code("12345").is_err());
        assert!(normalize_code("12345678901a").is_err());
        let code = new_code().unwrap();
        assert_eq!(normalize_code(&code).unwrap(), code);
    }

    #[test]
    fn a_record_survives_signing_and_names_the_host() {
        let key = derive_key("123456789012").unwrap();
        assert_eq!(key.public(), derive_key("123456789012").unwrap().public());
        assert_ne!(key.public(), derive_key("123456789013").unwrap().public());
        let host = SecretKey::from_bytes(&[7; 32]).public();
        let packet = record(&key, host)
            .unwrap()
            .to_pkarr_signed_packet(&key, RECORD_TTL_SECS)
            .unwrap();
        let info = EndpointInfo::from_pkarr_signed_packet(&packet).unwrap();
        assert_eq!(host_in(&info).unwrap(), host);
    }

    /// A proxy that tunnels `CONNECT`, and plays the lookup server itself for
    /// plain requests. Returns its address and the targets it was asked for.
    async fn proxy() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let targets = Arc::new(Mutex::new(Vec::new()));
        let seen = targets.clone();
        let stored = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (seen, stored) = (seen.clone(), stored.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if stream.read_line(&mut head).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let mut words = head.split(' ');
                    let (method, target) = (words.next().unwrap(), words.next().unwrap());
                    seen.lock().push(target.to_string());
                    if method == "CONNECT" {
                        let mut far = TcpStream::connect(target).await.unwrap();
                        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut far).await;
                        return;
                    }
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let body = if method == "PUT" {
                        stored.lock().clone_from(&body);
                        Vec::new()
                    } else {
                        stored.lock().clone()
                    };
                    let status = if method == "GET" && body.is_empty() {
                        404
                    } else {
                        200
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(&body).await.unwrap();
                });
            }
        });
        (address, targets)
    }

    #[tokio::test]
    async fn codes_are_published_and_found_through_the_proxy() {
        let (proxy, targets) = proxy().await;
        let servers = Servers {
            // Does not exist, so only the proxy can answer.
            lookup: "http://lookup.invalid/pkarr".into(),
            proxy,
            ..Default::default()
        };
        let host = SecretKey::from_bytes(&[7; 32]).public();
        let missing = resolve(&servers, "123456789012").await;
        assert_eq!(missing.unwrap_err(), "device_not_found");
        publish(&servers, host, "123456789012").await.unwrap();
        assert_eq!(resolve(&servers, "123456789012").await.unwrap(), host);
        // A record of another code is not taken for this one.
        let other = resolve(&servers, "123456789013").await;
        assert_eq!(other.unwrap_err(), "the device record is malformed");
        assert!(targets.lock()[0].starts_with("http://lookup.invalid/pkarr/"));

        let direct = Servers {
            proxy: String::new(),
            ..servers
        };
        let error = resolve(&direct, "123456789012").await.unwrap_err();
        assert!(error.starts_with("lookup_failed"), "{error}");
        assert!(!error.contains("pkarr"), "{error}");
    }

    /// Both use the public servers with throwaway identities.
    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn a_published_code_connects_two_machines() {
        meet(Servers::default(), false).await;
    }

    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn two_machines_meet_through_a_proxy() {
        let (proxy, targets) = proxy().await;
        let servers = Servers {
            proxy,
            ..Default::default()
        };
        meet(servers, false).await;
        let targets = targets.lock();
        println!("through the proxy: {targets:?}");
        assert!(targets.iter().any(|t| t.contains("dns.iroh")));
        assert!(targets.iter().any(|t| t.contains("relay")));
    }

    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn a_direct_path_can_be_avoided() {
        meet(Servers::default(), true).await;
    }

    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn a_code_looked_up_too_early_is_found_once_published() {
        let servers = Servers::default();
        let code = new_code().unwrap();
        for _ in 0..3 {
            assert!(resolve(&servers, &code).await.is_err());
        }
        let host = SecretKey::from_bytes(&[7; 32]).public();
        publish(&servers, host, &code).await.unwrap();
        let started = std::time::Instant::now();
        while resolve(&servers, &code).await != Ok(host) {
            assert!(started.elapsed() < Duration::from_secs(30));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        println!("found after {:?}", started.elapsed());
    }

    async fn meet(servers: Servers, relay_only: bool) {
        use crate::remote::link;
        use crate::remote::protocol::ALPN;

        let host = servers
            .endpoint()
            .unwrap()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        timeout(Duration::from_secs(20), host.online())
            .await
            .unwrap();
        let code = new_code().unwrap();
        publish(&servers, host.id(), &code).await.unwrap();

        let mut controller = servers.endpoint().unwrap();
        if relay_only {
            controller = controller.clear_ip_transports();
        }
        let controller = controller.bind().await.unwrap();
        let found = resolve(&servers, &code).await.unwrap();
        assert_eq!(found, host.id());
        let limiter = Default::default();
        let started = std::time::Instant::now();
        let (connected, accepted) = tokio::join!(
            link::connect(
                &controller,
                found.into(),
                "pw",
                "controller",
                Default::default()
            ),
            async {
                let connection = host.accept().await.unwrap().await.unwrap();
                link::accept(&host, connection, |_, _| "pw".into(), "host", &limiter).await
            }
        );
        println!("connected in {:?}", started.elapsed());
        let connected = connected.unwrap();
        accepted.unwrap();
        if relay_only {
            assert!(link::is_relayed(&connected.connection));
        }
    }
}
