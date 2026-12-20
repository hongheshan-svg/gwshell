//! Terminals on the host. A broken connection does not end one: the program
//! runs on for a while, and whoever comes back continues where they were cut
//! off. Anything else that ends the session ends its terminals at once.

use super::{bulk, link};
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream};
use iroh::EndpointId;
use parking_lot::{Condvar, Mutex};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, Notify};

const MAX_INPUT: usize = 64 * 1024;
/// Output is passed on at most this often; see `pty.rs` for why.
const OUTPUT_PACE: Duration = Duration::from_millis(8);
/// How long a program waits for its user after a broken connection.
const KEEP_FOR: Duration = Duration::from_secs(10 * 60);
/// Output that can be shown again, or for the first time, after that.
const KEPT: usize = 1024 * 1024;
/// More than this on its way slows the program down. Less than `KEPT`.
const MAX_UNSENT: u64 = 256 * 1024;
const PIECE: usize = 64 * 1024;
/// How long someone who replaced their own old connection counts as back.
const RETURNING_FOR: Duration = Duration::from_secs(10);
/// There is nothing to come back to.
pub const GONE: &str = "terminal_gone";

const DATA: u8 = 0;
const RESIZE: u8 = 1;

/// What the controller sends to a terminal.
#[derive(Debug, PartialEq, Eq)]
pub enum TerminalInput {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

impl TerminalInput {
    async fn write(&self, tx: &mut SendStream) -> Result<(), String> {
        let (kind, body) = match self {
            Self::Data(data) => (DATA, data.clone()),
            Self::Resize { cols, rows } => {
                (RESIZE, [cols.to_be_bytes(), rows.to_be_bytes()].concat())
            }
        };
        let mut frame = vec![kind];
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        tx.write_all(&frame).await.map_err(|e| e.to_string())
    }

    async fn read(rx: &mut RecvStream) -> Result<Self, String> {
        let kind = rx.read_u8().await.map_err(|e| e.to_string())?;
        let len = rx.read_u32().await.map_err(|e| e.to_string())? as usize;
        if len > MAX_INPUT {
            return Err("terminal input too large".into());
        }
        let mut body = vec![0; len];
        rx.read_exact(&mut body).await.map_err(|e| e.to_string())?;
        match (kind, body.as_slice()) {
            (DATA, _) => Ok(Self::Data(body)),
            (RESIZE, [a, b, c, d]) => Ok(Self::Resize {
                cols: u16::from_be_bytes([*a, *b]),
                rows: u16::from_be_bytes([*c, *d]),
            }),
            _ => Err("unknown terminal message".into()),
        }
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols: cols.clamp(2, 1000),
        rows: rows.clamp(1, 1000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// What a program printed lately. Positions count from its start.
#[derive(Default)]
struct Output {
    recent: VecDeque<u8>,
    end: u64,
    /// How much has been sent; none while nobody is there to read it.
    sent: Option<u64>,
    /// Counts who reads it, as the last one may not know yet that they lost it.
    reader: u64,
    over: bool,
}

impl Output {
    fn start(&self) -> u64 {
        self.end - self.recent.len() as u64
    }
}

#[derive(Default)]
struct Screen {
    output: Mutex<Output>,
    /// There is room for more output.
    room: Condvar,
    news: Notify,
}

impl Screen {
    /// Blocks while the reader is far behind. Without one, the oldest goes.
    fn push(&self, data: &[u8]) -> bool {
        let mut output = self.output.lock();
        while !output.over && output.sent.is_some_and(|s| output.end - s > MAX_UNSENT) {
            self.room.wait(&mut output);
        }
        if output.over {
            return false;
        }
        output.recent.extend(data);
        output.end += data.len() as u64;
        let excess = output.recent.len().saturating_sub(KEPT);
        output.recent.drain(..excess);
        drop(output);
        self.news.notify_one();
        true
    }

    fn finish(&self) {
        self.output.lock().over = true;
        self.room.notify_all();
        self.news.notify_one();
    }

    /// What comes next for this reader; nothing once there is no more.
    async fn next(&self, reader: u64) -> Option<Vec<u8>> {
        loop {
            {
                let output = self.output.lock();
                let sent = output.sent.filter(|_| output.reader == reader)?;
                if sent < output.end {
                    let from = (sent - output.start()) as usize;
                    let to = output.recent.len().min(from + PIECE);
                    return Some(output.recent.range(from..to).copied().collect());
                }
                if output.over {
                    return None;
                }
            }
            self.news.notified().await;
        }
    }

    fn sent(&self, reader: u64, count: usize) {
        let mut output = self.output.lock();
        if output.reader == reader {
            output.sent = output.sent.map(|sent| sent + count as u64);
            self.room.notify_all();
        }
    }
}

/// A program in a terminal of its own, ended when this is dropped.
struct Shell {
    input: mpsc::Sender<TerminalInput>,
    screen: Arc<Screen>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.killer.kill();
        self.screen.finish();
    }
}

impl Shell {
    /// Blocks while the program starts.
    fn start(command: CommandBuilder, cols: u16, rows: u16) -> Result<Self, String> {
        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .map_err(|e| e.to_string())?;
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| e.to_string())?;
        // While this end is open, the output would never end.
        drop(pair.slave);
        let killer = child.clone_killer();
        let master: Box<dyn MasterPty + Send> = pair.master;
        let mut writer = master.take_writer().map_err(|e| e.to_string())?;
        let mut reader = master.try_clone_reader().map_err(|e| e.to_string())?;
        let (input, mut typed) = mpsc::channel(64);
        let screen = Arc::new(Screen::default());
        let printed = screen.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            while let Ok(got @ 1..) = reader.read(&mut buffer) {
                if !printed.push(&buffer[..got]) {
                    break;
                }
            }
            printed.finish();
        });
        std::thread::spawn(move || {
            while let Some(message) = typed.blocking_recv() {
                let result = match message {
                    TerminalInput::Data(data) => {
                        writer.write_all(&data).and_then(|()| writer.flush())
                    }
                    TerminalInput::Resize { cols, rows } => {
                        let _ = master.resize(size(cols, rows));
                        Ok(())
                    }
                };
                if result.is_err() {
                    break;
                }
            }
        });
        let rest = screen.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            // Windows keeps the output open after the program ended.
            loop {
                let before = rest.output.lock().end;
                std::thread::sleep(Duration::from_millis(300));
                let output = rest.output.lock();
                let waiting = output.sent.is_some_and(|sent| sent < output.end);
                if output.over || (output.end == before && !waiting) {
                    break;
                }
            }
            rest.finish();
        });
        Ok(Self {
            input,
            screen,
            killer,
        })
    }
}

/// Who started a terminal, and what they call it.
type Owner = (EndpointId, String);

static SHELLS: Mutex<Vec<(Owner, Arc<Shell>)>> = Mutex::new(Vec::new());
static RETURNING: Mutex<Vec<(EndpointId, Instant)>> = Mutex::new(Vec::new());

fn find(owner: &Owner) -> Option<Arc<Shell>> {
    let shells = SHELLS.lock();
    let found = shells.iter().find(|(whose, _)| whose == owner);
    found.map(|(_, shell)| shell.clone())
}

fn end(shell: &Arc<Shell>) {
    let mut shells = SHELLS.lock();
    let at = shells.iter().position(|(_, open)| Arc::ptr_eq(open, shell));
    let ended = at.map(|at| shells.swap_remove(at));
    drop(shells);
    drop(ended);
}

/// Close a connection because its user is back with a new one.
pub fn replace(old: &Connection) {
    let mut returning = RETURNING.lock();
    returning.retain(|(_, at)| at.elapsed() < RETURNING_FOR);
    returning.push((old.remote_id(), Instant::now()));
    drop(returning);
    old.close(0u32.into(), b"replaced");
}

/// End what waits for somebody to come back: they are no longer welcome.
pub fn forget() {
    RETURNING.lock().clear();
    let mut gone = Vec::new();
    SHELLS.lock().retain(|(_, shell)| {
        let waiting = shell.screen.output.lock().sent.is_none();
        if waiting {
            gone.push(shell.clone());
        }
        !waiting
    });
}

/// Whether its user will be back, or is already, after this connection ended.
pub fn may_come_back(connection: &Connection) -> bool {
    match connection.close_reason() {
        Some(ConnectionError::ApplicationClosed(close)) => close.reason == link::COMING_BACK,
        // Only this side knows why it did that.
        Some(ConnectionError::LocallyClosed) => {
            let returning = RETURNING.lock();
            let peer = connection.remote_id();
            let back =
                |(who, at): &(EndpointId, Instant)| *who == peer && at.elapsed() < RETURNING_FOR;
            returning.iter().any(back)
        }
        _ => link::is_broken(connection),
    }
}

/// A terminal with someone at it.
pub struct Attached {
    shell: Arc<Shell>,
    connection: Connection,
    reader: u64,
    /// Where its output continues.
    pub from: u64,
}

impl Attached {
    fn new(shell: Arc<Shell>, connection: &Connection, seen: u64) -> Self {
        let mut output = shell.screen.output.lock();
        output.reader += 1;
        let from = seen.clamp(output.start(), output.end);
        output.sent = Some(from);
        let reader = output.reader;
        drop(output);
        Self {
            shell,
            connection: connection.clone(),
            reader,
            from,
        }
    }

    /// Connect the program to the controller until either ends.
    pub async fn run(self, tx: &mut SendStream, rx: &mut RecvStream) {
        let input = self.shell.input.clone();
        let typing = async {
            while let Ok(message) = TerminalInput::read(rx).await {
                if input.send(message).await.is_err() {
                    break;
                }
            }
            // Nothing more to type into, but there may be more to read.
            if input.is_closed() {
                std::future::pending::<()>().await;
            }
        };
        let screen = &self.shell.screen;
        let printing = async {
            while let Some(data) = screen.next(self.reader).await {
                if tx.write_all(&data).await.is_err() {
                    break;
                }
                screen.sent(self.reader, data.len());
            }
        };
        tokio::select! {
            () = typing => {}
            () = printing => {}
        }
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut output = self.shell.screen.output.lock();
        if output.reader != self.reader {
            return;
        }
        output.sent = None;
        drop(output);
        self.shell.screen.room.notify_all();
        let runtime = tokio::runtime::Handle::try_current();
        let (true, Ok(runtime)) = (may_come_back(&self.connection), runtime) else {
            end(&self.shell);
            return;
        };
        let (shell, reader) = (Arc::downgrade(&self.shell), self.reader);
        runtime.spawn(async move {
            tokio::time::sleep(KEEP_FOR).await;
            if let Some(shell) = shell.upgrade() {
                if shell.screen.output.lock().reader == reader {
                    end(&shell);
                }
            }
        });
    }
}

/// Host side: start a terminal, or return to one after having `seen` so much.
pub async fn open(
    connection: &Connection,
    key: Option<String>,
    seen: Option<u64>,
    (cols, rows): (u16, u16),
    command: impl FnOnce() -> CommandBuilder + Send + 'static,
) -> Result<Attached, String> {
    let key = key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if key.len() > 64 {
        return Err("invalid terminal".into());
    }
    let owner = (connection.remote_id(), key);
    if let Some(seen) = seen {
        let shell = find(&owner).ok_or(GONE)?;
        let attached = Attached::new(shell, connection, seen);
        let resize = TerminalInput::Resize { cols, rows };
        let _ = attached.shell.input.try_send(resize);
        return Ok(attached);
    }
    let shell = tokio::task::spawn_blocking(move || Shell::start(command(), cols, rows))
        .await
        .map_err(|e| e.to_string())??;
    let shell = Arc::new(shell);
    let mut shells = SHELLS.lock();
    if shells.iter().any(|(whose, _)| *whose == owner) {
        return Err("this terminal is already open".into());
    }
    shells.push((owner, shell.clone()));
    drop(shells);
    Ok(Attached::new(shell, connection, 0))
}

enum Ending {
    /// The program, or the one who used it, is done.
    Done,
    Lost,
}

/// A terminal as the controller knows it.
struct Remote {
    key: String,
    seen: u64,
    size: (u16, u16),
}

impl Remote {
    /// Pass everything on until the program, the user or the line is gone.
    async fn drive(
        &mut self,
        stream: bulk::Terminal,
        typed: &mut mpsc::Receiver<TerminalInput>,
        show: &(impl Fn(Vec<u8>) -> bool + Send + Sync),
    ) -> Ending {
        let (mut tx, mut rx) = (stream.tx, stream.rx);
        let Self { seen, size, .. } = self;
        *seen = stream.from;
        let typing = async {
            while let Some(message) = typed.recv().await {
                if let TerminalInput::Resize { cols, rows } = message {
                    *size = (cols, rows);
                }
                if message.write(&mut tx).await.is_err() {
                    // The output tells why, and may not have ended yet.
                    std::future::pending::<()>().await;
                }
            }
        };
        let printing = async {
            let mut buffer = vec![0u8; PIECE];
            loop {
                match rx.read(&mut buffer).await {
                    Ok(Some(got)) => {
                        *seen += got as u64;
                        if !show(buffer[..got].to_vec()) {
                            return Ending::Done;
                        }
                    }
                    Ok(None) => return Ending::Done,
                    Err(_) => return Ending::Lost,
                }
                tokio::time::sleep(OUTPUT_PACE).await;
            }
        };
        let ending = tokio::select! {
            () = typing => Ending::Done,
            ending = printing => ending,
        };
        let _ = tx.finish();
        ending
    }

    /// Wait for a new connection and continue there. What is typed meanwhile
    /// is lost, as nobody would see what it does.
    async fn come_back(
        &mut self,
        reach: &(impl Fn() -> Option<Connection> + Send + Sync),
        typed: &mut mpsc::Receiver<TerminalInput>,
    ) -> Option<bulk::Terminal> {
        let deadline = tokio::time::Instant::now() + KEEP_FOR;
        while tokio::time::Instant::now() < deadline {
            loop {
                match typed.try_recv() {
                    Ok(TerminalInput::Resize { cols, rows }) => self.size = (cols, rows),
                    Ok(TerminalInput::Data(_)) => {}
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => return None,
                }
            }
            if let Some(connection) = reach().filter(|c| c.close_reason().is_none()) {
                let opened =
                    bulk::open_terminal(&connection, &self.key, Some(self.seen), self.size);
                match opened.await {
                    Ok(stream) => return Some(stream),
                    Err(e) if e == GONE || e == bulk::SHELL_DISABLED => return None,
                    Err(_) => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        None
    }
}

/// Controller side: open a terminal. `show` gets its output, then an empty
/// piece once it has ended. Dropping the sender ends it. `reach` gives the
/// connection to the host as it is now.
pub async fn run(
    reach: impl Fn() -> Option<Connection> + Send + Sync + 'static,
    size: (u16, u16),
    show: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
) -> Result<mpsc::Sender<TerminalInput>, String> {
    let connection = reach().ok_or("not connected")?;
    let mut remote = Remote {
        key: uuid::Uuid::new_v4().to_string(),
        seen: 0,
        size,
    };
    let mut stream = bulk::open_terminal(&connection, &remote.key, None, size).await?;
    let (input, mut typed) = mpsc::channel::<TerminalInput>(256);
    tokio::spawn(async move {
        loop {
            // Older hosts end it with the connection.
            let kept = stream.kept;
            let ending = remote.drive(stream, &mut typed, &show).await;
            if !kept || matches!(ending, Ending::Done) {
                break;
            }
            match remote.come_back(&reach, &mut typed).await {
                Some(next) => stream = next,
                None => break,
            }
        }
        show(Vec::new());
    });
    Ok(input)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::remote::{link::tests::connected_pair, protocol::ALPN};

    /// A plain shell: the user's own may be slow or chatty.
    async fn serve(connection: Connection) {
        while let Ok((mut tx, mut rx)) = connection.accept_bi().await {
            let connection = connection.clone();
            tokio::spawn(async move {
                let shell = || CommandBuilder::new("/bin/sh");
                let _ = bulk::answer_terminal(&connection, &mut tx, &mut rx, shell).await;
                let _ = tx.finish();
                let _ = tx.stopped().await;
            });
        }
    }

    struct Viewer(mpsc::UnboundedReceiver<Vec<u8>>, String);

    impl Viewer {
        /// Read until this shows up; none means until the end.
        async fn until(&mut self, text: Option<&str>) {
            let read = async {
                while !text.is_some_and(|text| self.1.contains(text)) {
                    let data = self.0.recv().await.expect("the terminal is gone");
                    if data.is_empty() {
                        assert!(text.is_none(), "ended: {}", self.1);
                        return;
                    }
                    self.1.push_str(&String::from_utf8_lossy(&data));
                }
            };
            let read = tokio::time::timeout(Duration::from_secs(20), read).await;
            assert!(read.is_ok(), "waiting for {text:?}: {}", self.1);
        }
    }

    type Line = Arc<Mutex<Option<Connection>>>;

    async fn start(line: &Line) -> (mpsc::Sender<TerminalInput>, Viewer) {
        let (shown, screen) = mpsc::unbounded_channel();
        let reach = line.clone();
        let show = move |data| shown.send(data).is_ok();
        let input = run(move || reach.lock().clone(), (80, 24), show);
        (input.await.unwrap(), Viewer(screen, String::new()))
    }

    async fn type_in(input: &mpsc::Sender<TerminalInput>, text: &str) {
        let data = TerminalInput::Data(text.as_bytes().to_vec());
        input.send(data).await.unwrap();
    }

    #[tokio::test]
    async fn a_terminal_runs_commands_and_reports_its_end() {
        let (controller, host, _endpoints) = connected_pair().await;
        tokio::spawn(serve(host.connection.clone()));
        let line = Arc::new(Mutex::new(Some(controller.connection.clone())));
        let (input, mut viewer) = start(&line).await;
        let (cols, rows) = (111, 22);
        let resize = TerminalInput::Resize { cols, rows };
        input.send(resize).await.unwrap();
        type_in(&input, "stty size; exit\n").await;
        viewer.until(None).await;
        assert!(viewer.1.contains("22 111"), "{}", viewer.1);
    }

    #[tokio::test]
    async fn a_terminal_outlasts_only_a_broken_connection() {
        let (controller, host, endpoints) = connected_pair().await;
        tokio::spawn(serve(host.connection.clone()));
        let line = Arc::new(Mutex::new(Some(controller.connection.clone())));
        let (input, mut viewer) = start(&line).await;
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("flag").display().to_string();
        // Split, so that the echo of the command does not look like output.
        let job = format!("echo be''fore; while [ ! -e {flag} ]; do sleep 0.1; done; echo mean''while; echo $((6*7))x\n");
        type_in(&input, &job).await;
        viewer.until(Some("before")).await;

        // The line breaks, and the command goes on with nobody there.
        line.lock().take();
        replace(&host.connection);
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(&flag, "").unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!viewer.1.contains("meanwhile"));

        let reconnect = || async {
            let address = endpoints[1].addr();
            let (ours, theirs) = tokio::join!(endpoints[0].connect(address, ALPN), async {
                endpoints[1].accept().await.unwrap().await.unwrap()
            });
            (ours.unwrap(), theirs)
        };
        let (ours, theirs) = reconnect().await;
        tokio::spawn(serve(theirs.clone()));
        *line.lock() = Some(ours);
        viewer.until(Some("42x")).await;
        type_in(&input, "echo af''ter\n").await;
        viewer.until(Some("after")).await;
        for once in ["before", "meanwhile", "after"] {
            assert_eq!(viewer.1.matches(once).count(), 1, "{}", viewer.1);
        }

        // The host's user sends the visitor away: nothing is left to find.
        RETURNING.lock().clear();
        line.lock().take();
        theirs.close(0u32.into(), b"disconnected by host");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (ours, theirs) = reconnect().await;
        tokio::spawn(serve(theirs));
        *line.lock() = Some(ours);
        viewer.until(None).await;
    }

    #[test]
    fn without_a_reader_the_oldest_output_goes() {
        let screen = Screen::default();
        for _ in 0..KEPT / 1000 + 5 {
            assert!(screen.push(&[b'x'; 1000]));
        }
        let output = screen.output.lock();
        assert_eq!(output.recent.len(), KEPT);
        assert_eq!(output.start(), output.end - KEPT as u64);
        drop(output);
        screen.finish();
        assert!(!screen.push(b"late"));
    }
}
