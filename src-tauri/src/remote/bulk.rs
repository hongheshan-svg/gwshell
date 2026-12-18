//! Files and clipboard images. Each transfer gets a stream of its own, so a
//! large one never holds up input or video.

use super::clipboard::{Clip, ClipboardInbox, Image};
use super::protocol::{read_message, write_message, ClipboardFile};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const MAX_REQUEST_LEN: usize = 64 * 1024;
const MAX_REPLY_LEN: usize = 16 * 1024 * 1024;
const MAX_IMAGE_LEN: usize = 64 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;
/// How long a peer may stay silent mid-transfer.
const IDLE: Duration = Duration::from_secs(60);
pub const FILES_DISABLED: &str = "files_disabled";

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

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Request {
    /// Followed by the PNG.
    ClipboardImage,
    /// No path means the home directory.
    List {
        path: Option<String>,
    },
    /// Followed by `size` bytes.
    Put {
        dir: String,
        name: String,
        size: u64,
    },
    Get {
        path: String,
    },
    MakeDir {
        dir: String,
        name: String,
    },
    /// A private folder for files on their way to the clipboard.
    MakeTempDir,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Reply {
    Listing {
        listing: Listing,
    },
    /// Followed by `size` bytes for `Get`; go ahead for `Put`.
    Ready {
        size: u64,
    },
    Done {
        path: String,
    },
    Failed {
        message: String,
    },
}

async fn idle<T, E: ToString>(
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    timeout(IDLE, work)
        .await
        .map_err(|_| "the transfer stalled".to_string())?
        .map_err(|e| e.to_string())
}

async fn open(
    connection: &Connection,
    request: &Request,
) -> Result<(SendStream, RecvStream), String> {
    let (mut tx, rx) = idle(connection.open_bi()).await?;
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

/// Removes a partly written file unless the transfer completes.
struct Partial(Option<PathBuf>);

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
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

/// Create `name` in `dir`, numbering it rather than replacing anything.
async fn create_unique(dir: &Path, name: &str) -> Result<(tokio::fs::File, PathBuf), String> {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    for attempt in 0..1000 {
        let path = match attempt {
            0 => dir.join(name),
            n => dir.join(format!("{stem} ({n}){extension}")),
        };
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

/// Answer transfers the peer opens, until the connection ends.
pub async fn serve(connection: Connection, files: bool, clipboard: Option<ClipboardInbox>) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
    while let Ok((mut tx, mut rx)) = connection.accept_bi().await {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let clipboard = clipboard.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let work = answer(&mut tx, &mut rx, files, clipboard);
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

async fn answer(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    files: bool,
    clipboard: Option<ClipboardInbox>,
) -> Result<(), String> {
    let request: Request = idle(read_message(rx, MAX_REQUEST_LEN)).await?;
    if !files && !matches!(request, Request::ClipboardImage) {
        return Err(FILES_DISABLED.into());
    }
    match request {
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
        Request::Put { dir, name, size } => {
            check_name(&name)?;
            let (mut file, path) = create_unique(Path::new(&dir), &name).await?;
            let mut partial = Partial(Some(path.clone()));
            idle(write_message(tx, &Reply::Ready { size })).await?;
            copy(rx, &mut file, size, &|_| {}).await?;
            file.sync_all().await.map_err(|e| e.to_string())?;
            partial.0 = None;
            let path = path.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::MakeTempDir => {
            let path = private_temp_dir()?.to_string_lossy().into_owned();
            idle(write_message(tx, &Reply::Done { path })).await
        }
        Request::MakeDir { dir, name } => {
            let path = create_unique_dir(Path::new(&dir), &name)?;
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
            idle(write_message(tx, &Reply::Ready { size: meta.len() })).await?;
            copy(&mut file, tx, meta.len(), &|_| {}).await
        }
    }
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

/// Readable by this user only: the system's temp folder may be shared.
fn private_temp_dir() -> Result<PathBuf, String> {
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
        file.path = upload(connection, Path::new(&file.path), dir.clone(), &|_| {}).await?;
    }
    Ok(files)
}

/// Fetch files copied on the host; returns where they are here.
pub async fn pull_clipboard(
    connection: &Connection,
    files: Vec<ClipboardFile>,
) -> Result<Vec<PathBuf>, String> {
    let dir = private_temp_dir()?;
    // The host stated no size we could trust, so count what really arrives.
    let too_much = tokio::sync::Notify::new();
    let finished = AtomicU64::new(0);
    let latest = AtomicU64::new(0);
    let progress = |now: u64| {
        latest.store(now, Ordering::Relaxed);
        if finished.load(Ordering::Relaxed) + now > MAX_CLIPBOARD_FILES {
            too_much.notify_one();
        }
    };
    let fetch = async {
        let mut local = Vec::new();
        for file in files {
            // The host may run another OS, with other separators.
            let name = file.path.rsplit(['/', '\\']).next().unwrap_or_default();
            check_name(name)?;
            if file.dir {
                let path = file.path.clone();
                local.push(download_dir(connection, path, name, &dir, &progress).await?);
            } else {
                let target = dir.join(name);
                download(connection, file.path.clone(), &target, &progress).await?;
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
    if result.is_err() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    result
}

async fn make_remote_dir(
    connection: &Connection,
    dir: String,
    name: String,
) -> Result<String, String> {
    let (_tx, mut rx) = open(connection, &Request::MakeDir { dir, name }).await?;
    match reply(&mut rx).await? {
        Reply::Done { path } => Ok(path),
        _ => Err("unexpected reply".into()),
    }
}

/// Upload a file, or a folder with everything in it except links. Returns
/// where it ended up on the host.
pub async fn upload(
    connection: &Connection,
    local: &Path,
    dir: String,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<String, String> {
    let meta = tokio::fs::metadata(local)
        .await
        .map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return upload_file(connection, local, dir, progress).await;
    }
    let file_name = |path: &Path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .ok_or("invalid file name")
    };
    let top = make_remote_dir(connection, dir, file_name(local)?).await?;
    let mut queue = vec![(local.to_path_buf(), top.clone(), 0)];
    let mut total = 0;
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
                let remote = make_remote_dir(connection, to.clone(), file_name(&path)?).await?;
                queue.push((path, remote, depth + 1));
            } else if kind.is_file() {
                let before = total;
                upload_file(connection, &path, to.clone(), &|n| progress(before + n)).await?;
                total += entry.metadata().await.map_err(|e| e.to_string())?.len();
            }
        }
    }
    Ok(top)
}

/// Download a folder into `parent`, without following links. Returns the copy.
pub async fn download_dir(
    connection: &Connection,
    path: String,
    name: &str,
    parent: &Path,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<PathBuf, String> {
    let top = create_unique_dir(parent, name)?;
    let mut queue = vec![(path, top.clone(), 0)];
    let mut total = 0;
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
            if entry.dir {
                let local = create_unique_dir(&to, &entry.name)?;
                queue.push((entry.path, local, depth + 1));
            } else {
                let before = total;
                let local = to.join(&entry.name);
                download(connection, entry.path, &local, &|n| progress(before + n)).await?;
                total += entry.size;
            }
        }
    }
    Ok(top)
}

async fn upload_file(
    connection: &Connection,
    local: &Path,
    dir: String,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<String, String> {
    let meta = tokio::fs::metadata(local)
        .await
        .map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid file name")?
        .to_string();
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| e.to_string())?;
    let size = meta.len();
    let (mut tx, mut rx) = open(connection, &Request::Put { dir, name, size }).await?;
    reply(&mut rx).await?;
    if let Err(error) = copy(&mut file, &mut tx, size, progress).await {
        // The host knows better why it stopped reading, e.g. a full disk.
        return Err(reply(&mut rx).await.err().unwrap_or(error));
    }
    match reply(&mut rx).await? {
        Reply::Done { path } => Ok(path),
        _ => Err("unexpected reply".into()),
    }
}

/// Downloads next to `local` first, so a failure leaves an existing file alone.
pub async fn download(
    connection: &Connection,
    path: String,
    local: &Path,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), String> {
    let (_tx, mut rx) = open(connection, &Request::Get { path }).await?;
    let Reply::Ready { size } = reply(&mut rx).await? else {
        return Err("unexpected reply".into());
    };
    let dir = local.parent().ok_or("invalid destination")?;
    let name = format!(".gwshell-{}.part", uuid::Uuid::new_v4());
    let (mut file, temporary) = create_unique(dir, &name).await?;
    let mut partial = Partial(Some(temporary.clone()));
    copy(&mut rx, &mut file, size, progress).await?;
    file.sync_all().await.map_err(|e| e.to_string())?;
    drop(file);
    tokio::fs::rename(&temporary, local)
        .await
        .map_err(|e| e.to_string())?;
    partial.0 = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::link::tests::connected_pair;

    #[tokio::test]
    async fn files_go_both_ways_without_replacing_anything() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(host.connection.clone(), true, None));
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let content: Vec<u8> = (0..700_000u32).map(|i| i as u8).collect();
        let source = here.path().join("报告 v1.txt");
        std::fs::write(&source, &content).unwrap();
        let dir = there.path().to_str().unwrap().to_string();

        let seen = AtomicU64::new(0);
        let progress = |n| seen.store(n, Ordering::Relaxed);
        for _ in 0..2 {
            upload(&controller.connection, &source, dir.clone(), &progress)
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
        download(&controller.connection, path, &target, &|_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), content);
        let missing = download(
            &controller.connection,
            "/no/such/file".into(),
            &target,
            &|_| {},
        );
        assert!(missing.await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), content, "left alone");
        assert_eq!(std::fs::read_dir(here.path()).unwrap().count(), 2);
        serving.abort();
    }

    #[tokio::test]
    async fn folders_go_both_ways_without_following_links() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(host.connection.clone(), true, None));
        let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = here.path().join("project");
        std::fs::create_dir_all(project.join("src/empty")).unwrap();
        std::fs::write(project.join("a.txt"), b"aaa").unwrap();
        std::fs::write(project.join("src/b.txt"), b"bb").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&project, project.join("loop")).unwrap();

        let dir = there.path().to_str().unwrap().to_string();
        let seen = AtomicU64::new(0);
        let progress = |n| seen.store(n, Ordering::Relaxed);
        let top = upload(&controller.connection, &project, dir, &progress)
            .await
            .unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), 5);
        assert!(!Path::new(&top).join("loop").exists());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&top, Path::new(&top).join("loop")).unwrap();

        // The name is taken here, so the copy gets a number.
        download_dir(
            &controller.connection,
            top,
            "project",
            here.path(),
            &progress,
        )
        .await
        .unwrap();
        let copy = here.path().join("project (1)");
        assert_eq!(std::fs::read(copy.join("a.txt")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(copy.join("src/b.txt")).unwrap(), b"bb");
        assert!(copy.join("src/empty").is_dir());
        assert!(!copy.join("loop").exists());
        serving.abort();
    }

    #[tokio::test]
    async fn copied_files_reach_the_other_clipboard() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(host.connection.clone(), true, None));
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
        let serving = tokio::spawn(serve(host.connection.clone(), false, None));
        let error = list_remote(&controller.connection, None).await.unwrap_err();
        assert_eq!(error, FILES_DISABLED);
        serving.abort();
    }

    #[tokio::test]
    async fn an_interrupted_upload_leaves_nothing_behind() {
        let (controller, host, _endpoints) = connected_pair().await;
        let serving = tokio::spawn(serve(host.connection.clone(), true, None));
        let there = tempfile::tempdir().unwrap();
        let request = Request::Put {
            dir: there.path().to_str().unwrap().into(),
            name: "half.bin".into(),
            size: 1000,
        };
        let (mut tx, mut rx) = open(&controller.connection, &request).await.unwrap();
        reply(&mut rx).await.unwrap();
        tx.write_all(&[1; 10]).await.unwrap();
        tx.finish().unwrap();
        assert!(reply(&mut rx).await.is_err());
        assert_eq!(std::fs::read_dir(there.path()).unwrap().count(), 0);
        serving.abort();
    }

    #[test]
    fn names_cannot_leave_the_directory() {
        for name in ["", ".", "..", "../x", "a/b", "a\\b", "C:x", "a\0b"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
        assert!(check_name("..x 报告.tar.gz").is_ok());
    }
}
