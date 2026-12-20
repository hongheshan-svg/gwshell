//! Files and clipboard images. Each transfer gets a stream of its own, so a
//! large one never holds up input or video.

use super::clipboard::{Clip, ClipboardInbox, Image};
use super::link;
use super::protocol::{read_message, write_message, ClipboardFile};
use super::{apps, terminal, tunnel};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::timeout;

const MAX_REQUEST_LEN: usize = 64 * 1024;
const MAX_REPLY_LEN: usize = 16 * 1024 * 1024;
const MAX_IMAGE_LEN: usize = 64 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;
/// How long a peer may stay silent mid-transfer.
const IDLE: Duration = Duration::from_secs(60);
pub const FILES_DISABLED: &str = "files_disabled";
pub const NAME_TAKEN: &str = "name_taken";
pub const SHELL_DISABLED: &str = "shell_disabled";

/// What the other side may ask for, besides sending clipboard images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rights {
    pub files: bool,
    /// Terminals and forwarded ports.
    pub shell: bool,
    /// Programs may be started. Not a right of its own to grant: the one
    /// controlling could click them anyway.
    pub apps: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    /// Reached through a link, which could lead in circles.
    pub link: bool,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<Entry>,
}

/// What to do when the host already has something of that name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conflict {
    Replace,
    KeepBoth,
    Skip,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Request {
    /// Followed by the PNG.
    ClipboardImage,
    /// No path means the home directory.
    List {
        path: Option<String>,
    },
    /// After `Ready` states how much is already there, the rest follows.
    Put {
        dir: String,
        name: String,
        size: u64,
        tag: String,
        conflict: Conflict,
    },
    /// Drop what an unfinished `Put` left.
    Discard {
        dir: String,
        tag: String,
    },
    /// After `Ready`, the controller sends the position to start from.
    Get {
        path: String,
    },
    MakeDir {
        dir: String,
        name: String,
        /// Use a folder of that name if there is one.
        merge: bool,
    },
    Rename {
        path: String,
        name: String,
    },
    Delete {
        path: String,
    },
    /// A private folder for files on their way to the clipboard.
    MakeTempDir,
    /// The programs that can be started.
    Apps,
    /// Start one of them, by the id `Apps` gave.
    StartApp {
        id: String,
    },
    /// From `Ready` on, the stream is the connection to that port.
    Connect {
        host: String,
        port: u16,
    },
    /// From `Ready` on, the stream is the terminal. `Ready` says where in its
    /// output that starts.
    Terminal {
        cols: u16,
        rows: u16,
        /// What the controller calls it.
        #[serde(default)]
        key: Option<String>,
        /// Return to it, having seen this much of its output.
        #[serde(default)]
        seen: Option<u64>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Reply {
    Listing {
        listing: Listing,
    },
    /// The file's size for `Get`; how much of it is there for `Put`.
    Ready {
        size: u64,
        /// Changes whenever the file does.
        version: String,
    },
    Done {
        path: String,
    },
    Apps {
        apps: Vec<apps::App>,
    },
    Failed {
        message: String,
    },
}

impl Reply {
    fn ready(size: u64) -> Self {
        Self::Ready {
            size,
            version: String::new(),
        }
    }
}

async fn idle<T, E: ToString>(
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    timeout(IDLE, work)
        .await
        .map_err(|_| "the transfer stalled".to_string())?
        .map_err(|e| e.to_string())
}

impl Request {
    /// People wait for what a terminal or tunnel carries, unlike for files.
    fn priority(&self) -> i32 {
        match self {
            Self::Terminal { .. } => link::PICTURES,
            Self::Connect { .. } => link::TUNNELS,
            _ => 0,
        }
    }
}

async fn open(
    connection: &Connection,
    request: &Request,
) -> Result<(SendStream, RecvStream), String> {
    let (mut tx, rx) = idle(connection.open_bi()).await?;
    link::first(&tx, request.priority());
    idle(write_message(&mut tx, request)).await?;
    Ok((tx, rx))
}

async fn reply(rx: &mut RecvStream) -> Result<Reply, String> {
    match idle(read_message(rx, MAX_REPLY_LEN)).await? {
        Reply::Failed { message } => Err(message),
        reply => Ok(reply),
    }
}

async fn copy<R, W>(
    from: &mut R,
    to: &mut W,
    size: u64,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), String>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut buffer = vec![0u8; CHUNK];
    let mut done = 0u64;
    while done < size {
        let want = CHUNK.min(usize::try_from(size - done).unwrap_or(CHUNK));
        let got = idle(from.read(&mut buffer[..want])).await?;
        if got == 0 {
            return Err("the file ended early".into());
        }
        idle(to.write_all(&buffer[..got])).await?;
        done += got as u64;
        progress(done);
    }
    idle(to.flush()).await
}

/// Names the unfinished copy of a file: any change to the source gives it
/// another tag, so a copy is never completed with content of another version.
fn tag(parts: &[&str]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part.as_bytes());
    }
    let digest = context.finish();
    digest.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn modified(meta: &std::fs::Metadata) -> String {
    meta.modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_nanos().to_string())
        .unwrap_or_default()
}

fn partial_path(dir: &Path, tag: &str) -> Result<PathBuf, String> {
    if tag.len() != 32 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid transfer".into());
    }
    Ok(dir.join(format!(".{tag}.gwpart")))
}

/// The unfinished copy, positioned at its end, and how long it already is.
async fn open_partial(path: &Path, size: u64) -> Result<(tokio::fs::File, u64), String> {
    // Never through a link someone else may have put there.
    if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err("the unfinished copy is not a regular file".into());
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .await
        .map_err(|e| e.to_string())?;
    let mut have = file.metadata().await.map_err(|e| e.to_string())?.len();
    if have > size {
        file.set_len(0).await.map_err(|e| e.to_string())?;
        have = 0;
    }
    file.seek(SeekFrom::Start(have))
        .await
        .map_err(|e| e.to_string())?;
    Ok((file, have))
}

/// How long an unfinished copy waits for another try.
const ABANDONED: Duration = Duration::from_secs(7 * 24 * 3600);

/// Remove unfinished copies in this folder that nobody came back for.
fn sweep(dir: &Path, age: Duration) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (name, path) = (entry.file_name(), entry.path());
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix('.')?.strip_suffix(".gwpart"))
            .is_some_and(|tag| partial_path(dir, tag).is_ok());
        if !ours || CLAIMS.lock().contains(&path) {
            continue;
        }
        let old = entry.metadata().is_ok_and(|meta| {
            let since = meta.modified().ok().and_then(|at| at.elapsed().ok());
            meta.is_file() && since.is_some_and(|since| since > age)
        });
        if old {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The right to write an unfinished copy, held by one transfer at a time.
struct Claim(PathBuf);

static CLAIMS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

impl Claim {
    /// A transfer that just lost its connection may need a moment to go.
    async fn wait(path: &Path) -> Result<Self, String> {
        for _ in 0..50 {
            {
                let mut claims = CLAIMS.lock();
                if !claims.iter().any(|claimed| claimed == path) {
                    claims.push(path.to_path_buf());
                    return Ok(Self(path.to_path_buf()));
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err("this file is already being transferred".into())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        CLAIMS.lock().retain(|claimed| claimed != &self.0);
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Give a finished copy its real name.
async fn settle(
    partial: &Path,
    dir: &Path,
    name: &str,
    conflict: Conflict,
) -> Result<PathBuf, String> {
    let target = if conflict == Conflict::Replace {
        dir.join(name)
    } else {
        // Takes the name first, so nothing can slip in between.
        create_unique(dir, name).await?.1
    };
    tokio::fs::rename(partial, &target)
        .await
        .map_err(|e| e.to_string())?;
    Ok(target)
}

fn rename_entry(path: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let target = path.parent().ok_or("invalid path")?.join(name);
    // Changing only the case finds the file itself on some systems.
    let same = path
        .file_name()
        .and_then(|old| old.to_str())
        .is_some_and(|old| old.to_lowercase() == name.to_lowercase());
    if !same && exists(&target) {
        return Err(NAME_TAKEN.into());
    }
    std::fs::rename(path, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

/// A slip with one of these would cost everything.
fn is_protected(path: &Path) -> bool {
    let Ok(full) = dunce_canonical(path) else {
        return true;
    };
    let home = dirs::home_dir().and_then(|home| dunce_canonical(&home).ok());
    full.parent().is_none() || home.is_some_and(|home| home.starts_with(&full))
}

fn delete_entry(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return std::fs::remove_file(path).map_err(|e| e.to_string());
    }
    if is_protected(path) {
        return Err("this folder cannot be deleted".into());
    }
    std::fs::remove_dir_all(path).map_err(|e| e.to_string())
}

/// A bare file name, with nothing that could step out of the directory.
fn check_name(name: &str) -> Result<(), String> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'));
    if bad {
        return Err("invalid file name".into());
    }
    Ok(())
}

pub(super) fn numbered(dir: &Path, name: &str, attempt: u32) -> PathBuf {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    match attempt {
        0 => dir.join(name),
        n => dir.join(format!("{stem} ({n}){extension}")),
    }
}

/// Create `name` in `dir`, numbering it rather than replacing anything.
async fn create_unique(dir: &Path, name: &str) -> Result<(tokio::fs::File, PathBuf), String> {
    for attempt in 0..1000 {
        let path = numbered(dir, name, attempt);
        let options = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await;
        match options {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("too many files with that name".into())
}

/// Like `create_unique`, for a directory.
fn create_unique_dir(dir: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    for attempt in 0..1000 {
        let path = match attempt {
            0 => dir.join(name),
            n => dir.join(format!("{name} ({n})")),
        };
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("too many folders with that name".into())
}

fn list(path: Option<String>) -> Result<Listing, String> {
    let path = match path {
        Some(path) => PathBuf::from(path),
        None => dirs::home_dir().ok_or("no home directory")?,
    };
    let path = dunce_canonical(&path)?;
    let mut entries: Vec<Entry> = std::fs::read_dir(&path)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            // Follows links, so a linked directory can be opened.
            let meta = std::fs::metadata(entry.path()).ok()?;
            Some(Entry {
                name: entry.file_name().to_str()?.to_string(),
                path: entry.path().to_str()?.to_string(),
                dir: meta.is_dir(),
                link: entry.file_type().ok()?.is_symlink(),
                size: if meta.is_file() { meta.len() } else { 0 },
            })
        })
        .collect();
    entries.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
    Ok(Listing {
        parent: path.parent().and_then(Path::to_str).map(Into::into),
        path: path.to_string_lossy().into_owned(),
        entries,
    })
}

/// Absolute form, without the `\\?\` prefix Windows adds.
fn dunce_canonical(path: &Path) -> Result<PathBuf, String> {
    let full = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    if let Some(plain) = full.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        if !plain.starts_with("UNC") {
            return Ok(plain.into());
        }
    }
    Ok(full)
}

/// More at once is better sent as a folder.
const MAX_OFFERS: usize = 100;

/// How the other side is to see what the user here has picked for it. This
/// opens nothing: fetching takes the right to files.
pub fn describe_offer(paths: Vec<PathBuf>) -> Vec<Entry> {
    let describe = |path: PathBuf| {
        let path = dunce_canonical(&path).ok()?;
        let meta = std::fs::metadata(&path).ok()?;
        Some(Entry {
            name: path.file_name()?.to_string_lossy().into_owned(),
            path: path.to_str()?.into(),
            dir: meta.is_dir(),
            link: false,
            size: if meta.is_file() { meta.len() } else { 0 },
        })
    };
    paths
        .into_iter()
        .take(MAX_OFFERS)
        .filter_map(describe)
        .collect()
}

/// Room for what the peer has open at a time. Terminals and ports stay open for
/// long, so there is room for many.
#[derive(Clone)]
pub struct Slots {
    permits: Arc<Semaphore>,
    /// Whether the host's screen is locked: nobody may start programs then.
    pub locked: Arc<AtomicBool>,
}

impl Slots {
    const COUNT: usize = 128;

    pub fn in_use(&self) -> bool {
        self.permits.available_permits() < Self::COUNT
    }
}

impl Default for Slots {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(Self::COUNT)),
            locked: Arc::default(),
        }
    }
}

/// Answer transfers the peer opens, until the connection ends.
pub async fn serve(
    connection: Connection,
    rights: Rights,
    clipboard: Option<ClipboardInbox>,
    slots: Slots,
) {
    while let Ok((mut tx, mut rx)) = connection.accept_bi().await {
        let Ok(slot) = slots.permits.clone().acquire_owned().await else {
            return;
        };
        let clipboard = clipboard.clone();
        let connection = connection.clone();
        let locked = slots.locked.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let work = answer(&connection, &mut tx, &mut rx, rights, &locked, clipboard);
            let result = tokio::select! {
                result = work => result,
                _ = connection.closed() => return,
            };
            if let Err(message) = result {
                let _ = idle(write_message(&mut tx, &Reply::Failed { message })).await;
            }
            let _ = tx.finish();
        });
    }
}

/// The version in `Ready` of a terminal that outlasts a broken connection.
const KEPT: &str = "kept";

async fn attend(
    opened: terminal::Attached,
    tx: &mut SendStream,
    rx: &mut RecvStream,
) -> Result<(), String> {
    let ready = Reply::Ready {
        size: opened.from,
        version: KEPT.into(),
    };
    idle(write_message(tx, &ready)).await?;
    opened.run(tx, rx).await;
    Ok(())
}

async fn answer(
    connection: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    rights: Rights,
    locked: &AtomicBool,
    clipboard: Option<ClipboardInbox>,
) -> Result<(), String> {
    let request: Request = idle(read_message(rx, MAX_REQUEST_LEN)).await?;
    link::first(tx, request.priority());
    match request {
        Request::ClipboardImage => {}
        Request::Connect { .. } | Request::Terminal { .. } if !rights.shell => {
            return Err(SHELL_DISABLED.into());
        }
        Request::Connect { .. } | Request::Terminal { .. } => {}
        Request::Apps | Request::StartApp { .. } if !rights.apps => {
            return Err(apps::APPS_DISABLED.into());
        }
        Request::Apps | Request::StartApp { .. } if locked.load(Ordering::Acquire) => {
            return Err(apps::APPS_LOCKED.into());
        }
        Request::Apps | Request::StartApp { .. } => {}
        _ if !rights.files => return Err(FILES_DISABLED.into()),
        _ => {}
    }
    match request {
        Request::Apps => {
            let apps = tokio::task::spawn_blocking(apps::list)
                .await
                .map_err(|e| e.to_string())?;
            idle(write_message(tx, &Reply::Apps { apps })).await
        }
        Request::StartApp { id } => {
            let started = id.clone();
            tokio::task::spawn_blocking(move || apps::start(&id))
                .await
                .map_err(|e| e.to_string())??;
            idle(write_message(tx, &Reply::Done { path: started })).await
        }
        Request::Connect { host, port } => {
            let stream = tunnel::dial(&host, port).await?;
            idle(write_message(tx, &Reply::ready(0))).await?;
            tunnel::splice(tx, rx, stream).await;
            Ok(())
        }
        Request::Terminal {
            cols,
            rows,
            key,
            seen,
        } => {
            let command = || {
                let mut command = crate::pty::shell_command(None, "UTF-8");
                if let Some(home) = dirs::home_dir() {
                    command.cwd(home);
                }
                command
            };
            let opened = terminal::open(connection, key, seen, (cols, rows), command).await?;
            attend(opened, tx, rx).await
        }
        Request::ClipboardImage => {
            let Some(clipboard) = clipboard else {
                return Ok(());
            };
            let png = idle(rx.read_to_end(MAX_IMAGE_LEN)).await?;
            clipboard.set(Clip::Image(Image { png }));
            Ok(())
        }
        Request::List { path } => {
            let listing = tokio::task::spawn_blocking(move || list(path))
                .await
                .map_err(|e| e.to_string())??;
            idle(write_message(tx, &Reply::Listing { listing })).await
        }
        Request::Put {
            dir,
            name,
            size,
            tag,
            conflict,
        } => {
            check_name(&name)?;
            let dir = Path::new(&dir);
            let target = dir.join(&name);
            let partial = partial_path(dir, &tag)?;
            let folder = dir.to_path_buf();
            tokio::task::spawn_blocking(move || sweep(&folder, ABANDONED))
                .await
                .map_err(|e| e.to_string())?;
            // With an unfinished copy of ours here, whatever has the name is
            // something else, so skipping would lose the file unnoticed.
            let path = if conflict == Conflict::Skip && exists(&target) && !exists(&partial) {
                target
            } else {
                let _claim = Claim::wait(&partial).await?;
                let (mut file, have) = open_partial(&partial, size).await?;
                idle(write_message(tx, &Reply::ready(have))).await?;
                // If this fails, what arrived stays for another try.
                copy(rx, &mut file, size - have, &|_| {}).await?;
                file.sync_all().await.map_err(|e| e.to_string())?;
                drop(file);
                settle(&partial, dir, &name, conflict).await?
            };
            let path = path.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::Discard { dir, tag } => {
            let partial = partial_path(Path::new(&dir), &tag)?;
            let _claim = Claim::wait(&partial).await?;
            let _ = tokio::fs::remove_file(&partial).await;
            idle(write_message(tx, &Reply::Done { path: dir })).await
        }
        Request::Rename { path, name } => {
            let path = rename_entry(Path::new(&path), &name)?;
            let path = path.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::Delete { path } => {
            let target = PathBuf::from(&path);
            tokio::task::spawn_blocking(move || delete_entry(&target))
                .await
                .map_err(|e| e.to_string())??;
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::MakeTempDir => {
            let path = private_temp_dir()?.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::MakeDir { dir, name, merge } => {
            check_name(&name)?;
            let existing = Path::new(&dir).join(&name);
            let path = if merge && is_real_dir(&existing) {
                existing
            } else {
                create_unique_dir(Path::new(&dir), &name)?
            };
            let path = path.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::Get { path } => {
            let meta = tokio::fs::metadata(&path)
                .await
                .map_err(|e| e.to_string())?;
            // Reading a pipe or device could hang or never end.
            if !meta.is_file() {
                return Err("not a regular file".into());
            }
            let mut file = tokio::fs::File::open(&path)
                .await
                .map_err(|e| e.to_string())?;
            let size = meta.len();
            let version = modified(&meta);
            idle(write_message(tx, &Reply::Ready { size, version })).await?;
            let have = idle(rx.read_u64()).await?;
            if have > size {
                return Err("the file has changed".into());
            }
            file.seek(SeekFrom::Start(have))
                .await
                .map_err(|e| e.to_string())?;
            copy(&mut file, tx, size - have, &|_| {}).await
        }
    }
}

async fn open_tunnel(
    connection: &Connection,
    request: Request,
) -> Result<(SendStream, RecvStream), String> {
    let (tx, mut rx) = open(connection, &request).await?;
    match reply(&mut rx).await? {
        Reply::Ready { .. } => Ok((tx, rx)),
        _ => Err("unexpected reply".into()),
    }
}

/// Reach a port the host can reach.
pub async fn connect_port(
    connection: &Connection,
    host: String,
    port: u16,
) -> Result<(SendStream, RecvStream), String> {
    open_tunnel(connection, Request::Connect { host, port }).await
}

pub struct Terminal {
    pub tx: SendStream,
    pub rx: RecvStream,
    /// Where its output continues.
    pub from: u64,
    /// It outlasts a broken connection.
    pub kept: bool,
}

/// Start a terminal, or return to one after having `seen` so much of it.
pub async fn open_terminal(
    connection: &Connection,
    key: &str,
    seen: Option<u64>,
    (cols, rows): (u16, u16),
) -> Result<Terminal, String> {
    let request = Request::Terminal {
        cols,
        rows,
        key: Some(key.into()),
        seen,
    };
    let (tx, mut rx) = open(connection, &request).await?;
    match reply(&mut rx).await? {
        Reply::Ready { size, version } => Ok(Terminal {
            tx,
            rx,
            from: size,
            kept: version == KEPT,
        }),
        _ => Err("unexpected reply".into()),
    }
}

/// Like `answer`, with a program of the test's choice.
#[cfg(all(test, unix))]
pub async fn answer_terminal(
    connection: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    command: fn() -> portable_pty::CommandBuilder,
) -> Result<(), String> {
    let Request::Terminal {
        cols,
        rows,
        key,
        seen,
    } = idle(read_message(rx, MAX_REQUEST_LEN)).await?
    else {
        return Err("unexpected request".into());
    };
    match terminal::open(connection, key, seen, (cols, rows), command).await {
        Ok(opened) => attend(opened, tx, rx).await,
        Err(message) => idle(write_message(tx, &Reply::Failed { message })).await,
    }
}

/// The programs the host offers to start.
pub async fn list_apps(connection: &Connection) -> Result<Vec<apps::App>, String> {
    let (_tx, mut rx) = open(connection, &Request::Apps).await?;
    match reply(&mut rx).await? {
        Reply::Apps { apps } => Ok(apps),
        _ => Err("unexpected reply".into()),
    }
}

pub async fn start_app(connection: &Connection, id: String) -> Result<(), String> {
    simple(connection, &Request::StartApp { id })
        .await
        .map(|_| ())
}

pub async fn send_image(connection: &Connection, image: Image) -> Result<(), String> {
    if image.png.len() > MAX_IMAGE_LEN {
        return Err("the image is too large".into());
    }
    let (mut tx, _rx) = open(connection, &Request::ClipboardImage).await?;
    for chunk in image.png.chunks(CHUNK) {
        idle(tx.write_all(chunk)).await?;
    }
    tx.finish().map_err(|e| e.to_string())?;
    // Dropping the stream early could cut off what is still in flight.
    let _ = timeout(IDLE, tx.stopped()).await;
    Ok(())
}

pub async fn list_remote(connection: &Connection, path: Option<String>) -> Result<Listing, String> {
    let (_tx, mut rx) = open(connection, &Request::List { path }).await?;
    match reply(&mut rx).await? {
        Reply::Listing { listing } => Ok(listing),
        _ => Err("unexpected reply".into()),
    }
}

const MAX_DEPTH: usize = 64;
/// Copying starts the transfer, before anyone asked to paste: keep it modest.
const MAX_CLIPBOARD_FILES: u64 = 200 * 1024 * 1024;
pub const CLIPBOARD_TOO_LARGE: &str = "clipboard_files_too_large";

/// How long copied files stay when the app ended before clearing them away.
const KEEP_COPIES: Duration = Duration::from_secs(2 * 24 * 60 * 60);

/// Clear away the folders of `private_temp_dir` that are older than `age`.
fn sweep_copies(temp: &Path, age: Duration) {
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|n| n.strip_prefix(".gwshell-")?.strip_suffix(".clipboard"))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        // Of the entry itself, so a link is never followed.
        let old = |meta: std::fs::Metadata| {
            let since = meta.modified().ok()?.elapsed().ok()?;
            Some(meta.is_dir() && since > age)
        };
        if ours && entry.metadata().ok().and_then(old) == Some(true) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Files a host copied, on this disk until dropped.
struct Copied(PathBuf);

impl Drop for Copied {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        std::thread::spawn(move || std::fs::remove_dir_all(path));
    }
}

/// The latest is on the clipboard; the one before may still be being pasted.
static COPIED: Mutex<VecDeque<Copied>> = Mutex::new(VecDeque::new());
const MOST_COPIED: usize = 2;

/// Readable by this user only: the system's temp folder may be shared.
fn private_temp_dir() -> Result<PathBuf, String> {
    sweep_copies(&std::env::temp_dir(), KEEP_COPIES);
    let path = std::env::temp_dir().join(format!(".gwshell-{}.clipboard", uuid::Uuid::new_v4()));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Describe copied files, unless they are too large to send unasked.
pub fn describe_files(paths: &[PathBuf]) -> Result<Vec<ClipboardFile>, String> {
    let mut total = 0;
    let mut queue: Vec<(PathBuf, usize)> = paths.iter().map(|p| (p.clone(), 0)).collect();
    while let Some((path, depth)) = queue.pop() {
        let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.is_dir() && depth <= MAX_DEPTH {
            for entry in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
                queue.push((entry.map_err(|e| e.to_string())?.path(), depth + 1));
            }
        }
        // Counting entries too keeps a huge tree of empty files out.
        total += 4096 + if meta.is_file() { meta.len() } else { 0 };
        if total > MAX_CLIPBOARD_FILES {
            return Err(CLIPBOARD_TOO_LARGE.into());
        }
    }
    Ok(paths
        .iter()
        .filter_map(|path| {
            Some(ClipboardFile {
                path: path.to_str()?.to_string(),
                dir: path.is_dir(),
            })
        })
        .collect())
}

/// Copy local files to the host; returns where they are there.
pub async fn push_clipboard(
    connection: &Connection,
    paths: Vec<PathBuf>,
) -> Result<Vec<ClipboardFile>, String> {
    let mut files = tokio::task::spawn_blocking(move || describe_files(&paths))
        .await
        .map_err(|e| e.to_string())??;
    let (_tx, mut rx) = open(connection, &Request::MakeTempDir).await?;
    let Reply::Done { path: dir } = reply(&mut rx).await? else {
        return Err("unexpected reply".into());
    };
    for file in &mut files {
        let local = PathBuf::from(&file.path);
        let task = Task::new(&|_, _| {});
        file.path = upload(
            connection,
            &local,
            dir.clone(),
            None,
            Conflict::KeepBoth,
            &task,
        )
        .await?;
    }
    Ok(files)
}

/// Fetch files copied on the host; returns where they are here.
pub async fn pull_clipboard(
    connection: &Connection,
    files: Vec<ClipboardFile>,
) -> Result<Vec<PathBuf>, String> {
    let copied = Copied(private_temp_dir()?);
    let dir = copied.0.clone();
    // The host stated no size we could trust, so count what really arrives.
    let too_much = tokio::sync::Notify::new();
    let finished = AtomicU64::new(0);
    let latest = AtomicU64::new(0);
    let progress = |now: u64, _| {
        latest.store(now, Ordering::Relaxed);
        if finished.load(Ordering::Relaxed) + now > MAX_CLIPBOARD_FILES {
            too_much.notify_one();
        }
    };
    let task = Task::new(&progress);
    let fetch = async {
        let mut local = Vec::new();
        for file in files {
            // The host may run another OS, with other separators.
            let name = file.path.rsplit(['/', '\\']).next().unwrap_or_default();
            check_name(name)?;
            if file.dir {
                let path = file.path.clone();
                let into = create_unique_dir(&dir, name)?;
                download_dir(connection, path, &into, &task).await?;
                local.push(into);
            } else {
                let target = dir.join(name);
                download(connection, file.path.clone(), &target, &task).await?;
                local.push(target);
            }
            finished.fetch_add(latest.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        }
        Ok(local)
    };
    let result = tokio::select! {
        result = fetch => result,
        _ = too_much.notified() => Err(CLIPBOARD_TOO_LARGE.to_string()),
    };
    if result.is_ok() {
        let mut all = COPIED.lock();
        all.push_back(copied);
        if all.len() > MOST_COPIED {
            all.pop_front();
        }
    }
    result
}

/// What an unfinished transfer left behind, to continue from or to clear away.
#[derive(Debug, Clone)]
pub enum Leftover {
    Here(PathBuf),
    Host { dir: String, tag: String },
}

/// One transfer, as its user sees it.
pub struct Task<'a> {
    /// Bytes done, and all of them if known.
    progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync),
    leftover: Mutex<Option<Leftover>>,
}

impl<'a> Task<'a> {
    pub fn new(progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync)) -> Self {
        Self {
            progress,
            leftover: Mutex::new(None),
        }
    }

    pub fn leftover(&self) -> Option<Leftover> {
        self.leftover.lock().clone()
    }
}

impl Leftover {
    /// Clear it away. The host's part takes a connection; without one it goes
    /// when the host next sweeps that folder.
    pub async fn discard(self, connection: Option<&Connection>) {
        match self {
            Self::Here(path) => {
                if let Ok(_claim) = Claim::wait(&path).await {
                    let _ = tokio::fs::remove_file(&path).await;
                }
            }
            Self::Host { dir, tag } => {
                let request = Request::Discard { dir, tag };
                if let Some(connection) = connection {
                    let _ = simple(connection, &request).await;
                }
            }
        }
    }
}

/// A request that is answered with nothing but the path it was about.
async fn simple(connection: &Connection, request: &Request) -> Result<String, String> {
    let (_tx, mut rx) = open(connection, request).await?;
    match reply(&mut rx).await? {
        Reply::Done { path } => Ok(path),
        _ => Err("unexpected reply".into()),
    }
}

pub async fn make_dir(
    connection: &Connection,
    dir: String,
    name: String,
) -> Result<String, String> {
    let merge = false;
    simple(connection, &Request::MakeDir { dir, name, merge }).await
}

pub async fn rename(connection: &Connection, path: String, name: String) -> Result<String, String> {
    simple(connection, &Request::Rename { path, name }).await
}

pub async fn delete(connection: &Connection, path: String) -> Result<(), String> {
    let request = Request::Delete { path };
    simple(connection, &request).await.map(|_| ())
}

/// The size of everything `upload` would send.
fn total_size(path: &Path, depth: usize) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() || depth > MAX_DEPTH {
        return 0;
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| total_size(&entry.path(), depth + 1))
        .sum()
}

fn file_name(path: &Path) -> Result<String, String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(String::from)
        .ok_or("invalid file name".into())
}

/// Upload a file, or a folder with everything in it except links. `name`
/// renames it on the way. Returns where it ended up on the host.
pub async fn upload(
    connection: &Connection,
    local: &Path,
    dir: String,
    name: Option<String>,
    conflict: Conflict,
    task: &Task<'_>,
) -> Result<String, String> {
    let meta = tokio::fs::metadata(local)
        .await
        .map_err(|e| e.to_string())?;
    let name = match name {
        Some(name) => name,
        None => file_name(local)?,
    };
    if !meta.is_dir() {
        let whole = (0, Some(meta.len()));
        return upload_file(connection, local, dir, name, conflict, whole, task).await;
    }
    let path = local.to_path_buf();
    let total = tokio::task::spawn_blocking(move || total_size(&path, 0))
        .await
        .map_err(|e| e.to_string())?;
    let merge = conflict != Conflict::KeepBoth;
    let top = simple(connection, &Request::MakeDir { dir, name, merge }).await?;
    let mut queue = vec![(local.to_path_buf(), top.clone(), 0)];
    let mut done = 0;
    while let Some((from, to, depth)) = queue.pop() {
        if depth > MAX_DEPTH {
            return Err("the folder is nested too deeply".into());
        }
        let mut entries = tokio::fs::read_dir(&from)
            .await
            .map_err(|e| e.to_string())?;
        while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            let kind = entry.file_type().await.map_err(|e| e.to_string())?;
            let path = entry.path();
            if kind.is_dir() {
                let request = Request::MakeDir {
                    dir: to.clone(),
                    name: file_name(&path)?,
                    merge: true,
                };
                let remote = simple(connection, &request).await?;
                queue.push((path, remote, depth + 1));
            } else if kind.is_file() {
                let size = entry.metadata().await.map_err(|e| e.to_string())?.len();
                let (name, part) = (file_name(&path)?, (done, Some(total)));
                upload_file(connection, &path, to.clone(), name, conflict, part, task).await?;
                done += size;
            }
        }
    }
    Ok(top)
}

/// Make a new folder for `download_dir`, numbered if the name is taken.
pub fn new_local_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    create_unique_dir(parent, name)
}

/// A path in `parent` for a file another computer calls `name`, numbered if
/// the name is taken.
pub fn free_path(parent: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    (0..1000)
        .map(|attempt| numbered(parent, name, attempt))
        .find(|path| !exists(path))
        .ok_or_else(|| "too many files with that name".into())
}

/// Download what is in a folder into `into`, without following links. Files
/// that are already there stay as they are, so this can be repeated to finish
/// what was interrupted.
pub async fn download_dir(
    connection: &Connection,
    path: String,
    into: &Path,
    task: &Task<'_>,
) -> Result<(), String> {
    let mut queue = vec![(path, into.to_path_buf(), 0)];
    let mut done = 0;
    while let Some((from, to, depth)) = queue.pop() {
        if depth > MAX_DEPTH {
            return Err("the folder is nested too deeply".into());
        }
        for entry in list_remote(connection, Some(from)).await?.entries {
            if entry.link {
                continue;
            }
            // The host picks these names; they must not lead elsewhere.
            check_name(&entry.name)?;
            let local = to.join(&entry.name);
            if entry.dir {
                if !is_real_dir(&local) {
                    std::fs::create_dir(&local).map_err(|e| e.to_string())?;
                }
                queue.push((entry.path, local, depth + 1));
            } else {
                if !exists(&local) {
                    fetch(connection, entry.path, &local, (done, None), task).await?;
                }
                done += entry.size;
                (task.progress)(done, None);
            }
        }
    }
    Ok(())
}

/// `part` is what the whole transfer had done before this file, and its size.
#[allow(clippy::too_many_arguments)]
async fn upload_file(
    connection: &Connection,
    local: &Path,
    dir: String,
    name: String,
    conflict: Conflict,
    part: (u64, Option<u64>),
    task: &Task<'_>,
) -> Result<String, String> {
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().await.map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let size = meta.len();
    let source = local.to_string_lossy();
    let tag = tag(&[&source, &name, &size.to_string(), &modified(&meta)]);
    let report = |now| (task.progress)(part.0 + now, part.1);
    let request = Request::Put {
        dir: dir.clone(),
        name,
        size,
        tag: tag.clone(),
        conflict,
    };
    *task.leftover.lock() = Some(Leftover::Host { dir, tag });
    let (mut tx, mut rx) = open(connection, &request).await?;
    let sent = match reply(&mut rx).await? {
        Reply::Ready { size: have, .. } if have <= size => have,
        // Skipped: something of that name is there.
        Reply::Done { path } => {
            report(size);
            *task.leftover.lock() = None;
            return Ok(path);
        }
        _ => return Err("unexpected reply".into()),
    };
    file.seek(SeekFrom::Start(sent))
        .await
        .map_err(|e| e.to_string())?;
    report(sent);
    if let Err(error) = copy(&mut file, &mut tx, size - sent, &|n| report(sent + n)).await {
        // The host knows better why it stopped reading, e.g. a full disk.
        return Err(reply(&mut rx).await.err().unwrap_or(error));
    }
    match reply(&mut rx).await? {
        Reply::Done { path } => {
            *task.leftover.lock() = None;
            Ok(path)
        }
        _ => Err("unexpected reply".into()),
    }
}

/// Downloads next to `local` first, so a failure leaves an existing file alone.
pub async fn download(
    connection: &Connection,
    path: String,
    local: &Path,
    task: &Task<'_>,
) -> Result<(), String> {
    fetch(connection, path, local, (0, None), task).await
}

async fn fetch(
    connection: &Connection,
    path: String,
    local: &Path,
    part: (u64, Option<u64>),
    task: &Task<'_>,
) -> Result<(), String> {
    let (mut tx, mut rx) = open(connection, &Request::Get { path: path.clone() }).await?;
    let Reply::Ready { size, version } = reply(&mut rx).await? else {
        return Err("unexpected reply".into());
    };
    let dir = local.parent().ok_or("invalid destination")?;
    let name = file_name(local)?;
    let partial = partial_path(dir, &tag(&[&path, &name, &size.to_string(), &version]))?;
    let _claim = Claim::wait(&partial).await?;
    let (mut file, have) = open_partial(&partial, size).await?;
    *task.leftover.lock() = Some(Leftover::Here(partial.clone()));
    idle(tx.write_u64(have)).await?;
    // A single file is the whole transfer.
    let total = (part == (0, None)).then_some(size);
    let report = |now| (task.progress)(part.0 + now, total);
    report(have);
    copy(&mut rx, &mut file, size - have, &|n| report(have + n)).await?;
    file.sync_all().await.map_err(|e| e.to_string())?;
    drop(file);
    tokio::fs::rename(&partial, local)
        .await
        .map_err(|e| e.to_string())?;
    *task.leftover.lock() = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::link::tests::connected_pair;

    const FILES: Rights = Rights {
        files: true,
        shell: false,
        apps: false,
    };

    #[test]
    fn only_old_folders_of_our_own_are_swept() {
        let temp = tempfile::tempdir().unwrap();
        let ours = format!(".gwshell-{}.clipboard", uuid::Uuid::new_v4());
        let others = [".gwshell-mine.clipboard", "documents", "x.clipboard"];
        for name in others.iter().copied().chain([ours.as_str()]) {
            std::fs::create_dir(temp.path().join(name)).unwrap();
        }
        sweep_copies(temp.path(), Duration::from_secs(60));
        assert!(temp.path().join(&ours).exists());
        std::thread::sleep(Duration::from_millis(50));
        sweep_copies(temp.path(), Duration::ZERO);
        assert!(!temp.path().join(&ours).exists());
        assert!(others.iter().all(|name| temp.path().join(name).exists()));
    }

    #[tokio::test]
    async fn programs_are_listed_and_started_only_where_allowed() {
        let (controller, host, _endpoints) = connected_pair().await;
        let slots = Slots::default();
        let rights = Rights {
            apps: true,
            ..Default::default()
        };
        tokio::spawn(serve(host.connection.clone(), rights, None, slots.clone()));
        let listed = list_apps(&controller.connection).await.unwrap();
        // The host never starts what it did not list, whatever is asked.
        for id in ["", "/bin/sh", "../x", "0123456789abcdef01234567"] {
            let error = start_app(&controller.connection, id.into()).await;
            assert_eq!(error, Err(apps::APP_UNKNOWN.to_string()), "{id}");
        }
        assert!(listed.iter().all(|app| app.id != "/bin/sh"));
        // Nothing is started while the screen is locked.
        slots.locked.store(true, Ordering::Release);
        let error = list_apps(&controller.connection).await.unwrap_err();
        assert_eq!(error, apps::APPS_LOCKED);
        let id = listed.first().map_or("x".to_string(), |app| app.id.clone());
        let error = start_app(&controller.connection, id).await.unwrap_err();
        assert_eq!(error, apps::APPS_LOCKED);
    }

    #[tokio::test]
    async fn someone_without_the_right_cannot_list_or_start_programs() {
        // Watchers, and the unattended service, serve with no rights at all.
        let (controller, host, _endpoints) = connected_pair().await;
        tokio::spawn(serve(
            host.connection.clone(),
            Rights::default(),
            None,
            Slots::default(),
        ));
        let error = list_apps(&controller.connection).await.unwrap_err();
        assert_eq!(error, apps::APPS_DISABLED);
        let error = start_app(&controller.connection, "x".into()).await;
        assert_eq!(error, Err(apps::APPS_DISABLED.to_string()));
    }

    #[tokio::test]
    async fn files_go_both_ways_without_replacing_anything() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let content: Vec<u8> = (0..700_000u32).map(|i| i as u8).collect();
        let source = here.path().join("报告 v1.txt");
        std::fs::write(&source, &content).unwrap();
        let dir = there.path().to_str().unwrap().to_string();

        let seen = AtomicU64::new(0);
        let progress = |n, _| seen.store(n, Ordering::Relaxed);
        let task = Task::new(&progress);
        for _ in 0..2 {
            put(
                &controller.connection,
                &source,
                &dir,
                Conflict::KeepBoth,
                &task,
            )
            .await
            .unwrap();
        }
        assert_eq!(seen.load(Ordering::Relaxed), 700_000);

        let listing = list_remote(&controller.connection, Some(dir))
            .await
            .unwrap();
        let names: Vec<_> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["报告 v1 (1).txt", "报告 v1.txt"]);

        let target = here.path().join("back.txt");
        let path = listing.entries[0].path.clone();
        download(&controller.connection, path, &target, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), content);
        let missing = download(
            &controller.connection,
            "/no/such/file".into(),
            &target,
            &task,
        );
        assert!(missing.await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), content, "left alone");
        assert_eq!(std::fs::read_dir(here.path()).unwrap().count(), 2);
        serving.abort();
    }

    #[tokio::test]
    async fn folders_go_both_ways_without_following_links() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = here.path().join("project");
        std::fs::create_dir_all(project.join("src/empty")).unwrap();
        std::fs::write(project.join("a.txt"), b"aaa").unwrap();
        std::fs::write(project.join("src/b.txt"), b"bb").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&project, project.join("loop")).unwrap();

        let dir = there.path().to_str().unwrap().to_string();
        let seen = AtomicU64::new(0);
        let progress = |n, _| seen.store(n, Ordering::Relaxed);
        let task = Task::new(&progress);
        let top = put(
            &controller.connection,
            &project,
            &dir,
            Conflict::KeepBoth,
            &task,
        )
        .await
        .unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), 5);
        assert!(!Path::new(&top).join("loop").exists());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&top, Path::new(&top).join("loop")).unwrap();

        // The name is taken here, so the copy gets a number.
        let copy = new_local_dir(here.path(), "project").unwrap();
        assert_eq!(copy, here.path().join("project (1)"));
        // Repeating it fetches what is missing and leaves the rest.
        std::fs::write(copy.join("a.txt"), b"mine").unwrap();
        download_dir(&controller.connection, top.clone(), &copy, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(copy.join("a.txt")).unwrap(), b"mine");
        std::fs::remove_file(copy.join("a.txt")).unwrap();
        download_dir(&controller.connection, top, &copy, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(copy.join("a.txt")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(copy.join("src/b.txt")).unwrap(), b"bb");
        assert!(copy.join("src/empty").is_dir());
        assert!(!copy.join("loop").exists());
        serving.abort();
    }

    #[tokio::test]
    async fn copied_files_reach_the_other_clipboard() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let here = tempfile::tempdir().unwrap();
        let folder = here.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("x"), b"x").unwrap();
        let single = here.path().join("one.txt");
        std::fs::write(&single, b"one").unwrap();

        let copied = vec![single, folder];
        let there = push_clipboard(&controller.connection, copied)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&there[0].path).unwrap(), b"one");
        let back = pull_clipboard(&controller.connection, there.clone())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back[0]).unwrap(), b"one");
        assert_eq!(std::fs::read(back[1].join("x")).unwrap(), b"x");
        for path in [Path::new(&there[0].path), &back[0]] {
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }

        let huge = here.path().join("huge");
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(MAX_CLIPBOARD_FILES + 1).unwrap();
        assert_eq!(describe_files(&[huge]).unwrap_err(), CLIPBOARD_TOO_LARGE);
        serving.abort();
    }

    #[tokio::test]
    async fn files_are_refused_unless_the_host_allows_them() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(
            host.connection.clone(),
            Rights::default(),
            None,
            Slots::default(),
        ));
        let error = list_remote(&controller.connection, None).await.unwrap_err();
        assert_eq!(error, FILES_DISABLED);
        serving.abort();
    }

    #[test]
    fn offers_describe_what_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("give")).unwrap();
        std::fs::write(dir.path().join("one.txt"), "1").unwrap();
        let entries = describe_offer(
            ["give", "one.txt", "missing"]
                .map(|n| dir.path().join(n))
                .into(),
        );
        let seen: Vec<_> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.dir, e.size))
            .collect();
        assert_eq!(seen, [("give", true, 0), ("one.txt", false, 1)]);
    }

    #[test]
    fn names_from_the_host_stay_in_the_chosen_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name| free_path(dir.path(), name);
        std::fs::write(path("a.txt").unwrap(), "").unwrap();
        assert_eq!(path("a.txt").unwrap(), dir.path().join("a (1).txt"));
        for bad in ["../a", "..", "a/b", "C:\\x", ""] {
            assert!(path(bad).is_err(), "{bad}");
        }
    }

    async fn put(
        connection: &Connection,
        local: &Path,
        dir: &str,
        conflict: Conflict,
        task: &Task<'_>,
    ) -> Result<String, String> {
        upload(connection, local, dir.into(), None, conflict, task).await
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Stops a transfer once it has got somewhere, as a lost connection would.
    async fn interrupt(progress: &AtomicU64, work: impl std::future::Future) {
        let some = async {
            while progress.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            _ = work => panic!("finished too soon"),
            () = some => {}
        }
    }

    #[tokio::test]
    async fn interrupted_transfers_continue_where_they_stopped() {
        let (controller, host, _endpoints) = connected_pair().await;
        tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let connection = &controller.connection;
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let dir = there.path().to_str().unwrap();
        let content: Vec<u8> = (0..24_000_000u32).map(|i| (i / 7) as u8).collect();
        let source = here.path().join("big.bin");
        std::fs::write(&source, &content).unwrap();

        let (first, last) = (AtomicU64::new(u64::MAX), AtomicU64::new(0));
        let progress = |n, _| {
            let _ = first.compare_exchange(u64::MAX, n, Ordering::Relaxed, Ordering::Relaxed);
            last.store(n, Ordering::Relaxed);
        };
        let restart = || {
            first.store(u64::MAX, Ordering::Relaxed);
            last.store(0, Ordering::Relaxed);
        };
        let task = Task::new(&progress);
        let send = || put(connection, &source, dir, Conflict::KeepBoth, &task);

        interrupt(&last, send()).await;
        restart();
        let path = send().await.unwrap();
        assert!(first.load(Ordering::Relaxed) > 0, "started over");
        assert_eq!(std::fs::read(&path).unwrap(), content);
        assert_eq!(names(there.path()), ["big.bin"]);

        let back = here.path().join("back.bin");
        restart();
        interrupt(&last, download(connection, path.clone(), &back, &task)).await;
        assert!(!back.exists());
        restart();
        download(connection, path.clone(), &back, &task)
            .await
            .unwrap();
        assert!(first.load(Ordering::Relaxed) > 0, "started over");
        assert_eq!(std::fs::read(&back).unwrap(), content);

        // Another version must not be glued to the old beginning.
        std::fs::remove_file(&back).unwrap();
        restart();
        interrupt(&last, download(connection, path.clone(), &back, &task)).await;
        std::fs::write(&path, &content[1..]).unwrap();
        download(connection, path.clone(), &back, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), content[1..]);

        // Cancelling clears both ends.
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        restart();
        let dir = there.path().to_str().unwrap();
        interrupt(
            &last,
            put(connection, &source, dir, Conflict::KeepBoth, &task),
        )
        .await;
        let leftover = task.leftover().unwrap();
        leftover.discard(Some(connection)).await;
        assert_eq!(names(there.path()), [""; 0]);
        restart();
        let back = here.path().join("back.bin");
        interrupt(&last, download(connection, path, &back, &task)).await;
        assert_eq!(names(here.path()).len(), 1);
        let leftover = task.leftover().unwrap();
        leftover.discard(Some(connection)).await;
        assert_eq!(names(here.path()), [""; 0]);
    }

    #[tokio::test]
    async fn taken_names_are_handled_as_asked() {
        let (controller, host, _endpoints) = connected_pair().await;
        tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let connection = &controller.connection;
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let dir = there.path().to_str().unwrap();
        let folder = here.path().join("f");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a"), b"new").unwrap();
        std::fs::write(folder.join("b"), b"b").unwrap();
        let old = there.path().join("f");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("a"), b"old").unwrap();
        let task = Task::new(&|_, _| {});

        put(connection, &folder, dir, Conflict::Skip, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(old.join("a")).unwrap(), b"old");
        assert_eq!(names(&old), ["a", "b"]);
        // Ours was under way when something else took its name.
        let local = folder.join("a");
        let meta = std::fs::metadata(&local).unwrap();
        let tag = tag(&[&local.to_string_lossy(), "a", "3", &modified(&meta)]);
        std::fs::write(partial_path(&old, &tag).unwrap(), b"n").unwrap();
        let inside = old.to_str().unwrap();
        let path = put(connection, &local, inside, Conflict::Skip, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
        assert_eq!(std::fs::read(old.join("a")).unwrap(), b"old");
        assert_eq!(names(&old), ["a", "a (1)", "b"]);

        put(connection, &folder, dir, Conflict::Replace, &task)
            .await
            .unwrap();
        assert_eq!(std::fs::read(old.join("a")).unwrap(), b"new");
        assert_eq!(names(there.path()), ["f"]);
    }

    #[test]
    fn only_abandoned_copies_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let partial = partial_path(dir.path(), &tag(&["x"])).unwrap();
        for path in [partial, dir.path().join(".mine.gwpart")] {
            std::fs::write(path, b"x").unwrap();
        }
        sweep(dir.path(), ABANDONED);
        assert_eq!(names(dir.path()).len(), 2);
        std::thread::sleep(Duration::from_millis(20));
        sweep(dir.path(), Duration::from_millis(1));
        assert_eq!(names(dir.path()), [".mine.gwpart"]);
    }

    #[tokio::test]
    async fn entries_can_be_renamed_and_deleted() {
        let (controller, host, _endpoints) = connected_pair().await;
        tokio::spawn(serve(
            host.connection.clone(),
            FILES,
            None,
            Slots::default(),
        ));
        let connection = &controller.connection;
        let there = tempfile::tempdir().unwrap();
        let dir = there.path().to_str().unwrap().to_string();
        let made = make_dir(connection, dir, "new".into()).await.unwrap();
        std::fs::write(Path::new(&made).join("x"), b"x").unwrap();
        std::fs::write(there.path().join("keep"), b"k").unwrap();

        let taken = rename(connection, made.clone(), "keep".into()).await;
        assert_eq!(taken.unwrap_err(), NAME_TAKEN);
        assert!(rename(connection, made.clone(), "../up".into())
            .await
            .is_err());
        let moved = rename(connection, made, "New".into()).await.unwrap();
        assert_eq!(names(there.path()), ["New", "keep"]);

        #[cfg(unix)]
        {
            // Only the link goes, never what it points to.
            let link = there.path().join("link");
            std::os::unix::fs::symlink(&moved, &link).unwrap();
            let link = link.to_str().unwrap().to_string();
            delete(connection, link).await.unwrap();
            assert!(Path::new(&moved).join("x").exists());
        }
        delete(connection, moved).await.unwrap();
        assert_eq!(names(there.path()), ["keep"]);
    }

    #[test]
    fn whole_systems_and_homes_are_not_deleted() {
        let home = dirs::home_dir().unwrap();
        let root = home.ancestors().last().unwrap();
        // Asks the rule only: nothing in here could be removed by mistake.
        for path in [root, home.parent().unwrap()] {
            assert!(is_protected(path), "{path:?}");
        }
        assert!(is_protected(&home));
        assert!(!is_protected(tempfile::tempdir().unwrap().path()));
    }

    #[test]
    fn names_cannot_leave_the_directory() {
        for name in ["", ".", "..", "../x", "a/b", "a\\b", "C:x", "a\0b"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
        assert!(check_name("..x 报告.tar.gz").is_ok());
    }
}
