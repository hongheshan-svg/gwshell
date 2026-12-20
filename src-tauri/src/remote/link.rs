//! Connection setup: opening an authenticated link over iroh.

use super::auth::{AttemptLimiter, Exchange};
use super::protocol::{
    read_message, write_message, Handshake, RejectReason, VideoHeader, ALPN, MAX_HANDSHAKE_LEN,
    MAX_VIDEO_LEN, MEMBER_ALPN,
};
use super::visitors::is_temporary;
use futures_util::stream::{FuturesUnordered, StreamExt};
use iroh::endpoint::{Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
const NEXT_ATTEMPT: Duration = Duration::from_secs(4);
const MORE_ATTEMPTS: u32 = 4;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What goes first when the line cannot take everything: what the user does,
/// then what they see. Files have what is left, at 0.
const HANDS: i32 = 3;
pub const PICTURES: i32 = 2;
pub const TUNNELS: i32 = 1;
/// The colour of a picture that holds still comes after everything else the
/// user waits for, so it never holds up a main picture, and shares what is
/// left with files.
pub const COLOUR: i32 = 0;
/// How often to see whether colour on its way is still of use.
const ASK_AGAIN: Duration = Duration::from_millis(20);

pub fn first(stream: &SendStream, priority: i32) {
    // Fails only for a stream that is over anyway.
    let _ = stream.set_priority(priority);
}

/// An authenticated connection plus its control stream.
pub struct Link {
    pub connection: Connection,
    pub control_tx: SendStream,
    pub control_rx: RecvStream,
    pub peer_name: String,
    /// Opened with a one-time password.
    pub temporary: bool,
    pub wish: Wish,
    /// Let in as one of the user's own devices, with no password.
    pub member: bool,
}

/// What to do about someone who controls the host already.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wish {
    /// Replace them.
    pub take_over: bool,
    /// Only look, next to them.
    pub watch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Rejected(RejectReason),
    /// The host accepted us without proving it knows the password.
    HostUnverified,
    Failed(String),
}

impl From<String> for LinkError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

async fn bounded<T>(
    limit: Duration,
    what: &str,
    work: impl Future<Output = Result<T, LinkError>>,
) -> Result<T, LinkError> {
    timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(LinkError::Failed(format!("{what} timed out"))))
}

/// An attempt made while the network is away asks again ever more rarely, and
/// so notices late that it is back. So a new one joins it now and then; the
/// first to succeed counts.
pub async fn keep_trying<T, E, F>(attempt: impl Fn() -> F) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let mut running = FuturesUnordered::from_iter([attempt()]);
    let mut left = MORE_ATTEMPTS;
    loop {
        tokio::select! {
            Some(result) = running.next() => {
                if result.is_ok() || running.is_empty() {
                    return result;
                }
            }
            () = tokio::time::sleep(NEXT_ATTEMPT), if left > 0 => {
                left -= 1;
                running.push(attempt());
            }
        }
    }
}

/// Controller side: reach the host.
pub async fn dial(endpoint: &Endpoint, host: EndpointAddr) -> Result<Connection, LinkError> {
    dial_with(endpoint, host, ALPN).await
}

/// The same, for a protocol other than the password login.
pub async fn dial_with(
    endpoint: &Endpoint,
    host: EndpointAddr,
    alpn: &[u8],
) -> Result<Connection, LinkError> {
    bounded(DIAL_TIMEOUT, "connecting", async {
        endpoint
            .connect(host, alpn)
            .await
            .map_err(|e| LinkError::Failed(e.to_string()))
    })
    .await
}

/// `dial` and `introduce` in one.
#[cfg(test)]
pub async fn connect(
    endpoint: &Endpoint,
    host: EndpointAddr,
    password: &str,
    device_name: &str,
    wish: Wish,
) -> Result<Link, LinkError> {
    let connection = dial(endpoint, host).await?;
    introduce(endpoint, connection, password, device_name, wish).await
}

/// Controller side: prove to know the password, and have the host prove it.
pub async fn introduce(
    endpoint: &Endpoint,
    connection: Connection,
    password: &str,
    device_name: &str,
    wish: Wish,
) -> Result<Link, LinkError> {
    let result = bounded(
        HANDSHAKE_TIMEOUT,
        "authentication",
        authenticate_to_host(endpoint, connection.clone(), password, device_name, wish),
    )
    .await;
    if result.is_err() {
        connection.close(1u32.into(), b"authentication failed");
    }
    result
}

async fn authenticate_to_host(
    endpoint: &Endpoint,
    connection: Connection,
    password: &str,
    device_name: &str,
    wish: Wish,
) -> Result<Link, LinkError> {
    let (mut tx, mut rx) = connection
        .open_bi()
        .await
        .map_err(|e| LinkError::Failed(e.to_string()))?;
    first(&tx, HANDS);
    let exchange = Exchange::controller(
        password,
        endpoint.id().as_bytes(),
        connection.remote_id().as_bytes(),
    );
    let temporary = is_temporary(password);
    let hello = Handshake::Hello {
        device_name: device_name.to_string(),
        pake: exchange.message().to_vec(),
        temporary,
        take_over: wish.take_over,
        watch: wish.watch,
    };
    write_message(&mut tx, &hello).await?;

    let confirmation = match read_message(&mut rx, MAX_HANDSHAKE_LEN).await? {
        Handshake::Challenge { pake } => exchange.finish(&pake)?,
        Handshake::Rejected { reason } => return Err(LinkError::Rejected(reason)),
        _ => return Err(LinkError::Failed("unexpected handshake message".into())),
    };
    let tag = confirmation.controller_tag();
    write_message(&mut tx, &Handshake::Proof { tag }).await?;

    match read_message(&mut rx, MAX_HANDSHAKE_LEN).await? {
        Handshake::Accepted { tag, device_name } if confirmation.verify_host(&tag) => Ok(Link {
            connection,
            control_tx: tx,
            control_rx: rx,
            peer_name: device_name,
            temporary,
            wish,
            member: false,
        }),
        Handshake::Accepted { .. } => Err(LinkError::HostUnverified),
        Handshake::Rejected { reason } => Err(LinkError::Rejected(reason)),
        _ => Err(LinkError::Failed("unexpected handshake message".into())),
    }
}

/// Host side: authenticate a controller on a fresh connection. `password`
/// gives what this peer has to know, for a one-time password if told `true`.
pub async fn accept(
    endpoint: &Endpoint,
    connection: Connection,
    password: impl FnOnce(&[u8; 32], bool) -> String,
    device_name: &str,
    limiter: &AttemptLimiter,
) -> Result<Link, LinkError> {
    let result = bounded(
        HANDSHAKE_TIMEOUT,
        "authentication",
        authenticate_controller(endpoint, connection.clone(), password, device_name, limiter),
    )
    .await;
    if result.is_err() {
        // Closing at once would discard the rejection still in flight.
        tokio::spawn(async move {
            let _ = timeout(Duration::from_secs(2), connection.closed()).await;
            connection.close(1u32.into(), b"authentication failed");
        });
    }
    result
}

async fn authenticate_controller(
    endpoint: &Endpoint,
    connection: Connection,
    password: impl FnOnce(&[u8; 32], bool) -> String,
    device_name: &str,
    limiter: &AttemptLimiter,
) -> Result<Link, LinkError> {
    let peer = connection.remote_id();
    let (mut tx, mut rx) = connection
        .accept_bi()
        .await
        .map_err(|e| LinkError::Failed(e.to_string()))?;
    first(&tx, HANDS);
    let Handshake::Hello {
        device_name: peer_name,
        pake,
        temporary,
        take_over,
        watch,
    } = read_message(&mut rx, MAX_HANDSHAKE_LEN).await?
    else {
        return Err(LinkError::Failed("expected hello".into()));
    };
    if !limiter.begin(peer.as_bytes()) {
        return Err(reject(&mut tx, RejectReason::TooManyAttempts).await);
    }
    let password = password(peer.as_bytes(), temporary);
    // An empty password would let anyone in. It stands for a kind that is not
    // accepted, so the other side should get to try the other kind.
    if password.is_empty() {
        return Err(reject(&mut tx, RejectReason::WrongPassword).await);
    }

    let exchange = Exchange::host(&password, peer.as_bytes(), endpoint.id().as_bytes());
    let challenge = Handshake::Challenge {
        pake: exchange.message().to_vec(),
    };
    let confirmation = exchange.finish(&pake)?;
    write_message(&mut tx, &challenge).await?;

    let Handshake::Proof { tag } = read_message(&mut rx, MAX_HANDSHAKE_LEN).await? else {
        return Err(LinkError::Failed("expected proof".into()));
    };
    if !confirmation.verify_controller(&tag) {
        return Err(reject(&mut tx, RejectReason::WrongPassword).await);
    }
    limiter.succeeded(peer.as_bytes());
    let accepted = Handshake::Accepted {
        tag: confirmation.host_tag(),
        device_name: device_name.to_string(),
    };
    write_message(&mut tx, &accepted).await?;
    Ok(Link {
        connection,
        control_tx: tx,
        control_rx: rx,
        peer_name,
        temporary,
        wish: Wish { take_over, watch },
        member: false,
    })
}

/// Controller side, on a connection made with `MEMBER_ALPN` to the endpoint
/// id of a device from the list: iroh has proven the host's id, and the host
/// checks ours against its list.
pub async fn introduce_member(
    connection: Connection,
    device_name: &str,
    wish: Wish,
) -> Result<Link, LinkError> {
    let result = bounded(HANDSHAKE_TIMEOUT, "authentication", async {
        let (mut tx, mut rx) = connection
            .open_bi()
            .await
            .map_err(|e| LinkError::Failed(e.to_string()))?;
        first(&tx, HANDS);
        let hello = Handshake::Member {
            device_name: device_name.to_string(),
            take_over: wish.take_over,
            watch: wish.watch,
        };
        write_message(&mut tx, &hello).await?;
        match read_message(&mut rx, MAX_HANDSHAKE_LEN).await? {
            Handshake::Accepted { device_name, .. } => Ok(Link {
                connection: connection.clone(),
                control_tx: tx,
                control_rx: rx,
                peer_name: device_name,
                temporary: false,
                wish,
                member: true,
            }),
            Handshake::Rejected { reason } => Err(LinkError::Rejected(reason)),
            _ => Err(LinkError::Failed("unexpected handshake message".into())),
        }
    })
    .await;
    if result.is_err() {
        // A host that does not know this device closes without a word.
        let _ = timeout(Duration::from_secs(1), connection.closed()).await;
        let refused = is_closed_for(&connection, NOT_A_MEMBER);
        connection.close(1u32.into(), b"authentication failed");
        if refused {
            return Err(LinkError::Rejected(RejectReason::NotMember));
        }
    }
    result
}

/// Why a host turned a device away that is not in its list.
const NOT_A_MEMBER: &[u8] = b"not a member";

/// Host side on `MEMBER_ALPN`. A peer that `is_member` does not say yes to is
/// turned away before a single byte is read from it.
pub async fn accept_member(
    connection: Connection,
    is_member: impl FnOnce(&EndpointId) -> bool,
    device_name: &str,
) -> Result<Link, LinkError> {
    let peer = connection.remote_id();
    if connection.alpn() != MEMBER_ALPN || !is_member(&peer) {
        connection.close(2u32.into(), NOT_A_MEMBER);
        return Err(LinkError::Rejected(RejectReason::NotMember));
    }
    let result = bounded(HANDSHAKE_TIMEOUT, "authentication", async {
        let (mut tx, mut rx) = connection
            .accept_bi()
            .await
            .map_err(|e| LinkError::Failed(e.to_string()))?;
        first(&tx, HANDS);
        let Handshake::Member {
            device_name: peer_name,
            take_over,
            watch,
        } = read_message(&mut rx, MAX_HANDSHAKE_LEN).await?
        else {
            return Err(LinkError::Failed("expected a member hello".into()));
        };
        let accepted = Handshake::Accepted {
            tag: Vec::new(),
            device_name: device_name.to_string(),
        };
        write_message(&mut tx, &accepted).await?;
        Ok(Link {
            connection: connection.clone(),
            control_tx: tx,
            control_rx: rx,
            peer_name,
            temporary: false,
            wish: Wish { take_over, watch },
            member: true,
        })
    })
    .await;
    if result.is_err() {
        connection.close(1u32.into(), b"authentication failed");
    }
    result
}

async fn reject(tx: &mut SendStream, reason: RejectReason) -> LinkError {
    let _ = write_message(tx, &Handshake::Rejected { reason }).await;
    let _ = tx.finish();
    LinkError::Rejected(reason)
}

/// Why the host ended a session in favour of another controller.
pub const TAKEN_OVER: &[u8] = b"taken_over";

/// Why the host ended a session in which nothing happened for long.
pub const IDLE: &[u8] = b"idle";

/// Whether the other side ended the connection, and for this reason.
pub fn is_closed_for(connection: &Connection, reason: &[u8]) -> bool {
    matches!(
        connection.close_reason(),
        Some(ConnectionError::ApplicationClosed(close)) if close.reason == reason
    )
}

/// Closed by a controller that gave up on it and will be back with another.
pub const COMING_BACK: &[u8] = b"coming back";

/// Whether the connection was lost, instead of being closed by either side.
pub fn is_broken(connection: &Connection) -> bool {
    matches!(
        connection.close_reason(),
        Some(
            ConnectionError::TimedOut | ConnectionError::Reset | ConnectionError::TransportError(_)
        )
    )
}

/// Wait until traffic goes directly, for at most `limit`.
pub async fn goes_direct(connection: &Connection, limit: Duration) -> bool {
    let mut paths = connection.paths_stream();
    let direct = paths.wait_any(|path| path.is_selected() && path.is_ip());
    timeout(limit, direct)
        .await
        .is_ok_and(|path| path.is_some())
}

/// Wait until traffic takes a relay server, or the connection ends.
pub async fn falls_back(connection: &Connection) {
    let mut paths = connection.paths_stream();
    paths
        .wait_any(|path| path.is_selected() && path.is_relay())
        .await;
}

/// Whether traffic currently takes a relay server instead of going directly.
pub fn is_relayed(connection: &Connection) -> bool {
    connection
        .paths()
        .iter()
        .any(|path| path.is_selected() && path.is_relay())
}

/// 100 ms of sound, sent twice. What waits longer on this side is too old to
/// be heard.
const WAITING_SOUND: usize = 20 * 2 * 130;

pub fn transport() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(super::pace::PaceFactory))
        .datagram_send_buffer_size(WAITING_SOUND)
        // Packets that overtake each other are not lost.
        .packet_threshold(30)
        .time_threshold(1.25)
        .build()
}

/// How many bytes the line takes before they have to wait on this side.
pub fn room(connection: &Connection) -> u64 {
    connection
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .map_or(u64::MAX, |path| path.stats().cwnd)
}

/// Send one encoded frame on a stream of its own. What it returns resolves
/// once the other side has all of it.
pub async fn send_frame(
    connection: &Connection,
    header: &VideoHeader,
    payload: &[u8],
) -> Result<impl Future<Output = ()> + Send + 'static, String> {
    let mut stream = connection.open_uni().await.map_err(|e| e.to_string())?;
    first(&stream, PICTURES);
    stream
        .write_all(&header.encode())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(payload).await.map_err(|e| e.to_string())?;
    stream.finish().map_err(|e| e.to_string())?;
    let arrived = stream.stopped();
    Ok(async move {
        let _ = arrived.await;
    })
}

/// Send the colour of a picture, which may take long on a slow line. Nothing
/// waits for it, and `wanted` is asked all the while: as soon as a newer
/// picture is out, what is left of it would only take room from that.
pub async fn send_colour(
    connection: &Connection,
    header: &VideoHeader,
    payload: &[u8],
    wanted: impl Fn() -> bool,
) -> Result<(), String> {
    let mut stream = connection.open_uni().await.map_err(|e| e.to_string())?;
    first(&stream, COLOUR);
    let head = header.encode();
    for piece in std::iter::once(&head[..]).chain(payload.chunks(16 * 1024)) {
        let done = {
            let mut writing = std::pin::pin!(stream.write_all(piece));
            loop {
                tokio::select! {
                    done = &mut writing => break Some(done),
                    () = tokio::time::sleep(ASK_AGAIN) => {
                        if !wanted() {
                            break None;
                        }
                    }
                }
            }
        };
        match done {
            Some(done) => done.map_err(|e| e.to_string())?,
            None => {
                let _ = stream.reset(0u32.into());
                return Ok(());
            }
        }
    }
    stream.finish().map_err(|e| e.to_string())?;
    // Most of it may still wait on this side.
    let mut arrived = std::pin::pin!(stream.stopped());
    loop {
        tokio::select! {
            _ = &mut arrived => return Ok(()),
            () = tokio::time::sleep(ASK_AGAIN) => {
                if !wanted() {
                    let _ = stream.reset(0u32.into());
                    return Ok(());
                }
            }
        }
    }
}

/// What arrives on the streams of pictures.
pub enum Arriving {
    /// A picture, header included, exactly as the WebView expects it.
    Picture(Vec<u8>),
    /// The colour of one, which must not hold up the pictures after it. Gives
    /// nothing if the other side thought better of it.
    Colour(std::pin::Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send>>),
}

/// The next picture, in the order they were sent, or colour that begins.
pub async fn next_frame(connection: &Connection) -> Result<(u8, Arriving), String> {
    loop {
        let mut stream = connection.accept_uni().await.map_err(|e| e.to_string())?;
        let mut frame = vec![0; VideoHeader::LEN];
        if let Err(error) = stream.read_exact(&mut frame).await {
            // Colour that was given up before it began.
            if connection.close_reason().is_none() {
                continue;
            }
            return Err(error.to_string());
        }
        let header = VideoHeader::decode(&frame)?;
        let rest = async move {
            let data = stream.read_to_end(MAX_VIDEO_LEN).await;
            frame.extend(data.map_err(|e| e.to_string())?);
            Ok::<_, String>(frame)
        };
        let arriving = if header.colour {
            Arriving::Colour(Box::pin(async move { rest.await.ok() }))
        } else {
            Arriving::Picture(rest.await?)
        };
        return Ok((header.view, arriving));
    }
}

/// The next frame of any kind.
#[cfg(test)]
pub async fn receive_frame(connection: &Connection) -> Result<Vec<u8>, String> {
    loop {
        match next_frame(connection).await?.1 {
            Arriving::Picture(frame) => return Ok(frame),
            Arriving::Colour(frame) => {
                if let Some(frame) = frame.await {
                    return Ok(frame);
                }
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::protocol::{Codec, Control, MAX_CONTROL_LEN};
    use super::*;
    use iroh::endpoint::presets;
    use iroh::{RelayMode, TransportAddr};

    /// Offline endpoint: no relay, no address lookup, so tests stay local.
    async fn local_endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .transport_config(transport())
            .bind()
            .await
            .unwrap()
    }

    fn loopback_addr(endpoint: &Endpoint) -> EndpointAddr {
        let port = endpoint
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .unwrap()
            .port();
        EndpointAddr::from_parts(
            endpoint.id(),
            [TransportAddr::Ip(([127, 0, 0, 1], port).into())],
        )
    }

    /// Dropping an endpoint kills its connections, so the results keep both.
    struct Pair {
        controller: Result<Link, LinkError>,
        host: Result<Link, LinkError>,
        _endpoints: [Endpoint; 2],
    }

    async fn pair(
        controller_pw: &str,
        host_pw: &'static str,
        limiter: Arc<AttemptLimiter>,
    ) -> Pair {
        let host = local_endpoint().await;
        let controller = local_endpoint().await;
        let addr = loopback_addr(&host);
        let (connected, accepted) = tokio::join!(
            connect(
                &controller,
                addr,
                controller_pw,
                "controller",
                Wish::default()
            ),
            async {
                let connection = host.accept().await.unwrap().await.unwrap();
                accept(&host, connection, |_, _| host_pw.into(), "host", &limiter).await
            }
        );
        Pair {
            controller: connected,
            host: accepted,
            _endpoints: [controller, host],
        }
    }

    /// Controller link, host link, and the endpoints that keep them alive.
    pub async fn connected_pair() -> (Link, Link, [Endpoint; 2]) {
        let pair = pair("pw", "pw", Default::default()).await;
        (
            pair.controller.unwrap(),
            pair.host.unwrap(),
            pair._endpoints,
        )
    }

    #[tokio::test]
    async fn authenticated_link_carries_control_and_video() {
        let pair = pair("pw", "pw", Default::default()).await;
        let (mut controller, mut host) = (pair.controller.unwrap(), pair.host.unwrap());
        assert_eq!(controller.peer_name, "host");
        assert_eq!(host.peer_name, "controller");

        write_message(
            &mut controller.control_tx,
            &Control::RequestKeyframe { view: 0 },
        )
        .await
        .unwrap();
        let got: Control = read_message(&mut host.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(got, Control::RequestKeyframe { view: 0 });

        let header = VideoHeader {
            view: 0,
            codec: Codec::H264,
            keyframe: true,
            sequence: 1,
            capture_us: 2,
            width: 64,
            height: 48,
            colour: false,
            half: 0,
        };
        let payload = vec![7u8; 300_000];
        let (sent, frame) = tokio::join!(
            send_frame(&host.connection, &header, &payload),
            receive_frame(&controller.connection)
        );
        drop(sent.unwrap());
        let frame = frame.unwrap();
        assert_eq!(VideoHeader::decode(&frame).unwrap(), header);
        assert_eq!(&frame[VideoHeader::LEN..], &payload[..]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_attempt_does_not_hold_up_the_next() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let begun = AtomicU32::new(0);
        let third_works = || async {
            match begun.fetch_add(1, Ordering::Relaxed) {
                0 => std::future::pending().await,
                1 => Err("no"),
                _ => Ok("connected"),
            }
        };
        let start = tokio::time::Instant::now();
        assert_eq!(keep_trying(third_works).await, Ok("connected"));
        assert_eq!(start.elapsed(), NEXT_ATTEMPT * 2);
        // A clear answer needs no second opinion.
        let refused = || async { Err::<(), _>("refused") };
        assert_eq!(keep_trying(refused).await, Err("refused"));
        assert_eq!(start.elapsed(), NEXT_ATTEMPT * 2);
    }

    #[tokio::test]
    async fn control_messages_go_first() {
        let pair = pair("pw", "pw", Default::default()).await;
        let (controller, host) = (pair.controller.unwrap(), pair.host.unwrap());
        assert_eq!(controller.control_tx.priority(), Ok(HANDS));
        assert_eq!(host.control_tx.priority(), Ok(HANDS));
    }

    #[tokio::test]
    async fn wrong_password_is_reported_to_both_sides() {
        let pair = pair("guess", "pw", Default::default()).await;
        let expected = LinkError::Rejected(RejectReason::WrongPassword);
        assert_eq!(pair.controller.err(), Some(expected.clone()));
        assert_eq!(pair.host.err(), Some(expected));
    }

    #[tokio::test]
    async fn empty_host_password_never_admits_anyone() {
        let pair = pair("", "", Default::default()).await;
        assert_eq!(
            pair.controller.err(),
            Some(LinkError::Rejected(RejectReason::WrongPassword))
        );
    }

    #[tokio::test]
    async fn exhausted_limiter_rejects_even_the_right_password() {
        let limiter = Arc::new(AttemptLimiter::default());
        for i in 0..=u8::MAX {
            limiter.begin(&[i; 32]);
        }
        let pair = pair("pw", "pw", limiter).await;
        assert_eq!(
            pair.controller.err(),
            Some(LinkError::Rejected(RejectReason::TooManyAttempts))
        );
    }

    /// Run by hand, in release mode, to see what the transport itself costs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "prints timings"]
    async fn frame_delivery_time() {
        use crate::remote::protocol::Codec;
        use std::time::Instant;
        let (controller, host, _endpoints) = connected_pair().await;
        // 40 and 150 Mbit/s at 60 and 144 pictures a second.
        for (fps, len) in [(60u32, 83_000usize), (144, 35_000), (144, 130_000)] {
            let base = Instant::now();
            let connection = host.connection.clone();
            let sender = tokio::spawn(async move {
                let mut beat = tokio::time::interval(Duration::from_secs_f64(1.0 / f64::from(fps)));
                for sequence in 0..300 {
                    beat.tick().await;
                    let header = VideoHeader {
                        view: 0,
                        codec: Codec::Hevc,
                        keyframe: false,
                        sequence,
                        capture_us: base.elapsed().as_micros() as u64,
                        width: 3840,
                        height: 2160,
                        colour: false,
                        half: 0,
                    };
                    drop(
                        send_frame(&connection, &header, &vec![7; len])
                            .await
                            .unwrap(),
                    );
                }
            });
            let mut times = Vec::new();
            for _ in 0..300 {
                let frame = receive_frame(&controller.connection).await.unwrap();
                let sent = VideoHeader::decode(&frame).unwrap().capture_us;
                times.push(base.elapsed().as_micros() as u64 - sent);
            }
            sender.await.unwrap();
            times.sort();
            println!(
                "{fps} fps, {len} bytes: median {} us, 99% {} us",
                times[150], times[297]
            );
        }
    }

    /// Run by hand, like `pictures_over_this_line`. With `OTHER` set, an
    /// ordinary download uses the line as well.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "measures for some seconds"]
    async fn files_over_this_line() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let other = Arc::new(AtomicUsize::new(0));
        if std::env::var_os("OTHER").is_some() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut download =
                std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let other = other.clone();
            std::thread::spawn(move || {
                let mut upload = listener.accept().unwrap().0;
                while upload.write_all(&[1; 1 << 16]).is_ok() {}
            });
            std::thread::spawn(move || {
                let mut buffer = vec![0; 1 << 16];
                while let Ok(got @ 1..) = download.read(&mut buffer) {
                    other.fetch_add(got, Ordering::Relaxed);
                }
            });
        }
        let (controller, host, _endpoints) = connected_pair().await;
        let began = std::time::Instant::now();
        let sender = tokio::spawn(async move {
            let mut stream = host.connection.open_uni().await.unwrap();
            while stream.write_all(&[1; 1 << 16]).await.is_ok() {}
        });
        let mut stream = controller.connection.accept_uni().await.unwrap();
        let (mut got, mut buffer) = (0, vec![0; 1 << 16]);
        while began.elapsed() < Duration::from_secs(10) {
            let next = timeout(Duration::from_secs(1), stream.read(&mut buffer));
            got += next.await.map_or(0, |n| n.unwrap().unwrap_or(0));
        }
        sender.abort();
        let mbit = |bytes: usize| bytes as f64 * 8.0 / 10e6;
        let other = mbit(other.load(Ordering::Relaxed));
        println!("files {:.1} Mbit/s, another download {other:.1}", mbit(got));
    }

    /// Run by hand: what the public relays cost when no direct path exists.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "uses the public relays"]
    async fn relayed_delivery_time() {
        use crate::remote::protocol::Codec;
        use std::time::Instant;
        let relay_only = || Endpoint::builder(presets::N0).clear_ip_transports();
        let host = relay_only()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        host.online().await;
        let controller = relay_only().bind().await.unwrap();
        let address = host.addr();
        let (outgoing, incoming) = tokio::join!(controller.connect(address, ALPN), async {
            host.accept().await.unwrap().await
        });
        let (outgoing, incoming) = (outgoing.unwrap(), incoming.unwrap());
        assert!(is_relayed(&outgoing));
        for path in &outgoing.paths() {
            println!(
                "relay {:?}, round trip {:?}",
                path.remote_addr(),
                path.rtt()
            );
        }
        // 5 and 20 Mbit/s at 30 pictures a second, three seconds each.
        for len in [21_000usize, 83_000] {
            let base = Instant::now();
            let connection = incoming.clone();
            tokio::spawn(async move {
                let mut beat = tokio::time::interval(Duration::from_millis(33));
                for sequence in 0..90 {
                    beat.tick().await;
                    let header = VideoHeader {
                        view: 0,
                        codec: Codec::Hevc,
                        keyframe: false,
                        sequence,
                        capture_us: base.elapsed().as_micros() as u64,
                        width: 1920,
                        height: 1080,
                        colour: false,
                        half: 0,
                    };
                    drop(
                        send_frame(&connection, &header, &vec![7; len])
                            .await
                            .unwrap(),
                    );
                }
            });
            let mut times = Vec::new();
            for _ in 0..90 {
                let next = receive_frame(&outgoing);
                let Ok(frame) = tokio::time::timeout(Duration::from_secs(20), next).await else {
                    break;
                };
                let sent = VideoHeader::decode(&frame.unwrap()).unwrap().capture_us;
                times.push((base.elapsed().as_micros() as u64 - sent) / 1000);
            }
            let count = times.len();
            times.sort();
            println!(
                "{len} bytes: {count}/90 arrived, median {} ms, 90% {} ms",
                times[count / 2],
                times[count * 9 / 10]
            );
        }
    }

    #[tokio::test]
    async fn colour_on_its_way_holds_up_no_picture_and_can_be_given_up() {
        let (controller, host, _endpoints) = connected_pair().await;
        let header = |sequence, colour| VideoHeader {
            view: 0,
            codec: Codec::H264,
            keyframe: true,
            sequence,
            capture_us: 0,
            width: 16,
            height: 16,
            colour,
            half: u8::from(colour),
        };
        // Colour that never ends, then a picture.
        let mut slow = host.connection.open_uni().await.unwrap();
        slow.write_all(&header(1, true).encode()).await.unwrap();
        let _sent = send_frame(&host.connection, &header(2, false), &[5; 100])
            .await
            .unwrap();
        let wait = Duration::from_secs(5);
        let next = || tokio::time::timeout(wait, next_frame(&controller.connection));
        let (0, Arriving::Colour(colour)) = next().await.unwrap().unwrap() else {
            panic!("the colour of view 0 came first");
        };
        let (0, Arriving::Picture(picture)) = next().await.unwrap().unwrap() else {
            panic!("held up");
        };
        assert_eq!(VideoHeader::decode(&picture).unwrap().sequence, 2);
        slow.reset(0u32.into()).unwrap();
        assert!(tokio::time::timeout(wait, colour).await.unwrap().is_none());

        // More than fits on its way while nobody reads, and no longer wanted.
        let (useless, large) = (header(2, true), vec![1; 30_000_000]);
        let sending = send_colour(&host.connection, &useless, &large, || false);
        tokio::time::timeout(wait, sending).await.unwrap().unwrap();
        // Wanted to the end.
        let connection = host.connection.clone();
        let kept = tokio::spawn(async move {
            send_colour(&connection, &header(3, true), &[7; 300_000], || true).await
        });
        let frame = loop {
            let (0, Arriving::Colour(colour)) = next().await.unwrap().unwrap() else {
                panic!("not a picture");
            };
            if let Some(frame) = tokio::time::timeout(wait, colour).await.unwrap() {
                break frame;
            }
        };
        assert_eq!(frame.len(), VideoHeader::LEN + 300_000);
        kept.await.unwrap().unwrap();
    }
}
