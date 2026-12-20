//! Linux host for X11 sessions: MIT-SHM capture plus software encoding.

use super::input::{DisplayArea, Injector};
use super::resolution::{self, Resizer};
use super::software::{self, Grabber, Picture};
use super::{
    AudioSink, AudioStream, EncoderConfig, Gate, InputSink, Platform, Size, VideoSink, VideoStream,
};
use crate::remote::protocol::{Control, Cursor, Display};
use parking_lot::Mutex;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::ImageFormat;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// From the first report to the look at the screen.
const SETTLE: Duration = Duration::from_millis(1);

/// Until the displays are where they belong after a change.
const REARRANGE: Duration = Duration::from_millis(100);

/// Kept open, as the pointer is asked for many times a second.
#[derive(Default)]
pub struct LinuxPlatform {
    pointer: Mutex<Option<RustConnection>>,
}

impl LinuxPlatform {
    /// Wayland hides other windows from X11 clients, so capture there would
    /// only ever show black.
    pub fn detect() -> Result<Self, String> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Err("Wayland sessions cannot be controlled yet; log in with Xorg".into());
        }
        if std::env::var_os("DISPLAY").is_none() {
            return Err("no X11 display".into());
        }
        Ok(Self::default())
    }
}

pub struct MonitorInfo {
    pub name: String,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub primary: bool,
    pub output: Option<u32>,
}

pub fn connect() -> Result<(RustConnection, u32), String> {
    let (connection, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = connection.setup().roots[screen].root;
    Ok((connection, root))
}

pub fn monitors(connection: &RustConnection, root: u32) -> Result<Vec<MonitorInfo>, String> {
    let reply = connection
        .randr_get_monitors(root, true)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    Ok(reply
        .monitors
        .into_iter()
        .enumerate()
        .map(|(index, m)| MonitorInfo {
            name: format!("Display {}", index + 1),
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            primary: m.primary,
            output: m.outputs.first().copied(),
        })
        .collect())
}

fn monitor(id: u32) -> Result<MonitorInfo, String> {
    let (connection, root) = connect()?;
    monitors(&connection, root)?
        .into_iter()
        .nth(id as usize)
        .ok_or_else(|| "that display is no longer connected".into())
}

/// A System V shared memory segment, detached on drop.
struct Segment {
    id: i32,
    address: *mut u8,
    len: usize,
}

impl Segment {
    fn new(len: usize) -> Result<Self, String> {
        // SAFETY: a fresh private segment, readable by this user only. Marking
        // it for removal right after attaching would stop the X server from
        // attaching too, so `release_id` does that later.
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            if id < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let address = libc::shmat(id, std::ptr::null(), 0);
            if address as isize == -1 {
                let error = std::io::Error::last_os_error().to_string();
                libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                return Err(error);
            }
            Ok(Self {
                id,
                address: address.cast(),
                len,
            })
        }
    }

    /// Let the kernel free the segment once everyone has detached.
    fn release_id(&self) {
        // SAFETY: `id` is a segment this process created.
        unsafe { libc::shmctl(self.id, libc::IPC_RMID, std::ptr::null_mut()) };
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: mapped for `len` bytes until drop; the server only writes
        // while a GetImage request is outstanding, and we wait for each reply.
        unsafe { std::slice::from_raw_parts(self.address, self.len) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: `address` came from shmat and is not used afterwards.
        unsafe { libc::shmdt(self.address.cast()) };
    }
}

struct X11Grabber {
    id: u32,
    connection: RustConnection,
    root: u32,
    monitor: MonitorInfo,
    segment: Segment,
    segment_xid: u32,
    /// Tells when something is drawn, if the server can.
    damage: Option<u32>,
}

impl X11Grabber {
    fn open(id: u32) -> Result<Self, String> {
        let (connection, root) = connect()?;
        // Asked for before looking, so that no change is missed.
        connection
            .randr_select_input(root, NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE)
            .map_err(|e| e.to_string())?;
        let monitor = monitors(&connection, root)?
            .into_iter()
            .nth(id as usize)
            .ok_or("that display is no longer connected")?;
        let segment = Segment::new(usize::from(monitor.width) * usize::from(monitor.height) * 4)?;
        let segment_xid = connection.generate_id().map_err(|e| e.to_string())?;
        let attached = connection
            .shm_attach(segment_xid, segment.id as u32, false)
            .map_err(|e| e.to_string())
            .and_then(|cookie| cookie.check().map_err(|e| e.to_string()));
        segment.release_id();
        attached?;
        let damage = watch(&connection, root);
        Ok(Self {
            id,
            connection,
            root,
            monitor,
            segment,
            segment_xid,
            damage,
        })
    }

    /// Wait until something is drawn anywhere, or `wait` is over. True when
    /// the displays were arranged anew.
    fn rest(&self, wait: Duration) -> Result<bool, String> {
        let until = Instant::now() + wait;
        let mut drawn = false;
        loop {
            while let Some(event) = self
                .connection
                .poll_for_event()
                .map_err(|e| e.to_string())?
            {
                match event {
                    Event::DamageNotify(_) => drawn = true,
                    Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => return Ok(true),
                    _ => {}
                }
            }
            if drawn {
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let Some(_) = self.damage else {
                std::thread::sleep(left);
                return Ok(false);
            };
            let mut socket = libc::pollfd {
                fd: self.connection.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Rounded up, or the last bit would be spent asking.
            let millis = left.as_millis() as i32 + 1;
            // SAFETY: one entry, as stated, that outlives the call.
            unsafe { libc::poll(&mut socket, 1, millis) };
        }
        if !wait.is_zero() {
            // Programs draw in several steps; half a picture helps nobody.
            std::thread::sleep(SETTLE);
        }
        Ok(false)
    }
}

/// Ask to be told about everything that is drawn.
fn watch(connection: &RustConnection, root: u32) -> Option<u32> {
    connection.damage_query_version(1, 1).ok()?.reply().ok()?;
    let damage = connection.generate_id().ok()?;
    let created = connection.damage_create(damage, root, ReportLevel::NON_EMPTY);
    created.ok()?.check().ok()?;
    Some(damage)
}

impl Grabber for X11Grabber {
    fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
        if self.rest(wait)? {
            // Looking at where it was would fail, or show another display.
            std::thread::sleep(REARRANGE);
            *self = Self::open(self.id)?;
        }
        if let Some(damage) = self.damage {
            // From here on it reports again. Before looking, so that nothing
            // drawn meanwhile is missed.
            self.connection
                .damage_subtract(damage, x11rb::NONE, x11rb::NONE)
                .map_err(|e| e.to_string())?;
        }
        // Looked at even without a report: not every driver tells everything.
        let m = &self.monitor;
        let reply = self
            .connection
            .shm_get_image(
                self.root,
                m.x,
                m.y,
                m.width,
                m.height,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.segment_xid,
                0,
            )
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if !matches!(reply.depth, 24 | 32) {
            return Err(format!("unsupported colour depth {}", reply.depth));
        }
        let pixels = self.segment.bytes();
        if picture.pixels == pixels {
            return Ok(false);
        }
        picture.width = m.width.into();
        picture.height = m.height.into();
        picture.stride = picture.width * 4;
        picture.pixels.clear();
        picture.pixels.extend_from_slice(pixels);
        Ok(true)
    }
}

/// `parec` ships with PulseAudio's tools and also works with PipeWire.
struct Parec {
    child: std::process::Child,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Parec {
    fn start(mut sink: AudioSink) -> Result<Self, String> {
        let mut child = std::process::Command::new("parec")
            .args([
                "--device=@DEFAULT_MONITOR@",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("sound needs parec (pulseaudio-utils): {e}"))?;
        let mut output = child.stdout.take().ok_or("parec has no output")?;
        let thread = std::thread::spawn(move || {
            let mut bytes = [0u8; 960];
            while output.read_exact(&mut bytes).is_ok() {
                let mut samples = [0i16; 480];
                for (sample, pair) in samples.iter_mut().zip(bytes.chunks_exact(2)) {
                    *sample = i16::from_le_bytes([pair[0], pair[1]]);
                }
                sink(&samples);
            }
        });
        Ok(Self {
            child,
            thread: Some(thread),
        })
    }
}

impl Drop for Parec {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// X11 themes use both their own names and the CSS ones.
fn css_name(name: &str) -> &str {
    match name {
        "xterm" | "ibeam" | "text" => "text",
        "hand1" | "hand2" | "pointer" | "pointing_hand" => "pointer",
        "watch" | "wait" => "wait",
        "left_ptr_watch" | "progress" => "progress",
        "crosshair" | "cross" | "tcross" => "crosshair",
        "fleur" | "move" | "all-scroll" => "move",
        "sb_h_double_arrow" | "ew-resize" | "col-resize" | "left_side" | "right_side" => {
            "ew-resize"
        }
        "sb_v_double_arrow" | "ns-resize" | "row-resize" | "top_side" | "bottom_side" => {
            "ns-resize"
        }
        "nwse-resize" | "top_left_corner" | "bottom_right_corner" => "nwse-resize",
        "nesw-resize" | "top_right_corner" | "bottom_left_corner" => "nesw-resize",
        "grab" | "openhand" => "grab",
        "grabbing" | "closedhand" => "grabbing",
        "not-allowed" | "crossed_circle" => "not-allowed",
        _ => "default",
    }
}

impl Platform for LinuxPlatform {
    fn cursor(&self) -> Option<Cursor> {
        let mut slot = self.pointer.lock();
        if slot.is_none() {
            let (connection, _) = connect().ok()?;
            connection.xfixes_query_version(5, 0).ok()?.reply().ok()?;
            *slot = Some(connection);
        }
        let reply = slot
            .as_ref()?
            .xfixes_get_cursor_image_and_name()
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        let Some(reply) = reply else {
            *slot = None;
            return None;
        };
        let name = String::from_utf8_lossy(&reply.name);
        Some(Cursor::Name(css_name(&name).into()))
    }

    fn locked(&self) -> Option<bool> {
        let session = std::env::var("XDG_SESSION_ID").ok()?;
        let output = std::process::Command::new("loginctl")
            .args(["show-session", &session, "--property=LockedHint", "--value"])
            .output()
            .ok()?;
        match String::from_utf8_lossy(&output.stdout).trim() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }

    fn lock(&self) -> Result<(), String> {
        let status = std::process::Command::new("loginctl")
            .arg("lock-session")
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("the session could not be locked".into())
        }
    }

    /// The ramps of the displays go black, which captures do not see.
    fn privacy_screen(&self) -> Result<Box<dyn Send>, String> {
        Ok(Box::new(super::gamma::open()?))
    }

    fn sizes(&self, display: u32) -> Vec<Size> {
        resolution::sizes(display)
    }

    fn resizer(&self, display: u32) -> Result<Box<dyn Resizer>, String> {
        resolution::open(display)
    }

    fn displays(&self) -> Result<Vec<Display>, String> {
        let (connection, root) = connect()?;
        Ok(monitors(&connection, root)?
            .into_iter()
            .enumerate()
            .map(|(index, m)| Display {
                id: index as u32,
                name: m.name,
                width: m.width.into(),
                height: m.height.into(),
                primary: m.primary,
            })
            .collect())
    }

    fn supports_colour(&self) -> bool {
        true
    }

    fn start_video(
        &self,
        display: u32,
        config: EncoderConfig,
        gate: Gate,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStream>, String> {
        let open = move || X11Grabber::open(display);
        Ok(Box::new(software::start(open, config, gate, sink)?))
    }

    fn input(&self, display: u32) -> Result<Box<dyn InputSink>, String> {
        Ok(Box::new(Injector::new(self.area(display)?)?))
    }

    fn area(&self, display: u32) -> Result<DisplayArea, String> {
        let m = monitor(display)?;
        Ok(DisplayArea {
            x: m.x.into(),
            y: m.y.into(),
            width: m.width.into(),
            height: m.height.into(),
        })
    }

    fn start_audio(&self, sink: AudioSink) -> Result<AudioStream, String> {
        Ok(Box::new(Parec::start(sink)?))
    }

    fn mic_support(&self) -> crate::remote::mic::Support {
        super::mic_linux::support()
    }

    fn start_mic(&self) -> Result<Box<dyn crate::remote::mic::Speaker>, String> {
        Ok(Box::new(super::mic_linux::VirtualMic::start()?))
    }
}

impl InputSink for Injector {
    fn apply(&mut self, message: &Control) -> Result<(), String> {
        Injector::apply(self, message)
    }
}
