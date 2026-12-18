//! Finding a host by its 12-digit device code, without a server of our own.
//!
//! The code is stretched into a signing key, and the host publishes its
//! endpoint id under that key on a public pkarr relay. Whoever knows the code
//! can look the host up, or overwrite the record, but still cannot get in or
//! learn the password: the PAKE in `auth` is bound to both endpoint ids.
//! Argon2 makes walking the whole code space impractical.

use argon2::{Algorithm, Argon2, Params, Version};
use iroh::address_lookup::{PkarrRelayClient, N0_DNS_PKARR_RELAY_PROD};
use iroh::endpoint_info::{EndpointData, EndpointInfo, UserData};
use iroh::{Endpoint, EndpointId, SecretKey};
use std::str::FromStr;
use std::time::Duration;
use tokio::time::timeout;

const CODE_DIGITS: usize = 12;
const SALT: &[u8] = b"gwshell remote device code v1";
const RECORD_TTL_SECS: u32 = 300;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
pub const REPUBLISH_INTERVAL: Duration = Duration::from_secs(300);

pub fn new_code() -> Result<String, String> {
    let space = 10u64.pow(CODE_DIGITS as u32);
    // Reject the tail so every code is equally likely.
    let limit = u64::MAX - u64::MAX % space;
    loop {
        let mut bytes = [0u8; 8];
        getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
        let value = u64::from_le_bytes(bytes);
        if value < limit {
            return Ok(format!("{:0width$}", value % space, width = CODE_DIGITS));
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

async fn key_for(code: &str) -> Result<SecretKey, String> {
    let code = code.to_string();
    tokio::task::spawn_blocking(move || derive_key(&code))
        .await
        .map_err(|e| e.to_string())?
}

fn client(endpoint: &Endpoint) -> Result<PkarrRelayClient, String> {
    Ok(PkarrRelayClient::new(
        N0_DNS_PKARR_RELAY_PROD
            .parse()
            .map_err(|_| "bad relay url")?,
        endpoint.tls_config().clone(),
        endpoint.dns_resolver().map_err(|e| e.to_string())?.clone(),
    ))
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
pub async fn publish(endpoint: &Endpoint, code: &str) -> Result<(), String> {
    let key = key_for(code).await?;
    let packet = record(&key, endpoint.id())?
        .to_pkarr_signed_packet(&key, RECORD_TTL_SECS)
        .map_err(|e| e.to_string())?;
    timeout(LOOKUP_TIMEOUT, client(endpoint)?.publish(&packet))
        .await
        .map_err(|_| "publishing the device code timed out".to_string())?
        .map_err(|e| e.to_string())
}

pub async fn resolve(endpoint: &Endpoint, code: &str) -> Result<EndpointId, String> {
    let key = key_for(code).await?;
    let packet = timeout(LOOKUP_TIMEOUT, client(endpoint)?.resolve(key.public()))
        .await
        .map_err(|_| "looking up the device timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let info = EndpointInfo::from_pkarr_signed_packet(&packet).map_err(|e| e.to_string())?;
    host_in(&info)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Uses the public pkarr relay with throwaway identities.
    #[tokio::test]
    #[ignore = "needs internet access"]
    async fn a_published_code_connects_two_machines() {
        use crate::remote::link;
        use crate::remote::protocol::ALPN;
        use iroh::endpoint::presets;

        let host = Endpoint::builder(presets::N0)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        timeout(Duration::from_secs(20), host.online())
            .await
            .unwrap();
        let code = new_code().unwrap();
        publish(&host, &code).await.unwrap();

        let controller = Endpoint::bind(presets::N0).await.unwrap();
        let found = resolve(&controller, &code).await.unwrap();
        assert_eq!(found, host.id());
        let limiter = Default::default();
        let started = std::time::Instant::now();
        let (connected, accepted) = tokio::join!(
            link::connect(&controller, found.into(), "pw", "controller"),
            async {
                let connection = host.accept().await.unwrap().await.unwrap();
                link::accept(&host, connection, "pw", "host", &limiter).await
            }
        );
        println!("connected in {:?}", started.elapsed());
        connected.unwrap();
        accepted.unwrap();
    }
}
