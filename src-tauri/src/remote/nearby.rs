//! Finding a host without any server: by asking the local network, or the one
//! address the user typed.
//!
//! The host never announces itself. It answers only who already knows its
//! device code (or, between "My devices", its endpoint id), and stays silent
//! otherwise, so nobody can list the computers of a network. A question does
//! not say what it asks for: it carries a salted hash. The answer is signed
//! with the key behind the code. It only tells where the host is; getting in
//! takes the password as ever, and iroh checks that the one reached there is
//! the one that was named.

use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, Signature, TransportAddr};
use ring::digest::{Context, SHA256};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinSet;
use tokio::time::{timeout, Instant};

/// Where hosts listen for questions.
pub const PORT: u16 = 47825;
/// Where they would like their connections, so that a router can pass them on.
/// Always the one after `PORT`, also for another port typed by the user.
pub const QUIC_PORT: u16 = PORT + 1;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 71, 87);

const QUESTION: &[u8; 6] = b"GWSN1?";
const ANSWER: &[u8; 6] = b"GWSN1!";
const CONTEXT: &[u8] = b"gwshell remote nearby v1";
/// Questions are padded to this, and no answer is longer: so nobody can use
/// hosts to flood others.
const LEN: usize = 512;
const NONCE: usize = 16;
const ADDRESS: usize = 18;
const MAX_ADDRESSES: usize = 16;
const ANSWERS_PER_SECOND: u32 = 50;

/// When to ask, as single packets get lost, and when to stop waiting.
const ASK_AT: [u64; 4] = [0, 250, 800, 1600];
const PATIENCE: Duration = Duration::from_millis(2500);

type Nonce = [u8; NONCE];

fn tag(nonce: &Nonce, key: &EndpointId) -> [u8; 32] {
    let mut hash = Context::new(&SHA256);
    hash.update(CONTEXT);
    hash.update(nonce);
    hash.update(key.as_bytes());
    let mut out = [0; 32];
    out.copy_from_slice(hash.finish().as_ref());
    out
}

fn question(nonce: &Nonce, key: &EndpointId) -> Vec<u8> {
    let mut packet = [&QUESTION[..], nonce, &tag(nonce, key)].concat();
    packet.resize(LEN, 0);
    packet
}

/// The nonce, and which of our keys is meant.
fn asked<'a>(packet: &[u8], keys: &'a [SecretKey]) -> Option<(Nonce, &'a SecretKey)> {
    if packet.len() < LEN {
        return None;
    }
    let rest = packet.strip_prefix(&QUESTION[..])?;
    let (nonce, rest) = rest.split_first_chunk::<NONCE>()?;
    let wanted = rest.first_chunk::<32>()?;
    let key = keys.iter().find(|k| tag(nonce, &k.public()) == *wanted)?;
    Some((*nonce, key))
}

struct Place {
    host: EndpointId,
    /// Ports for connections over IPv4 and IPv6; 0 for none.
    ports: [u16; 2],
    addresses: Vec<SocketAddr>,
}

fn signed(nonce: &Nonce, body: &[u8]) -> Vec<u8> {
    [CONTEXT, nonce, body].concat()
}

fn answer(nonce: &Nonce, key: &SecretKey, place: &Place) -> Vec<u8> {
    let mut body = place.host.as_bytes().to_vec();
    for port in place.ports {
        body.extend(port.to_be_bytes());
    }
    for address in place.addresses.iter().take(MAX_ADDRESSES) {
        let ip = match address.ip() {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        };
        body.extend(ip.octets());
        body.extend(address.port().to_be_bytes());
    }
    let signature = key.sign(&signed(nonce, &body));
    [&ANSWER[..], nonce, &signature.to_bytes(), &body].concat()
}

fn answered(packet: &[u8], nonce: &Nonce, key: &EndpointId) -> Option<Place> {
    let rest = packet.strip_prefix(&ANSWER[..])?;
    let rest = rest.strip_prefix(&nonce[..])?;
    let (signature, body) = rest.split_first_chunk::<64>()?;
    let signature = Signature::from_bytes(signature);
    key.verify(&signed(nonce, body), &signature).ok()?;
    let (host, rest) = body.split_first_chunk::<32>()?;
    let (ports, rest) = rest.split_first_chunk::<4>()?;
    let mut addresses = Vec::new();
    for address in rest.chunks_exact(ADDRESS).take(MAX_ADDRESSES) {
        let (ip, port) = address.split_first_chunk::<16>()?;
        let port = u16::from_be_bytes(port.try_into().ok()?);
        addresses.push(SocketAddr::new(Ipv6Addr::from(*ip).to_canonical(), port));
    }
    Some(Place {
        host: EndpointId::from_bytes(host).ok()?,
        ports: [
            u16::from_be_bytes([ports[0], ports[1]]),
            u16::from_be_bytes([ports[2], ports[3]]),
        ],
        addresses,
    })
}

/// What the user typed as an address: a name or IP address, and maybe a port.
pub fn parse_address(input: &str) -> Result<(String, u16), String> {
    const BAD: &str = "bad_direct_address";
    let input = input.trim();
    let port = |text: &str| match text.parse::<u16>() {
        // The port after it must exist too.
        Ok(port) if port > 0 && port < u16::MAX => Ok(port),
        _ => Err(BAD.to_string()),
    };
    let (host, port) = if let Some(rest) = input.strip_prefix('[') {
        let (host, rest) = rest.split_once(']').ok_or(BAD)?;
        let port = match rest.strip_prefix(':') {
            Some(text) => port(text)?,
            None if rest.is_empty() => PORT,
            None => return Err(BAD.into()),
        };
        host.parse::<Ipv6Addr>().map_err(|_| BAD)?;
        (host, port)
    } else if input.matches(':').count() == 1 {
        let (host, text) = input.split_once(':').ok_or(BAD)?;
        (host, port(text)?)
    } else {
        (input, PORT)
    };
    let known = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_');
    let named = !host.is_empty() && host.len() <= 253 && host.chars().all(known);
    if named || host.parse::<Ipv6Addr>().is_ok() {
        Ok((host.to_string(), port))
    } else {
        Err(BAD.into())
    }
}

/// Where the typed address leads.
pub async fn look_up(address: &(String, u16)) -> Vec<SocketAddr> {
    let asking = tokio::net::lookup_host((address.0.clone(), address.1));
    match timeout(Duration::from_secs(5), asking).await {
        Ok(Ok(found)) => found.take(4).collect(),
        _ => Vec::new(),
    }
}

/// Where connections are expected if questions go to `asked`.
fn beside(asked: SocketAddr) -> TransportAddr {
    TransportAddr::Ip(SocketAddr::new(asked.ip(), asked.port().saturating_add(1)))
}

/// A host whose id is known, probably at one of the typed addresses.
pub fn expected(host: EndpointId, typed: &[SocketAddr]) -> EndpointAddr {
    let mut host = EndpointAddr::new(host);
    for address in typed {
        host.addrs.insert(beside(*address));
    }
    host
}

async fn local_networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let list = || {
        netdev::get_interfaces()
            .into_iter()
            .filter(|i| i.is_up() && !i.is_loopback())
            .flat_map(|i| i.ipv4)
            .map(|net| (net.addr(), net.broadcast()))
            .collect()
    };
    tokio::task::spawn_blocking(list).await.unwrap_or_default()
}

/// A socket on one of our addresses, and where to send the question from it.
struct Outlet {
    socket: UdpSocket,
    targets: Vec<SocketAddr>,
}

async fn outlets(typed: Vec<SocketAddr>) -> Vec<Outlet> {
    let mut outlets = Vec::new();
    for (ip, broadcast) in local_networks().await {
        let Ok(socket) = UdpSocket::bind((ip, 0)).await else {
            continue;
        };
        // Some networks pass on only one of the two.
        let _ = SockRef::from(&socket).set_multicast_if_v4(&ip);
        let _ = socket.set_broadcast(true);
        let targets = [GROUP, broadcast].map(|to| SocketAddr::from((to, PORT)));
        outlets.push(Outlet {
            socket,
            targets: targets.to_vec(),
        });
    }
    for any in [
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    ] {
        let targets: Vec<_> = typed
            .iter()
            .filter(|t| t.is_ipv4() == any.is_ipv4())
            .copied()
            .collect();
        if targets.is_empty() {
            continue;
        }
        if let Ok(socket) = UdpSocket::bind(any).await {
            outlets.push(Outlet { socket, targets });
        }
    }
    outlets
}

async fn ask(outlet: Outlet, key: EndpointId) -> Option<EndpointAddr> {
    let mut nonce = [0; NONCE];
    getrandom::getrandom(&mut nonce).ok()?;
    let question = question(&nonce, &key);
    let started = Instant::now();
    let mut times = ASK_AT
        .map(|ms| started + Duration::from_millis(ms))
        .into_iter()
        .peekable();
    let mut buffer = [0; LEN];
    loop {
        let next = times.peek().copied();
        tokio::select! {
            () = tokio::time::sleep_until(next.unwrap_or(started + PATIENCE)) => {
                next?;
                times.next();
                for target in &outlet.targets {
                    let _ = outlet.socket.send_to(&question, *target).await;
                }
            }
            received = outlet.socket.recv_from(&mut buffer) => {
                let Ok((length, from)) = received else {
                    // Windows reports here that nobody listened at a target.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                };
                let Some(place) = answered(&buffer[..length], &nonce, &key) else {
                    continue;
                };
                let from = SocketAddr::new(from.ip().to_canonical(), from.port());
                let port = place.ports[usize::from(from.is_ipv6())];
                let mut found = EndpointAddr::new(place.host);
                // A router in between may have passed on both ports.
                found.addrs.insert(beside(from));
                if port != 0 {
                    found.addrs.insert(TransportAddr::Ip(SocketAddr::new(from.ip(), port)));
                }
                found.addrs.extend(place.addresses.into_iter().map(TransportAddr::Ip));
                return Some(found);
            }
        }
    }
}

/// Ask the local network, and the addresses the user typed, for the host
/// behind `key`.
pub async fn find(key: EndpointId, typed: Vec<SocketAddr>) -> Option<EndpointAddr> {
    // Ends the others when dropped.
    let mut asking = JoinSet::new();
    for outlet in outlets(typed).await {
        asking.spawn(ask(outlet, key));
    }
    while let Some(result) = asking.join_next().await {
        if let Ok(Some(found)) = result {
            return Some(found);
        }
    }
    None
}

fn listen_on(ip: IpAddr, port: u16) -> std::io::Result<UdpSocket> {
    let domain = Domain::for_address(SocketAddr::new(ip, port));
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if ip.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(ip, port).into())?;
    UdpSocket::from_std(socket.into())
}

/// Join on every network; those that come later, too.
async fn keep_joining(socket: Arc<UdpSocket>) {
    loop {
        for (ip, _) in local_networks().await {
            // Fails where it has joined already.
            let _ = socket.join_multicast_v4(GROUP, ip);
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

fn place(endpoint: &Endpoint) -> Place {
    let port = |v6: bool| {
        let bound = endpoint.bound_sockets();
        let socket = bound.iter().find(|s| s.is_ipv6() == v6);
        socket.map_or(0, SocketAddr::port)
    };
    let (ports, at) = ([port(false), port(true)], endpoint.addr());
    let addresses = at.ip_addrs().filter(|a| !a.ip().is_loopback());
    Place {
        host: endpoint.id(),
        ports,
        addresses: addresses.take(MAX_ADDRESSES).copied().collect(),
    }
}

async fn serve_on(socket: &UdpSocket, endpoint: &Endpoint, keys: &[SecretKey]) {
    let mut buffer = [0; LEN];
    let (mut since, mut count) = (Instant::now(), 0);
    loop {
        let Ok((length, from)) = socket.recv_from(&mut buffer).await else {
            // Also when an answer could not be delivered, on Windows.
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let Some((nonce, key)) = asked(&buffer[..length], keys) else {
            continue;
        };
        if since.elapsed() >= Duration::from_secs(1) {
            (since, count) = (Instant::now(), 0);
        }
        count += 1;
        if count <= ANSWERS_PER_SECOND {
            let packet = answer(&nonce, key, &place(endpoint));
            let _ = socket.send_to(&packet, from).await;
        }
    }
}

/// Answer those who know one of `keys`, for as long as this is polled.
pub async fn serve(endpoint: &Endpoint, keys: &[SecretKey], port: u16) {
    loop {
        // Another program, or another user's GWShell, may have the port.
        let Ok(v4) = listen_on(Ipv4Addr::UNSPECIFIED.into(), port) else {
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        };
        let v4 = Arc::new(v4);
        let v6 = listen_on(Ipv6Addr::UNSPECIFIED.into(), port).ok();
        let over_v6 = async {
            match &v6 {
                Some(socket) => serve_on(socket, endpoint, keys).await,
                None => std::future::pending().await,
            }
        };
        tokio::join!(
            serve_on(&v4, endpoint, keys),
            over_v6,
            keep_joining(v4.clone())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::link;
    use crate::remote::protocol::ALPN;
    use iroh::endpoint::presets;
    use iroh::RelayMode;

    fn key(byte: u8) -> SecretKey {
        SecretKey::from_bytes(&[byte; 32])
    }

    #[test]
    fn only_who_knows_the_key_is_answered() {
        let keys = [key(1), key(2)];
        let nonce = [9; NONCE];
        let packet = question(&nonce, &key(2).public());
        let (seen, found) = asked(&packet, &keys).unwrap();
        assert_eq!((seen, found.public()), (nonce, key(2).public()));
        assert!(asked(&question(&nonce, &key(3).public()), &keys).is_none());
        // It does not give away what it asks for.
        let public = key(2).public();
        assert!(!packet.windows(32).any(|part| part == public.as_bytes()));
        // A short question could be answered with more than was sent.
        assert!(asked(&packet[..100], &keys).is_none());
        assert!(asked(&[], &keys).is_none());
    }

    #[test]
    fn answers_are_signed_and_never_longer_than_questions() {
        let nonce = [9; NONCE];
        let addresses: Vec<SocketAddr> = (0..40)
            .map(|i| format!("192.168.1.{i}:5000").parse().unwrap())
            .collect();
        let place = Place {
            host: key(5).public(),
            ports: [1, 2],
            addresses,
        };
        let packet = answer(&nonce, &key(1), &place);
        assert!(packet.len() <= LEN, "{}", packet.len());
        let read = answered(&packet, &nonce, &key(1).public()).unwrap();
        assert_eq!((read.host, read.ports), (place.host, place.ports));
        assert_eq!(read.addresses, place.addresses[..MAX_ADDRESSES]);

        assert!(answered(&packet, &[8; NONCE], &key(1).public()).is_none());
        assert!(answered(&packet, &nonce, &key(2).public()).is_none());
        for at in 0..packet.len() {
            let mut changed = packet.clone();
            changed[at] ^= 1;
            assert!(answered(&changed, &nonce, &key(1).public()).is_none());
            assert!(answered(&packet[..at], &nonce, &key(1).public()).is_none());
        }
    }

    #[test]
    fn addresses_are_read_however_they_are_typed() {
        let good = [
            (" 203.0.113.5 ", "203.0.113.5", PORT),
            ("203.0.113.5:9000", "203.0.113.5", 9000),
            ("my-pc.tail1234.ts.net", "my-pc.tail1234.ts.net", PORT),
            ("home.example.com:9000", "home.example.com", 9000),
            ("2001:db8::5", "2001:db8::5", PORT),
            ("[2001:db8::5]", "2001:db8::5", PORT),
            ("[2001:db8::5]:9000", "2001:db8::5", 9000),
        ];
        for (input, host, port) in good {
            assert_eq!(parse_address(input), Ok((host.into(), port)), "{input}");
        }
        for bad in [
            "",
            "https://a.example",
            "a b",
            "a:0",
            "a:65535",
            "a:x",
            "[a]:1",
            "[::1]x",
            "1::2::3",
        ] {
            assert!(parse_address(bad).is_err(), "{bad}");
        }
    }

    /// No relay and no lookup: there is nothing but the two computers.
    async fn offline() -> Endpoint {
        Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_typed_address_is_enough_without_any_server() {
        let host = offline().await;
        let code = key(1);
        // A free port that is not used by a real host on this computer.
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let serving = {
            let (host, keys) = (host.clone(), vec![code.clone(), host.secret_key().clone()]);
            tokio::spawn(async move { serve(&host, &keys, port).await })
        };
        let typed = vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
        let by_code = find(code.public(), typed.clone()).await.unwrap();
        assert_eq!(by_code.id, host.id());
        // "My devices" ask by the endpoint id instead.
        let by_id = find(host.id(), typed.clone()).await.unwrap();
        assert_eq!(by_id.id, host.id());
        assert!(find(key(3).public(), typed).await.is_none());

        let controller = offline().await;
        let limiter = Default::default();
        let (connected, accepted) = tokio::join!(
            link::connect(&controller, by_code, "pw", "controller", Default::default()),
            async {
                let connection = host.accept().await.unwrap().await.unwrap();
                link::accept(&host, connection, |_, _| "pw".into(), "host", &limiter).await
            }
        );
        let connection = connected.unwrap().connection;
        accepted.unwrap();
        assert!(link::goes_direct(&connection, Duration::from_secs(5)).await);
        serving.abort();
    }
}
