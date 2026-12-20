use crate::config::Config;
use crate::limit::Limiter;
use crate::store::{Login, Poll, Store};
use crate::util::{clean_name, is_hex, keyed_hash, random_hex, sha256_hex};
use crate::{pages, wechat};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Form, Json, Router};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;

const BODY_LIMIT: usize = 16 * 1024;

pub struct App {
    pub config: Config,
    pub store: Arc<Store>,
    http: reqwest::Client,
    limiter: Limiter,
}

impl App {
    pub fn new(config: Config) -> Result<Self, String> {
        let store = Store::open(Some(&config.data_dir))?;
        Self::with_store(config, store)
    }

    pub fn with_store(config: Config, store: Store) -> Result<Self, String> {
        Ok(Self {
            limiter: Limiter::new(config.rate_per_minute),
            http: wechat::client()?,
            store: Arc::new(store),
            config,
        })
    }

    pub async fn sweep(&self) {
        let store = self.store.clone();
        let _ = tokio::task::spawn_blocking(move || store.sweep()).await;
    }

    /// Run a short database job off the async threads.
    async fn db<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Result<T, Failure> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || job(&store))
            .await
            .map_err(|_| Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
    }
}

type Shared = Arc<App>;

#[derive(Debug)]
pub struct Failure(StatusCode, &'static str);

impl Failure {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self(status, code)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

const BAD: Failure = Failure(StatusCode::BAD_REQUEST, "bad_request");
const DENIED: Failure = Failure(StatusCode::UNAUTHORIZED, "denied");
const GONE: Failure = Failure(StatusCode::NOT_FOUND, "not_found");

pub fn router(app: Shared) -> Router {
    let header = |name: &'static str, value: &'static str| {
        SetResponseHeaderLayer::overriding(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        )
    };
    Router::new()
        .route("/v1/challenge", post(challenge))
        .route("/v1/login/start", post(start))
        .route("/v1/wechat/callback", get(callback))
        .route("/v1/login/confirm", post(confirm))
        .route("/v1/login/poll", post(poll))
        .route("/v1/devices", post(register).get(list))
        .route("/v1/devices/{endpoint}", delete(remove))
        .route("/v1/logout", post(logout))
        .route("/v1/account/delete", post(delete_account))
        .layer(middleware::from_fn_with_state(app.clone(), limits))
        .layer(RequestBodyLimitLayer::new(BODY_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(15),
        ))
        .layer(header(
            "content-security-policy",
            "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ))
        .layer(header("x-content-type-options", "nosniff"))
        .layer(header("x-frame-options", "DENY"))
        .layer(header("referrer-policy", "no-referrer"))
        .layer(header("cache-control", "no-store"))
        .layer(header(
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ))
        .layer(header("cross-origin-resource-policy", "same-origin"))
        .with_state(app)
}

/// The address a request comes from, for the rate limit only.
fn client_key(app: &App, headers: &HeaderMap, peer: SocketAddr) -> String {
    if app.config.trust_proxy {
        let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
        if let Some(last) = forwarded.and_then(|v| v.rsplit(',').next()) {
            return last.trim().to_string();
        }
    }
    peer.ip().to_string()
}

async fn limits(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let cost = match request.uri().path() {
        "/v1/login/start" => 6,
        "/v1/wechat/callback" | "/v1/login/confirm" | "/v1/account/delete" => 3,
        _ => 1,
    };
    let key = client_key(&app, request.headers(), peer);
    if !app.limiter.allow(&key, cost) {
        return Failure::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    }
    next.run(request).await
}

// ---- proof that a caller owns an endpoint id ----

/// What a device signs. The purpose and the endpoint are inside, so a
/// signature for one thing cannot be used for another.
pub fn proof_message(purpose: &str, endpoint: &str, challenge: &str, extra: &str) -> Vec<u8> {
    format!("gwshell-login-v1\0{purpose}\0{endpoint}\0{challenge}\0{extra}").into_bytes()
}

fn verify(endpoint: &str, message: &[u8], signature: &str) -> bool {
    let (Ok(key), Ok(sig)) = (hex::decode(endpoint), hex::decode(signature)) else {
        return false;
    };
    let (Ok(key), Ok(sig)) = (
        <[u8; 32]>::try_from(key.as_slice()),
        <[u8; 64]>::try_from(sig.as_slice()),
    ) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&key) else {
        return false;
    };
    key.verify_strict(message, &Signature::from_bytes(&sig))
        .is_ok()
}

#[derive(Deserialize)]
struct Proof {
    challenge: String,
    signature: String,
}

/// A fresh challenge, spent here, and a good signature over it.
async fn check_proof(
    app: &App,
    purpose: &str,
    endpoint: &str,
    extra: &str,
    proof: &Proof,
) -> Result<(), Failure> {
    if !is_hex(endpoint, 64) || !is_hex(&proof.challenge, 32) {
        return Err(BAD);
    }
    let c = proof.challenge.clone();
    if !app.db(move |s| s.take_challenge(&c)).await? {
        return Err(DENIED);
    }
    if verify(
        endpoint,
        &proof_message(purpose, endpoint, &proof.challenge, extra),
        &proof.signature,
    ) {
        Ok(())
    } else {
        Err(DENIED)
    }
}

async fn challenge(State(app): State<Shared>) -> Result<Json<serde_json::Value>, Failure> {
    let c = random_hex(16);
    let stored = c.clone();
    app.db(move |s| s.new_challenge(&stored))
        .await?
        .map_err(|_| Failure::new(StatusCode::SERVICE_UNAVAILABLE, "busy"))?;
    Ok(Json(serde_json::json!({ "challenge": c })))
}

// ---- signing in ----

#[derive(Deserialize)]
struct StartBody {
    endpoint: String,
    name: String,
    #[serde(flatten)]
    proof: Proof,
}

#[derive(Serialize)]
struct Started {
    login_id: String,
    poll_secret: String,
    url: String,
    expires_in: u64,
}

fn authorize_url(config: &Config, state: &str) -> String {
    let redirect = format!("{}/v1/wechat/callback", config.public_url);
    format!(
        "{}?appid={}&redirect_uri={}&response_type=code&scope=snsapi_login&state={}#wechat_redirect",
        config.wechat_authorize,
        percent(&config.appid),
        percent(&redirect),
        state
    )
}

fn percent(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn start(
    State(app): State<Shared>,
    Json(body): Json<StartBody>,
) -> Result<Json<Started>, Failure> {
    let name = clean_name(&body.name);
    check_proof(&app, "start", &body.endpoint, &body.name, &body.proof).await?;
    let (id, state, poll_secret) = (random_hex(16), random_hex(32), random_hex(32));
    let login = Login {
        id: id.clone(),
        endpoint: body.endpoint,
        name,
    };
    let (state_hash, poll_hash, ttl) = (
        sha256_hex(&state),
        sha256_hex(&poll_secret),
        app.config.login_ttl_secs,
    );
    app.db(move |s| s.start_login(&login, &state_hash, &poll_hash, ttl))
        .await?
        .map_err(|_| Failure::new(StatusCode::SERVICE_UNAVAILABLE, "busy"))?;
    Ok(Json(Started {
        login_id: id,
        poll_secret,
        url: authorize_url(&app.config, &state),
        expires_in: app.config.login_ttl_secs,
    }))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

fn html(status: StatusCode, body: String) -> Response {
    (status, Html(body)).into_response()
}

fn failed_page() -> Response {
    html(
        StatusCode::BAD_REQUEST,
        pages::message(
            "登录失败 / Sign-in failed",
            "这个链接已失效，请在 GWShell 里重新登录。This link is not valid any more. Start again in GWShell.",
        ),
    )
}

/// WeChat sends the browser back here. Nobody is signed in by this alone: the
/// page asks the person to confirm which computer it is for.
async fn callback(State(app): State<Shared>, Query(q): Query<CallbackQuery>) -> Response {
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return failed_page();
    };
    if !is_hex(&state, 64) || code.is_empty() || code.len() > 256 {
        return failed_page();
    }
    let state_hash = sha256_hex(&state);
    let Ok(Some(login)) = app.db(move |s| s.take_state(&state_hash)).await else {
        return failed_page();
    };
    let found = wechat::exchange(
        &app.http,
        &app.config.wechat_api,
        &app.config.appid,
        &app.config.app_secret,
        &code,
    )
    .await;
    let Ok(who) = found else {
        let id = login.id.clone();
        let _ = app.db(move |s| s.fail_login(&id)).await;
        return failed_page();
    };
    let account = keyed_hash(&app.config.hash_key, &[who.kind, &who.id]);
    let confirm_token = random_hex(32);
    let (id, token_hash) = (login.id.clone(), sha256_hex(&confirm_token));
    let stored = app
        .db(move |s| s.await_confirm(&id, &account, &token_hash))
        .await;
    if !matches!(stored, Ok(true)) {
        return failed_page();
    }
    html(
        StatusCode::OK,
        pages::confirm(&login.id, &confirm_token, &login.name, &login.endpoint),
    )
}

#[derive(Deserialize)]
struct ConfirmForm {
    id: String,
    token: String,
    decision: String,
}

async fn confirm(State(app): State<Shared>, Form(form): Form<ConfirmForm>) -> Response {
    if !is_hex(&form.id, 32) || !is_hex(&form.token, 64) {
        return failed_page();
    }
    let yes = form.decision == "yes";
    let ok = app.db(move |s| s.decide(&form.id, &form.token, yes)).await;
    match (ok, yes) {
        (Ok(true), true) => html(
            StatusCode::OK,
            pages::message(
                "已登录 / Signed in",
                "可以关闭本页，回到 GWShell。You can close this page and go back to GWShell.",
            ),
        ),
        (Ok(true), false) => html(
            StatusCode::OK,
            pages::message("已取消 / Cancelled", "没有登录。Nobody was signed in."),
        ),
        _ => failed_page(),
    }
}

#[derive(Deserialize)]
struct PollBody {
    login_id: String,
    poll_secret: String,
    #[serde(flatten)]
    proof: Proof,
}

/// Only the computer that started the login, with its secret and its key,
/// can ask. Anyone else gets the same "not found" as for a login that never was.
async fn poll(
    State(app): State<Shared>,
    Json(body): Json<PollBody>,
) -> Result<Json<serde_json::Value>, Failure> {
    if !is_hex(&body.login_id, 32) || !is_hex(&body.poll_secret, 64) {
        return Err(GONE);
    }
    let (id, hash) = (body.login_id.clone(), sha256_hex(&body.poll_secret));
    let Some(endpoint) = app.db(move |s| s.endpoint_of(&id, &hash)).await? else {
        return Err(GONE);
    };
    check_proof(&app, "poll", &endpoint, &body.login_id, &body.proof)
        .await
        .map_err(|_| GONE)?;
    let id = body.login_id.clone();
    match app.db(move |s| s.poll(&id)).await? {
        Poll::Wait => Ok(Json(serde_json::json!({ "status": "wait" }))),
        Poll::Denied => Ok(Json(serde_json::json!({ "status": "denied" }))),
        Poll::Ready { account } => {
            let token = random_hex(32);
            let (hash, ttl) = (sha256_hex(&token), app.config.token_ttl_secs);
            app.db(move |s| s.add_token(&hash, &account, &endpoint, ttl))
                .await?
                .map_err(|_| Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
            Ok(Json(
                serde_json::json!({ "status": "ready", "token": token, "expires_in": ttl }),
            ))
        }
    }
}

// ---- the devices of one account ----

struct Auth {
    account: String,
    endpoint: String,
    token_hash: String,
}

async fn auth(app: &App, headers: &HeaderMap) -> Result<Auth, Failure> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| is_hex(t, 64))
        .ok_or(DENIED)?;
    let token_hash = sha256_hex(token);
    let hash = token_hash.clone();
    let session = app.db(move |s| s.session(&hash)).await?.ok_or(DENIED)?;
    Ok(Auth {
        account: session.account,
        endpoint: session.endpoint,
        token_hash,
    })
}

#[derive(Deserialize)]
struct RegisterBody {
    name: String,
    #[serde(flatten)]
    proof: Proof,
}

async fn register(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<RegisterBody>,
) -> Result<StatusCode, Failure> {
    let who = auth(&app, &headers).await?;
    // The device registers itself, with the key the token was made for.
    check_proof(&app, "register", &who.endpoint, &body.name, &body.proof).await?;
    let name = clean_name(&body.name);
    app.db(move |s| s.register(&who.account, &who.endpoint, &name))
        .await?
        .map_err(|_| Failure::new(StatusCode::CONFLICT, "too_many"))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list(
    State(app): State<Shared>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Failure> {
    let who = auth(&app, &headers).await?;
    let rows = app.db(move |s| s.devices(&who.account)).await?;
    let devices: Vec<_> = rows
        .into_iter()
        .map(
            |d| serde_json::json!({ "endpoint": d.endpoint, "name": d.name, "seen_at": d.seen_at }),
        )
        .collect();
    Ok(Json(serde_json::json!({ "devices": devices })))
}

async fn remove(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(endpoint): Path<String>,
) -> Result<StatusCode, Failure> {
    let who = auth(&app, &headers).await?;
    if !is_hex(&endpoint, 64) {
        return Err(BAD);
    }
    // A device of another account looks like a device that does not exist.
    if app
        .db(move |s| s.remove_device(&who.account, &endpoint))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(GONE)
    }
}

async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Result<StatusCode, Failure> {
    let who = auth(&app, &headers).await?;
    app.db(move |s| s.revoke(&who.token_hash)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_account(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(proof): Json<Proof>,
) -> Result<StatusCode, Failure> {
    let who = auth(&app, &headers).await?;
    check_proof(&app, "delete", &who.endpoint, "", &proof).await?;
    app.db(move |s| s.delete_account(&who.account)).await?;
    Ok(StatusCode::NO_CONTENT)
}
