//! One controller's session on the host: streams video out, applies input.

use super::audio::Packetizer;
use super::{
    AudioStream, EncodedFrame, EncoderConfig, InputSink, Platform, VideoEvent, VideoStream,
};
use crate::remote::bulk;
use crate::remote::clipboard::{Clip, ClipboardSync};
use crate::remote::link::{send_frame, Link};
use crate::remote::protocol::{
    read_message, write_message, Codec, Control, Cursor, Display, VideoHeader, MAX_CONTROL_LEN,
};
use iroh::endpoint::Connection;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc as sync_mpsc, Arc};
use std::time::Duration;
use tokio::sync::mpsc;

/// Frames encoded but not yet handed to the network. Past this, new pictures
/// are skipped: a fresh frame later beats a stale one now.
const MAX_IN_FLIGHT: u32 = 2;
const MIN_BITRATE_KBPS: u32 = 500;
const MAX_BITRATE_KBPS: u32 = 150_000;
const ADAPT_INTERVAL: Duration = Duration::from_millis(500);

/// Back off fast when pictures were skipped, recover slowly when none were.
fn next_bitrate(current: u32, skipped: u32, ceiling: u32) -> u32 {
    let next = match skipped {
        0 => current + current / 20,
        1 | 2 => current,
        _ => current / 4 * 3,
    };
    next.clamp(MIN_BITRATE_KBPS.min(ceiling), ceiling)
}

/// Even dimensions within `max_edge`, keeping the aspect ratio.
fn fit(display: &Display, max_edge: u32) -> (u32, u32) {
    let long = display.width.max(display.height).max(1);
    let scale = if max_edge == 0 || max_edge >= long {
        1.0
    } else {
        f64::from(max_edge) / f64::from(long)
    };
    let even = |v: u32| ((f64::from(v) * scale).round() as u32 & !1).max(2);
    (even(display.width), even(display.height))
}

enum Job {
    StartVideo { display: u32, config: EncoderConfig },
    Keyframe,
    Audio(bool),
    Privacy(bool),
    Lock,
    Bitrate(u32),
    Input(Control),
}

/// Report the pointer's look whenever it changes.
fn watch_cursor(platform: &dyn Platform, changes: &mpsc::Sender<Cursor>) {
    let mut last = None;
    while !changes.is_closed() {
        let current = platform.cursor();
        if current.is_some() && current != last {
            last = current.clone();
            if current.is_some_and(|cursor| changes.blocking_send(cursor).is_err()) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Owns the OS handles on a thread of its own: capture setup and input calls
/// may block, and input must be applied in order.
fn worker(
    platform: Arc<dyn Platform>,
    jobs: sync_mpsc::Receiver<Job>,
    events: mpsc::UnboundedSender<VideoEvent>,
    replies: mpsc::UnboundedSender<Control>,
    in_flight: Arc<AtomicU32>,
    skipped: Arc<AtomicU32>,
    connection: Connection,
) {
    let mut video: Option<Box<dyn VideoStream>> = None;
    let mut input: Option<Box<dyn InputSink>> = None;
    let mut audio: Option<AudioStream> = None;
    let mut privacy: Option<Box<dyn Send>> = None;
    for job in jobs {
        match job {
            Job::StartVideo { display, config } => {
                // Release held keys and the old capture before replacing them.
                drop(input.take());
                drop(video.take());
                let (gate_count, gate_skipped) = (in_flight.clone(), skipped.clone());
                let gate = Arc::new(move || {
                    let open = gate_count.load(Ordering::Acquire) < MAX_IN_FLIGHT;
                    if !open {
                        gate_skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    open
                });
                let (events, sent) = (events.clone(), in_flight.clone());
                let sink = Arc::new(move |event| {
                    let is_frame = matches!(event, VideoEvent::Frame(_));
                    if is_frame {
                        sent.fetch_add(1, Ordering::AcqRel);
                    }
                    if events.send(event).is_err() && is_frame {
                        sent.fetch_sub(1, Ordering::AcqRel);
                    }
                });
                match platform.start_video(display, config, gate, sink) {
                    Ok(stream) => video = Some(stream),
                    Err(error) => {
                        let _ = replies.send(Control::Error { message: error });
                    }
                }
                // Viewing still works without input permission.
                match platform.input(display) {
                    Ok(sink) => input = Some(sink),
                    Err(error) => {
                        let _ = replies.send(Control::Error { message: error });
                    }
                }
            }
            Job::Privacy(on) => {
                drop(privacy.take());
                if on {
                    match platform.privacy_screen() {
                        Ok(screen) => privacy = Some(screen),
                        Err(error) => {
                            let _ = replies.send(Control::Error { message: error });
                        }
                    }
                }
                // What is, not what was asked: the controller must never
                // believe the screen is dark when it is not.
                let _ = replies.send(Control::Privacy {
                    on: privacy.is_some(),
                });
            }
            Job::Lock => {
                if let Err(error) = platform.lock() {
                    let _ = replies.send(Control::Error { message: error });
                }
            }
            Job::Audio(on) => {
                drop(audio.take());
                if on {
                    let connection = connection.clone();
                    let mut packets = Packetizer::default();
                    let sink = Box::new(move |samples: &[i16]| {
                        packets.push(samples, |packet| {
                            // Late sound is worthless: lost packets stay lost.
                            let _ = connection.send_datagram(packet.into());
                        });
                    });
                    match platform.start_audio(sink) {
                        Ok(stream) => audio = Some(stream),
                        Err(error) => {
                            let _ = replies.send(Control::Error { message: error });
                        }
                    }
                }
            }
            Job::Keyframe => {
                if let Some(video) = &mut video {
                    video.request_keyframe();
                }
            }
            Job::Bitrate(kbps) => {
                if let Some(video) = &mut video {
                    video.set_bitrate(kbps);
                }
            }
            Job::Input(message) => {
                if let Some(input) = &mut input {
                    let _ = input.apply(&message);
                }
            }
        }
    }
}

/// Serve a controller until either side ends the session.
pub async fn run(
    link: Link,
    platform: Arc<dyn Platform>,
    clipboard: Option<ClipboardSync>,
    allow_files: bool,
) -> Result<(), String> {
    let mut clipboard = clipboard;
    let Link {
        connection,
        mut control_tx,
        mut control_rx,
        ..
    } = link;
    let listing = platform.clone();
    let displays = tokio::task::spawn_blocking(move || {
        // Finding out about HEVC may take a trial run of the encoder.
        let displays = listing.displays()?;
        Ok::<_, String>((displays, listing.supports_hevc()))
    })
    .await
    .map_err(|e| e.to_string())?;
    let (displays, hevc_available) = match displays {
        Ok(found) => found,
        Err(message) => {
            let notice = Control::Error {
                message: message.clone(),
            };
            let _ = write_message(&mut control_tx, &notice).await;
            let _ = control_tx.finish();
            // Let the explanation arrive before the connection goes away.
            let _ = tokio::time::timeout(Duration::from_secs(2), connection.closed()).await;
            connection.close(0u32.into(), b"unavailable");
            return Err(message);
        }
    };
    let listing = Control::Displays {
        displays: displays.clone(),
        os: std::env::consts::OS.into(),
    };
    write_message(&mut control_tx, &listing).await?;

    let in_flight = Arc::new(AtomicU32::new(0));
    let skipped = Arc::new(AtomicU32::new(0));
    let (jobs, job_rx) = sync_mpsc::channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (reply_tx, mut replies) = mpsc::unbounded_channel();
    // Ends by itself once the session drops the receiver.
    let (cursor_tx, mut cursors) = mpsc::channel::<Cursor>(1);
    let pointer = platform.clone();
    std::thread::Builder::new()
        .name("remote-cursor".into())
        .spawn(move || watch_cursor(&*pointer, &cursor_tx))
        .map_err(|e| e.to_string())?;
    let (worker_in_flight, worker_skipped) = (in_flight.clone(), skipped.clone());
    let worker_connection = connection.clone();
    std::thread::Builder::new()
        .name("remote-host".into())
        .spawn(move || {
            worker(
                platform,
                job_rx,
                event_tx,
                reply_tx,
                worker_in_flight,
                worker_skipped,
                worker_connection,
            )
        })
        .map_err(|e| e.to_string())?;

    // Reading a message is not cancel-safe, so it gets a task of its own.
    let (message_tx, mut messages) = mpsc::channel::<Control>(256);
    let reader = tokio::spawn(async move {
        while let Ok(message) = read_message(&mut control_rx, MAX_CONTROL_LEN).await {
            if message_tx.send(message).await.is_err() {
                break;
            }
        }
    });

    let (frame_tx, mut frames) = mpsc::unbounded_channel::<(VideoHeader, Vec<u8>)>();
    let (video_connection, sent) = (connection.clone(), in_flight.clone());
    let sender = tokio::spawn(async move {
        while let Some((header, data)) = frames.recv().await {
            let result = send_frame(&video_connection, &header, &data).await;
            sent.fetch_sub(1, Ordering::AcqRel);
            if result.is_err() {
                break;
            }
        }
    });

    let inbox = clipboard.as_ref().map(ClipboardSync::inbox);
    let transfers = tokio::spawn(bulk::serve(connection.clone(), allow_files, inbox.clone()));

    let mut current: Option<EncoderConfig> = None;
    let mut ceiling = MAX_BITRATE_KBPS;
    let mut sequence = 0u32;
    let mut adapt = tokio::time::interval(ADAPT_INTERVAL);
    let result = loop {
        tokio::select! {
            message = messages.recv() => {
                let Some(message) = message else { break Ok(()) };
                match message {
                    Control::StartVideo { display, max_fps, max_bitrate_kbps, max_edge, hevc } => {
                        let Some(target) = displays.iter().find(|d| d.id == display) else {
                            let notice = Control::Error { message: "unknown display".into() };
                            if let Err(e) = write_message(&mut control_tx, &notice).await {
                                break Err(e);
                            }
                            continue;
                        };
                        let (width, height) = fit(target, max_edge);
                        ceiling = max_bitrate_kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
                        let config = EncoderConfig {
                            codec: if hevc && hevc_available { Codec::Hevc } else { Codec::H264 },
                            width,
                            height,
                            fps: max_fps.clamp(1, 240),
                            bitrate_kbps: ceiling,
                        };
                        current = Some(config);
                        let _ = jobs.send(Job::StartVideo { display, config });
                    }
                    Control::RequestKeyframe => {
                        let _ = jobs.send(Job::Keyframe);
                    }
                    Control::ClipboardFiles { files } => {
                        if let Some(inbox) = inbox.as_ref().filter(|_| allow_files) {
                            let paths = files.into_iter().map(|f| f.path.into()).collect();
                            inbox.set(Clip::Files(paths));
                        }
                    }
                    Control::Privacy { on } => {
                        let _ = jobs.send(Job::Privacy(on));
                    }
                    Control::Lock => {
                        let _ = jobs.send(Job::Lock);
                    }
                    Control::SetAudio { on } => {
                        let _ = jobs.send(Job::Audio(on));
                    }
                    Control::Ping { sent_us } => {
                        if let Err(e) = write_message(&mut control_tx, &Control::Pong { sent_us }).await {
                            break Err(e);
                        }
                    }
                    Control::ClipboardText { text } => {
                        if let Some(inbox) = &inbox {
                            inbox.set(Clip::Text(text));
                        }
                    }
                    input => {
                        let _ = jobs.send(Job::Input(input));
                    }
                }
            }
            event = events.recv() => match event {
                Some(VideoEvent::Frame(EncodedFrame { codec, data, keyframe, capture_us })) => {
                    let Some(config) = current else { continue };
                    let header = VideoHeader {
                        codec,
                        keyframe,
                        sequence,
                        capture_us,
                        width: config.width as u16,
                        height: config.height as u16,
                    };
                    sequence = sequence.wrapping_add(1);
                    if frame_tx.send((header, data)).is_err() {
                        break Err("the video stream closed".into());
                    }
                }
                Some(VideoEvent::Stopped(message)) => {
                    if let Err(e) = write_message(&mut control_tx, &Control::Error { message }).await {
                        break Err(e);
                    }
                }
                None => break Err("the capture worker stopped".into()),
            },
            Some(cursor) = cursors.recv() => {
                if let Err(e) = write_message(&mut control_tx, &Control::Cursor { cursor }).await {
                    break Err(e);
                }
            }
            Some(message) = replies.recv() => {
                if let Err(e) = write_message(&mut control_tx, &message).await {
                    break Err(e);
                }
            }
            Some(clip) = ClipboardSync::changed(&mut clipboard) => match clip {
                Clip::Text(text) => {
                    if let Err(e) = write_message(&mut control_tx, &Control::ClipboardText { text }).await {
                        break Err(e);
                    }
                }
                Clip::Files(paths) => {
                    if !allow_files {
                        continue;
                    }
                    let found = tokio::task::spawn_blocking(move || bulk::describe_files(&paths));
                    let message = match found.await.map_err(|e| e.to_string()).and_then(|f| f) {
                        Ok(files) => Control::ClipboardFiles { files },
                        Err(message) => Control::Error { message },
                    };
                    if let Err(e) = write_message(&mut control_tx, &message).await {
                        break Err(e);
                    }
                }
                Clip::Image(image) => {
                    let connection = connection.clone();
                    tokio::spawn(async move { bulk::send_image(&connection, image).await });
                }
            },
            _ = adapt.tick() => {
                let Some(config) = &mut current else { continue };
                let next = next_bitrate(config.bitrate_kbps, skipped.swap(0, Ordering::Relaxed), ceiling);
                if next != config.bitrate_kbps {
                    config.bitrate_kbps = next;
                    let _ = jobs.send(Job::Bitrate(next));
                }
            }
            _ = connection.closed() => break Ok(()),
        }
    };
    reader.abort();
    transfers.abort();
    sender.abort();
    connection.close(0u32.into(), b"session ended");
    // Dropping `jobs` ends the worker, which stops the capture and lifts any
    // key or button the controller still held.
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::link::{receive_frame, tests::connected_pair};
    use crate::remote::protocol::MouseButton;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct FakePlatform {
        applied: Arc<Mutex<Vec<Control>>>,
        bitrates: Arc<Mutex<Vec<u32>>>,
        denied: bool,
    }
    struct FakeVideo {
        sink: super::super::VideoSink,
        bitrates: Arc<Mutex<Vec<u32>>>,
    }
    struct FakeInput(Arc<Mutex<Vec<Control>>>);

    fn frame(keyframe: bool) -> VideoEvent {
        VideoEvent::Frame(EncodedFrame {
            codec: Codec::Hevc,
            data: vec![keyframe as u8; 1000],
            keyframe,
            capture_us: 5,
        })
    }

    impl VideoStream for FakeVideo {
        fn request_keyframe(&mut self) {
            (self.sink)(frame(true));
        }
        fn set_bitrate(&mut self, kbps: u32) {
            self.bitrates.lock().push(kbps);
        }
    }
    impl InputSink for FakeInput {
        fn apply(&mut self, message: &Control) -> Result<(), String> {
            self.0.lock().push(message.clone());
            Ok(())
        }
    }
    impl Platform for FakePlatform {
        fn supports_hevc(&self) -> bool {
            true
        }
        fn displays(&self) -> Result<Vec<Display>, String> {
            if self.denied {
                return Err("no permission".into());
            }
            Ok(vec![Display {
                id: 7,
                name: "Main".into(),
                width: 3840,
                height: 2160,
                primary: true,
            }])
        }
        fn start_video(
            &self,
            _display: u32,
            _config: EncoderConfig,
            gate: super::super::Gate,
            sink: super::super::VideoSink,
        ) -> Result<Box<dyn VideoStream>, String> {
            assert!(gate());
            sink(frame(true));
            sink(frame(false));
            Ok(Box::new(FakeVideo {
                sink,
                bitrates: self.bitrates.clone(),
            }))
        }
        fn input(&self, _display: u32) -> Result<Box<dyn InputSink>, String> {
            Ok(Box::new(FakeInput(self.applied.clone())))
        }
    }

    #[tokio::test]
    async fn a_session_streams_video_and_applies_input_in_order() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform::default();
        let applied = platform.applied.clone();
        let running = tokio::spawn(run(host, Arc::new(platform), None, false));

        let listing: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert!(matches!(listing, Control::Displays { displays, .. } if displays[0].id == 7));

        let inputs = [
            Control::MouseMove { x: 0.5, y: 0.5 },
            Control::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            Control::Key {
                code: "KeyV".into(),
                down: true,
            },
        ];
        let start = Control::StartVideo {
            display: 7,
            max_fps: 60,
            max_bitrate_kbps: 20_000,
            max_edge: 1920,
            hevc: true,
        };
        write_message(&mut controller.control_tx, &start)
            .await
            .unwrap();
        for input in &inputs {
            write_message(&mut controller.control_tx, input)
                .await
                .unwrap();
        }
        write_message(&mut controller.control_tx, &Control::RequestKeyframe)
            .await
            .unwrap();

        for (sequence, keyframe) in [(0, true), (1, false), (2, true)] {
            let frame = receive_frame(&controller.connection).await.unwrap();
            let header = VideoHeader::decode(&frame).unwrap();
            assert_eq!((header.sequence, header.keyframe), (sequence, keyframe));
            assert_eq!((header.width, header.height), (1920, 1080));
            assert_eq!(header.codec, Codec::Hevc);
        }
        // The keyframe job was queued after the inputs, so they have run.
        assert_eq!(*applied.lock(), inputs);

        write_message(&mut controller.control_tx, &Control::Ping { sent_us: 42 })
            .await
            .unwrap();
        let pong: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(pong, Control::Pong { sent_us: 42 });

        controller.connection.close(0u32.into(), b"bye");
        assert_eq!(running.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn a_host_that_cannot_capture_says_why() {
        let (mut controller, host, _endpoints) = connected_pair().await;
        let platform = FakePlatform {
            denied: true,
            ..Default::default()
        };
        tokio::spawn(run(host, Arc::new(platform), None, false));
        let message: Control = read_message(&mut controller.control_rx, MAX_CONTROL_LEN)
            .await
            .unwrap();
        assert_eq!(
            message,
            Control::Error {
                message: "no permission".into()
            }
        );
    }

    #[test]
    fn bitrate_backs_off_fast_and_recovers_within_the_ceiling() {
        assert_eq!(next_bitrate(20_000, 10, 20_000), 15_000);
        assert_eq!(next_bitrate(10_000, 0, 20_000), 10_500);
        assert_eq!(next_bitrate(20_000, 0, 20_000), 20_000);
        assert_eq!(next_bitrate(600, 10, 20_000), MIN_BITRATE_KBPS);
    }

    #[test]
    fn scaling_keeps_the_aspect_ratio_and_even_sizes() {
        let display = |width, height| Display {
            id: 1,
            name: String::new(),
            width,
            height,
            primary: true,
        };
        assert_eq!(fit(&display(3840, 2160), 0), (3840, 2160));
        assert_eq!(fit(&display(3840, 2160), 1920), (1920, 1080));
        assert_eq!(fit(&display(1080, 1920), 1280), (720, 1280));
        assert_eq!(fit(&display(1367, 769), 0), (1366, 768));
    }
}
