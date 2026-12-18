//! A mature FTP server built on `libunftp`, exposed with the same small
//! interface as the in-house [`Server`]: bind once, report the address, and
//! stop on request. `libunftp` speaks the whole FTP protocol — timestamps in
//! listings, SIZE, MDTM, MLSD, passive mode — which the hand-written server
//! only partly covered.
//!
//! The server runs on its own Tokio runtime in a background thread, the way
//! the SFTP server does, so the recovery's main loop stays synchronous. A
//! watch channel carries the stop signal into that runtime.

use crate::{Authenticator, Outcome};
use anyhow::{Context, Result};
use async_trait::async_trait;
use libunftp::auth::{AuthenticationError, Credentials, DefaultUser};
use libunftp::{options, Server as UnftpServer};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use tokio::sync::watch;
use unftp_sbe_fs::ServerExt;

/// Adapts the recovery's synchronous login check to libunftp's async one.
/// The root libunftp serves is fixed when the server is built, so a passing
/// login only needs to say "allow"; per-user roots are not used here.
struct Gate<A>(A);

impl<A> fmt::Debug for Gate<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Gate")
    }
}

#[async_trait]
impl<A: Authenticator> libunftp::auth::Authenticator<DefaultUser> for Gate<A> {
    async fn authenticate(&self, user: &str, creds: &Credentials) -> Result<DefaultUser, AuthenticationError> {
        let password = creds.password.as_deref().unwrap_or("");
        match self.0.authenticate(user, password) {
            Outcome::Allow { .. } => Ok(DefaultUser),
            Outcome::Deny => Err(AuthenticationError::BadPassword),
        }
    }
}

/// An FTP server listening until told to stop.
pub struct Server {
    addr: SocketAddr,
    stop: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Bind `addr` and serve files under `root`, checking logins with `auth`.
    /// The port is bound before this returns so the caller can report it at
    /// once. `stop()` ends the server and joins its thread.
    pub fn start<A: Authenticator>(addr: SocketAddr, root: PathBuf, auth: A) -> Result<Server> {
        // Bind a probe to learn the address (port 0 picks a free one for the
        // tests), then release it so libunftp can bind the same port itself.
        let probe = std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
        let addr = probe.local_addr().context("read the FTP address")?;
        drop(probe);

        let (stop, watch_rx) = watch::channel(false);
        let gate = Arc::new(Gate(auth));
        let thread = thread::Builder::new().name("ftp".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            runtime.block_on(async move {
                let mut rx = watch_rx.clone();
                let shutdown = async move {
                    // Resolve when the main loop tells us to stop.
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                    options::Shutdown::new().grace_period(std::time::Duration::from_secs(2))
                };
                let server = UnftpServer::with_fs(root)
                    .authenticator(gate)
                    .passive_ports(20000..20010)
                    .shutdown_indicator(shutdown)
                    .build();
                let Ok(server) = server else { return };
                let _ = server.listen(addr.to_string()).await;
            });
        })?;

        // Wait until libunftp is actually accepting before returning, so the
        // caller can use the address at once without racing the runtime's
        // start-up. The probe connection is harmless: libunftp sees a client
        // that immediately goes away.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(100)).is_ok() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow::anyhow!("FTP server did not start listening"));
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(Server { addr, stop, thread: Some(thread) })
    }

    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Ask the server to stop and wait for its thread to finish.
    pub fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    fn allow(_user: &str, password: &str) -> Outcome {
        if password == "123456" {
            Outcome::Allow { root: PathBuf::from("/") }
        } else {
            Outcome::Deny
        }
    }

    struct FtpClient {
        control: BufReader<TcpStream>,
    }

    impl FtpClient {
        fn connect(addr: SocketAddr) -> FtpClient {
            let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            FtpClient { control: BufReader::new(stream) }
        }

        fn read(&mut self) -> String {
            let mut line = String::new();
            self.control.read_line(&mut line).unwrap();
            line
        }

        fn send(&mut self, cmd: &str) -> String {
            self.control.get_mut().write_all(format!("{cmd}\r\n").as_bytes()).unwrap();
            self.read()
        }

        fn passive_data(&mut self) -> TcpStream {
            let reply = self.send("PASV");
            assert!(reply.starts_with("227"), "PASV reply: {reply}");
            let inside = reply.split('(').nth(1).unwrap().split(')').next().unwrap();
            let n: Vec<u16> = inside.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            let port = n[4] * 256 + n[5];
            let host = format!("{}.{}.{}.{}", n[0], n[1], n[2], n[3]);
            TcpStream::connect((host, port)).unwrap()
        }
    }

    #[test]
    fn libunftp_serves_listings_with_times_and_size() {
        let dir = std::env::temp_dir().join(format!("skyward-unftp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("note.txt"), b"hello").unwrap();

        let server = Server::start("127.0.0.1:0".parse().unwrap(), dir.clone(), allow).unwrap();
        let mut client = FtpClient::connect(server.local_addr());
        assert!(client.read().starts_with("220"));
        assert!(client.send("USER anyone").starts_with("331"));
        assert!(client.send("PASS wrong").starts_with("530"), "wrong password refused");
        assert!(client.send("USER anyone").starts_with("331"));
        assert!(client.send("PASS 123456").starts_with("230"), "right password accepted");
        assert!(client.send("TYPE I").starts_with("200"));

        // SIZE must answer with 213, not an error the client flags.
        let size = client.send("SIZE note.txt");
        assert!(size.starts_with("213"), "SIZE reply: {size:?}");
        assert!(size.trim().ends_with("5"), "SIZE reply: {size:?}");

        // LIST must carry a timestamp, the thing clients show as file time.
        let mut data = client.passive_data();
        assert!(client.send("LIST").starts_with("150"));
        let mut body = String::new();
        data.read_to_string(&mut body).unwrap();
        assert!(client.read().starts_with("226"));
        assert!(body.contains("note.txt"), "LIST names the file: {body:?}");
        // A standard listing has a month like Jan..Dec and an HH:MM time.
        let has_time = body.lines().any(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            parts.len() >= 8 && parts.iter().any(|p| p.contains(':'))
        });
        assert!(has_time, "LIST carries a timestamp: {body:?}");

        client.send("QUIT");
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
