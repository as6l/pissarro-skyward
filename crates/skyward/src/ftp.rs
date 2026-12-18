//! Tying the FTP server to the recovery's own rules for a password.
//!
//! The server runs on its own threads and knows nothing about the screen
//! lock. When a client logs in, this bridge decides what the password is
//! worth: while the data is closed it asks the main loop to try an unlock
//! (the secure world counts those tries, so the gate allows only two), and
//! once unlocked it compares against the password the unlock used, held in
//! memory only. Failures spent while closed are kept across a restart in a
//! file the caller reads and writes; the password itself never leaves
//! memory.

use skyward_ftp::gate::{Gate, Verdict};
use skyward_ftp::{Authenticator, Outcome};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A login that needs the secure world to judge it. The FTP thread sends
/// this to the main loop and waits for the answer.
pub struct Verify {
    /// The password the client gave, to try as an unlock.
    pub password: Vec<u8>,
    /// Where the FTP thread waits for whether the unlock worked.
    pub reply: Sender<bool>,
    /// When the request was made, on a monotonic clock, for the log.
    pub at: u64,
}

/// The password of a successful unlock, held only in memory and shared
/// between the pages and the FTP server. Either can unlock the data; once
/// one has, both know the password and FTP compares against it locally.
pub type SharedSecret = Arc<Mutex<Option<Vec<u8>>>>;

/// Make an empty shared password.
pub fn secret() -> SharedSecret {
    Arc::new(Mutex::new(None))
}

/// The shared side of the bridge, held by the authenticator and by the main
/// loop. One gate serves every FTP connection, so the two closed tries are
/// two in total, not two per client.
pub struct Bridge {
    pub gate: Mutex<Gate>,
    /// Sends unlock requests to the main loop.
    ask: Mutex<Option<Sender<Verify>>>,
    /// The folder offered once a login is accepted.
    root: PathBuf,
    /// How long an FTP thread waits for the main loop to answer an unlock.
    wait: Duration,
    /// The password shared with the pages, held only in memory.
    secret: SharedSecret,
}

impl Bridge {
    /// Make a bridge and the channel its unlock requests travel on. The
    /// caller keeps `requests` in the main loop and drains it each tick.
    /// A password already found by the pages opens the gate at once.
    pub fn new(root: PathBuf, failures: u32, wait: Duration, secret: SharedSecret) -> (Arc<Bridge>, Receiver<Verify>) {
        let (ask, requests) = mpsc::channel();
        let mut gate = Gate::with_failures(failures);
        if let Some(known) = secret.lock().expect("the shared password is not poisoned").clone() {
            gate.unlocked(&known);
        }
        let bridge = Arc::new(Bridge {
            gate: Mutex::new(gate),
            ask: Mutex::new(Some(ask)),
            root,
            wait,
            secret,
        });
        (bridge, requests)
    }

    /// The authenticator handed to the FTP server.
    pub fn authenticator(bridge: &Arc<Bridge>) -> impl Authenticator {
        BridgeAuth { bridge: bridge.clone() }
    }

    /// Stop taking unlock requests, as the server winding down does.
    pub fn close(&self) {
        *self.ask.lock().expect("the FTP ask channel is not poisoned") = None;
    }

    fn request(&self, password: Vec<u8>, at: u64, reply: Sender<bool>) -> bool {
        let sender = self.ask.lock().expect("the FTP ask channel is not poisoned").clone();
        let Some(sender) = sender else { return false };
        sender.send(Verify { password, reply, at }).is_ok()
    }
}

/// The authenticator the FTP server calls on each login.
struct BridgeAuth {
    bridge: Arc<Bridge>,
}

impl Authenticator for BridgeAuth {
    fn authenticate(&self, _user: &str, password: &str) -> Outcome {
        let bytes = password.as_bytes();
        let now = now_ms();
        let verdict = self.bridge.gate.lock().expect("the FTP gate is not poisoned").check(bytes, now);
        if verdict != Verdict::TryUnlock {
            return if verdict == Verdict::Allow { self.allow() } else { self.deny() };
        }
        let (reply, back) = mpsc::channel();
        let sent = self.bridge.request(bytes.to_vec(), now, reply);
        let worked = sent && back.recv_timeout(self.bridge.wait).unwrap_or(false);
        // Only this thread touches the gate, so the two closed tries are
        // counted once and a success is remembered once.
        let mut gate = self.bridge.gate.lock().expect("the FTP gate is not poisoned");
        if worked {
            gate.unlocked(bytes);
        } else {
            gate.wrong_unlock();
        }
        drop(gate);
        if worked {
            // Let the pages know the password FTP used, so the data stays
            // unlocked for them too and a later restart of FTP knows it.
            *self.bridge.secret.lock().expect("the shared password is not poisoned") = Some(bytes.to_vec());
            self.allow()
        } else {
            self.deny()
        }
    }
}

impl BridgeAuth {
    fn allow(&self) -> Outcome {
        Outcome::Allow { root: self.bridge.root.clone() }
    }

    fn deny(&self) -> Outcome {
        Outcome::Deny
    }
}

/// Milliseconds on a clock that keeps going while the phone sleeps, for the
/// rate window; falls back to a steady fallback on a computer in tests.
pub fn now_ms() -> u64 {
    #[cfg(target_os = "android")]
    {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } == 0 {
            return ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000;
        }
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// The protocol serving files, plain FTP on port 21 or SFTP on port 22.
pub enum Listener {
    Ftp(skyward_ftp::unftp::Server),
    Sftp(skyward_ftp::sftp::Server),
}

impl Listener {
    pub fn local_addr(&self) -> std::net::SocketAddr {
        match self {
            Listener::Ftp(s) => s.local_addr(),
            Listener::Sftp(s) => s.local_addr(),
        }
    }

    pub fn stop(self) {
        match self {
            Listener::Ftp(s) => s.stop(),
            Listener::Sftp(s) => s.stop(),
        }
    }
}

/// A running file server and the channel its unlock requests come back on.
pub struct Service {
    /// The listener and its threads; dropped to stop serving.
    pub server: Listener,
    /// The gate the main loop reads the spent-tries count from.
    pub bridge: Arc<Bridge>,
    /// Unlock requests the FTP threads send to the main loop.
    pub requests: Receiver<Verify>,
}

/// Start serving `root` over the chosen protocol, judging logins with
/// `failures` closed tries already spent. When the data needs no screen
/// lock (`data_open`), a fresh six-digit password is made, remembered by
/// the gate and returned for the pages to show; otherwise the screen lock
/// itself is the password. The caller keeps the returned service in the
/// main loop and drains [`Service::requests`] each tick.
pub fn start(
    root: PathBuf,
    failures: u32,
    secret: SharedSecret,
    mode: skyward_ui::app::FtpMode,
    data_open: bool,
) -> anyhow::Result<(Service, Option<String>)> {
    let (bridge, requests) = Bridge::new(root, failures, Duration::from_secs(120), secret.clone());
    let auth = Bridge::authenticator(&bridge);

    let mut code = None;
    if data_open {
        // No screen lock to try: make a random password and hold it in the
        // gate so logins are compared locally, and tell the pages what it is.
        let made = skyward_ftp::random_code();
        let bytes = made.as_bytes().to_vec();
        bridge.gate.lock().expect("the FTP gate is not poisoned").unlocked(&bytes);
        *secret.lock().expect("the shared password is not poisoned") = Some(bytes);
        code = Some(made);
    }

    let server = match mode {
        // SFTP keeps the shared root handed to `start`.
        skyward_ui::app::FtpMode::Sftp => Listener::Sftp(skyward_ftp::sftp::Server::start("0.0.0.0:22".parse().expect("port 22"), auth)?),
        // Plain FTP serves the whole filesystem from `/`, so a computer can
        // reach anything the recovery can see; libunftp handles the protocol.
        _ => Listener::Ftp(skyward_ftp::unftp::Server::start(
            "0.0.0.0:21".parse().expect("port 21"),
            PathBuf::from("/"),
            auth,
        )?),
    };
    Ok((Service { server, bridge, requests }, code))
}

/// Where the number of closed tries already spent is kept. /metadata needs
/// no screen lock and is there before the data partition opens, so the
/// limit holds even across a restart of the recovery.
const FAILURES: &str = "/metadata/skyward/ftp-failures";

/// Read the closed tries already spent. Damage or absence means none; a
/// too-large count is capped so a corrupt file cannot lock FTP forever
/// beyond the gate's own limit.
pub fn read_failures() -> u32 {
    let text = match std::fs::read_to_string(FAILURES) {
        Ok(t) => t,
        Err(_) => return 0,
    };
    text.trim().parse::<u32>().unwrap_or(0).min(skyward_ftp::gate::CLOSED_TRIES)
}

/// Keep the closed tries spent. /metadata is read-only apart from the
/// moment a file is written, so it is opened up only meanwhile.
pub fn save_failures(count: u32) -> anyhow::Result<()> {
    skyward_vab::metadata_writable(true)?;
    let result = (|| -> anyhow::Result<()> {
        if let Some(parent) = std::path::Path::new(FAILURES).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = format!("{FAILURES}.new");
        std::fs::write(&tmp, count.to_string())?;
        std::fs::rename(tmp, FAILURES)?;
        Ok(())
    })();
    let back = skyward_vab::metadata_writable(false);
    result.and(back)
}
