//! Terminals on the host, and ports of its network opened on the controller.
//! Either lasts as long as its stream, which is opened through `bulk`.

use iroh::endpoint::{Connection, RecvStream, SendStream};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::time::Duration;
use tokio::io::{copy_bidirectional, join, AsyncReadExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INPUT: usize = 64 * 1024;
/// Output is passed on at most this often; see `pty.rs` for why.
const OUTPUT_PACE: Duration = Duration::from_millis(8);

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

/// A program in a terminal of its own, ended when this is dropped.
pub struct Shell {
    input: mpsc::Sender<TerminalInput>,
    output: mpsc::Receiver<Vec<u8>>,
    exited: tokio::sync::oneshot::Receiver<()>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.killer.kill();
    }
}

impl Shell {
    /// Blocks while the program starts.
    pub fn start(command: CommandBuilder, cols: u16, rows: u16) -> Result<Self, String> {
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
        // Bounded, so a flood of output slows the program, not us.
        let (printed, output) = mpsc::channel(16);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            while let Ok(got @ 1..) = reader.read(&mut buffer) {
                if printed.blocking_send(buffer[..got].to_vec()).is_err() {
                    break;
                }
            }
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
        let (exit, exited) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = exit.send(());
        });
        Ok(Self {
            input,
            output,
            exited,
            killer,
        })
    }

    /// Host side: connect the program to the controller until either ends.
    pub async fn attach(mut self, tx: &mut SendStream, rx: &mut RecvStream) {
        let input = self.input.clone();
        let typing = async {
            while let Ok(message) = TerminalInput::read(rx).await {
                if input.send(message).await.is_err() {
                    break;
                }
            }
        };
        let printing = async {
            let mut running = true;
            loop {
                let data = tokio::select! {
                    data = self.output.recv() => data,
                    _ = &mut self.exited, if running => {
                        running = false;
                        continue;
                    }
                    // Windows keeps the output open after the program ended.
                    () = tokio::time::sleep(Duration::from_millis(300)), if !running => None,
                };
                let Some(data) = data else { break };
                if tx.write_all(&data).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = typing => {}
            () = printing => {}
        }
    }
}

/// Controller side: run a terminal's stream. `show` gets its output, then an
/// empty piece once it has ended. Dropping the sender ends the terminal.
pub fn drive_terminal(
    mut tx: SendStream,
    mut rx: RecvStream,
    show: impl Fn(Vec<u8>) -> bool + Send + Sync + 'static,
) -> mpsc::Sender<TerminalInput> {
    let (input, mut typed) = mpsc::channel::<TerminalInput>(256);
    tokio::spawn(async move {
        let typing = async {
            while let Some(message) = typed.recv().await {
                if message.write(&mut tx).await.is_err() {
                    break;
                }
            }
        };
        let printing = async {
            let mut buffer = vec![0u8; 64 * 1024];
            while let Ok(Some(got)) = rx.read(&mut buffer).await {
                if !show(buffer[..got].to_vec()) {
                    return;
                }
                tokio::time::sleep(OUTPUT_PACE).await;
            }
        };
        tokio::select! {
            () = typing => {}
            () = printing => {}
        }
        let _ = tx.finish();
        show(Vec::new());
    });
    input
}

/// Host side: reach a port of this computer or its network.
pub async fn dial(host: &str, port: u16) -> Result<TcpStream, String> {
    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| "connection timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

pub async fn splice(tx: &mut SendStream, rx: &mut RecvStream, mut stream: TcpStream) {
    let _ = copy_bidirectional(&mut join(rx, tx), &mut stream).await;
}

/// Controller side: a port on this computer only. The listener lives until
/// the returned task is aborted or the connection ends.
pub async fn forward(
    connection: Connection,
    local_port: u16,
    host: String,
    port: u16,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let listener = TcpListener::bind(("127.0.0.1", local_port))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => "port_in_use".into(),
            _ => e.to_string(),
        })?;
    Ok(tokio::spawn(async move {
        // Aborting the listener also ends what came in through it.
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        // Out of file handles, most likely: do not spin.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let (connection, host) = (connection.clone(), host.clone());
                    clients.spawn(async move {
                        if let Ok((mut tx, mut rx)) =
                            super::bulk::connect_port(&connection, host, port).await
                        {
                            splice(&mut tx, &mut rx, stream).await;
                        }
                    });
                }
                Some(_) = clients.join_next() => {}
                _ = connection.closed() => break,
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::bulk::{self, Rights};
    use crate::remote::link::tests::connected_pair;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_forwarded_port_reaches_the_host_and_stops_on_request() {
        let (controller, host, _endpoints) = connected_pair().await;
        let rights = Rights {
            shell: true,
            ..Default::default()
        };
        tokio::spawn(bulk::serve(
            host.connection.clone(),
            rights,
            None,
            Default::default(),
        ));
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let visits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = visits.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = server.accept().await.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut got = [0; 4];
                if stream.read_exact(&mut got).await.is_ok() {
                    got.reverse();
                    stream.write_all(&got).await.unwrap();
                }
            }
        });
        // Find a free port, then hand it over.
        let spare = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = spare.local_addr().unwrap().port();
        let target = || "127.0.0.1".to_string();
        let connection = controller.connection.clone();
        let taken = forward(connection.clone(), local, target(), port).await;
        assert_eq!(taken.err().as_deref(), Some("port_in_use"));
        drop(spare);

        let task = forward(connection, local, target(), port).await.unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"gnip");

        task.abort();
        let _ = task.await;
        // Another test may have been given the port by now, so being able to
        // connect says nothing; reaching the server would.
        let _late = TcpStream::connect(("127.0.0.1", local)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(visits.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn nothing_opens_unless_the_host_allows_it() {
        let (controller, host, _endpoints) = connected_pair().await;
        let rights = Rights {
            files: true,
            ..Default::default()
        };
        tokio::spawn(bulk::serve(
            host.connection.clone(),
            rights,
            None,
            Default::default(),
        ));
        let connection = &controller.connection;
        let port = bulk::connect_port(connection, "127.0.0.1".into(), 1).await;
        assert_eq!(port.err().as_deref(), Some(bulk::SHELL_DISABLED));
        let terminal = bulk::open_terminal(connection, 80, 24).await;
        assert_eq!(terminal.err().as_deref(), Some(bulk::SHELL_DISABLED));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_terminal_runs_commands_and_reports_its_end() {
        let (controller, host, _endpoints) = connected_pair().await;
        let connection = host.connection.clone();
        tokio::spawn(async move {
            let (mut tx, mut rx) = connection.accept_bi().await.unwrap();
            // A plain shell: the user's own may be slow or chatty.
            let shell = Shell::start(CommandBuilder::new("/bin/sh"), 80, 24).unwrap();
            shell.attach(&mut tx, &mut rx).await;
            let _ = tx.finish();
            let _ = tx.stopped().await;
        });
        let (tx, rx) = controller.connection.open_bi().await.unwrap();
        let (shown, mut screen) = mpsc::unbounded_channel();
        let input = drive_terminal(tx, rx, move |data| shown.send(data).is_ok());
        input
            .send(TerminalInput::Resize {
                cols: 111,
                rows: 22,
            })
            .await
            .unwrap();
        input
            .send(TerminalInput::Data(b"stty size; exit\n".to_vec()))
            .await
            .unwrap();
        let mut all = Vec::new();
        let finished = async {
            while let Some(data) = screen.recv().await {
                if data.is_empty() {
                    return;
                }
                all.extend(data);
            }
        };
        timeout(Duration::from_secs(20), finished).await.unwrap();
        let text = String::from_utf8_lossy(&all);
        assert!(text.contains("22 111"), "{text}");
    }
}
