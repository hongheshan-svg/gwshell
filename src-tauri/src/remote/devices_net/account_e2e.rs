// Included into `tests` of `devices_net`. The real login server (built from
// `server/`) on loopback, a mock WeChat, and two clients: the whole flow.
// It builds the server, so it runs only with GWSHELL_E2E=1.
use crate::remote::account::{Peer, Polled, Server};
use iroh::SecretKey;
use std::process::{Child, Command, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// WeChat as the server sees it: a code is exchanged for an id.
async fn mock_wechat(known: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let known = known.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..n]).to_string();
                let code = head
                    .split("code=")
                    .nth(1)
                    .and_then(|r| r.split(['&', ' ']).next())
                    .unwrap_or("");
                let known = known.lock().iter().any(|c| c == code);
                let body = if known {
                    r#"{"openid":"o-anna","unionid":"u-anna"}"#
                } else {
                    r#"{"errcode":40029}"#
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{address}")
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn build_server() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../server");
    let target = dir.join("target");
    let built = Command::new("cargo")
        .args(["build", "--quiet", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target)
        .status()
        .unwrap();
    assert!(built.success());
    let name = if cfg!(windows) {
        "gwshell-login-server.exe"
    } else {
        "gwshell-login-server"
    };
    target.join("debug").join(name)
}

/// The person at the browser: WeChat sends it back, then it says yes.
async fn sign_in(
    server: &Server,
    key: &SecretKey,
    name: &str,
    codes: &Mutex<Vec<String>>,
) -> String {
    let started = server.start(key, name).await.unwrap();
    let state = started
        .url
        .split("state=")
        .nth(1)
        .unwrap()
        .split('#')
        .next()
        .unwrap();
    let code = format!("wx{}", &state[..8]);
    codes.lock().push(code.clone());
    let http = reqwest::Client::new();
    let callback = std::env::var("GWSHELL_E2E_PUBLIC").unwrap();
    let page = http
        .get(format!(
            "{callback}/v1/wechat/callback?code={code}&state={state}"
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let field = |n: &str| {
        let marker = format!("name=\"{n}\" value=\"");
        page.split(&marker)
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string()
    };
    let form = format!("id={}&token={}&decision=yes", field("id"), field("token"));
    let confirmed = http
        .post(format!("{callback}/v1/login/confirm"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .unwrap();
    assert!(confirmed.status().is_success());
    for _ in 0..20 {
        if let Polled::Ready { token } = server.poll(key, &started).await.unwrap() {
            return token;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not signed in");
}

#[tokio::test]
async fn the_whole_flow_with_the_real_server_and_two_clients() {
    if std::env::var("GWSHELL_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: set GWSHELL_E2E=1 to build and run the login server");
        return;
    }
    let binary = build_server();
    let codes = Arc::new(Mutex::new(Vec::new()));
    let wechat = mock_wechat(codes.clone()).await;
    let port = free_port();
    let public = format!("http://127.0.0.1:{port}");
    std::env::set_var("GWSHELL_E2E_PUBLIC", &public);
    let data = std::env::temp_dir().join(format!("gwshell-e2e-{port}"));
    let process = Command::new(binary)
        .env_clear()
        .env("GWSHELL_LISTEN", format!("127.0.0.1:{port}"))
        .env("GWSHELL_PUBLIC_URL", &public)
        .env("GWSHELL_WECHAT_APPID", "wx-test-appid")
        .env("GWSHELL_WECHAT_SECRET", "test-secret")
        .env("GWSHELL_WECHAT_API", &wechat)
        .env(
            "GWSHELL_WECHAT_AUTHORIZE",
            format!("{wechat}/connect/qrconnect"),
        )
        .env("GWSHELL_DATA_DIR", &data)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(process);
    let server = Server::new(&public, None).unwrap();
    for _ in 0..100 {
        if reqwest::Client::new()
            .post(format!("{public}/v1/challenge"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // a is in a group with c; b is new. All three are the same person.
    let (a, c) = paired().await;
    let b = node("gamma", 3).await;
    let keys: Vec<SecretKey> = [&a, &b, &c]
        .iter()
        .map(|n| n.endpoint.secret_key().clone())
        .collect();
    let mut tokens = Vec::new();
    for (key, node) in keys.iter().zip([&a, &b, &c]) {
        let token = sign_in(&server, key, &node.own.name, &codes).await;
        server.register(&token, key, &node.own.name).await.unwrap();
        tokens.push(token);
    }
    let seen: Vec<Peer> = server.list(&tokens[1]).await.unwrap();
    assert_eq!(seen.len(), 3);
    // The sign-in of a person that is not the same person sees none of them.
    assert!(server.list(&"0".repeat(64)).await.is_err());

    // b asks a. The server only said where to look.
    let screens = Arc::new(Screens::default());
    open_for(&a, &[&b], &screens, true);
    ask(&b, &a, &looking(&screens)).await.unwrap();
    assert!(a.knows(&b) && b.knows(&a) && b.knows(&c));

    // Removing a computer at the server never touches the group.
    let removed = server.logout(&tokens[1]).await;
    assert!(removed.is_ok());
    assert!(
        server.list(&tokens[1]).await.is_err(),
        "the token is revoked"
    );
    assert!(b.devices.in_group() && a.knows(&b));
    let _ = std::fs::remove_dir_all(data);
}
