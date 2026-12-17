//! An SFTP server for a recovery, speaking SSH with password login checked
//! by the same [`Authenticator`] the FTP server uses, then the SFTP
//! subsystem over a session channel. Files are served from the root the
//! authenticator grants, with the same escape guard as FTP: a path that
//! leaves that root is refused.
//!
//! The host key is Ed25519, made once and kept under `/metadata` so a
//! client does not see it change between restarts of the recovery. Russh
//! brings its own async runtime; the server runs it on a background thread
//! and answers a stop flag so the pages can turn it off as they do FTP.

use crate::Authenticator;
use anyhow::{Context, Result};
use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::{Ed25519Keypair, Ed25519PrivateKey, KeypairData};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};
use std::collections::HashMap;
use std::fs::{self, File as StdFile, OpenOptions};
use std::io::{Read as _, Seek as _, Write as _};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Where the Ed25519 host key is kept. `/metadata` needs no screen lock and
/// survives a reboot, so the key stays the same across recovery restarts.
const HOST_KEY: &str = "/metadata/skyward/sftp-hostkey";

/// A running SFTP server, stopped when the pages turn remote transfer off.
pub struct Server {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Bind `addr` and serve `auth` on a background tokio runtime. The port
    /// is bound before this returns so the caller can report it at once.
    pub fn start<A: Authenticator>(addr: SocketAddr, auth: A) -> Result<Server> {
        Self::start_with_key_path(addr, auth, std::path::PathBuf::from(HOST_KEY))
    }

    /// As [`Server::start`], but keeping the host key at `key_path`: the
    /// pages use the persisted path, tests use a throwaway one.
    pub fn start_with_key_path<A: Authenticator>(addr: SocketAddr, auth: A, key_path: std::path::PathBuf) -> Result<Server> {
        // Bind on the caller's thread so bind errors come back here; hand
        // the listener to the runtime thread once it is bound.
        let listener = std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr().context("read the SFTP address")?;
        let stop = Arc::new(AtomicBool::new(false));
        let watch = stop.clone();
        let key = load_or_make_key(&key_path)?;
        let thread = thread::Builder::new().name("sftp".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = e;
                    return;
                }
            };
            runtime.block_on(async move {
                let config = Arc::new(russh::server::Config {
                    auth_rejection_time: Duration::from_secs(3),
                    auth_rejection_time_initial: Some(Duration::from_secs(0)),
                    keys: vec![key],
                    ..Default::default()
                });
                let mut ssh = SshServer { auth: Arc::new(auth), stop: watch };
                let stream = match tokio::net::TcpListener::from_std(listener) {
                    Ok(s) => s,
                    Err(_) => return,
                };
                loop {
                    // A short accept poll keeps the stop flag responsive.
                    match tokio::time::timeout(Duration::from_millis(100), stream.accept()).await {
                        Ok(Ok((socket, _peer))) => {
                            let config = config.clone();
                            let handler = ssh.new_client(None);
                            tokio::spawn(async move {
                                let _ = russh::server::run_stream(config, socket, handler).await;
                            });
                        }
                        Ok(Err(_)) => break,
                        Err(_) => {
                            if ssh.stop.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    }
                }
            });
        })?;
        Ok(Server { stop, addr, thread: Some(thread) })
    }

    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop listening; open sessions wind down on their own.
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

/// Load the persisted host key, or make and save one the first time.
fn load_or_make_key(path: &Path) -> Result<PrivateKey> {
    if let Some(key) = fs::read(path).ok().and_then(|bytes| PrivateKey::from_bytes(&bytes).ok()) {
        return Ok(key);
    }
    let mut seed = [0u8; Ed25519PrivateKey::BYTE_SIZE];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("random for the SFTP host key: {e}"))?;
    let private = Ed25519PrivateKey::from_bytes(&seed);
    let keypair = Ed25519Keypair::from(private);
    let key = PrivateKey::new(KeypairData::Ed25519(keypair), "").context("make the SFTP host key")?;
    let bytes = key.to_bytes().context("write the SFTP host key")?;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(path, &*bytes) {
        let _ = e;
    }
    Ok(key)
}

/// The SSH server: hands each connection a session that will authenticate
/// through the shared authenticator.
struct SshServer {
    auth: Arc<dyn Authenticator>,
    stop: Arc<AtomicBool>,
}

impl russh::server::Server for SshServer {
    type Handler = SshSession;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        SshSession {
            auth: self.auth.clone(),
            clients: HashMap::new(),
            root: None,
        }
    }
}

/// One SSH connection. Login is checked by the bridge; the granted root is
/// kept for the SFTP subsystem opened later on a session channel.
struct SshSession {
    auth: Arc<dyn Authenticator>,
    clients: HashMap<ChannelId, Channel<Msg>>,
    root: Option<PathBuf>,
}

impl russh::server::Handler for SshSession {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        // A check may run scrypt and the secure world, which takes a while;
        // keep it off the runtime's workers so other logins still answer.
        let auth = self.auth.clone();
        let (user, password) = (user.to_string(), password.to_string());
        let outcome = tokio::task::spawn_blocking(move || auth.authenticate(&user, &password)).await?;
        match outcome {
            crate::Outcome::Allow { root } => {
                self.root = Some(root);
                Ok(Auth::Accept)
            }
            crate::Outcome::Deny => Ok(Auth::reject()),
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.clients.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        session.close(channel)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(channel) = self.clients.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let Some(root) = self.root.clone() else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        let handler = FsHandler::new(root);
        russh_sftp::server::run(channel.into_stream(), handler).await;
        Ok(())
    }
}

/// A file or directory handle held open for a client. One handle id is
/// handed out per open; bytes and directory listings are keyed by it.
enum Open {
    File(StdFile),
    Dir { path: PathBuf, entries: Vec<PathBuf>, next: usize },
}

/// The SFTP filesystem, rooted where the login was granted.
struct FsHandler {
    root: PathBuf,
    handles: HashMap<Vec<u8>, Open>,
    next: u64,
}

impl FsHandler {
    fn new(root: PathBuf) -> Self {
        Self { root, handles: HashMap::new(), next: 0 }
    }

    /// Map a client path into the granted root, refusing anything that
    /// would climb out of it. `/` is the root itself.
    fn resolve(&self, path: &str) -> Result<PathBuf, StatusCode> {
        let mut out = self.root.clone();
        for part in Path::new(path).components() {
            match part {
                Component::Normal(name) => out.push(name),
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir | Component::Prefix(_) => return Err(StatusCode::PermissionDenied),
            }
        }
        Ok(out)
    }

    fn handle_path(&self, handle: &SftpHandle) -> Result<&Open, StatusCode> {
        self.handles.get(handle.as_bytes()).ok_or(StatusCode::NoSuchFile)
    }

    fn new_handle(&mut self, open: Open) -> SftpHandle {
        self.next += 1;
        let id = format!("h{}", self.next).into_bytes();
        self.handles.insert(id.clone(), open);
        SftpHandle::from(id)
    }
}

fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: String::new(), language_tag: String::new() }
}

fn attrs(meta: &fs::Metadata) -> FileAttributes {
    let mut a = FileAttributes {
        size: Some(meta.len()),
        uid: None,
        user: None,
        gid: None,
        group: None,
        permissions: None,
        atime: None,
        mtime: None,
    };
    let ft = meta.file_type();
    if ft.is_dir() {
        a.set_dir(true);
    } else if ft.is_symlink() {
        a.set_symlink(true);
    } else {
        a.set_regular(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.uid = Some(meta.uid());
        a.gid = Some(meta.gid());
        a.permissions = Some(meta.mode());
        a.atime = Some(meta.atime() as u32);
        a.mtime = Some(meta.mtime() as u32);
    }
    a
}

impl russh_sftp::server::Handler for FsHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, _path: SftpString) -> Result<Name, Self::Error> {
        Ok(Name { id, files: vec![File::dummy("/")] })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let p = self.resolve(&path)?;
        let meta = fs::symlink_metadata(p).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs { id, attrs: attrs(&meta) })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let p = self.resolve(&path)?;
        let meta = fs::metadata(p).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs { id, attrs: attrs(&meta) })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let meta = match self.handle_path(&handle)? {
            Open::File(f) => f.metadata().map_err(|_| StatusCode::Failure)?,
            Open::Dir { path, .. } => fs::metadata(path).map_err(|_| StatusCode::NoSuchFile)?,
        };
        Ok(Attrs { id, attrs: attrs(&meta) })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let p = self.resolve(&filename)?;
        let options: OpenOptions = pflags.into();
        let file = options.open(&p).map_err(|_| StatusCode::Failure)?;
        Ok(Handle { id, handle: self.new_handle(Open::File(file)) })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.handles.remove(handle.as_bytes());
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let file = match self.handles.get_mut(handle.as_bytes()) {
            Some(Open::File(f)) => f,
            _ => return Err(StatusCode::NoSuchFile),
        };
        file.seek(std::io::SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = file.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let file = match self.handles.get_mut(handle.as_bytes()) {
            Some(Open::File(f)) => f,
            _ => return Err(StatusCode::NoSuchFile),
        };
        file.seek(std::io::SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
        file.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let p = self.resolve(&path)?;
        let mut entries = Vec::new();
        for item in fs::read_dir(p).map_err(|_| StatusCode::NoSuchFile)?.flatten() {
            entries.push(item.path());
        }
        Ok(Handle { id, handle: self.new_handle(Open::Dir { path: self.resolve(&path)?, entries, next: 0 }) })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let dir = match self.handles.get_mut(handle.as_bytes()) {
            Some(Open::Dir { entries, next, path }) => (entries, next, path),
            _ => return Err(StatusCode::NoSuchFile),
        };
        let (entries, next, path) = dir;
        if *next >= entries.len() {
            return Err(StatusCode::Eof);
        }
        let mut files = Vec::new();
        while *next < entries.len() && files.len() < 32 {
            let p = &entries[*next];
            *next += 1;
            if let Ok(meta) = fs::symlink_metadata(p) {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                files.push(File::new(name, attrs(&meta)));
            }
        }
        let _ = path;
        Ok(Name { id, files })
    }

    async fn mkdir(&mut self, id: u32, path: SftpString, _attrs: FileAttributes) -> Result<Status, Self::Error> {
        let p = self.resolve(&path)?;
        fs::create_dir(p).map_err(|_| StatusCode::Failure)?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        let p = self.resolve(&path)?;
        fs::remove_dir(p).map_err(|_| StatusCode::Failure)?;
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let p = self.resolve(&filename)?;
        fs::remove_file(p).map_err(|_| StatusCode::Failure)?;
        Ok(ok(id))
    }

    async fn rename(&mut self, id: u32, oldpath: SftpString, newpath: SftpString) -> Result<Status, Self::Error> {
        let from = self.resolve(&oldpath)?;
        let to = self.resolve(&newpath)?;
        fs::rename(from, to).map_err(|_| StatusCode::Failure)?;
        Ok(ok(id))
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let _ = self.resolve(&path)?;
        Ok(ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        _handle: SftpHandle,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        Ok(ok(id))
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: SftpString,
        targetpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let link = self.resolve(&linkpath)?;
        let target = self.resolve(&targetpath)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).map_err(|_| StatusCode::Failure)?;
            Ok(ok(id))
        }
        #[cfg(not(unix))]
        {
            let _ = (link, target);
            Err(StatusCode::OpUnsupported)
        }
    }

    async fn readlink(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let p = self.resolve(&path)?;
        let target = fs::read_link(p).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Name { id, files: vec![File::dummy(target.to_string_lossy().to_string())] })
    }
}
