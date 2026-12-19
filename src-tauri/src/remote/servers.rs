//! The servers that help two computers find each other: iroh's public ones, or
//! the user's own (`iroh-relay` and `iroh-dns-server`).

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
    /// An HTTP proxy for the way to both servers. Direct connections between
    /// the computers do not use it. Stored as it is, so without a password.
    pub proxy: String,
}

fn check_proxy(address: &str) -> Result<(), String> {
    let url = Url::parse(address).map_err(|_| "bad_proxy_address")?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && bare {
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
        };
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

    pub fn endpoint(&self) -> Result<Builder, String> {
        let mut builder = Endpoint::builder(presets::N0);
        if !self.proxy.is_empty() {
            builder = builder.proxy_url(self.proxy.parse().map_err(|_| "bad_proxy_address")?);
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

    #[test]
    fn proxies_are_plain_addresses() {
        let with = |proxy: &str| Servers {
            proxy: proxy.into(),
            ..Default::default()
        };
        for good in [" http://127.0.0.1:7890 ", "https://proxy.example.com/"] {
            assert!(with(good).cleaned().unwrap().endpoint().is_ok(), "{good}");
        }
        for bad in [
            "127.0.0.1:7890",
            "socks5://127.0.0.1:1080",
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
}
