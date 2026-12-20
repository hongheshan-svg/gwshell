//! iroh speaks to HTTP proxies only. For a SOCKS5 proxy, this listens on the
//! loopback as an HTTP proxy that passes every connection on to it.

use crate::ssh::socks5_handshake;
use base64::prelude::{Engine, BASE64_STANDARD};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEAD: usize = 8 * 1024;

/// Where a bridge listens, and the password that keeps other programs and
/// users of this computer out of the proxy behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct Bridge {
    address: SocketAddr,
    secret: String,
}

impl Bridge {
    /// As the address of an HTTP proxy.
    pub fn url(&self) -> String {
        format!("http://{USER}:{}@{}", self.secret, self.address)
    }

    /// The header by which iroh and reqwest show the password.
    fn expected(&self) -> String {
        let login = BASE64_STANDARD.encode(format!("{USER}:{}", self.secret));
        format!("Basic {login}")
    }
}

const USER: &str = "gwshell";

/// Bridges by the proxy they lead to. They last as long as the app.
static BRIDGES: LazyLock<Mutex<HashMap<String, Bridge>>> = LazyLock::new(Mutex::default);

/// The HTTP proxy that stands in for the SOCKS5 proxy at `proxy`
/// ("host:port"). Needs a Tokio runtime.
pub fn bridge(proxy: &str) -> std::io::Result<Bridge> {
    let mut bridges = BRIDGES.lock();
    if let Some(bridge) = bridges.get(proxy) {
        return Ok(bridge.clone());
    }
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let bridge = Bridge {
        address: listener.local_addr()?,
        secret: uuid::Uuid::new_v4().simple().to_string(),
    };
    let expected = bridge.expected();
    let listener = TcpListener::from_std(listener)?;
    let target = proxy.to_string();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                // Such as too many open files; that may pass.
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let (target, expected) = (target.clone(), expected.clone());
            tokio::spawn(async move { pass_on(stream, &target, &expected).await });
        }
    });
    bridges.insert(proxy.into(), bridge.clone());
    Ok(bridge)
}

async fn pass_on(mut near: TcpStream, proxy: &str, expected: &str) {
    let far = timeout(SETUP_TIMEOUT, async {
        let (host, port) = requested(&mut near, expected).await?;
        let mut far = TcpStream::connect(proxy).await.map_err(|e| e.to_string())?;
        socks5_handshake(&mut far, &host, port, None).await?;
        Ok::<_, String>(far)
    })
    .await;
    let Ok(Ok(mut far)) = far else {
        let _ = near
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
            .await;
        return;
    };
    let _ = far.set_nodelay(true);
    let _ = near.set_nodelay(true);
    if near.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    }
}

/// Reads `CONNECT host:port` and the headers, and not a byte more.
async fn requested(stream: &mut TcpStream, expected: &str) -> Result<(String, u16), String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err("the request is too long".into());
        }
        head.push(stream.read_u8().await.map_err(|e| e.to_string())?);
    }
    let head = String::from_utf8_lossy(&head);
    if !is_allowed(&head, expected) {
        return Err("wrong password for the proxy".into());
    }
    target(&head).ok_or_else(|| "not a CONNECT request".into())
}

fn is_allowed(head: &str, expected: &str) -> bool {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization") && value.trim() == expected
        })
}

fn target(head: &str) -> Option<(String, u16)> {
    let (host, port) = head
        .strip_prefix("CONNECT ")?
        .split(' ')
        .next()?
        .rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = port.parse().ok()?;
    (!host.is_empty()).then(|| (host.into(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_read_from_the_request() {
        let read = |line: &str| target(&format!("{line}\r\nhost: x\r\n\r\n"));
        assert_eq!(read("CONNECT a.b:443 HTTP/1.1"), Some(("a.b".into(), 443)));
        assert_eq!(read("CONNECT [::1]:80 HTTP/1.1"), Some(("::1".into(), 80)));
        for bad in ["GET / HTTP/1.1", "CONNECT a.b HTTP/1.1", "CONNECT :1 X"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn connections_go_through_the_socks_proxy() {
        // Takes one connection, notes where it should go, then echoes.
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = proxy.local_addr().unwrap().to_string();
        let seen = tokio::spawn(async move {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            stream.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 5 + 9 + 2];
            stream.read_exact(&mut request).await.unwrap();
            stream
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut word = [0; 4];
            stream.read_exact(&mut word).await.unwrap();
            stream.write_all(&word).await.unwrap();
            request[5..].to_vec()
        });
        let http = bridge(&address).unwrap();
        assert_eq!(bridge(&address).unwrap(), http, "one is enough");
        // Another program on this computer gets nowhere.
        for header in ["", "Proxy-Authorization: Basic eDp5\r\n"] {
            let mut stream = TcpStream::connect(http.address).await.unwrap();
            let request = format!("CONNECT relay.org:443 HTTP/1.1\r\n{header}\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = [0; 12];
            stream.read_exact(&mut answer).await.unwrap();
            assert_eq!(&answer, b"HTTP/1.1 502");
        }
        let login = http.expected();
        let request =
            format!("CONNECT relay.org:443 HTTP/1.1\r\nproxy-authorization: {login}\r\n\r\n");
        let mut stream = TcpStream::connect(http.address).await.unwrap();
        stream
            .write_all(format!("{request}ping").as_bytes())
            .await
            .unwrap();
        let mut answer = [0; 23];
        stream.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 200 OK\r\n\r\nping");
        assert_eq!(seen.await.unwrap(), b"relay.org\x01\xbb");

        // Nothing listens there any more.
        let mut stream = TcpStream::connect(http.address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 502");
    }
}
