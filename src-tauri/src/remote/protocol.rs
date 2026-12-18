//! Wire format shared by the controller and the host.
//!
//! One bidirectional stream carries length-prefixed JSON control messages.
//! Each video frame travels on its own unidirectional stream. Frames depend on
//! the one before, so they are still read in order; separate streams give frame
//! boundaries for free and keep video from blocking control messages.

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
    StartVideo {
        display: u32,
        max_fps: u32,
        max_bitrate_kbps: u32,
        /// Long-edge cap in pixels; 0 keeps the native resolution.
        max_edge: u32,
        hevc: bool,
    },
    RequestKeyframe,
    SetAudio {
        on: bool,
    },
    /// Position as a fraction of the display, so scaling never matters.
    MouseMove {
        x: f64,
        y: f64,
    },
    /// Raw movement in pixels, for games that capture the pointer.
    MouseDelta {
        dx: f64,
        dy: f64,
    },
    /// Lock the host's screen.
    Lock,
    /// Black out the host's own screen while the controller still sees it.
    /// The host answers with the state it is really in.
    Privacy {
        on: bool,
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
    Displays {
        displays: Vec<Display>,
        /// `std::env::consts::OS`, so the controller can map shortcuts.
        os: String,
    },
    Error {
        message: String,
    },
    Cursor {
        cursor: Cursor,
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
    pub codec: Codec,
    pub keyframe: bool,
    /// Consecutive within a session; a gap means a frame was lost.
    pub sequence: u32,
    pub capture_us: u64,
    pub width: u16,
    pub height: u16,
}

impl VideoHeader {
    pub const LEN: usize = 18;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        out[0] = self.codec as u8;
        out[1] = self.keyframe as u8;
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
            codec: match b[0] {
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
            codec: Codec::Hevc,
            keyframe: true,
            sequence: 7,
            capture_us: 1 << 40,
            width: 3840,
            height: 2160,
        };
        assert_eq!(VideoHeader::decode(&header.encode()).unwrap(), header);
    }

    #[test]
    fn bad_video_headers_are_errors() {
        assert!(VideoHeader::decode(&[1; 3]).is_err());
        assert!(VideoHeader::decode(&[9; VideoHeader::LEN]).is_err());
    }

    #[test]
    fn a_host_cannot_claim_a_route() {
        let json = serde_json::to_string(&Control::Route { relayed: false }).unwrap();
        assert!(!matches!(
            serde_json::from_str(&json),
            Ok(Control::Route { .. })
        ));
    }
}
