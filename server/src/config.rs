//! Configuration comes only from the environment. A secret can instead be
//! named as a file (`NAME_FILE`) that only the service may read.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Where the callback of WeChat reaches this server: `https://host`.
    pub public_url: String,
    pub appid: String,
    pub app_secret: String,
    /// Key of the hash that stands for a WeChat user. Never leaves the server.
    pub hash_key: [u8; 32],
    pub data_dir: PathBuf,
    /// Page where the user scans the code. Overridable for tests only.
    pub wechat_authorize: String,
    /// Where the code is exchanged. Overridable for tests only.
    pub wechat_api: String,
    pub login_ttl_secs: u64,
    pub token_ttl_secs: u64,
    /// Trust `X-Forwarded-For` from a reverse proxy in front of this server.
    pub trust_proxy: bool,
    /// Requests per minute and address for the sensitive endpoints.
    pub rate_per_minute: u32,
}

pub const DEFAULT_AUTHORIZE: &str = "https://open.weixin.qq.com/connect/qrconnect";
pub const DEFAULT_API: &str = "https://api.weixin.qq.com";

type Env = HashMap<String, String>;

fn secret(env: &Env, name: &str) -> Result<Option<String>, String> {
    if let Some(path) = env.get(&format!("{name}_FILE")) {
        check_private(path)?;
        let text = std::fs::read_to_string(path).map_err(|_| format!("cannot read {name}_FILE"))?;
        return Ok(Some(text.trim().to_string()));
    }
    Ok(env.get(name).map(|v| v.trim().to_string()))
}

#[cfg(unix)]
fn check_private(path: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|_| format!("cannot read {path}"))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{path} must be readable by the service only (chmod 600)"
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_path: &str) -> Result<(), String> {
    Ok(())
}

/// https, or http to this very computer (tests, or a proxy on the same host).
pub fn is_safe_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let bare = host.rsplit_once('@').is_none() && !host.is_empty();
    let name = host.rsplit_once(':').map_or(host, |(h, _)| h);
    let loopback = matches!(name, "127.0.0.1" | "localhost" | "[::1]");
    bare && (scheme == "https" || (scheme == "http" && loopback))
}

impl Config {
    pub fn from_env(env: &Env) -> Result<Self, String> {
        let need = |name: &str| {
            secret(env, name)?
                .filter(|v| !v.is_empty())
                .ok_or(format!("{name} is not set"))
        };
        let num = |name: &str, default: u64| -> Result<u64, String> {
            env.get(name).map_or(Ok(default), |v| {
                v.parse().map_err(|_| format!("{name} is not a number"))
            })
        };
        let public_url = need("GWSHELL_PUBLIC_URL")?
            .trim_end_matches('/')
            .to_string();
        if !is_safe_url(&public_url) {
            return Err("GWSHELL_PUBLIC_URL must be https (http only for loopback)".into());
        }
        let data_dir = PathBuf::from(
            env.get("GWSHELL_DATA_DIR")
                .cloned()
                .unwrap_or_else(|| "data".into()),
        );
        let hash_key = match secret(env, "GWSHELL_HASH_KEY")? {
            Some(hex_key) => {
                let bytes =
                    hex::decode(&hex_key).map_err(|_| "GWSHELL_HASH_KEY must be 64 hex digits")?;
                <[u8; 32]>::try_from(bytes.as_slice())
                    .map_err(|_| "GWSHELL_HASH_KEY must be 64 hex digits")?
            }
            None => crate::util::stored_key(&data_dir)?,
        };
        let wechat_authorize = env
            .get("GWSHELL_WECHAT_AUTHORIZE")
            .cloned()
            .unwrap_or_else(|| DEFAULT_AUTHORIZE.into());
        let wechat_api = env
            .get("GWSHELL_WECHAT_API")
            .cloned()
            .unwrap_or_else(|| DEFAULT_API.into());
        if !is_safe_url(&wechat_authorize) || !is_safe_url(&wechat_api) {
            return Err("the WeChat addresses must be https".into());
        }
        Ok(Self {
            listen: env
                .get("GWSHELL_LISTEN")
                .map_or("127.0.0.1:8787", String::as_str)
                .parse()
                .map_err(|_| "GWSHELL_LISTEN is not an address")?,
            public_url,
            appid: need("GWSHELL_WECHAT_APPID")?,
            app_secret: need("GWSHELL_WECHAT_SECRET")?,
            hash_key,
            data_dir,
            wechat_authorize,
            wechat_api: wechat_api.trim_end_matches('/').to_string(),
            login_ttl_secs: num("GWSHELL_LOGIN_TTL_SECS", 300)?,
            token_ttl_secs: num("GWSHELL_TOKEN_TTL_SECS", 30 * 24 * 3600)?,
            trust_proxy: env.get("GWSHELL_TRUST_PROXY").is_some_and(|v| v == "1"),
            rate_per_minute: num("GWSHELL_RATE_PER_MINUTE", 300)?
                .try_into()
                .map_err(|_| "rate too large")?,
        })
    }
}

impl std::fmt::Debug for Config {
    // Secrets stay out of any log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("public_url", &self.public_url)
            .finish_non_exhaustive()
    }
}
