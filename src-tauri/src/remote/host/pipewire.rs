//! Screen pictures from PipeWire, through a libpipewire that is looked up
//! when the first picture is wanted. Nothing is linked, so a computer without
//! it only loses Wayland capture.
//!
//! Structs are read at the offsets of libpipewire 0.3 / libspa 0.2; the
//! numbers were taken from its headers.

use super::software::{Grabber, Picture};
use super::spa::{self, Negotiated};
use crate::remote::protocol::Cursor;
use parking_lot::{Condvar, Mutex};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

type Pw = *mut c_void;

/// `pw_stream_events`, version 2.
#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const u8)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

const STREAM_EVENTS_VERSION: u32 = 2;
const DIRECTION_INPUT: c_int = 0;
const FLAG_AUTOCONNECT: c_int = 1;
const FLAG_MAP_BUFFERS: c_int = 1 << 2;
const DATA_DMA_BUF: u32 = 3;

struct Api {
    init: unsafe extern "C" fn(*mut c_int, *mut c_void),
    loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> Pw,
    loop_get: unsafe extern "C" fn(Pw) -> Pw,
    loop_start: unsafe extern "C" fn(Pw) -> c_int,
    loop_stop: unsafe extern "C" fn(Pw),
    loop_lock: unsafe extern "C" fn(Pw),
    loop_unlock: unsafe extern "C" fn(Pw),
    loop_destroy: unsafe extern "C" fn(Pw),
    context_new: unsafe extern "C" fn(Pw, Pw, usize) -> Pw,
    context_destroy: unsafe extern "C" fn(Pw),
    connect_fd: unsafe extern "C" fn(Pw, c_int, Pw, usize) -> Pw,
    core_disconnect: unsafe extern "C" fn(Pw) -> c_int,
    properties_new: unsafe extern "C" fn(*const c_char, ...) -> Pw,
    stream_new: unsafe extern "C" fn(Pw, *const c_char, Pw) -> Pw,
    stream_listen: unsafe extern "C" fn(Pw, *mut c_void, *const StreamEvents, *mut c_void),
    stream_connect: unsafe extern "C" fn(Pw, c_int, u32, c_int, *const *const c_void, u32) -> c_int,
    stream_params: unsafe extern "C" fn(Pw, *const *const c_void, u32) -> c_int,
    stream_dequeue: unsafe extern "C" fn(Pw) -> *mut c_void,
    stream_queue: unsafe extern "C" fn(Pw, *mut c_void) -> c_int,
    stream_destroy: unsafe extern "C" fn(Pw),
}

/// The library stays loaded for the life of the process.
fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

fn load() -> Result<Api, String> {
    // SAFETY: a plain library lookup by name; the result is checked.
    let handle = unsafe {
        libc::dlopen(
            c"libpipewire-0.3.so.0".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
    };
    if handle.is_null() {
        return Err("wayland_no_pipewire".into());
    }
    macro_rules! symbol {
        ($name:literal) => {{
            // SAFETY: `handle` is open; the type it is turned into is the
            // function's signature in the PipeWire headers, spelled out in
            // `Api`.
            let found = unsafe { libc::dlsym(handle, concat!($name, "\0").as_ptr().cast()) };
            if found.is_null() {
                return Err("wayland_no_pipewire".into());
            }
            unsafe { std::mem::transmute_copy(&found) }
        }};
    }
    let api = Api {
        init: symbol!("pw_init"),
        loop_new: symbol!("pw_thread_loop_new"),
        loop_get: symbol!("pw_thread_loop_get_loop"),
        loop_start: symbol!("pw_thread_loop_start"),
        loop_stop: symbol!("pw_thread_loop_stop"),
        loop_lock: symbol!("pw_thread_loop_lock"),
        loop_unlock: symbol!("pw_thread_loop_unlock"),
        loop_destroy: symbol!("pw_thread_loop_destroy"),
        context_new: symbol!("pw_context_new"),
        context_destroy: symbol!("pw_context_destroy"),
        connect_fd: symbol!("pw_context_connect_fd"),
        core_disconnect: symbol!("pw_core_disconnect"),
        properties_new: symbol!("pw_properties_new"),
        stream_new: symbol!("pw_stream_new"),
        stream_listen: symbol!("pw_stream_add_listener"),
        stream_connect: symbol!("pw_stream_connect"),
        stream_params: symbol!("pw_stream_update_params"),
        stream_dequeue: symbol!("pw_stream_dequeue_buffer"),
        stream_queue: symbol!("pw_stream_queue_buffer"),
        stream_destroy: symbol!("pw_stream_destroy"),
    };
    // SAFETY: documented to be called once before anything else.
    unsafe { (api.init)(null_mut(), null_mut()) };
    Ok(api)
}

/// What the loop's thread hands to the one asking for pictures.
#[derive(Default)]
struct Frames {
    state: Mutex<FrameState>,
    wake: Condvar,
}

#[derive(Default)]
struct FrameState {
    frame: Picture,
    fresh: bool,
    error: Option<String>,
    /// The size the compositor settled on, before any picture.
    size: Option<(u32, u32)>,
}

impl Frames {
    fn fail(&self, error: &str) {
        let mut state = self.state.lock();
        state.error.get_or_insert_with(|| error.to_string());
        self.wake.notify_all();
    }
}

/// Lives on the loop's thread from the stream's start to its destruction.
struct Callbacks {
    api: &'static Api,
    stream: AtomicPtr<c_void>,
    frames: Arc<Frames>,
    cursor: Arc<Mutex<Option<Cursor>>>,
    negotiated: Option<Negotiated>,
    scratch: Picture,
    pointer: Option<u32>,
}

unsafe extern "C" fn state_changed(
    data: *mut c_void,
    old: c_int,
    new: c_int,
    error: *const c_char,
) {
    // SAFETY: `data` is the `Callbacks` this stream was made with.
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if new < 0 {
        let reason = if error.is_null() {
            String::new()
        } else {
            // SAFETY: PipeWire passes a C string that lasts for the call.
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        eprintln!("[remote] PipeWire stream failed: {reason}");
        callbacks.frames.fail("wayland_closed");
    } else if new == 0 && old > 0 {
        // The node is gone: the user ended the share, or the session did.
        callbacks.frames.fail("wayland_closed");
    }
}

unsafe extern "C" fn param_changed(data: *mut c_void, id: u32, param: *const u8) {
    if id != spa::PARAM_FORMAT {
        return;
    }
    // SAFETY: as above, and only this thread uses the struct.
    let callbacks = unsafe { &mut *data.cast::<Callbacks>() };
    if param.is_null() {
        callbacks.negotiated = None;
        return;
    }
    // SAFETY: a pod starts with its body's size, which follows the 8 bytes.
    let bytes = unsafe {
        let size = param.cast::<u32>().read() as usize;
        std::slice::from_raw_parts(param, size.saturating_add(8).min(1 << 16))
    };
    let Some(format) = spa::parse_format(bytes) else {
        eprintln!("[remote] unreadable PipeWire format: {bytes:02x?}");
        callbacks.frames.fail("wayland_format");
        return;
    };
    callbacks.negotiated = Some(format);
    callbacks.frames.state.lock().size = Some((format.width, format.height));
    // Say what memory and extra data we can take, or the default is used.
    let requests = [
        spa::aligned(&spa::buffers_request()),
        spa::aligned(&spa::cursor_request()),
        spa::aligned(&spa::crop_request()),
        spa::aligned(&spa::header_request()),
    ];
    let pointers: Vec<*const c_void> = requests.iter().map(|r| r.as_ptr().cast()).collect();
    // SAFETY: the stream is the one that called us; the pods outlive the call.
    unsafe {
        (callbacks.api.stream_params)(
            callbacks.stream.load(Ordering::Acquire),
            pointers.as_ptr(),
            pointers.len() as u32,
        );
    }
}

unsafe extern "C" fn process(data: *mut c_void) {
    // SAFETY: as above.
    let callbacks = unsafe { &mut *data.cast::<Callbacks>() };
    let stream = callbacks.stream.load(Ordering::Acquire);
    let mut latest: *mut c_void = null_mut();
    loop {
        // SAFETY: the stream is live while its loop calls us.
        let buffer = unsafe { (callbacks.api.stream_dequeue)(stream) };
        if buffer.is_null() {
            break;
        }
        if !latest.is_null() {
            // Only the newest is of use; give the older one back.
            // SAFETY: a buffer taken from this stream, not queued yet.
            unsafe { (callbacks.api.stream_queue)(stream, latest) };
        }
        latest = buffer;
    }
    if latest.is_null() {
        return;
    }
    // SAFETY: valid until it is queued again just below.
    unsafe { callbacks.take(latest) };
    // SAFETY: as above.
    unsafe { (callbacks.api.stream_queue)(stream, latest) };
}

/// The metadata of one kind that a buffer carries.
///
/// # Safety
/// `buffer` must be a live `spa_buffer`.
unsafe fn meta<'a>(buffer: *const u8, kind: u32) -> Option<&'a [u8]> {
    // SAFETY: offsets of spa_buffer: n_metas at 0, metas at 8.
    unsafe {
        let count = buffer.cast::<u32>().read() as usize;
        let metas = buffer.add(8).cast::<*const u8>().read();
        if metas.is_null() {
            return None;
        }
        (0..count).find_map(|i| {
            // spa_meta is 16 bytes: type, size, data.
            let entry = metas.add(i * 16);
            let found = entry.cast::<u32>().read();
            let size = entry.add(4).cast::<u32>().read();
            let data = entry.add(8).cast::<*const u8>().read();
            (found == kind && !data.is_null())
                .then(|| std::slice::from_raw_parts(data, size as usize))
        })
    }
}

/// What the first data block of a buffer says about itself.
struct Block {
    kind: u32,
    memory: *const u8,
    size: usize,
    offset: usize,
    used: usize,
    stride: i32,
    flags: i32,
}

/// # Safety
/// `buffer` must be a live `spa_buffer`.
unsafe fn first_block(buffer: *const u8) -> Option<Block> {
    // SAFETY: spa_buffer: n_datas at 4, datas at 16; spa_data is 40 bytes with
    // type at 0, maxsize at 20, data at 24 and chunk at 32; spa_chunk has
    // offset, size, stride and flags.
    unsafe {
        if buffer.add(4).cast::<u32>().read() == 0 {
            return None;
        }
        let data = buffer.add(16).cast::<*const u8>().read();
        if data.is_null() {
            return None;
        }
        let chunk = data.add(32).cast::<*const u8>().read();
        if chunk.is_null() {
            return None;
        }
        Some(Block {
            kind: data.cast::<u32>().read(),
            memory: data.add(24).cast::<*const u8>().read(),
            size: data.add(20).cast::<u32>().read() as usize,
            offset: chunk.cast::<u32>().read() as usize,
            used: chunk.add(4).cast::<u32>().read() as usize,
            stride: chunk.add(8).cast::<i32>().read(),
            flags: chunk.add(12).cast::<i32>().read(),
        })
    }
}

impl Callbacks {
    /// # Safety
    /// `pw_buffer` must be one dequeued from this stream and not yet queued.
    unsafe fn take(&mut self, pw_buffer: *mut c_void) {
        // SAFETY: a pw_buffer starts with its spa_buffer pointer, which lives
        // as long as it does.
        let buffer = unsafe { pw_buffer.cast::<*const u8>().read() };
        if buffer.is_null() {
            return;
        }
        // SAFETY: as above.
        if let Some(bytes) = unsafe { meta(buffer, spa::META_CURSOR) } {
            self.note_pointer(bytes);
        }
        let Some(format) = self.negotiated else {
            return;
        };
        // SAFETY: as above.
        if let Some(header) = unsafe { meta(buffer, spa::META_HEADER) } {
            let flags = header
                .get(..4)
                .map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
            if flags & spa::HEADER_CORRUPTED != 0 {
                return;
            }
        }
        // SAFETY: as above.
        let Some(block) = (unsafe { first_block(buffer) }) else {
            return;
        };
        if block.kind == DATA_DMA_BUF {
            self.frames.fail("wayland_dmabuf");
            return;
        }
        // Without pixels it is a pointer or a damage-free update.
        let empty = block.used == 0 || block.flags & (spa::CHUNK_CORRUPTED | spa::CHUNK_EMPTY) != 0;
        let end = block.size.min(block.offset.saturating_add(block.used));
        if block.memory.is_null() || empty || block.offset >= end {
            return;
        }
        // SAFETY: the mapping is `size` bytes long, as the buffer says.
        let bytes = unsafe {
            std::slice::from_raw_parts(block.memory.add(block.offset), end - block.offset)
        };
        let (width, height) = (format.width as usize, format.height as usize);
        // SAFETY: as above.
        let region = unsafe { meta(buffer, spa::META_CROP) }
            .and_then(|crop| spa::parse_crop(crop, (width, height)))
            .unwrap_or(spa::Region {
                x: 0,
                y: 0,
                width,
                height,
            });
        let stride = usize::try_from(block.stride)
            .ok()
            .filter(|s| *s > 0)
            .unwrap_or(width * 4);
        if !spa::copy_frame(bytes, stride, format.format, region, &mut self.scratch) {
            return;
        }
        // SAFETY: as above.
        if let Some(turn) = unsafe { meta(buffer, spa::META_TRANSFORM) } {
            if let Some(b) = turn.get(..4) {
                let value = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
                spa::undo_transform(&mut self.scratch, value);
            }
        }
        let mut state = self.frames.state.lock();
        let same = state.frame.width == self.scratch.width
            && state.frame.height == self.scratch.height
            && state.frame.pixels == self.scratch.pixels;
        if !same {
            std::mem::swap(&mut state.frame, &mut self.scratch);
            state.fresh = true;
            self.frames.wake.notify_one();
        }
    }

    fn note_pointer(&mut self, bytes: &[u8]) {
        let Some(pointer) = spa::parse_pointer(bytes) else {
            return;
        };
        // An id of 0 is no pointer, and one with no bitmap is a move only.
        if pointer.id == 0 || pointer.bitmap.is_none() || self.pointer == Some(pointer.id) {
            return;
        }
        if let Some(image) = spa::pointer_image(bytes, &pointer) {
            self.pointer = Some(pointer.id);
            *self.cursor.lock() = Some(image);
        }
    }
}

/// One stream of a portal's share. Dropping it ends the capture.
pub struct PipewireGrabber {
    api: &'static Api,
    thread_loop: Pw,
    context: Pw,
    core: Pw,
    stream: Pw,
    frames: Arc<Frames>,
    // Kept alive until the loop is stopped; PipeWire holds pointers into them.
    hook: Box<[u64; 6]>,
    events: Box<StreamEvents>,
    callbacks: *mut Callbacks,
}

impl PipewireGrabber {
    /// `remote` is what the portal's `OpenPipeWireRemote` gave; `node` one of
    /// its streams. Pointer pictures go to `cursor`.
    pub fn open(
        remote: OwnedFd,
        node: u32,
        cursor: Arc<Mutex<Option<Cursor>>>,
    ) -> Result<Self, String> {
        let api = api()?;
        let frames = Arc::new(Frames::default());
        let callbacks = Box::into_raw(Box::new(Callbacks {
            api,
            stream: AtomicPtr::new(null_mut()),
            frames: frames.clone(),
            cursor,
            negotiated: None,
            scratch: Picture::default(),
            pointer: None,
        }));
        let mut grabber = Self {
            api,
            thread_loop: null_mut(),
            context: null_mut(),
            core: null_mut(),
            stream: null_mut(),
            frames,
            hook: Box::new([0; 6]),
            events: Box::new(StreamEvents {
                version: STREAM_EVENTS_VERSION,
                destroy: None,
                state_changed: Some(state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(process),
                drained: None,
                command: None,
                trigger_done: None,
            }),
            callbacks,
        };
        // Dropping `grabber` on any early return undoes what was made so far.
        let fd = remote.into_raw_fd();
        // SAFETY: every call gets what the one before returned, and each
        // result is checked. The stream is only touched with the loop locked.
        unsafe {
            grabber.thread_loop = (api.loop_new)(c"gwshell-capture".as_ptr(), null());
            if grabber.thread_loop.is_null() {
                libc::close(fd);
                return Err("wayland_pipewire: no loop".into());
            }
            grabber.context = (api.context_new)((api.loop_get)(grabber.thread_loop), null_mut(), 0);
            if grabber.context.is_null() {
                libc::close(fd);
                return Err("wayland_pipewire: no context".into());
            }
            if (api.loop_start)(grabber.thread_loop) < 0 {
                libc::close(fd);
                return Err("wayland_pipewire: the loop did not start".into());
            }
            (api.loop_lock)(grabber.thread_loop);
            let result = grabber.connect(fd, node);
            (api.loop_unlock)(grabber.thread_loop);
            result?;
        }
        Ok(grabber)
    }

    /// # Safety
    /// The loop must be locked and `fd` a PipeWire socket; it is taken over.
    unsafe fn connect(&mut self, fd: c_int, node: u32) -> Result<(), String> {
        let api = self.api;
        // SAFETY: see the caller; the properties are handed over to the stream.
        unsafe {
            self.core = (api.connect_fd)(self.context, fd, null_mut(), 0);
            // It owns the socket now, and closes it when it fails.
            if self.core.is_null() {
                return Err("wayland_pipewire: no connection".into());
            }
            let properties = (api.properties_new)(
                c"media.type".as_ptr(),
                c"Video".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                c"Screen".as_ptr(),
                null::<c_char>(),
            );
            self.stream = (api.stream_new)(self.core, c"gwshell".as_ptr(), properties);
            if self.stream.is_null() {
                return Err("wayland_pipewire: no stream".into());
            }
            (*self.callbacks)
                .stream
                .store(self.stream, Ordering::Release);
            (api.stream_listen)(
                self.stream,
                self.hook.as_mut_ptr().cast(),
                &*self.events,
                self.callbacks.cast(),
            );
            let offer = spa::aligned(&spa::format_offer());
            let params = [offer.as_ptr().cast::<c_void>()];
            let status = (api.stream_connect)(
                self.stream,
                DIRECTION_INPUT,
                node,
                FLAG_AUTOCONNECT | FLAG_MAP_BUFFERS,
                params.as_ptr(),
                1,
            );
            if status < 0 {
                return Err(format!("wayland_pipewire: connect failed ({status})"));
            }
        }
        Ok(())
    }

    /// The compositor's picture size, once it has said.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.frames.state.lock().size
    }
}

impl Grabber for PipewireGrabber {
    fn grab(&mut self, picture: &mut Picture, wait: Duration) -> Result<bool, String> {
        let mut state = self.frames.state.lock();
        if !state.fresh && state.error.is_none() && !wait.is_zero() {
            self.frames.wake.wait_for(&mut state, wait);
        }
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        if !state.fresh {
            return Ok(false);
        }
        state.fresh = false;
        picture.width = state.frame.width;
        picture.height = state.frame.height;
        picture.stride = state.frame.stride;
        picture.pixels.clear();
        picture.pixels.extend_from_slice(&state.frame.pixels);
        Ok(true)
    }
}

impl Drop for PipewireGrabber {
    fn drop(&mut self) {
        let api = self.api;
        // SAFETY: tears down in the reverse order of making, each only if it
        // was made. The stream and core are touched with the loop locked, and
        // the loop is stopped before the callbacks' memory is freed.
        unsafe {
            if !self.thread_loop.is_null() {
                (api.loop_lock)(self.thread_loop);
                if !self.stream.is_null() {
                    (api.stream_destroy)(self.stream);
                }
                if !self.core.is_null() {
                    (api.core_disconnect)(self.core);
                }
                (api.loop_unlock)(self.thread_loop);
                (api.loop_stop)(self.thread_loop);
            }
            if !self.context.is_null() {
                (api.context_destroy)(self.context);
            }
            if !self.thread_loop.is_null() {
                (api.loop_destroy)(self.thread_loop);
            }
            drop(Box::from_raw(self.callbacks));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// With a PipeWire daemon and a video source in it:
    /// `PW_NODE=<id> PW_EXPECT=0,0,255 cargo test --lib live_pipewire -- --ignored --nocapture`
    /// (the expected first pixel as bytes of our BGRA layout).
    #[test]
    #[ignore = "needs a running PipeWire with a video source"]
    fn live_pipewire() {
        let node: u32 = std::env::var("PW_NODE").unwrap().parse().unwrap();
        let expect: Vec<u8> = std::env::var("PW_EXPECT")
            .unwrap()
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect();
        let socket =
            std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap()).join("pipewire-0");
        // Opening and closing again must be as safe as the first time.
        for round in 0..3 {
            let fd = OwnedFd::from(UnixStream::connect(&socket).unwrap());
            let mut grabber = PipewireGrabber::open(fd, node, Arc::default()).unwrap();
            let mut picture = Picture::default();
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < until && picture.pixels.is_empty() {
                grabber
                    .grab(&mut picture, Duration::from_millis(200))
                    .unwrap();
            }
            println!(
                "round {round}: {}x{} stride {} first pixel {:?} size {:?}",
                picture.width,
                picture.height,
                picture.stride,
                &picture.pixels[..4],
                grabber.size()
            );
            assert!(picture.width > 0 && picture.stride == picture.width * 4);
            assert_eq!(&picture.pixels[..3], &expect[..]);
        }
    }
}
