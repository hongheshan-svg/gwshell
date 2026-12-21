//! Wire format shared by the controller and the host.
//!
//! One bidirectional stream carries length-prefixed JSON control messages.
//! Each video frame travels on its own unidirectional stream. Frames depend on
//! the one before, so they are still read in order; separate streams give frame
//! boundaries for free and keep video from blocking control messages.

use super::bulk::Entry;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFile {
    pub path: String,
    pub dir: bool,
}

/// The host pointer's look.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cursor {
    /// A CSS cursor name.
    Name(String),
    Image {
        png_base64: String,
        x: u32,
        y: u32,
    },
}

pub const ALPN: &[u8] = b"gwshell/remote/1";

/// Asking a host to wake a computer in its network. A protocol of its own, so
/// that a host without it refuses before it starts or disturbs any session.
pub const WAKE_ALPN: &[u8] = b"gwshell/wake/1";

/// A session between two computers of one user, without a password: the
/// host lets in the endpoint ids of its devices list. A protocol of its own,
/// so that no password login can end up here and no empty password is ever
/// involved.
pub const MEMBER_ALPN: &[u8] = b"gwshell/member/1";

/// Pairing computers and keeping their lists in step (`devices_net`).
pub const DEVICES_ALPN: &[u8] = b"gwshell/devices/1";

/// Before authentication a peer is a stranger: give it no room to allocate.
pub const MAX_HANDSHAKE_LEN: usize = 4 * 1024;
/// Large enough for a clipboard image.
pub const MAX_CONTROL_LEN: usize = 16 * 1024 * 1024;
pub const MAX_VIDEO_LEN: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Handshake {
    /// Controller to host: opens the password exchange.
    Hello {
        device_name: String,
        pake: Vec<u8>,
        /// Which password it is for: a one-time one, or the permanent one.
        #[serde(default)]
        temporary: bool,
        /// End the session of whoever controls the host now.
        #[serde(default)]
        take_over: bool,
        /// Only look, next to whoever controls the host.
        #[serde(default)]
        watch: bool,
    },
    /// Controller to host on `MEMBER_ALPN`: nothing is proven here, the
    /// connection's endpoint ids are what counts.
    Member {
        device_name: String,
        #[serde(default)]
        take_over: bool,
        #[serde(default)]
        watch: bool,
    },
    /// Host to controller.
    Challenge {
        pake: Vec<u8>,
    },
    /// Controller to host: proves the password.
    Proof {
        tag: Vec<u8>,
    },
    /// Host to controller: proves the password in return.
    Accepted {
        tag: Vec<u8>,
        device_name: String,
    },
    Rejected {
        reason: RejectReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    WrongPassword,
    TooManyAttempts,
    Busy,
    Declined,
    /// On `MEMBER_ALPN`: this device is not in the host's list.
    NotMember,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

/// A stroke, or the next piece of one that was begun with the same id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrokePart {
    pub id: u32,
    /// 0xRRGGBB.
    pub color: u32,
    /// Fractions of the display: `width` and the first of each point of its
    /// width, the second of its height.
    pub width: f32,
    pub points: Vec<[f32; 2]>,
}

/// Text that must not end up in a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    Restart,
    Shutdown,
}

/// A game controller in XInput's layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PadState {
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub id: u32,
    pub name: String,
    /// Physical pixels.
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Control {
    // Controller to host
    /// `view` numbers the pictures shown at the same time, each of one
    /// display; 0 is the main one.
    StartVideo {
        #[serde(default)]
        view: u8,
        display: u32,
        max_fps: u32,
        max_bitrate_kbps: u32,
        /// Long-edge cap in pixels; 0 keeps the native resolution.
        max_edge: u32,
        hevc: bool,
        /// Also send the full-resolution colour of a picture that holds
        /// still. Only asked for after the host announced it.
        #[serde(default)]
        colour: bool,
        /// The colour may come in two halves, U and V of the size of the
        /// screen each, where one picture of twice the height is too large.
        #[serde(default)]
        halves: bool,
    },
    StopVideo {
        view: u8,
    },
    RequestKeyframe {
        #[serde(default)]
        view: u8,
    },
    /// Draw on the display shown in `view`.
    Stroke {
        #[serde(default)]
        view: u8,
        #[serde(flatten)]
        part: StrokePart,
    },
    ClearStrokes,
    SetAudio {
        on: bool,
    },
    /// Let programs on the host hear the controller's microphone, which then
    /// travels as datagrams. Only asked for after the host announced `mic`.
    SetMic {
        on: bool,
    },
    /// Give the host a screen that is not there, to show here as another
    /// one; or take it away. Only asked for after the host announced it.
    SetExtraScreen {
        on: bool,
    },
    /// Position as a fraction of the display, so scaling never matters.
    MouseMove {
        #[serde(default)]
        view: u8,
        x: f64,
        y: f64,
    },
    /// Raw movement in pixels, for games that capture the pointer.
    MouseDelta {
        dx: f64,
        dy: f64,
    },
    Gamepad {
        index: u8,
        state: PadState,
    },
    GamepadGone {
        index: u8,
    },
    /// Lock the host's screen.
    Lock,
    /// Black out the host's own screen while the controller still sees it.
    /// The host answers with the state it is really in.
    Privacy {
        on: bool,
    },
    /// Lock the host's screen as soon as the session ends, however it ends.
    LockAtEnd {
        on: bool,
    },
    /// Type the system password into the lock screen.
    Unlock {
        password: Secret,
    },
    /// Silence the host's own speakers; the controller still hears it. The
    /// host answers with the state it is really in.
    Silence {
        on: bool,
    },
    Power {
        action: PowerAction,
    },
    /// The same later, even without us; or not any more. Not a field of
    /// `Power`: an older host would miss it and do it right away.
    PowerTimer {
        action: Option<PowerAction>,
        #[serde(default)]
        minutes: u32,
    },
    /// Give a display another resolution until the session ends; None gives it
    /// its own one back.
    SetMode {
        display: u32,
        size: Option<[u32; 2]>,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// `code` is a W3C `KeyboardEvent.code`: a physical key, not a character.
    Key {
        code: String,
        down: bool,
    },
    /// Composed (IME) text.
    Text {
        text: String,
    },
    /// Lift every held key and button, e.g. when the controller loses focus.
    ReleaseAll,

    // Host to controller
    /// The host's user is being asked. Everything else waits until then.
    Asking,
    Displays {
        displays: Vec<Display>,
        /// `std::env::consts::OS`, so the controller can map shortcuts.
        os: String,
        /// Network hardware addresses, for waking it up later.
        #[serde(default)]
        wake: Vec<String>,
        /// Runs as a service, so it also reaches the sign-in screen.
        #[serde(default)]
        unattended: bool,
        /// Terminals and forwarded ports are allowed.
        #[serde(default)]
        shell: bool,
        /// Drawing on the screens is possible.
        #[serde(default)]
        notes: bool,
        /// Programs can be listed and started.
        #[serde(default)]
        apps: bool,
        /// Pictures that hold still can come with their full colour.
        #[serde(default)]
        colour: bool,
        /// This session can only look.
        #[serde(default)]
        watching: bool,
        /// A virtual microphone is there to play the controller's into.
        #[serde(default)]
        mic: bool,
        /// What programs there pick as their microphone, when `mic` is set.
        #[serde(default)]
        mic_name: String,
        /// A screen that is not there can be made (`SetExtraScreen`).
        #[serde(default)]
        extra_screen: bool,
    },
    /// The displays after a screen was made or taken away; `display` is the
    /// one made, while there is one.
    ExtraScreen {
        displays: Vec<Display>,
        display: Option<u32>,
    },
    /// Whether the controller's microphone is played on the host now. The
    /// host ends it without being asked too, and says so with this.
    Mic {
        on: bool,
    },
    Error {
        message: String,
    },
    /// Whether the host's screen is locked, at the start and on changes.
    Locked {
        on: bool,
    },
    Cursor {
        cursor: Cursor,
    },
    /// What `PowerTimer` has led to, at the start and on changes.
    PowerPlan {
        action: Option<PowerAction>,
        left_s: u64,
    },

    /// A display's resolution, those it can take and the one it goes back to;
    /// at the start, and when it changed or moved, whoever did that.
    Modes {
        display: u32,
        size: [u32; 2],
        original: [u32; 2],
        sizes: Vec<[u32; 2]>,
    },

    // Either way
    /// Files copied on the host, for the controller to fetch; or files the
    /// controller has already uploaded, to put on the host's clipboard.
    ClipboardFiles {
        files: Vec<ClipboardFile>,
    },
    ClipboardText {
        text: String,
    },
    Ping {
        sent_us: u64,
    },
    /// Made by the controller for its own window; never read from the wire.
    #[serde(skip_deserializing)]
    Route {
        relayed: bool,
    },
    Pong {
        sent_us: u64,
    },
    /// The user there has picked these for the controller to fetch.
    Offer {
        entries: Vec<Entry>,
    },
    /// Packets of the host that got lost lately, in thousandths.
    Loss {
        permille: u16,
    },
    /// From a newer version. Ignoring it beats ending the session.
    #[serde(other)]
    Unknown,
}

pub async fn write_message<W, T>(writer: &mut W, message: &T) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = serde_json::to_vec(message).map_err(|e| e.to_string())?;
    if body.len() > MAX_CONTROL_LEN {
        return Err("message too large".into());
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    writer.write_all(&frame).await.map_err(|e| e.to_string())
}

pub async fn read_message<R, T>(reader: &mut R, max_len: usize) -> Result<T, String>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let len = reader.read_u32().await.map_err(|e| e.to_string())? as usize;
    if len > max_len {
        return Err(format!("message of {len} bytes exceeds {max_len}"));
    }
    let mut body = vec![0; len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
}

/// Fixed big-endian header in front of each encoded frame. The same bytes are
/// handed to the WebView unchanged, so the frontend parser must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoHeader {
    /// Below `MAX_VIEWS`; shares a byte with the keyframe mark.
    pub view: u8,
    pub codec: Codec,
    pub keyframe: bool,
    /// Consecutive within a view; a gap means a frame was lost.
    pub sequence: u32,
    pub capture_us: u64,
    pub width: u16,
    pub height: u16,
    /// The colour of the picture with this `sequence`, not a picture of its
    /// own: its luma holds U on top of V, so it is twice as high as `height`.
    pub colour: bool,
    /// Of a colour picture: 0 if it holds U and V (twice as high as `height`),
    /// 1 if only U, 2 if only V, each as high as the screen. Both halves of
    /// one `sequence` are needed.
    pub half: u8,
}

/// Pictures shown at the same time. Each takes a capture and an encoder.
pub const MAX_VIEWS: u8 = 8;

/// Top bit of the first byte: an older viewer would not know the codec, but
/// it never asks for these.
const COLOUR_MARK: u8 = 0x80;
/// Bits 4 and 5 of the second byte, only set for halves of a colour picture
/// that an older viewer never asks for.
const HALF_SHIFT: u8 = 4;

impl VideoHeader {
    pub const LEN: usize = 18;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        out[0] = self.codec as u8 | (self.colour as u8) << 7;
        out[1] = self.keyframe as u8 | (self.view << 1) | ((self.half & 3) << HALF_SHIFT);
        out[2..6].copy_from_slice(&self.sequence.to_be_bytes());
        out[6..14].copy_from_slice(&self.capture_us.to_be_bytes());
        out[14..16].copy_from_slice(&self.width.to_be_bytes());
        out[16..18].copy_from_slice(&self.height.to_be_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let b: &[u8; Self::LEN] = bytes
            .get(..Self::LEN)
            .and_then(|b| b.try_into().ok())
            .ok_or("video header truncated")?;
        Ok(Self {
            view: (b[1] >> 1) & (MAX_VIEWS - 1),
            half: (b[1] >> HALF_SHIFT) & 3,
            colour: b[0] & COLOUR_MARK != 0,
            codec: match b[0] & !COLOUR_MARK {
                1 => Codec::H264,
                2 => Codec::Hevc,
                other => return Err(format!("unknown video codec {other}")),
            },
            keyframe: b[1] & 1 != 0,
            sequence: u32::from_be_bytes([b[2], b[3], b[4], b[5]]),
            capture_us: u64::from_be_bytes([b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13]]),
            width: u16::from_be_bytes([b[14], b[15]]),
            height: u16::from_be_bytes([b[16], b[17]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_messages_round_trip() {
        let message = Control::Key {
            code: "KeyC".into(),
            down: true,
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &message).await.unwrap();
        let back: Control = read_message(&mut wire.as_slice(), MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(back, message);
    }

    #[tokio::test]
    async fn oversized_length_is_rejected_before_reading_the_body() {
        let wire = u32::MAX.to_be_bytes();
        let err = read_message::<_, Handshake>(&mut wire.as_slice(), MAX_HANDSHAKE_LEN)
            .await
            .unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn video_header_round_trips() {
        let header = VideoHeader {
            view: MAX_VIEWS - 1,
            codec: Codec::Hevc,
            keyframe: true,
            sequence: 7,
            capture_us: 1 << 40,
            width: 3840,
            height: 2160,
            colour: false,
            half: 0,
        };
        assert_eq!(VideoHeader::decode(&header.encode()).unwrap(), header);
        let colour = VideoHeader {
            colour: true,
            keyframe: true,
            ..header
        };
        let bytes = colour.encode();
        assert_eq!(bytes[0], 0x82, "HEVC with the colour mark");
        assert_eq!(VideoHeader::decode(&bytes).unwrap(), colour);
        // Halves keep their view, and the main picture's bytes are as before.
        for half in 1..=2 {
            let part = VideoHeader { half, ..colour };
            let bytes = part.encode();
            assert_eq!(bytes[1], 1 | (MAX_VIEWS - 1) << 1 | half << 4);
            assert_eq!(VideoHeader::decode(&bytes).unwrap(), part);
        }
        assert_eq!(header.encode()[1], 1 | (MAX_VIEWS - 1) << 1);
    }

    #[test]
    fn bad_video_headers_are_errors() {
        assert!(VideoHeader::decode(&[1; 3]).is_err());
        assert!(VideoHeader::decode(&[9; VideoHeader::LEN]).is_err());
    }

    #[test]
    fn a_host_cannot_claim_a_route() {
        let json = serde_json::to_string(&Control::Route { relayed: false }).unwrap();
        assert_eq!(
            serde_json::from_str::<Control>(&json).unwrap(),
            Control::Unknown
        );
    }

    #[test]
    fn messages_without_a_view_mean_the_main_one() {
        let json = r#"{"t":"mouse_move","x":0.5,"y":0.25}"#;
        let expected = Control::MouseMove {
            view: 0,
            x: 0.5,
            y: 0.25,
        };
        assert_eq!(serde_json::from_str::<Control>(json).unwrap(), expected);
        let json = r#"{"t":"stroke","view":1,"id":3,"color":255,"width":0.01,"points":[[0,1]]}"#;
        let Control::Stroke { view, part } = serde_json::from_str(json).unwrap() else {
            panic!("not a stroke");
        };
        assert_eq!((view, part.id, part.points), (1, 3, vec![[0.0, 1.0]]));
    }

    #[test]
    fn passwords_are_not_printed() {
        let message = Control::Unlock {
            password: Secret("hunter2".into()),
        };
        assert!(!format!("{message:?}").contains("hunter2"));
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(serde_json::from_str::<Control>(&json).unwrap(), message);
    }

    #[test]
    fn messages_from_a_newer_version_are_not_errors() {
        let message = r#"{"t":"not_invented_yet","x":1}"#;
        assert_eq!(
            serde_json::from_str::<Control>(message).unwrap(),
            Control::Unknown
        );
    }
}
