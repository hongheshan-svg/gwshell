//! Two-way clipboard sync, text and images, for the length of a session.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc as sync_mpsc;
use std::time::Duration;
#[cfg(desktop)]
use std::time::Instant;
use tokio::sync::mpsc;

/// With a change counter a check costs next to nothing, so check often: a copy
/// should be there by the time the user pastes.
const POLL: Duration = Duration::from_millis(100);
/// Without one, every check reads the content.
const POLL_CONTENT: Duration = Duration::from_millis(300);
const POLL_IMAGE: Duration = Duration::from_secs(2);
/// Leaves room for JSON escaping within the control message limit.
const MAX_TEXT: usize = 2 * 1024 * 1024;
/// Decoded size; enough for an 8K screenshot.
const MAX_PIXELS: usize = 8192 * 4608;

#[derive(Clone, PartialEq)]
pub struct Image {
    pub png: Vec<u8>,
}

#[derive(Clone, PartialEq)]
pub enum Clip {
    Text(String),
    Image(Image),
    Files(Vec<PathBuf>),
}

/// Puts the peer's content on the local clipboard.
#[derive(Clone)]
pub struct ClipboardInbox(sync_mpsc::Sender<Clip>);

impl ClipboardInbox {
    pub fn set(&self, clip: Clip) {
        let _ = self.0.send(clip);
    }
}

pub struct ClipboardSync {
    incoming: ClipboardInbox,
    changes: mpsc::UnboundedReceiver<Clip>,
}

/// Grows whenever the clipboard changes; None where the OS has no such thing.
fn change_count() -> Option<u64> {
    #[cfg(target_os = "macos")]
    return Some(objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as u64);
    #[cfg(windows)]
    {
        // SAFETY: takes no arguments and has no preconditions.
        let count = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        // Zero means this session may not see the clipboard.
        (count != 0).then_some(count.into())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    None
}

#[cfg(desktop)]
fn encode(image: &arboard::ImageData) -> Option<Image> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, image.width as u32, image.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&image.bytes).ok()?;
    writer.finish().ok()?;
    Some(Image { png })
}

#[cfg(desktop)]
fn decode(image: &Image) -> Option<arboard::ImageData<'static>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&image.png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width as usize, reader.info().height as usize);
    // Our side always sends RGBA. Check the size before allocating for it.
    if reader.output_color_type().0 != png::ColorType::Rgba
        || width.checked_mul(height)? > MAX_PIXELS
    {
        return None;
    }
    let mut bytes = vec![0; reader.output_buffer_size()?];
    reader.next_frame(&mut bytes).ok()?;
    Some(arboard::ImageData {
        width,
        height,
        bytes: bytes.into(),
    })
}

#[cfg(desktop)]
/// Decides what counts as a local change, so content that arrived from the
/// peer is never echoed back.
#[derive(Default)]
struct Tracker {
    last: Option<u64>,
}

#[cfg(desktop)]
impl Tracker {
    fn is_new(&mut self, content: impl Hash) -> bool {
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        let hash = hasher.finish();
        self.last.replace(hash) != Some(hash)
    }
}

#[cfg(desktop)]
struct Watcher {
    clipboard: arboard::Clipboard,
    tracker: Tracker,
    count: Option<u64>,
    image_due: Instant,
}

#[cfg(desktop)]
impl Watcher {
    /// New local content, if any.
    fn check(&mut self) -> Option<Clip> {
        let count = change_count();
        if count.is_some() && count == self.count {
            return None;
        }
        self.count = count;
        // First: copied files usually come with their names as text.
        if let Ok(files) = self.clipboard.get().file_list() {
            if !files.is_empty() {
                return self.tracker.is_new(&files).then_some(Clip::Files(files));
            }
        }
        if let Ok(text) = self.clipboard.get_text() {
            if !text.is_empty() {
                let new = text.len() <= MAX_TEXT && self.tracker.is_new(&text);
                return new.then_some(Clip::Text(text));
            }
        }
        if count.is_none() && Instant::now() < self.image_due {
            return None;
        }
        self.image_due = Instant::now() + POLL_IMAGE;
        let image = self.clipboard.get_image().ok()?;
        if image.width * image.height > MAX_PIXELS || !self.tracker.is_new(&image.bytes) {
            return None;
        }
        encode(&image).map(Clip::Image)
    }

    fn set(&mut self, clip: Clip) {
        let done = match clip {
            Clip::Text(text) => self.clipboard.set_text(text).is_ok(),
            Clip::Files(files) => self.clipboard.set().file_list(&files).is_ok(),
            Clip::Image(image) => {
                decode(&image).is_some_and(|image| self.clipboard.set_image(image).is_ok())
            }
        };
        if done {
            // The OS may convert what it stores: remember how it reads back.
            self.image_due = Instant::now();
            let _ = self.check();
        }
    }
}

impl ClipboardSync {
    /// Starts watching. What is already on the clipboard is not sent: it may
    /// predate the session and have nothing to do with it.
    #[cfg(mobile)]
    pub fn start() -> Result<Self, String> {
        Err("no clipboard to watch on this device".into())
    }

    /// Starts watching. What is already on the clipboard is not sent: it may
    /// predate the session and have nothing to do with it.
    #[cfg(desktop)]
    pub fn start() -> Result<Self, String> {
        let (incoming, inbox) = sync_mpsc::channel::<Clip>();
        let (tx, changes) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("remote-clipboard".into())
            .spawn(move || {
                let Ok(clipboard) = arboard::Clipboard::new() else {
                    return;
                };
                let mut watcher = Watcher {
                    clipboard,
                    tracker: Tracker::default(),
                    count: None,
                    image_due: Instant::now(),
                };
                let _ = watcher.check();
                let poll = match watcher.count {
                    Some(_) => POLL,
                    None => POLL_CONTENT,
                };
                loop {
                    match inbox.recv_timeout(poll) {
                        Ok(clip) => watcher.set(clip),
                        Err(sync_mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(clip) = watcher.check() {
                                if tx.send(clip).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(sync_mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            incoming: ClipboardInbox(incoming),
            changes,
        })
    }

    pub fn inbox(&self) -> ClipboardInbox {
        self.incoming.clone()
    }

    /// The next local change. Pending forever when sync is off.
    pub async fn changed(sync: &mut Option<Self>) -> Option<Clip> {
        let received = match sync {
            Some(sync) => sync.changes.recv().await,
            None => std::future::pending().await,
        };
        if received.is_none() {
            // No clipboard on this machine: stop asking.
            *sync = None;
        }
        received
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_different_content_is_new() {
        let mut tracker = Tracker::default();
        assert!(tracker.is_new("from peer"));
        assert!(!tracker.is_new("from peer"));
        assert!(tracker.is_new("local copy"));
        assert!(tracker.is_new("from peer"));
    }

    #[test]
    fn images_survive_the_trip_and_bad_ones_are_dropped() {
        let pixels: Vec<u8> = (0..5 * 3 * 4).collect();
        let image = arboard::ImageData {
            width: 5,
            height: 3,
            bytes: pixels.clone().into(),
        };
        let sent = encode(&image).unwrap();
        let back = decode(&sent).unwrap();
        assert_eq!((back.width, back.height), (5, 3));
        assert_eq!(back.bytes.as_ref(), pixels);
        assert!(decode(&Image { png: vec![1; 50] }).is_none());
        let half = sent.png[..sent.png.len() / 2].to_vec();
        assert!(decode(&Image { png: half }).is_none());
    }
}
