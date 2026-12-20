//! A virtual microphone through PulseAudio or PipeWire's PulseAudio server,
//! the way the sound capture already talks to it (`parec`): a null sink and
//! a source made from it, which programs list as "GWShell Microphone". Both
//! exist only while the controller's microphone is on. Nothing is installed
//! and the default input is left as it was.

use crate::remote::mic::{parse_defaults, parse_modules, Speaker, Support};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

const SINK: &str = "gwshell_mic_sink";
const SOURCE: &str = "gwshell_mic";
/// The output of a computer without a sound card, while the microphone is on.
const OUTPUT: &str = "gwshell_mic_output";
/// What the sound server calls its own stand-in for a missing sound card.
const NO_CARD: &str = "auto_null";
/// What is in the names of everything made here, to find leftovers by.
const MARK: &str = "gwshell_mic";
const NAME: &str = "GWShell Microphone";
/// The sound server may be slow to answer, but never for long.
const WAIT: Duration = Duration::from_secs(5);

/// Run a tool of the sound server and return what it printed.
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut out = child.stdout.take().ok_or("no output")?;
    let mut err = child.stderr.take().ok_or("no output")?;
    let reader = std::thread::spawn(move || {
        let (mut text, mut error) = (String::new(), String::new());
        let _ = out.read_to_string(&mut text);
        let _ = err.read_to_string(&mut error);
        (text, error)
    });
    let until = Instant::now() + WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("{program} did not answer"));
            }
        }
    };
    let (text, error) = reader.join().map_err(|_| "no output".to_string())?;
    if status.success() {
        Ok(text)
    } else {
        Err(format!("{program}: {}", error.trim()))
    }
}

pub fn support() -> Support {
    let available = run("pactl", &["info"]).is_ok() && run("pacat", &["--version"]).is_ok();
    Support {
        available,
        name: if available { NAME } else { "PulseAudio" }.into(),
    }
}

/// Everything made here is unloaded as soon as its input closes: when we say
/// so, or when this app is gone, even if it crashed.
fn guard() -> Result<Child, String> {
    const SCRIPT: &str = "read _; for m in $(pactl list short modules | grep \"$1\" | cut -f1); do pactl unload-module \"$m\"; done";
    Command::new("sh")
        .args(["-c", SCRIPT, "sh", MARK])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Not stopped along with the app.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("microphone: {e}"))
}

fn unload_all() {
    let modules = run("pactl", &["list", "short", "modules"]).unwrap_or_default();
    // The source first, as it is made from the sink.
    for module in parse_modules(&modules, MARK).iter().rev() {
        let _ = run("pactl", &["unload-module", &module.to_string()]);
    }
}

pub struct VirtualMic {
    player: Child,
    input: Option<ChildStdin>,
    guard: Child,
}

impl VirtualMic {
    pub fn start() -> Result<Self, String> {
        let before = parse_defaults(&run("pactl", &["info"])?);
        // What an earlier run left behind, if it could not clean up.
        unload_all();
        let guard = guard()?;
        let mut mic = Self::make(&before, guard)?;
        mic.input = mic.player.stdin.take();
        if let Some(input) = &mic.input {
            // PulseAudio may take two seconds to start the new sink. What fills
            // the pipe meanwhile would stay ahead of all later sound: 64 KB are
            // a third of a second, one page is 20 ms.
            // SAFETY: a plain call on a pipe that is open.
            unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        }
        Ok(mic)
    }

    fn make(before: &crate::remote::mic::Defaults, mut guard: Child) -> Result<Self, String> {
        // The server's stand-in goes away as soon as there is any other output,
        // and then all sound would play into the microphone.
        let no_card = before.sink.as_deref() == Some(NO_CARD);
        let made = (|| {
            if no_card {
                let sink = format!("sink_name={OUTPUT}");
                run("pactl", &["load-module", "module-null-sink", &sink])?;
            }
            run(
                "pactl",
                &[
                    "load-module",
                    "module-null-sink",
                    &format!("sink_name={SINK}"),
                    &format!("sink_properties=\"device.description='{NAME} (internal)'\""),
                ],
            )?;
            run(
                "pactl",
                &[
                    "load-module",
                    "module-remap-source",
                    &format!("source_name={SOURCE}"),
                    &format!("master={SINK}.monitor"),
                    &format!("source_properties=\"device.description='{NAME}'\""),
                ],
            )?;
            // New devices may have taken over as the defaults.
            let after = parse_defaults(&run("pactl", &["info"])?);
            let monitor = format!("{OUTPUT}.monitor");
            let (sink, source) = if no_card {
                (Some(OUTPUT), Some(monitor.as_str()))
            } else {
                (before.sink.as_deref(), before.source.as_deref())
            };
            if after.source.as_deref() != source {
                if let Some(source) = source {
                    run("pactl", &["set-default-source", source])?;
                }
            }
            if after.sink.as_deref() != sink {
                if let Some(sink) = sink {
                    run("pactl", &["set-default-sink", sink])?;
                }
            }
            Command::new("pacat")
                .args([
                    "--playback",
                    &format!("--device={SINK}"),
                    "--format=s16le",
                    "--rate=48000",
                    "--channels=2",
                    "--latency-msec=20",
                    "--client-name=GWShell",
                    "--stream-name=Microphone",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("microphone needs pacat (pulseaudio-utils): {e}"))
        })();
        match made {
            Ok(player) => Ok(Self {
                player,
                input: None,
                guard,
            }),
            Err(error) => {
                unload_all();
                let _ = guard.kill();
                let _ = guard.wait();
                Err(error)
            }
        }
    }
}

impl Speaker for VirtualMic {
    fn play(&mut self, samples: &[i16]) {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        if let Some(input) = &mut self.input {
            // A player that has gone away is noticed by the session ending.
            if input.write_all(&bytes).is_err() {
                self.input = None;
            }
        }
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        self.input = None;
        let _ = self.player.kill();
        let _ = self.player.wait();
        unload_all();
        let _ = self.guard.kill();
        let _ = self.guard.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a sound server: `cargo test live_host_microphone -- --ignored`.
    #[test]
    #[ignore]
    fn live_host_microphone() {
        assert!(support().available);
        let before = parse_defaults(&run("pactl", &["info"]).unwrap());
        let mut mic = VirtualMic::start().unwrap();
        let during = parse_defaults(&run("pactl", &["info"]).unwrap());
        if before.sink.as_deref() == Some(NO_CARD) {
            assert_eq!(during.sink.as_deref(), Some(OUTPUT));
        } else {
            assert_eq!(during, before);
        }
        let sources = run("pactl", &["list", "sources"]).unwrap();
        assert!(
            sources.contains(&format!("Description: {NAME}\n")),
            "{sources}"
        );
        // When each of them first hears something.
        let start = Instant::now();
        let listen = |device: &str| {
            let device = format!("--device={device}");
            let mut child = Command::new("timeout")
                .args(["4", "parec", &device, "--format=s16le", "--rate=48000"])
                .args(["--latency-msec=20", "--process-time-msec=5"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            std::thread::spawn(move || {
                let mut out = child.stdout.take().unwrap();
                let (mut first, mut loud) = (None, 0);
                let mut block = [0u8; 960];
                while out.read_exact(&mut block).is_ok() {
                    let is_loud =
                        |b: &&[u8]| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() > 2000;
                    let found = block.chunks_exact(2).filter(is_loud).count();
                    if found > 0 && first.is_none() {
                        first = Some(start.elapsed());
                    }
                    loud += found;
                }
                let _ = child.wait();
                (first, loud / 96)
            })
        };
        let heard = listen(SOURCE);
        let outside = listen("@DEFAULT_MONITOR@");
        // Silence until the server has started the sink, then a tone.
        let tone = Duration::from_millis(2500);
        let mut at = 0usize;
        while start.elapsed() < Duration::from_millis(3500) {
            let loud = if start.elapsed() < tone { 0.0 } else { 8000.0 };
            let wave = |i: usize| ((i as f32 * 0.0576).sin() * loud) as i16;
            let piece: Vec<i16> = (at..at + 240).flat_map(|i| [wave(i); 2]).collect();
            mic.play(&piece);
            at += 240;
            let due = start + Duration::from_micros(at as u64 * 1_000_000 / 48_000);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let ((first, loud), (_, outside)) = (heard.join().unwrap(), outside.join().unwrap());
        let late = first.unwrap().saturating_sub(tone);
        println!("{loud} ms of sound after {late:?}, {outside} ms in the output");
        assert!(loud > 600 && outside == 0 && late < Duration::from_millis(150));
        drop(mic);
        assert_eq!(
            parse_defaults(&run("pactl", &["info"]).unwrap()).sink,
            before.sink
        );
        assert!(!run("pactl", &["list", "short", "modules"])
            .unwrap()
            .contains(MARK));
        // Without a chance to clean up, the guard does it.
        let mut mic = VirtualMic::start().unwrap();
        drop(mic.guard.stdin.take());
        std::thread::sleep(Duration::from_secs(1));
        assert!(!run("pactl", &["list", "short", "modules"])
            .unwrap()
            .contains(MARK));
    }
}
