//! The controller's microphone on the host. It travels as the host's sound
//! does, in the other direction: Opus in 5 ms pieces over datagrams (see
//! `sound.rs`), put in order and repaired here, then played into a virtual
//! microphone that programs on the host can pick. The host never sends its
//! own sound through it, as that device is not the default output.

use super::host::audio::Packetizer;
use super::sound::{Incoming, SAMPLES};
use iroh::endpoint::Connection;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// What the host offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Support {
    pub available: bool,
    /// What programs pick as their microphone when `available`; otherwise the
    /// product that would give the host one, for the controller to suggest.
    pub name: String,
}

/// Plays interleaved 48 kHz stereo into the virtual microphone. May block.
/// Dropping it removes whatever was made for it.
pub trait Speaker: Send {
    fn play(&mut self, samples: &[i16]);
}

// ---- Controller side ----

/// Turns what the microphone gave into datagrams.
pub struct Sender {
    packets: Packetizer,
    lossy: Lossy,
}

impl Sender {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            packets: Packetizer::new()?,
            lossy: Lossy::default(),
        })
    }

    /// `mono` is 16-bit little-endian bytes at 48 kHz; the odd one is dropped.
    pub fn push(&mut self, connection: &Connection, mono: &[u8], now: Instant) {
        let stats = connection.stats();
        let twice = self
            .lossy
            .update(now, stats.sent_packets, stats.lost_packets);
        self.packets.push(&to_stereo(mono), twice, |packet| {
            // Late sound is worthless: lost packets stay lost.
            let _ = connection.send_datagram(packet.into());
        });
    }
}

/// Both channels the same, as the pieces are stereo.
fn to_stereo(mono: &[u8]) -> Vec<i16> {
    mono.chunks_exact(2)
        .flat_map(|pair| {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            [sample, sample]
        })
        .collect()
}

/// Whether the line loses enough for each piece to be sent twice, as the host
/// does for its sound. Looks at the last second and stays careful for a while.
#[derive(Default)]
struct Lossy {
    checked: Option<Instant>,
    sent: u64,
    lost: u64,
    last: Option<Instant>,
}

impl Lossy {
    const EVERY: Duration = Duration::from_secs(1);
    const FOR: Duration = Duration::from_secs(15);
    /// In thousandths.
    const SHARE: u64 = 5;

    fn update(&mut self, now: Instant, sent: u64, lost: u64) -> bool {
        if self.checked.map_or(true, |at| now - at >= Self::EVERY) {
            let sent_now = sent.saturating_sub(self.sent);
            let lost_now = lost.saturating_sub(self.lost);
            // Too few say nothing.
            if sent_now >= 50 && lost_now * 1000 / sent_now >= Self::SHARE {
                self.last = Some(now);
            }
            (self.checked, self.sent, self.lost) = (Some(now), sent, lost);
        }
        self.last.is_some_and(|at| now - at < Self::FOR)
    }
}

// ---- Host side ----

/// Pieces waiting for the device; more than this is sound that is too late.
const WAITING: usize = 8;
/// What is played of those waiting: 20 ms, as the controller sends 11 at once.
const KEPT: usize = 4;

/// Plays what arrives into a `Speaker` until dropped.
pub struct HostMic {
    task: tokio::task::JoinHandle<()>,
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HostMic {
    pub fn start(connection: Connection, speaker: Box<dyn Speaker>) -> Result<Self, String> {
        let (pieces, queue) = mpsc::sync_channel::<[i16; SAMPLES]>(WAITING);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("remote-mic".into())
            .spawn(move || play_all(speaker, &queue, &flag))
            .map_err(|e| e.to_string())?;
        let task = tokio::spawn(receive(connection, pieces));
        Ok(Self {
            task,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for HostMic {
    fn drop(&mut self) {
        self.task.abort();
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs on a thread of its own, as the device may block.
fn play_all(
    mut speaker: Box<dyn Speaker>,
    queue: &mpsc::Receiver<[i16; SAMPLES]>,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        let Ok(piece) = queue.recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        // They come a few at a time. What piled up beyond that while the
        // device was busy is old by now.
        let mut pieces: Vec<_> = std::iter::once(piece).chain(queue.try_iter()).collect();
        let old = pieces.len().saturating_sub(KEPT);
        for piece in pieces.drain(old..) {
            speaker.play(&piece);
        }
    }
}

/// Orders and repairs the datagrams; what the device cannot take is dropped.
async fn receive(connection: Connection, pieces: mpsc::SyncSender<[i16; SAMPLES]>) {
    let Ok(mut incoming) = Incoming::new() else {
        return;
    };
    loop {
        let lone = Instant::now() + Duration::from_millis(20);
        let until = incoming.deadline().map_or(lone, |at| at.min(lone));
        let received = tokio::time::timeout_at(until.into(), connection.read_datagram());
        let packet = match received.await {
            Ok(Ok(packet)) => Some(packet),
            Ok(Err(_)) => return,
            Err(_) => None,
        };
        let mut out = |_: u32, samples: &[i16; SAMPLES]| {
            let _ = pieces.try_send(*samples);
        };
        let now = Instant::now();
        if let Some((sequence, piece)) = packet.as_deref().and_then(|p| p.split_first_chunk::<4>())
        {
            incoming.take(now, u32::from_be_bytes(*sequence), piece, &mut out);
        }
        if incoming.deadline().is_some_and(|at| at <= now) {
            incoming.give_up(now, &mut out);
        }
    }
}

// ---- Virtual audio cables ----

/// A virtual audio cable that somebody installed: what is played into one
/// end comes out of the other as a microphone. The names are those in the
/// products' public documentation. Add products here.
#[allow(dead_code)] // each platform uses its own list
pub struct Cable {
    pub product: &'static str,
    /// Part of the output device's name, in lower case.
    pub output: &'static str,
    /// The device's name has "Input" where programs pick "Output".
    pub swap: bool,
}

#[allow(dead_code)]
pub const WINDOWS_CABLES: &[Cable] = &[
    Cable {
        product: "VB-CABLE",
        output: "cable input (vb-audio virtual cable)",
        swap: true,
    },
    Cable {
        product: "VB-CABLE",
        output: "cable input",
        swap: true,
    },
    Cable {
        product: "VB-CABLE A+B",
        output: "cable-a input",
        swap: true,
    },
    Cable {
        product: "VB-CABLE A+B",
        output: "cable-b input",
        swap: true,
    },
    Cable {
        product: "VB-Audio Hi-Fi Cable",
        output: "hi-fi cable input",
        swap: true,
    },
    Cable {
        product: "Virtual Audio Cable",
        output: "(virtual audio cable)",
        swap: false,
    },
];

#[allow(dead_code)]
pub const MACOS_CABLES: &[Cable] = &[
    Cable {
        product: "BlackHole",
        output: "blackhole 2ch",
        swap: false,
    },
    Cable {
        product: "BlackHole",
        output: "blackhole",
        swap: false,
    },
    Cable {
        product: "Soundflower",
        output: "soundflower (2ch)",
        swap: false,
    },
];

/// The product to suggest where none is installed.
#[allow(dead_code)]
pub fn suggestion(cables: &[Cable]) -> &'static str {
    cables.first().map_or("", |cable| cable.product)
}

/// The first cable, in the order of the list, that one of the output devices
/// is an end of: the index of the device and what programs pick.
#[allow(dead_code)]
pub fn find_cable(cables: &[Cable], devices: &[String]) -> Option<(usize, String)> {
    cables.iter().find_map(|cable| {
        let at = devices
            .iter()
            .position(|name| name.to_lowercase().contains(cable.output))?;
        let name = &devices[at];
        let pick = if cable.swap {
            name.replacen("Input", "Output", 1)
        } else {
            name.clone()
        };
        Some((at, pick))
    })
}

// ---- PulseAudio and PipeWire ----

/// The names PulseAudio gives to what this computer uses by default.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // only Linux asks
pub struct Defaults {
    pub sink: Option<String>,
    pub source: Option<String>,
}

/// From the text of `pactl info`.
#[allow(dead_code)]
pub fn parse_defaults(info: &str) -> Defaults {
    let value = |key: &str| {
        info.lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|name| !name.is_empty() && *name != "@DEFAULT_SINK@")
            .map(String::from)
    };
    Defaults {
        sink: value("Default Sink:"),
        source: value("Default Source:"),
    }
}

/// The numbers of the loaded modules (from `pactl list short modules`) that
/// have `needle` in their arguments, so that leftovers of a crashed run go.
#[allow(dead_code)]
pub fn parse_modules(listing: &str, needle: &str) -> Vec<u32> {
    listing
        .lines()
        .filter(|line| line.contains(needle))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::sound::Encoder;
    use std::sync::Arc;

    #[test]
    fn mono_becomes_stereo_and_a_stray_byte_is_ignored() {
        let bytes = [1, 0, 2, 0, 0xff, 0xff, 7];
        assert_eq!(to_stereo(&bytes), [1, 1, 2, 2, -1, -1]);
    }

    #[test]
    fn sent_pieces_are_numbered_and_arrive_in_order_despite_loss() {
        let mut packets = Packetizer::new().unwrap();
        let mut sent = Vec::new();
        // 20 pieces of 5 ms, loud.
        let loud: Vec<i16> = (0..SAMPLES * 20).map(|i| (i % 200) as i16 * 40).collect();
        packets.push(&loud, true, |p| sent.push(p));
        let mut incoming = Incoming::new().unwrap();
        let mut order = Vec::new();
        let start = Instant::now();
        for (i, packet) in sent.iter().enumerate() {
            let sequence = u32::from_be_bytes(packet[..4].try_into().unwrap());
            // The first copy of piece 5 is lost; its copy follows later.
            if sequence == 5 && i < 12 {
                continue;
            }
            let now = start + Duration::from_millis(i as u64);
            incoming.take(now, sequence, &packet[4..], &mut |s, _| order.push(s));
        }
        let now = start + Duration::from_secs(1);
        incoming.give_up(now, &mut |s, _| order.push(s));
        assert_eq!(order, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn the_device_gets_the_newest_and_the_queue_stays_bounded() {
        struct Collect(Arc<parking_lot::Mutex<Vec<i16>>>, Arc<AtomicBool>);
        impl Speaker for Collect {
            fn play(&mut self, samples: &[i16]) {
                self.0.lock().push(samples[0]);
                // A slow device.
                while !self.1.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        let (pieces, queue) = mpsc::sync_channel::<[i16; SAMPLES]>(WAITING);
        let played = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let go = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let speaker = Box::new(Collect(played.clone(), go.clone()));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || play_all(speaker, &queue, &flag));
        // The first one blocks the device; the rest is more than fits.
        for i in 0..40i16 {
            let _ = pieces.try_send([i; SAMPLES]);
            std::thread::sleep(Duration::from_millis(2));
        }
        go.store(true, Ordering::Release);
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Release);
        thread.join().unwrap();
        let played = played.lock();
        // The first, and after the stall the newest of the queue in their order.
        assert_eq!(*played, [0, 5, 6, 7, 8]);
    }

    #[test]
    fn a_lossy_line_is_noticed_and_forgotten() {
        let start = Instant::now();
        let mut lossy = Lossy::default();
        assert!(!lossy.update(start, 0, 0));
        // 100 packets, 2 lost: 20 per thousand.
        let t1 = start + Duration::from_secs(2);
        assert!(lossy.update(t1, 100, 2));
        assert!(lossy.update(t1 + Duration::from_secs(10), 300, 2));
        assert!(!lossy.update(t1 + Duration::from_secs(20), 500, 2));
    }

    #[test]
    fn few_packets_say_nothing() {
        let start = Instant::now();
        let mut lossy = Lossy::default();
        assert!(!lossy.update(start + Duration::from_secs(2), 10, 5));
    }

    #[test]
    fn encoder_pieces_fit_a_datagram() {
        let mut encoder = Encoder::new().unwrap();
        let piece = encoder.encode(&[1000; SAMPLES]).unwrap();
        assert!(piece.len() + 4 < 1200);
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn windows_cables_are_found_by_name_and_programs_pick_the_other_end() {
        let devices = names(&[
            "Speakers (Realtek(R) Audio)",
            "CABLE Input (VB-Audio Virtual Cable)",
        ]);
        let (at, pick) = find_cable(WINDOWS_CABLES, &devices).unwrap();
        assert_eq!(at, 1);
        assert_eq!(pick, "CABLE Output (VB-Audio Virtual Cable)");
        let devices = names(&["CABLE-A Input (VB-Audio Cable A)"]);
        let (_, pick) = find_cable(WINDOWS_CABLES, &devices).unwrap();
        assert_eq!(pick, "CABLE-A Output (VB-Audio Cable A)");
        let devices = names(&["Line 1 (Virtual Audio Cable)"]);
        let (_, pick) = find_cable(WINDOWS_CABLES, &devices).unwrap();
        assert_eq!(pick, "Line 1 (Virtual Audio Cable)");
    }

    #[test]
    fn macos_cables_and_nothing_else() {
        let devices = names(&["MacBook Pro Speakers", "BlackHole 16ch", "BlackHole 2ch"]);
        let (at, pick) = find_cable(MACOS_CABLES, &devices).unwrap();
        // The stereo one is preferred to the other sizes.
        assert_eq!((at, pick.as_str()), (2, "BlackHole 2ch"));
        let devices = names(&["BlackHole 16ch"]);
        assert_eq!(find_cable(MACOS_CABLES, &devices).unwrap().0, 0);
        assert!(find_cable(MACOS_CABLES, &names(&["Speakers", "Headphones"])).is_none());
        assert!(find_cable(WINDOWS_CABLES, &names(&["Speakers"])).is_none());
        assert_eq!(suggestion(MACOS_CABLES), "BlackHole");
        assert_eq!(suggestion(WINDOWS_CABLES), "VB-CABLE");
    }

    #[test]
    fn the_sound_server_is_read() {
        let info = "Server String: /run/user/1000/pulse/native\nDefault Sample Specification: s16le 2ch 44100Hz\nDefault Sink: alsa_output.pci-0000_00_1f.3.analog-stereo\nDefault Source: alsa_input.pci-0000_00_1f.3.analog-stereo\nCookie: 1234\n";
        let defaults = parse_defaults(info);
        assert_eq!(
            defaults.sink.as_deref(),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(
            defaults.source.as_deref(),
            Some("alsa_input.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(parse_defaults("Default Sink: \n"), Defaults::default());
        assert_eq!(parse_defaults(""), Defaults::default());
        let modules = "0\tmodule-device-restore\t\n7\tmodule-null-sink\tsink_name=gwshell_mic sink_properties=x\n8\tmodule-remap-source\tmaster=gwshell_mic.monitor source_name=gwshell_microphone\n9\tmodule-other\t\n";
        assert_eq!(parse_modules(modules, "gwshell_mic"), [7, 8]);
        assert!(parse_modules("garbage gwshell_mic\n", "gwshell_mic").is_empty());
    }
}
