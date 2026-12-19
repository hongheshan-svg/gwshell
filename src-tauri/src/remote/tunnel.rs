//! Ports of the host's network opened on the controller. Each connection lasts
//! as long as its stream, which is opened through `bulk`.

use iroh::endpoint::{Connection, RecvStream, SendStream};
use std::time::Duration;
use tokio::io::{copy_bidirectional, join};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        let terminal = bulk::open_terminal(connection, "key", None, (80, 24)).await;
        assert_eq!(terminal.err().as_deref(), Some(bulk::SHELL_DISABLED));
    }
}
