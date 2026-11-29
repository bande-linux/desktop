use std::io;
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use crate::host::Host;

/// Copies both ways between the two ends until each has said all it will.
pub fn relay(unix: UnixStream, tcp: TcpStream) {
    let (unix_read, tcp_read) = match (unix.try_clone(), tcp.try_clone()) {
        (Ok(unix_read), Ok(tcp_read)) => (unix_read, tcp_read),
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!("cannot pass a connection on: {error}");
            return;
        }
    };
    let up = thread::Builder::new()
        .name("relay".to_owned())
        .spawn(move || {
            if let Err(error) = io::copy(&mut &unix_read, &mut &tcp) {
                tracing::debug!("a connection ended: {error}");
            }
            if let Err(error) = tcp.shutdown(Shutdown::Write) {
                tracing::debug!("a connection had already ended: {error}");
            }
        });
    if let Err(error) = io::copy(&mut &tcp_read, &mut &unix) {
        tracing::debug!("a connection ended: {error}");
    }
    if let Err(error) = unix.shutdown(Shutdown::Write) {
        tracing::debug!("a connection had already ended: {error}");
    }
    match up {
        Ok(up) => {
            if up.join().is_err() {
                tracing::warn!("a connection stopped");
            }
        }
        Err(error) => tracing::warn!("cannot pass a connection on: {error}"),
    }
}

fn pass_on(connection: UnixStream, host: &Host) {
    match TcpStream::connect((host.name.as_str(), host.port)) {
        Ok(tcp) => relay(connection, tcp),
        Err(error) => tracing::warn!("cannot reach {host}: {error}"),
    }
}

/// Connects each connection the sandbox makes to its model's host, and nowhere else.
pub fn serve(
    listener: UnixListener,
    host: Host,
    first: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let mut first = Some(first);
    thread::Builder::new()
        .name("proxy".to_owned())
        .spawn(move || {
            for connection in listener.incoming() {
                let connection = match connection {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!("the proxy stopped: {error}");
                        return;
                    }
                };
                if let Some(first) = first.take() {
                    first();
                }
                let host = host.clone();
                let passed = thread::Builder::new()
                    .name("connection".to_owned())
                    .spawn(move || pass_on(connection, &host));
                if let Err(error) = passed {
                    tracing::warn!("cannot pass a connection on: {error}");
                }
            }
        })?;
    Ok(())
}
