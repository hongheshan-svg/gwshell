//! The one thing asked of WeChat: whose code is this. Nothing but a stable
//! id is kept; the access token it also returns is dropped at once.

use serde::Deserialize;
use std::time::Duration;

#[derive(Deserialize)]
struct Reply {
    openid: Option<String>,
    unionid: Option<String>,
    errcode: Option<i64>,
}

pub struct Identity {
    /// "unionid" or "openid": ids of different kinds never collide.
    pub kind: &'static str,
    pub id: String,
}

pub fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

pub async fn exchange(
    http: &reqwest::Client,
    api: &str,
    appid: &str,
    secret: &str,
    code: &str,
) -> Result<Identity, String> {
    let response = http
        .get(format!("{api}/sns/oauth2/access_token"))
        .query(&[
            ("appid", appid),
            ("secret", secret),
            ("code", code),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await
        // The address holds the secret: it must not reach a log.
        .map_err(|e| e.without_url().to_string())?;
    if !response.status().is_success() {
        return Err("wechat_http".into());
    }
    let body = response
        .bytes()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if body.len() > 16 * 1024 {
        return Err("wechat_big".into());
    }
    let reply: Reply = serde_json::from_slice(&body).map_err(|_| "wechat_bad")?;
    if reply.errcode.is_some_and(|c| c != 0) {
        return Err("wechat_refused".into());
    }
    let sane = |s: &String| !s.is_empty() && s.len() <= 128;
    match (reply.unionid.filter(sane), reply.openid.filter(sane)) {
        (Some(id), _) => Ok(Identity {
            kind: "unionid",
            id,
        }),
        (None, Some(id)) => Ok(Identity { kind: "openid", id }),
        _ => Err("wechat_bad".into()),
    }
}
