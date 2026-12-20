//! The servers that help two computers find each other: iroh's public ones, or
//! the user's own (`iroh-relay` and `iroh-dns-server`).

use super::socks;
use iroh::address_lookup::{PkarrPublisher, PkarrResolver, N0_DNS_PKARR_RELAY_PROD};
use iroh::endpoint::{presets, Builder};
use iroh::{Endpoint, RelayMode, RelayUrl};
use reqwest::Url;
use serde::{Deserialize, Serialize};

/// Empty addresses stand for the public servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Servers {
    /// Passes traffic on when no direct connection is possible.
    pub relay: String,
    /// Where device codes are published and looked up (pkarr over HTTPS).
    pub lookup: String,
    /// An HTTP or SOCKS5 proxy for the way to both servers. Direct connections between
    /// the computers do not use it. Stored as it is, so without a password.
    pub proxy: String,
    /// A login server of the user's own, so that signing in with an account
    /// lets their computers find each other. Empty: the feature stays hidden.
    pub login: String,
}

fn check_proxy(address: &str) -> Result<(), String> {
    let url = Url::parse(address).map_err(|_| "bad_proxy_address")?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    // Without a known scheme, the path of a bare address is empty.
    let socks = url.scheme() == "socks5" && url.port().is_some() && url.path().is_empty();
    let known = matches!(url.scheme(), "http" | "https") && url.path() == "/";
    if (known || socks) && url.host_str().is_some() && bare {
        Ok(())
    } else {
        Err("bad_proxy_address".into())
    }
}

fn check(address: &str) -> Result<(), String> {
    let url: RelayUrl = address.parse().map_err(|_| "bad_server_address")?;
    if url.scheme() == "https" && url.host_str().is_some() {
        Ok(())
    } else {
        Err("bad_server_address".into())
    }
}

impl Servers {
    pub fn cleaned(self) -> Result<Self, String> {
        let servers = Self {
            relay: self.relay.trim().into(),
            lookup: self.lookup.trim().into(),
            proxy: self.proxy.trim().into(),
            login: self.login.trim().into(),
        };
        if !servers.login.is_empty() {
            super::account::check_login_address(&servers.login)?;
        }
        if !servers.proxy.is_empty() {
            check_proxy(&servers.proxy)?;
        }
        for address in [&servers.relay, &servers.lookup] {
            if !address.is_empty() {
                check(address)?;
            }
        }
        Ok(servers)
    }

    pub fn lookup_url(&self) -> &str {
        if self.lookup.is_empty() {
            N0_DNS_PKARR_RELAY_PROD
        } else {
            &self.lookup
        }
    }

    /// The HTTP proxy to use, if any. Needs a Tokio runtime.
    pub fn http_proxy(&self) -> Result<Option<Url>, String> {
        if self.proxy.is_empty() {
            return Ok(None);
        }
        let url: Url = self.proxy.parse().map_err(|_| "bad_proxy_address")?;
        if url.scheme() != "socks5" {
            return Ok(Some(url));
        }
        let (Some(host), Some(port)) = (url.host_str(), url.port()) else {
            return Err("bad_proxy_address".into());
        };
        let bridge = socks::bridge(&format!("{host}:{port}")).map_err(|e| e.to_string())?;
        let url = bridge.url().parse();
        url.map(Some).map_err(|_| "bad_proxy_address".into())
    }

    pub fn endpoint(&self) -> Result<Builder, String> {
        let mut builder = Endpoint::builder(presets::N0).transport_config(super::link::transport());
        if let Some(proxy) = self.http_proxy()? {
            builder = builder.proxy_url(proxy);
        }
        if !self.relay.is_empty() {
            let relay: RelayUrl = self.relay.parse().map_err(|_| "bad_server_address")?;
            builder = builder.relay_mode(RelayMode::custom([relay]));
        }
        if !self.lookup.is_empty() {
            let publisher = self.lookup.parse().map_err(|_| "bad_server_address")?;
            let resolver = self.lookup.parse().map_err(|_| "bad_server_address")?;
            // Nothing goes to the public servers any more.
            builder = builder
                .clear_address_lookup()
                .address_lookup(PkarrPublisher::builder(publisher))
                .address_lookup(PkarrResolver::builder(resolver));
        }
        Ok(builder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers(relay: &str, lookup: &str) -> Servers {
        Servers {
            relay: relay.into(),
            lookup: lookup.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn proxies_are_plain_addresses() {
        let with = |proxy: &str| Servers {
            proxy: proxy.into(),
            ..Default::default()
        };
        for good in [
            " http://127.0.0.1:7890 ",
            "https://proxy.example.com/",
            "socks5://127.0.0.1:1080",
        ] {
            assert!(with(good).cleaned().unwrap().endpoint().is_ok(), "{good}");
        }
        for bad in [
            "127.0.0.1:7890",
            "socks5://127.0.0.1",
            "socks5://me:secret@127.0.0.1:1080",
            "socks4://127.0.0.1:1080",
            // It would be stored and shown in plain text.
            "http://me:secret@proxy.example.com:8080",
            "http://proxy.example.com/path",
        ] {
            assert!(with(bad).cleaned().is_err(), "{bad}");
        }
    }

    #[test]
    fn only_https_addresses_are_accepted() {
        let own = servers(
            " https://relay.example.com ",
            "https://dns.example.com/pkarr",
        );
        let own = own.cleaned().unwrap();
        assert_eq!(own.relay, "https://relay.example.com");
        assert_eq!(own.lookup_url(), "https://dns.example.com/pkarr");
        assert!(own.endpoint().is_ok());
        assert!(servers("http://relay.example.com", "").cleaned().is_err());
        assert!(servers("", "relay.example.com").cleaned().is_err());
        let public = Servers::default().cleaned().unwrap();
        assert_eq!(public.lookup_url(), N0_DNS_PKARR_RELAY_PROD);
    }

    #[test]
    fn the_login_server_is_https_or_loopback() {
        let with = |login: &str| Servers {
            login: login.into(),
            ..Default::default()
        };
        let own = with(" https://login.example.com ").cleaned().unwrap();
        assert_eq!(own.login, "https://login.example.com");
        assert!(with("http://127.0.0.1:8787").cleaned().is_ok());
        assert!(with("").cleaned().unwrap().login.is_empty());
        for bad in [
            "http://login.example.com",
            "login.example.com",
            "https://a:b@x.test",
        ] {
            assert!(with(bad).cleaned().is_err(), "{bad}");
        }
    }
}
