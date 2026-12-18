//! A small FTP server for a recovery, with the password checked by the
//! program that owns it rather than by this crate.
//!
//! The recovery cannot read the screen lock from the secure world: it can
//! only offer a password to it. So whoever starts this server supplies an
//! [`Authenticator`] that decides what a login means — trying to unlock the
//! data partition, for instance — and gives the folder to serve once it
//! answers yes. This crate speaks just enough FTP to copy files on and off:
//! logging in, listing, downloading and uploading over passive data
//! connections. It brings no async runtime and no TLS: a recovery is
//! a single-user, short-lived place, and the caller opens the port only
//! while a network is up.

pub mod gate;
pub mod sftp;
pub mod unftp;

use anyhow::{Context, Result};

/// A fresh six-digit password, for a data partition that needs no screen
/// lock: the client is told this instead of being told no password is
/// needed. Each digit is drawn from a random byte, rejecting bytes that
/// would bias the range.
pub fn random_code() -> String {
    let mut code = String::with_capacity(6);
    let mut byte = [0u8; 1];
    while code.len() < 6 {
        if getrandom::fill(&mut byte).is_err() {
            // A recovery with no entropy still gets a usable code.
            byte[0] = code.len() as u8;
        }
        if byte[0] < 250 {
            code.push(char::from(b'0' + byte[0] % 10));
        }
    }
    code
}
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// What a login is worth, as the owner of the password decides.
pub enum Outcome {
    /// The login is good; serve this folder as its root.
    Allow { root: PathBuf },
    /// The login is refused.
    Deny,
}

/// Checks a login. The caller implements this over whatever proves the
/// password: a lock to try unlocking, or a password already held in memory.
pub trait Authenticator: Send + Sync + 'static {
    /// Check `user` and `password`. This may take a while — an unlock goes
    /// through scrypt and the secure world — and runs on the connection's
    /// own thread, so other clients are not held up.
    fn authenticate(&self, user: &str, password: &str) -> Outcome;
}

impl<F> Authenticator for F
where
    F: Fn(&str, &str) -> Outcome + Send + Sync + 'static,
{
    fn authenticate(&self, user: &str, password: &str) -> Outcome {
        self(user, password)
    }
}

/// The range of ports a passive data connection may take. A recovery sits
/// behind no firewall of its own, but a client's network may allow only a
/// few ports out; a fixed, small range is easy to open, and is reported to
/// the client in the PASV reply.
const PASV_FIRST: u16 = 20000;
const PASV_LAST: u16 = 20009;

/// An FTP server, listening until told to stop.
pub struct Server {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Bind `addr` and serve `auth` in the background. The port is bound
    /// before this returns, so a caller can report the address at once.
    pub fn start<A: Authenticator>(addr: SocketAddr, auth: A) -> Result<Server> {
        let listener = TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr().context("read the FTP address")?;
        let stop = Arc::new(AtomicBool::new(false));
        let watch = stop.clone();
        let auth = Arc::new(auth);
        let thread = thread::Builder::new().name("ftp".into()).spawn(move || loop {
            if watch.load(Ordering::Relaxed) {
                break;
            }
            match listener.accept() {
                Ok((stream, peer)) => {
                    let auth = auth.clone();
                    let stop = watch.clone();
                    let _ = thread::Builder::new()
                        .name("ftp-client".into())
                        .spawn(move || Session::serve(stream, peer, auth, stop));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        })?;
        Ok(Server { stop, addr, thread: Some(thread) })
    }

    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop listening and let open sessions wind down. Already-running
    /// transfers are not cut short here; each sees the stop flag.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

    /// One client's session: the control connection speaks replies, and each
    /// transfer opens a second, passive data connection.
struct Session<A: Authenticator> {
    input: BufReader<TcpStream>,
    output: TcpStream,
    peer: SocketAddr,
    auth: Arc<A>,
    stop: Arc<AtomicBool>,
    /// The folder this session may touch, set once PASS succeeds.
    root: Option<PathBuf>,
    /// The current folder inside `root`.
    cwd: PathBuf,
    /// Where a PASV command left a listener waiting for the client.
    passive: Option<TcpListener>,
    /// The last TYPE: ASCII (the default) or binary.
    binary: bool,
    /// An offset a REST command set for the next transfer.
    restart: Option<u64>,
    /// The name USER gave, kept until PASS.
    user: Option<String>,
    /// The name RNFR gave, kept until RNTO.
    from: Option<String>,
}

impl<A: Authenticator> Session<A> {
    fn serve(stream: TcpStream, peer: SocketAddr, auth: Arc<A>, stop: Arc<AtomicBool>) {
        let output = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut session = Session {
            input: BufReader::new(stream),
            output,
            peer,
            auth,
            stop,
            root: None,
            cwd: PathBuf::from("/"),
            passive: None,
            binary: false,
            restart: None,
            user: None,
            from: None,
        };
        let _ = session.output.write_all(b"220 Skyward FTP ready\r\n");
        let _ = session.output.flush();
        let mut line = String::new();
        loop {
            if session.stop.load(Ordering::Relaxed) {
                let _ = session.output.write_all(b"421 Service shutting down\r\n");
                let _ = session.output.flush();
                break;
            }
            line.clear();
            let read = match session.input.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            };
            let _ = read;
            let command = line.trim_end_matches(['\r', '\n']);
            let (word, arg) = match command.split_once(' ') {
                Some((w, a)) => (w, a),
                None => (command, ""),
            };
            // Commands are case-insensitive in FTP.
            let upper = word.to_ascii_uppercase();
            if !session.handle(&upper, arg) {
                break;
            }
        }
    }

    /// Reply with a code and a line of text.
    fn reply(&mut self, code: u16, text: &str) -> bool {
        let line = format!("{code} {text}\r\n");
        self.output.write_all(line.as_bytes()).and_then(|_| self.output.flush()).is_ok()
    }

    fn reply_ok(&mut self) -> bool {
        self.reply(200, "OK")
    }

    /// Handle one command; false ends the session.
    fn handle(&mut self, command: &str, arg: &str) -> bool {
        match command {
            "USER" => {
                self.user = Some(arg.to_string());
                self.reply(331, "Password required")
            }
            "PASS" => self.login(arg),
            "QUIT" => {
                let _ = self.reply(221, "Goodbye");
                let _ = self.output.shutdown(Shutdown::Both);
                false
            }
            "SYST" => self.reply(215, "UNIX Type: L8"),
            "FEAT" => {
                self.reply(211, "End")
                    && self.output.write_all(b" SIZE\r\n MDTM\r\n UTF8\r\n").is_ok()
                    && self.output.flush().is_ok()
            }
            "NOOP" | "ABOR" => self.reply_ok(),
            "TYPE" => {
                self.binary = arg.eq_ignore_ascii_case("I");
                self.reply_ok()
            }
            "OPTS" if arg.eq_ignore_ascii_case("UTF8 ON") => self.reply_ok(),
            "PWD" | "XPWD" => {
                let path = self.virtual_path();
                self.reply(257, &format!("\"{}\" is the current directory", path.display()))
            }
            "CWD" | "XCWD" => self.change_dir(arg),
            "CDUP" | "XCUP" => self.change_dir(".."),
            "PASV" => self.passive(),
            // Active mode has the server connect back to the client, which
            // a client behind NAT cannot accept; this recovery serves only
            // passive connections.
            "PORT" => self.reply(502, "Active mode not supported; use PASV"),
            "EPSV" => self.passive(),
            "EPRT" => self.reply(522, "use PORT"),
            "LIST" | "NLST" | "MLSD" => self.list(command, arg),
            "RETR" => self.retrieve(arg),
            "STOR" | "APPE" => self.store(arg, command == "APPE"),
            "SIZE" => self.size(arg),
            "MDTM" => self.mdtm(arg),
            "REST" => self.restart_cmd(arg),
            "DELE" => self.delete(arg),
            "RMD" | "XRMD" => self.remove_dir(arg),
            "MKD" | "XMKD" => self.make_dir(arg),
            "RNFR" => {
                self.from = Some(arg.to_string());
                self.reply(350, "Ready for RNTO")
            }
            "RNTO" => self.rename(arg),
            _ => self.reply(502, "Command not implemented"),
        }
    }

    /// Check the password with the owner of the login. The answer names
    /// the folder to serve; until then no file command works.
    fn login(&mut self, password: &str) -> bool {
        let user = self.user.as_deref().unwrap_or("");
        match self.auth.authenticate(user, password) {
            Outcome::Allow { root } => {
                self.root = Some(root);
                self.cwd = PathBuf::from("/");
                self.reply(230, "Logged in")
            }
            Outcome::Deny => self.reply(530, "Login incorrect"),
        }
    }

    /// The folder the session serves, if logged in.
    fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// The path the client sees, built from the parts of `cwd`.
    fn virtual_path(&self) -> PathBuf {
        let mut path = PathBuf::from("/");
        for part in &self.cwd {
            path.push(part);
        }
        path
    }

    /// Resolve a client path to one on disk, refusing anything that would
    /// climb out of the root. An absolute path is from the root, a relative
    /// one from the current folder.
    fn resolve(&self, name: &str) -> Option<PathBuf> {
        let root = self.root()?;
        let mut out = self.cwd.clone();
        let given = Path::new(name);
        if given.is_absolute() {
            out.clear();
        }
        for part in given.components() {
            match part {
                Component::RootDir => out.clear(),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() {
                        return None;
                    }
                }
                Component::Normal(p) => out.push(p),
                Component::Prefix(_) => return None,
            }
        }
        // `out` may still begin with `/` from the initial cwd; joining an
        // absolute path would drop the root, so strip it first.
        Some(root.join(out.strip_prefix("/").unwrap_or(&out)))
    }

    /// Change folder, as long as it is a folder inside the root.
    fn change_dir(&mut self, name: &str) -> bool {
        let Some(into) = self.resolve(name) else {
            return self.reply(550, "Not a directory");
        };
        if !into.is_dir() {
            return self.reply(550, "Not a directory");
        }
        // Keep only the parts under the root, not the root itself.
        let relative = into.strip_prefix(self.root().unwrap()).unwrap_or(Path::new(""));
        self.cwd = relative.to_path_buf();
        self.reply_ok()
    }

    /// Open a passive data port and tell the client where to connect. The
    /// reply carries the address in the usual h,d,d,d,p,p form.
    fn passive(&mut self) -> bool {
        // Take the first free port in the passive range. A client may open
        // several data connections in a session, so one port can still be
        // in use by a transfer just ended.
        let mut bound = None;
        for port in PASV_FIRST..=PASV_LAST {
            match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)) {
                Ok(l) => {
                    bound = Some(l);
                    break;
                }
                Err(_) => continue,
            }
        }
        let listener = match bound {
            Some(l) => l,
            None => return self.reply(425, "No free passive port"),
        };
        let port = match listener.local_addr() {
            Ok(a) => a.port(),
            Err(_) => return self.reply(425, "Cannot open data port"),
        };
        // Report the address the client reached us on, not 0.0.0.0.
        let host = match self.output.local_addr() {
            Ok(a) => match a.ip() {
                std::net::IpAddr::V4(v) => v.octets(),
                std::net::IpAddr::V6(_) => self.peer.ip().to_string().parse::<Ipv4Addr>().map(|v| v.octets()).unwrap_or([127, 0, 0, 1]),
            },
            Err(_) => [127, 0, 0, 1],
        };
        self.passive = Some(listener);
        let p1 = port >> 8;
        let p0 = port & 0xff;
        self.reply(227, &format!("Entering Passive Mode ({},{},{},{},{},{})", host[0], host[1], host[2], host[3], p1, p0))
    }

    /// Take the passive data connection a PASV command opened.
    fn data_connection(&mut self) -> Option<TcpStream> {
        let listener = self.passive.take()?;
        listener.set_nonblocking(false).ok()?;
        let (stream, _) = listener.accept().ok()?;
        Some(stream)
    }

    /// Guard for commands that need a login. The reply says no, but the
    /// session goes on: a client may still send USER and PASS.
    fn need_login(&mut self) -> bool {
        if self.root.is_some() {
            true
        } else {
            self.reply(530, "Please log in first");
            false
        }
    }

    /// Send a directory listing over the data connection. A plain `LIST`
    /// uses a unix-style line so ordinary FTP clients show names and sizes.
    fn list(&mut self, command: &str, arg: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let target = if arg.is_empty() { PathBuf::from(".") } else { PathBuf::from(arg) };
        let Some(dir) = self.resolve(&target.to_string_lossy()) else {
            return self.reply(550, "Not a directory");
        };
        if !dir.is_dir() {
            return self.reply(550, "Not a directory");
        }
        let names = match fs_read_dir(&dir) {
            Ok(n) => n,
            Err(_) => return self.reply(550, "Cannot list directory"),
        };
        let mut body = Vec::new();
        for (name, meta) in names {
            if command == "MLSD" {
                let kind = if meta.is_dir() { "type=dir" } else { "type=file" };
                body.extend_from_slice(format!("{kind}; {name}\r\n").as_bytes());
            } else if command == "NLST" {
                body.extend_from_slice(format!("{name}\r\n").as_bytes());
            } else {
                let mark = if meta.is_dir() { "d" } else { "-" };
                let size = meta.len();
                body.extend_from_slice(format!("{mark}rw-r--r-- 1 0 0 {size:>12} Jan 01 00:00 {name}\r\n").as_bytes());
            }
        }
        self.reply(150, "Opening data connection")
            && self.send_data(&body)
            && self.reply(226, "Transfer complete")
    }

    /// Send bytes over a data connection just opened, then close it.
    fn send_data(&mut self, body: &[u8]) -> bool {
        let mut stream = match self.data_connection() {
            Some(s) => s,
            None => return self.reply(425, "No data connection") && false,
        };
        let sent = stream.write_all(body).and_then(|_| stream.flush());
        let _ = stream.shutdown(Shutdown::Both);
        sent.is_ok()
    }

    /// Send a file to the client.
    fn retrieve(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let Some(path) = self.resolve(name) else {
            return self.reply(550, "Bad path");
        };
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => return self.reply(550, "File not found"),
        };
        if let Some(offset) = self.restart.take() {
            use std::io::Seek;
            if file.seek(io::SeekFrom::Start(offset)).is_err() {
                return self.reply(550, "Cannot seek");
            }
        }
        let mut stream = match self.data_connection() {
            Some(s) => s,
            None => return self.reply(425, "No data connection") && false,
        };
        if !self.reply(150, "Opening data connection") {
            return false;
        }
        let mut buf = [0u8; 32768];
        let result = loop {
            match file.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = stream.write_all(&buf[..n]) {
                        break Err(e);
                    }
                }
                Err(e) => break Err(e),
            }
        };
        let _ = stream.shutdown(Shutdown::Both);
        if result.is_err() {
            return self.reply(426, "Transfer aborted") && false;
        }
        self.reply(226, "Transfer complete")
    }

    /// Receive a file from the client, writing under the served root.
    fn store(&mut self, name: &str, append: bool) -> bool {
        if !self.need_login() {
            return true;
        }
        let Some(path) = self.resolve(name) else {
            return self.reply(550, "Bad path");
        };
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return self.reply(550, "Cannot make folder");
        }
        let mut file = match std::fs::OpenOptions::new().write(true).create(true).append(append).truncate(!append).open(&path) {
            Ok(f) => f,
            Err(_) => return self.reply(550, "Cannot write file"),
        };
        let mut stream = match self.data_connection() {
            Some(s) => s,
            None => return self.reply(425, "No data connection") && false,
        };
        if !self.reply(150, "Opening data connection") {
            return false;
        }
        let mut buf = [0u8; 32768];
        let result = loop {
            match stream.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = file.write_all(&buf[..n]) {
                        break Err(e);
                    }
                }
                Err(e) => break Err(e),
            }
        };
        let _ = file.flush();
        let _ = stream.shutdown(Shutdown::Both);
        if result.is_err() {
            return self.reply(426, "Transfer aborted") && false;
        }
        self.reply(226, "Transfer complete")
    }

    /// Size of a file, for the SIZE command clients use before RESUME.
    fn size(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        match self.resolve(name).and_then(|p| std::fs::metadata(p).ok()) {
            Some(m) if m.is_file() => self.reply(213, &m.len().to_string()),
            _ => self.reply(550, "File not found"),
        }
    }

    /// Modification time in UTC, for clients that keep timestamps.
    fn mdtm(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let Some(path) = self.resolve(name) else {
            return self.reply(550, "File not found");
        };
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        match modified {
            Some(time) => {
                let secs = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                self.reply(213, &unix_utc(secs))
            }
            None => self.reply(550, "File not found"),
        }
    }

    /// Set the offset for the next REST-based resume.
    fn restart_cmd(&mut self, arg: &str) -> bool {
        match arg.trim().parse::<u64>() {
            Ok(offset) => {
                self.restart = Some(offset);
                self.reply(350, "Restart offset set")
            }
            Err(_) => self.reply(501, "Bad offset"),
        }
    }

    fn delete(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let done = self.resolve(name).is_some_and(|path| std::fs::remove_file(path).is_ok());
        if done { self.reply_ok() } else { self.reply(550, "Cannot delete") }
    }

    fn remove_dir(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let done = self.resolve(name).is_some_and(|path| std::fs::remove_dir(path).is_ok());
        if done { self.reply_ok() } else { self.reply(550, "Cannot remove directory") }
    }

    fn make_dir(&mut self, name: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let done = self.resolve(name).is_some_and(|path| std::fs::create_dir(path).is_ok());
        if done { self.reply(257, "Created") } else { self.reply(550, "Cannot create directory") }
    }

    fn rename(&mut self, to: &str) -> bool {
        if !self.need_login() {
            return true;
        }
        let from = self.from.take();
        let dst = self.resolve(to);
        let done = match (from, dst) {
            (Some(from), Some(dst)) => match self.resolve(&from) {
                Some(src) => std::fs::rename(src, dst).is_ok(),
                None => false,
            },
            _ => return self.reply(503, "Send RNFR first"),
        };
        if done { self.reply_ok() } else { self.reply(550, "Cannot rename") }
    }
}

/// A directory's entries as names and metadata, without pulling in an
/// extra crate for the type of the iterator.
fn fs_read_dir(dir: &Path) -> io::Result<Vec<(String, std::fs::Metadata)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(meta) = entry.metadata() {
            out.push((entry.file_name().to_string_lossy().into_owned(), meta));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Seconds since the epoch as `YYYYMMDDHHMMSS` in UTC, without a time crate.
/// Recovery keeps no time zone files; FTP timestamps are by convention UTC.
fn unix_utc(secs: u64) -> String {
    let days = secs / 86400;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}{m:02}{d:02}{:02}{:02}{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Howard Hinnant's days-to-civil conversion, valid for the years a phone
/// will see (1970 and later).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader as TestReader, Read as TestRead, Write as TestWrite};
    use std::net::TcpStream as TestStream;
    use std::time::Duration as TestDuration;

    struct Client {
        control: TestReader<TestStream>,
    }

    impl Client {
        fn connect(addr: SocketAddr) -> Client {
            let stream = TestStream::connect_timeout(&addr, TestDuration::from_secs(2)).unwrap();
            stream.set_read_timeout(Some(TestDuration::from_secs(3))).unwrap();
            Client { control: TestReader::new(stream) }
        }

        fn greeting(&mut self) -> String {
            self.read()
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

        /// Send a PASV command, parse the port, and connect the data socket.
        fn passive_data(&mut self) -> TestStream {
            let reply = self.send("PASV");
            assert!(reply.starts_with("227"), "PASV reply: {reply}");
            let inside = reply.split('(').nth(1).unwrap().split(')').next().unwrap();
            let n: Vec<u16> = inside.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            let port = n[4] * 256 + n[5];
            TestStream::connect(("127.0.0.1", port)).unwrap()
        }

        fn login(&mut self) {
            let reply = self.send("USER anyone");
            assert!(reply.starts_with("331"), "USER reply: {reply:?}");
            let reply = self.send("PASS secret");
            assert!(reply.starts_with("230"), "PASS reply: {reply:?}");
        }

        fn retr(&mut self, name: &str) -> Vec<u8> {
            let mut data = self.passive_data();
            assert!(self.send(&format!("RETR {name}")).starts_with("150"));
            let mut body = Vec::new();
            data.read_to_end(&mut body).unwrap();
            assert!(self.read().starts_with("226"));
            body
        }

        fn stor(&mut self, name: &str, body: &[u8]) {
            let mut data = self.passive_data();
            assert!(self.send(&format!("STOR {name}")).starts_with("150"));
            data.write_all(body).unwrap();
            drop(data);
            assert!(self.read().starts_with("226"));
        }

        fn list(&mut self) -> String {
            let mut data = self.passive_data();
            assert!(self.send("LIST").starts_with("150"));
            let mut body = String::new();
            data.read_to_string(&mut body).unwrap();
            assert!(self.read().starts_with("226"));
            body
        }
    }

    fn server(root: PathBuf) -> (Server, SocketAddr) {
        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |user: &str, pass: &str| {
            if user == "anyone" && pass == "secret" { Outcome::Allow { root: root.clone() } } else { Outcome::Deny }
        })
        .unwrap();
        let addr = server.local_addr();
        (server, addr)
    }

    #[test]
    fn a_client_logs_in_lists_and_round_trips_a_file() {
        let dir = tempdir();
        let (server, addr) = server(dir.clone());
        let mut client = Client::connect(addr);
        assert!(client.greeting().starts_with("220"));
        assert!(client.send("LIST").starts_with("530"), "no file command before login");
        client.login();
        assert!(client.send("PWD").contains("/"));
        client.stor("note.txt", b"hello over ftp");
        assert_eq!(std::fs::read(dir.join("note.txt")).unwrap(), b"hello over ftp");
        assert_eq!(client.retr("note.txt"), b"hello over ftp");
        let list = client.list();
        assert!(list.contains("note.txt"), "listing names the file: {list}");
        assert!(client.send("QUIT").starts_with("221"));
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_password_is_refused() {
        let dir = tempdir();
        let (_server, addr) = server(dir.clone());
        let mut client = Client::connect(addr);
        client.greeting();
        assert!(client.send("USER anyone").starts_with("331"));
        assert!(client.send("PASS wrong").starts_with("530"));
        assert!(client.send("LIST").starts_with("530"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_client_cannot_climb_out_of_the_root() {
        let dir = tempdir();
        let (server, addr) = server(dir.clone());
        let mut client = Client::connect(addr);
        client.greeting();
        client.login();
        assert!(client.send("CWD ../../..").starts_with("550"), "climbing out is refused");
        assert!(client.send("RETR /../../etc/passwd").starts_with("550"), "reading out is refused");
        assert!(client.send("PWD").contains("/"));
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "skyward-ftp-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
