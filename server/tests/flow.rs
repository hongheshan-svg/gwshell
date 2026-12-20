//! The real server on loopback, with a mock WeChat. No real address is used.

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use ed25519_dalek::{Signer, SigningKey};
use gwshell_login_server::store::Store;
use gwshell_login_server::{router, App, Config};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

type Codes = Arc<Mutex<HashMap<String, String>>>;

/// WeChat as far as the server sees it: a code is exchanged for an id.
async fn mock_wechat() -> (String, Codes) {
    let codes: Codes = Arc::default();
    async fn exchange(
        State(codes): State<Codes>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        // The app secret reached us, as it should.
        assert_eq!(q.get("secret").map(String::as_str), Some("test-secret"));
        match q.get("code").and_then(|c| codes.lock().remove(c)) {
            Some(user) => Json(
                json!({ "access_token": "x", "openid": format!("open-{user}"), "unionid": format!("union-{user}") }),
            ),
            None => Json(json!({ "errcode": 40029, "errmsg": "invalid code" })),
        }
    }
    let app = Router::new()
        .route("/sns/oauth2/access_token", get(exchange))
        .with_state(codes.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, codes)
}

struct Fixture {
    url: String,
    app: Arc<App>,
    codes: Codes,
    http: reqwest::Client,
}

fn config(api: &str, url: &str) -> Config {
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        public_url: url.into(),
        appid: "wx-test-appid".into(),
        app_secret: "test-secret".into(),
        hash_key: [7; 32],
        data_dir: "unused".into(),
        wechat_authorize: "http://127.0.0.1/connect/qrconnect".into(),
        wechat_api: api.into(),
        login_ttl_secs: 300,
        token_ttl_secs: 3600,
        trust_proxy: false,
        rate_per_minute: 10_000,
    }
}

async fn fixture_with(tune: impl FnOnce(&mut Config)) -> Fixture {
    let (api, codes) = mock_wechat().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut config = config(&api, &url);
    tune(&mut config);
    let app = Arc::new(App::with_store(config, Store::open(None).unwrap()).unwrap());
    let served = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });
    Fixture {
        url,
        app,
        codes,
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    }
}

async fn fixture() -> Fixture {
    fixture_with(|_| {}).await
}

struct Device {
    key: SigningKey,
    endpoint: String,
    name: String,
}

impl Device {
    fn new(seed: u8, name: &str) -> Self {
        let key = SigningKey::from_bytes(&[seed; 32]);
        Self {
            endpoint: hex::encode(key.verifying_key().to_bytes()),
            key,
            name: name.into(),
        }
    }

    fn sign(&self, purpose: &str, challenge: &str, extra: &str) -> String {
        let message = format!(
            "gwshell-login-v1\0{purpose}\0{}\0{challenge}\0{extra}",
            self.endpoint
        );
        hex::encode(self.key.sign(message.as_bytes()).to_bytes())
    }
}

struct Started {
    login_id: String,
    poll_secret: String,
    url: String,
}

impl Fixture {
    async fn challenge(&self) -> String {
        let reply: Value = self
            .http
            .post(format!("{}/v1/challenge", self.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        reply["challenge"].as_str().unwrap().to_string()
    }

    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (u16, Value) {
        let mut request = self.http.post(format!("{}{path}", self.url)).json(&body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn start(&self, d: &Device) -> Started {
        let c = self.challenge().await;
        let (status, v) = self
            .post("/v1/login/start", None, json!({ "endpoint": d.endpoint, "name": d.name, "challenge": c, "signature": d.sign("start", &c, &d.name) }))
            .await;
        assert_eq!(status, 200, "{v}");
        Started {
            login_id: v["login_id"].as_str().unwrap().into(),
            poll_secret: v["poll_secret"].as_str().unwrap().into(),
            url: v["url"].as_str().unwrap().into(),
        }
    }

    async fn poll_as(&self, signer: &Device, login: &Started, secret: &str) -> (u16, Value) {
        let c = self.challenge().await;
        self.post(
            "/v1/login/poll",
            None,
            json!({ "login_id": login.login_id, "poll_secret": secret, "challenge": c, "signature": signer.sign("poll", &c, &login.login_id) }),
        )
        .await
    }

    async fn poll(&self, d: &Device, login: &Started) -> (u16, Value) {
        self.poll_as(d, login, &login.poll_secret).await
    }

    /// What the person does in the browser: WeChat sends it to the callback.
    async fn scan(&self, login: &Started, user: &str) -> (u16, String) {
        let state = login
            .url
            .split("state=")
            .nth(1)
            .unwrap()
            .split('#')
            .next()
            .unwrap()
            .to_string();
        let code = format!("code-{}-{}", user, state.get(..8).unwrap());
        self.codes.lock().insert(code.clone(), user.into());
        self.callback(&code, &state).await
    }

    async fn callback(&self, code: &str, state: &str) -> (u16, String) {
        let response = self
            .http
            .get(format!("{}/v1/wechat/callback", self.url))
            .query(&[("code", code), ("state", state)])
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    async fn press(&self, page: &str, decision: &str) -> (u16, String) {
        let field = |name: &str| {
            let marker = format!("name=\"{name}\" value=\"");
            page.split(&marker)
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap()
                .to_string()
        };
        let form = [
            ("id", field("id")),
            ("token", field("token")),
            ("decision", decision.to_string()),
        ];
        let response = self
            .http
            .post(format!("{}/v1/login/confirm", self.url))
            .form(&form)
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    /// A whole sign-in. The token.
    async fn sign_in(&self, d: &Device, user: &str) -> String {
        let login = self.start(d).await;
        let (status, page) = self.scan(&login, user).await;
        assert_eq!(status, 200);
        assert_eq!(
            self.poll(d, &login).await.1["status"],
            "wait",
            "not signed in before the confirmation"
        );
        assert_eq!(self.press(&page, "yes").await.0, 200);
        let (status, v) = self.poll(d, &login).await;
        assert_eq!(status, 200);
        assert_eq!(v["status"], "ready");
        v["token"].as_str().unwrap().to_string()
    }

    async fn register(&self, d: &Device, token: &str) -> u16 {
        let c = self.challenge().await;
        self.post(
            "/v1/devices",
            Some(token),
            json!({ "name": d.name, "challenge": c, "signature": d.sign("register", &c, &d.name) }),
        )
        .await
        .0
    }

    async fn list(&self, token: &str) -> (u16, Vec<String>) {
        let response = self
            .http
            .get(format!("{}/v1/devices", self.url))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let v: Value = response.json().await.unwrap_or(Value::Null);
        let ids = v["devices"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|d| d["endpoint"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (status, ids)
    }

    async fn remove(&self, token: &str, endpoint: &str) -> u16 {
        self.http
            .delete(format!("{}/v1/devices/{endpoint}", self.url))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
}

#[tokio::test]
async fn two_computers_of_one_person_find_each_other() {
    let f = fixture().await;
    let (a, b, c) = (
        Device::new(1, "alpha"),
        Device::new(2, "beta"),
        Device::new(3, "stranger"),
    );
    let (ta, tb, tc) = (
        f.sign_in(&a, "anna").await,
        f.sign_in(&b, "anna").await,
        f.sign_in(&c, "carl").await,
    );
    for (d, t) in [(&a, &ta), (&b, &tb), (&c, &tc)] {
        assert_eq!(f.register(d, t).await, 204);
    }
    let (_, seen) = f.list(&ta).await;
    assert_eq!(seen.len(), 2);
    assert!(seen.contains(&a.endpoint) && seen.contains(&b.endpoint));
    assert_eq!(f.list(&tc).await.1, vec![c.endpoint.clone()]);
    // Only a keyed hash of the person is stored: no id, no name.
    assert_eq!(f.app.store.count("devices"), 3);
}

#[tokio::test]
async fn a_callback_works_once_and_only_with_its_own_state() {
    let f = fixture().await;
    let a = Device::new(1, "alpha");
    let login = f.start(&a).await;
    let state = login
        .url
        .split("state=")
        .nth(1)
        .unwrap()
        .split('#')
        .next()
        .unwrap()
        .to_string();
    f.codes.lock().insert("c1".into(), "anna".into());
    assert_eq!(f.callback("c1", &state).await.0, 200);
    // The same callback again, even with a new code, is a replay.
    f.codes.lock().insert("c2".into(), "anna".into());
    assert_eq!(f.callback("c2", &state).await.0, 400);
    assert_eq!(f.callback("c2", &"0".repeat(64)).await.0, 400);
    assert_eq!(f.callback("c2", "short").await.0, 400);
    // A code WeChat does not know ends that login.
    let second = f.start(&a).await;
    let (status, _) = f.scan_unknown_code(&second).await;
    assert_eq!(status, 400);
}

impl Fixture {
    async fn scan_unknown_code(&self, login: &Started) -> (u16, String) {
        let state = login
            .url
            .split("state=")
            .nth(1)
            .unwrap()
            .split('#')
            .next()
            .unwrap()
            .to_string();
        self.callback("never-issued", &state).await
    }
}

#[tokio::test]
async fn the_page_names_the_computer_and_nothing_happens_without_a_yes() {
    let f = fixture().await;
    let a = Device::new(1, "<script>alert(1)</script>");
    let login = f.start(&a).await;
    let (_, page) = f.scan(&login, "anna").await;
    assert!(!page.contains("<script>"), "the name is escaped");
    assert!(page.contains("&lt;script&gt;"));
    assert!(page.contains(&a.endpoint[..4]));
    // A "no" signs nobody in.
    assert_eq!(f.press(&page, "no").await.0, 200);
    assert_eq!(f.poll(&a, &login).await.1["status"], "denied");
    // The page cannot be used a second time, nor with a made-up secret.
    assert_eq!(f.press(&page, "yes").await.0, 400);
}

#[tokio::test]
async fn a_forged_confirmation_does_not_sign_anybody_in() {
    let f = fixture().await;
    let a = Device::new(1, "alpha");
    let login = f.start(&a).await;
    let (_, page) = f.scan(&login, "anna").await;
    let forged = page.replace(
        &page.split("name=\"token\" value=\"").nth(1).unwrap()[..64],
        &"a".repeat(64),
    );
    assert_eq!(f.press(&forged, "yes").await.0, 400);
    assert_eq!(f.poll(&a, &login).await.1["status"], "wait");
}

#[tokio::test]
async fn a_stranger_cannot_poll_a_login() {
    let f = fixture().await;
    let (a, evil) = (Device::new(1, "alpha"), Device::new(9, "evil"));
    let login = f.start(&a).await;
    let (_, page) = f.scan(&login, "anna").await;
    f.press(&page, "yes").await;
    // Wrong secret, or the right secret signed with another key.
    assert_eq!(f.poll_as(&a, &login, &"0".repeat(64)).await.0, 404);
    assert_eq!(f.poll_as(&evil, &login, &login.poll_secret).await.0, 404);
    // A challenge works once: a replayed request fails.
    let c = f.challenge().await;
    let body = json!({ "login_id": login.login_id, "poll_secret": login.poll_secret, "challenge": c, "signature": a.sign("poll", &c, &login.login_id) });
    assert_eq!(
        f.post("/v1/login/poll", None, body.clone()).await.1["status"],
        "ready"
    );
    assert_eq!(f.post("/v1/login/poll", None, body).await.0, 404);
    // And the token was handed over once: the login is gone.
    assert_eq!(f.poll(&a, &login).await.0, 404);
}

#[tokio::test]
async fn a_signature_is_for_one_purpose_only() {
    let f = fixture().await;
    let a = Device::new(1, "alpha");
    let token = f.sign_in(&a, "anna").await;
    let c = f.challenge().await;
    // A signature made for "start" cannot register.
    let wrong = a.sign("start", &c, &a.name);
    assert_eq!(
        f.post(
            "/v1/devices",
            Some(&token),
            json!({ "name": a.name, "challenge": c, "signature": wrong })
        )
        .await
        .0,
        401
    );
    // A signature over another name is no signature for this one.
    let c = f.challenge().await;
    let other = a.sign("register", &c, "other");
    assert_eq!(
        f.post(
            "/v1/devices",
            Some(&token),
            json!({ "name": a.name, "challenge": c, "signature": other })
        )
        .await
        .0,
        401
    );
    // Nor can anybody start a login for a key they do not hold.
    let victim = Device::new(5, "victim");
    let c = f.challenge().await;
    let body = json!({ "endpoint": victim.endpoint, "name": "x", "challenge": c, "signature": a.sign("start", &c, "x") });
    assert_eq!(f.post("/v1/login/start", None, body).await.0, 401);
    assert_eq!(f.list(&token).await.1.len(), 0);
}

#[tokio::test]
async fn tokens_run_out_and_can_be_revoked() {
    let f = fixture_with(|c| c.token_ttl_secs = 1).await;
    let a = Device::new(1, "alpha");
    let token = f.sign_in(&a, "anna").await;
    assert_eq!(f.register(&a, &token).await, 204);
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(f.list(&token).await.0, 401);
    assert_eq!(f.register(&a, &token).await, 401);

    let g = fixture().await;
    let token = g.sign_in(&a, "anna").await;
    let out = g
        .http
        .post(format!("{}/v1/logout", g.url))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(out.status().as_u16(), 204);
    assert_eq!(g.list(&token).await.0, 401);
    assert_eq!(g.list("not-a-token").await.0, 401);
}

#[tokio::test]
async fn a_login_runs_out() {
    let f = fixture_with(|c| c.login_ttl_secs = 1).await;
    let a = Device::new(1, "alpha");
    let login = f.start(&a).await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(f.scan(&login, "anna").await.0, 400);
    assert_eq!(f.poll(&a, &login).await.0, 404);
}

#[tokio::test]
async fn a_computer_of_another_person_cannot_be_removed() {
    let f = fixture().await;
    let (a, b) = (Device::new(1, "alpha"), Device::new(2, "beta"));
    let (ta, tb) = (f.sign_in(&a, "anna").await, f.sign_in(&b, "bob").await);
    f.register(&a, &ta).await;
    f.register(&b, &tb).await;
    assert_eq!(f.remove(&tb, &a.endpoint).await, 404);
    assert_eq!(f.list(&ta).await.1, vec![a.endpoint.clone()]);
    assert_eq!(f.remove(&ta, &a.endpoint).await, 204);
    assert!(f.list(&ta).await.1.is_empty());
}

#[tokio::test]
async fn deleting_the_account_deletes_everything() {
    let f = fixture().await;
    let (a, b) = (Device::new(1, "alpha"), Device::new(2, "beta"));
    let (ta, tb) = (f.sign_in(&a, "anna").await, f.sign_in(&b, "anna").await);
    f.register(&a, &ta).await;
    f.register(&b, &tb).await;
    // Without the proof of the key, nothing is deleted.
    let c = f.challenge().await;
    assert_eq!(
        f.post(
            "/v1/account/delete",
            Some(&ta),
            json!({ "challenge": c, "signature": "00" })
        )
        .await
        .0,
        401
    );
    assert_eq!(f.list(&ta).await.1.len(), 2);
    let c = f.challenge().await;
    assert_eq!(
        f.post(
            "/v1/account/delete",
            Some(&ta),
            json!({ "challenge": c, "signature": a.sign("delete", &c, "") })
        )
        .await
        .0,
        204
    );
    assert_eq!(f.list(&tb).await.0, 401);
    assert_eq!(f.app.store.count("devices"), 0);
    assert_eq!(f.app.store.count("tokens"), 0);
    assert_eq!(f.app.store.count("logins"), 0);
}

#[tokio::test]
async fn limits_and_headers() {
    let f = fixture_with(|c| c.rate_per_minute = 12).await;
    let response = f
        .http
        .post(format!("{}/v1/challenge", f.url))
        .send()
        .await
        .unwrap();
    let h = response.headers();
    assert!(h["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'none'"));
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(h["cache-control"], "no-store");
    assert!(h.contains_key("strict-transport-security"));
    // A body of a few kilobytes is too much for any request here.
    let big = f
        .http
        .post(format!("{}/v1/login/start", f.url))
        .body(vec![b'a'; 64 * 1024])
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(big.status().as_u16(), 413);
    let mut refused = false;
    for _ in 0..30 {
        refused |= f
            .http
            .post(format!("{}/v1/challenge", f.url))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
            == 429;
    }
    assert!(refused, "too many requests are refused");
}

#[tokio::test]
async fn config_comes_from_the_environment_only_and_hides_secrets() {
    let env: HashMap<String, String> = [
        ("GWSHELL_PUBLIC_URL", "https://login.example.test/"),
        ("GWSHELL_WECHAT_APPID", "wx-test-appid"),
        ("GWSHELL_WECHAT_SECRET", "very-secret"),
        ("GWSHELL_HASH_KEY", &"ab".repeat(32)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let c = Config::from_env(&env).unwrap();
    assert_eq!(c.public_url, "https://login.example.test");
    assert!(!format!("{c:?}").contains("very-secret"));
    let mut bad = env.clone();
    bad.insert(
        "GWSHELL_PUBLIC_URL".into(),
        "http://login.example.test".into(),
    );
    assert!(Config::from_env(&bad).is_err());
    let mut missing = env;
    missing.remove("GWSHELL_WECHAT_SECRET");
    assert!(Config::from_env(&missing).is_err());
}
