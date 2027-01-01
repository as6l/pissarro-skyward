//! The phone's WLAN inside the recovery, on a thread of its own: the driver
//! brought up, the phone's own wpa_supplicant joining networks, and an
//! address asked for over DHCP and kept. The screen is told how things
//! stand each time that changes, and what a network was joined with once
//! it is joined. The first network found to reach the internet is asked
//! the time, which the system clock is set to.

use anyhow::{bail, ensure, Context, Result};
use skyward_config::{Firmware, Wlan as Config};
use skyward_net::dhcp::{self, Kept, Lease};
use skyward_net::http::Servers;
use skyward_net::iface;
use skyward_net::reach::{self, Reach};
use skyward_net::saved::{Saved, Secret};
use skyward_net::sntp::{self, Sought, Time};
use skyward_net::supplicant::{self, Bss, Control, Event as Told, Security};
use skyward_net::wlan::{self, Joined, Link, Next, Power, Stage, Traffic, Wlan};
use skyward_sys::worker::{self, Teller};
use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The first folder the firmware loader looks in that a recovery can
/// write.
const FIRMWARE: &str = "/etc/firmware";

/// Where a partition a firmware file is read from is mounted meanwhile.
const PARTITIONS: &str = "/skyward/wlan";

/// The supplicant's settings, and the folder of its control socket, in the
/// recovery service's own folder.
const HOME: &str = "/skyward/run/supplicant";

/// The user the supplicant takes on as it starts, who has to be able to
/// make its socket.
const WIFI: u32 = 1010;

/// How long the driver may take to make its interface, the chip's firmware
/// loading meanwhile.
const INTERFACE_WAIT: Duration = Duration::from_secs(20);

/// How often the interface is looked for, and asked to be taken up.
const INTERFACE_POLL: Duration = Duration::from_millis(100);

/// How long the chip's own settings may take to be written once the
/// driver's node is there, which the phone's assistant does.
const SETTINGS_WAIT: Duration = Duration::from_secs(20);

/// How long a scan may be turned away before the phone gives up on one.
const SCAN_WAIT: Duration = Duration::from_secs(15);

/// How long a scan may take to list what it found once the chip has taken
/// it.
const SCAN_SETTLE: Duration = Duration::from_secs(20);

/// How long the drivers may take to make their nodes once the modules are
/// loaded: a driver makes its own as it is loaded, so this is the wait for
/// ueventd rather than for the chip.
const NODE_WAIT: Duration = Duration::from_secs(4);

/// How often the chip is asked to switch on while it is still calibrating:
/// it answers the first ask with an error and begins starting all the same,
/// so asking again a moment later is what takes the wait out of the
/// switch-on.
const WRITE_AGAIN: Duration = Duration::from_secs(2);

/// Where the bring-up is held, which the phone's own programs and a
/// command run over adb can both reach.
const RUN: &str = "/skyward/run";

/// How long the supplicant may take to open its control socket.
const SOCKET_WAIT: Duration = Duration::from_secs(10);

/// How long the supplicant gets to end once asked to.
const END_WAIT: Duration = Duration::from_secs(3);

/// How often a network joined is read for its signal.
const POLL: Duration = Duration::from_secs(5);

/// How often what went over the interface is counted, for how fast it
/// goes.
const TRAFFIC: Duration = Duration::from_secs(1);

/// How long after the network gave no address it is asked again.
const RETRY: Duration = Duration::from_secs(10);

/// What the screen asks of the WLAN.
pub enum Command {
    On,
    Off,
    Scan,
    /// The networks every scan from here on asks for by name: those that
    /// hide their names, which no scan finds otherwise.
    Named(Vec<Vec<u8>>),
    /// Join a network, one `hidden` from the scans as it was joined
    /// before among them.
    Join { ssid: Vec<u8>, name: String, security: Security, password: String, hidden: bool },
    Leave,
}

/// What comes to the thread: a command, how asking for an address went,
/// how far the network joined reaches, the time the servers on the
/// internet gave or why they gave none, or that the screen has let the
/// thread go.
enum Inbox {
    Command(Command),
    Address(u64, Result<Asked>),
    Reach(u64, Reach),
    Time(Result<Time>),
    End,
}

enum Asked {
    Got(Lease),
    Kept(Kept),
}

/// What the thread tells the screen: how the WLAN stands, how fast data
/// went over it in the last second, that the network asked for is joined,
/// with what it was joined with, or that the system clock was set to the
/// time a server gave.
enum Report {
    Wlan(Wlan),
    Traffic(Traffic),
    Joined(Saved),
    Clock,
}

/// What the thread told since it was last asked.
#[derive(Default)]
pub struct Said {
    /// How the WLAN stands now.
    pub wlan: Option<Wlan>,
    /// How fast data went over it in the last second.
    pub traffic: Option<Traffic>,
    /// The networks joined, in the order they were, each with what it was
    /// joined with.
    pub joined: Vec<Saved>,
    /// Whether the system clock was set.
    pub clock_set: bool,
}

pub struct Worker {
    /// What the thread is asked, each of which wakes it.
    inbox: Teller<Inbox>,
    /// What the screen is told. The thread is waited for once it has been
    /// asked to end.
    worker: worker::Worker<Report>,
}

impl Worker {
    /// Start the thread, with the WLAN off. `modules` are the folders the
    /// driver's modules are found in, `libraries` the bundle of the vendor
    /// interface's libraries, and `servers` where the DNS servers the
    /// network gives are kept for whoever looks names up.
    pub fn start(cfg: Config, modules: Vec<PathBuf>, libraries: Option<PathBuf>, servers: Servers) -> Result<Worker> {
        let (inbox, asked) = worker::telling().context("make the WLAN thread's inbox")?;
        let back = inbox.clone();
        let worker = worker::Worker::start("wlan", move |tell| {
            let mut s = Station {
                cfg,
                modules,
                libraries,
                servers,
                state: Wlan::default(),
                running: None,
                sought: Sought::default(),
                named: Vec::new(),
                trying: None,
                back,
                tell,
            };
            s.run(&asked);
        })?;
        Ok(Worker { inbox, worker })
    }

    pub fn send(&self, c: Command) {
        self.inbox.tell(Inbox::Command(c));
    }

    /// Readable while the screen has something to be told.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// What the thread told since the last call.
    pub fn told(&self) -> Said {
        let mut said = Said::default();
        for report in self.worker.events() {
            match report {
                Report::Wlan(w) => said.wlan = Some(w),
                Report::Traffic(t) => said.traffic = Some(t),
                Report::Joined(network) => said.joined.push(network),
                Report::Clock => said.clock_set = true,
            }
        }
        said
    }
}

impl Drop for Worker {
    /// The WLAN goes off with the thread.
    fn drop(&mut self) {
        self.inbox.tell(Inbox::End);
    }
}

/// The supplicant running, and the address the network gave.
struct Running {
    child: Child,
    control: Control,
    monitor: Control,
    mac: [u8; 6],
    found: Vec<Bss>,
    lease: Option<Held>,
    /// The thread asking for an address or to keep one, and its number;
    /// what an earlier one answers is let go.
    asking: Option<(u64, Arc<AtomicBool>)>,
    asked: u64,
    /// The number of the last look at how far the network reaches; what an
    /// earlier one finds is let go.
    probed: u64,
    /// When to ask for an address again after the network gave none.
    retry_at: Option<Instant>,
    polled_at: Instant,
    /// What had gone over the interface when last counted, while it has an
    /// address.
    counted: Option<Counted>,
}

/// The interface's totals in and out, in bytes, and when they were read.
#[derive(Clone, Copy)]
struct Counted {
    at: Instant,
    rx: u64,
    tx: u64,
}

/// A lease, when it was given, and how far keeping it has come: 0 asks its
/// server at the renewal time, 1 any server at the rebinding time, 2 lets
/// it go when it runs out.
struct Held {
    lease: Lease,
    at: Instant,
    phase: u8,
}

impl Held {
    fn due(&self) -> Instant {
        let after = match self.phase {
            0 => self.lease.renew,
            1 => self.lease.rebind,
            _ => self.lease.seconds,
        };
        self.at + Duration::from_secs(after.into())
    }
}

struct Station {
    cfg: Config,
    modules: Vec<PathBuf>,
    libraries: Option<PathBuf>,
    servers: Servers,
    state: Wlan,
    running: Option<Running>,
    /// Whether the system clock has been set from the network, which a
    /// WLAN turned off and on again does not undo.
    sought: Sought,
    /// The networks each scan asks for by name.
    named: Vec<Vec<u8>>,
    /// What the network chosen is being joined with, until it is joined
    /// and the screen is told so, or it refuses the password.
    trying: Option<Saved>,
    /// What a thread asking for an address, looking how far the network
    /// reaches, or asking the time, answers to: the thread's own inbox.
    back: Teller<Inbox>,
    tell: Teller<Report>,
}

impl Station {
    fn run(&mut self, asked: &worker::Told<Inbox>) {
        let mut told = self.state.clone();
        loop {
            let mut fds = vec![libc::pollfd { fd: asked.fd(), events: libc::POLLIN, revents: 0 }];
            if let Some(r) = &self.running {
                fds.push(libc::pollfd { fd: r.monitor.fd(), events: libc::POLLIN, revents: 0 });
            }
            let timeout = self.next().map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32);
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "poll the WLAN thread's inputs: {e}");
            }
            for message in asked.take() {
                match message {
                    Inbox::Command(c) => self.command(c),
                    Inbox::Address(n, answer) => self.addressed(n, answer),
                    Inbox::Reach(n, reach) => self.reached(n, reach),
                    Inbox::Time(answer) => self.timed(answer),
                    Inbox::End => return self.off(),
                }
            }
            self.listen();
            self.timers();
            if self.state != told {
                told = self.state.clone();
                self.tell.tell(Report::Wlan(told.clone()));
            }
        }
    }

    /// The soonest a timer is due.
    fn next(&self) -> Option<Instant> {
        let r = self.running.as_ref()?;
        let poll = matches!(self.state.joined, Some(Joined { stage: Stage::Connected(_), .. })).then(|| r.polled_at + POLL);
        let count = r.lease.as_ref().map(|_| r.counted.map_or_else(Instant::now, |c| c.at + TRAFFIC));
        [r.lease.as_ref().filter(|_| r.asking.is_none()).map(Held::due), r.retry_at, poll, count].into_iter().flatten().min()
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::On => self.on(),
            Command::Off => self.off(),
            Command::Scan => {
                if let Some(r) = &self.running {
                    // A scan under way answers FAIL-BUSY, and its results
                    // come all the same.
                    match r.control.ask(&supplicant::scan_command(&self.named)) {
                        Ok(answer) if matches!(answer.trim_end(), "OK" | "FAIL-BUSY") => {}
                        Ok(answer) => {
                            let _ = skyward_sys::kmsg(&format!("wpa_supplicant did not scan: {}", answer.trim_end()));
                        }
                        Err(e) => self.lost(e),
                    }
                }
            }
            Command::Named(named) => self.named = named,
            Command::Join { ssid, name, security, password, hidden } => {
                self.unaddress();
                // One the last scan did not see may hide its name, as one
                // added by hand may; one that hid it before still does,
                // though a scan that asked for it by name has found it.
                let seen = self.running.as_ref().is_some_and(|r| r.found.iter().any(|b| b.ssid == ssid));
                let with = Saved { ssid: ssid.clone(), security, password: Secret(password), hidden: hidden || !seen };
                let mut joined = Joined { ssid, name, security, stage: Stage::Joining };
                self.trying = match self.join(&with) {
                    Ok(()) => Some(with),
                    Err(e) => {
                        let _ = skyward_sys::kmsg(&format!("joining {} failed: {e:#}", joined.name));
                        joined.stage = Stage::Failed;
                        None
                    }
                };
                self.state.joined = Some(joined);
            }
            Command::Leave => {
                self.unaddress();
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
                self.trying = None;
                self.state.joined = None;
            }
        }
    }

    fn on(&mut self) {
        if self.running.is_some() {
            return;
        }
        self.state.power = Power::Starting;
        self.tell.tell(Report::Wlan(self.state.clone()));
        match self.start() {
            Ok(r) => {
                self.running = Some(r);
                self.state.power = Power::On;
                self.command(Command::Scan);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("the WLAN did not come up: {e:#}"));
                self.state.power = Power::Failed(format!("{e:#}"));
            }
        }
    }

    fn start(&self) -> Result<Running> {
        bring_up(&self.cfg, &self.modules)?;
        let mut child = start_supplicant(&self.cfg, self.libraries.as_deref())?;
        let socket = Path::new(HOME).join("sockets").join(&self.cfg.interface);
        let connected = (|| -> Result<(Control, Control)> {
            let control = Control::open(&socket)?;
            ensure!(control.ask("PING")?.trim_end() == "PONG", "wpa_supplicant does not answer PING");
            let monitor = Control::open(&socket)?;
            monitor.attach()?;
            Ok((control, monitor))
        })();
        let (control, monitor) = match connected {
            Ok(both) => both,
            Err(e) => {
                end(&mut child, None);
                return Err(e);
            }
        };
        let mac = iface::hardware_address(&self.cfg.interface)?;
        Ok(Running {
            child,
            control,
            monitor,
            mac,
            found: Vec::new(),
            lease: None,
            asking: None,
            asked: 0,
            probed: 0,
            retry_at: None,
            polled_at: Instant::now(),
            counted: None,
        })
    }

    fn off(&mut self) {
        self.unaddress();
        if let Some(mut r) = self.running.take() {
            end(&mut r.child, Some(&r.control));
        }
        if let Err(e) = iface::set_up(&self.cfg.interface, false) {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        self.trying = None;
        self.state = Wlan::default();
    }

    /// The supplicant no longer answers: the WLAN is off, and why is said.
    fn lost(&mut self, e: anyhow::Error) {
        let _ = skyward_sys::kmsg(&format!("the WLAN went away: {e:#}"));
        self.off();
        self.state.power = Power::Failed(format!("{e:#}"));
    }

    fn join(&self, with: &Saved) -> Result<()> {
        let r = self.running.as_ref().context("the WLAN is off")?;
        r.control.order("REMOVE_NETWORK all")?;
        let id: u32 = r.control.ask("ADD_NETWORK")?.trim().parse().context("wpa_supplicant numbered the network with no number")?;
        for c in supplicant::network_commands(id, &with.ssid, with.security, &with.password.0, with.hidden)? {
            r.control.order(&c)?;
        }
        r.control.order(&format!("SELECT_NETWORK {id}"))
    }

    /// Read what the supplicant has told.
    fn listen(&mut self) {
        let Some(r) = &self.running else { return };
        let messages = match r.monitor.messages() {
            Ok(m) => m,
            Err(e) => return self.lost(e),
        };
        for m in messages {
            let Some(told) = supplicant::event(&m) else { continue };
            match told {
                Told::ScanResults => {
                    if let Err(e) = self.read_scan() {
                        return self.lost(e);
                    }
                }
                Told::ScanFailed => {}
                Told::Terminating => return self.lost(anyhow::anyhow!("wpa_supplicant ended")),
                other => self.joining(&other),
            }
        }
    }

    fn read_scan(&mut self) -> Result<()> {
        let r = self.running.as_mut().expect("scan results come from a supplicant running");
        let mut found = Vec::new();
        let mut first = 0;
        loop {
            let page = supplicant::bss_list(&r.control.ask(&supplicant::bss_command(first))?)?;
            let Some(last) = page.last() else { break };
            first = last.id + 1;
            found.extend(page);
        }
        self.state.networks = wlan::networks(&found);
        r.found = found;
        Ok(())
    }

    fn joining(&mut self, told: &Told) {
        let Some(j) = &mut self.state.joined else { return };
        match j.on(told) {
            Next::Show => {}
            // The keys are agreed, so the password is the network's: the
            // screen is told what joined it, once for each time it was
            // asked for.
            Next::Address => {
                if let Some(with) = self.trying.take() {
                    self.tell.tell(Report::Joined(with));
                }
                self.ask_address()
            }
            Next::Unaddress => self.unaddress(),
            Next::Forget => {
                self.trying = None;
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
            }
        }
    }

    /// Ask the network for an address, on a thread of its own.
    fn ask_address(&mut self) {
        let interface = self.cfg.interface.clone();
        let back = self.back.clone();
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        r.asked += 1;
        let n = r.asked;
        let stop = Arc::new(AtomicBool::new(false));
        r.asking = Some((n, stop.clone()));
        let mac = r.mac;
        let keeping = r.lease.as_ref().map(|h| (h.lease.clone(), h.phase));
        thread::spawn(move || {
            let answer = match keeping {
                None => dhcp::obtain(&interface, mac, &stop).map(Asked::Got),
                Some((lease, phase)) => dhcp::keep(&interface, mac, &lease, phase > 0, &stop).map(Asked::Kept),
            };
            back.tell(Inbox::Address(n, answer));
        });
    }

    fn addressed(&mut self, n: u64, answer: Result<Asked>) {
        let Some(r) = &mut self.running else { return };
        if r.asking.as_ref().map(|(m, _)| *m) != Some(n) {
            return;
        }
        r.asking = None;
        let lease = match answer {
            Ok(Asked::Got(lease)) | Ok(Asked::Kept(Kept::Kept(lease))) => lease,
            Ok(Asked::Kept(Kept::Unanswered)) => {
                if let Some(h) = &mut r.lease {
                    h.phase += 1;
                }
                return;
            }
            Ok(Asked::Kept(Kept::Refused)) => {
                self.unaddress();
                return self.ask_address();
            }
            Err(e) if e.is::<skyward_net::Stopped>() => return,
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("no address: {e:#}"));
                r.retry_at = Some(Instant::now() + RETRY);
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::NoAddress(format!("{e:#}"));
                }
                return;
            }
        };
        let same = r.lease.as_ref().is_some_and(|h| (h.lease.address, h.lease.mask, h.lease.router) == (lease.address, lease.mask, lease.router));
        if !same
            && let Err(e) = iface::configure(&self.cfg.interface, lease.address, lease.mask, lease.router)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
            r.retry_at = Some(Instant::now() + RETRY);
            if let Some(j) = &mut self.state.joined {
                j.stage = Stage::NoAddress(format!("{e:#}"));
            }
            return;
        }
        let _ = skyward_sys::kmsg(&format!(
            "{} has {} ({}) through {:?} for {} s, kept again after {} s",
            self.cfg.interface, lease.address, lease.mask, lease.router, lease.seconds, lease.renew
        ));
        *self.servers.lock().expect("the DNS servers are not held by a thread that panicked") = lease.dns.clone();
        let mut link = Link::new(&lease, r.mac);
        // An address kept keeps how far its network was found to reach; a
        // new one has it looked at.
        link.reach = match &self.state.joined {
            Some(Joined { stage: Stage::Connected(had), .. }) if same => had.reach.clone(),
            _ => None,
        };
        let look = link.reach.is_none().then(|| lease.dns.clone());
        r.lease = Some(Held { lease, at: Instant::now(), phase: 0 });
        if let Some(j) = &mut self.state.joined {
            j.stage = Stage::Connected(link);
        }
        if let Some(dns) = look {
            self.probe(dns);
        }
        self.poll_link();
    }

    /// Look how far the network joined reaches, on a thread of its own, the
    /// page's name looked up in the network's own DNS servers, `dns`.
    fn probe(&mut self, dns: Vec<Ipv4Addr>) {
        let (page, back) = (self.cfg.probe.clone(), self.back.clone());
        let Some(r) = &mut self.running else { return };
        r.probed += 1;
        let n = r.probed;
        thread::spawn(move || {
            let reach = reach::probe(&page, &dns);
            back.tell(Inbox::Reach(n, reach));
        });
    }

    fn reached(&mut self, n: u64, reach: Reach) {
        if self.running.as_ref().is_none_or(|r| r.probed != n) {
            return;
        }
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        let _ = skyward_sys::kmsg(&format!("the network on {} {reach}", self.cfg.interface));
        let online = reach == Reach::Online;
        link.reach = Some(reach);
        if online {
            self.ask_time();
        }
    }

    /// Whether the network joined was found to reach the internet.
    fn online(&self) -> bool {
        matches!(&self.state.joined, Some(Joined { stage: Stage::Connected(link), .. }) if link.reach == Some(Reach::Online))
    }

    /// The network joined reaches the internet: unless the system clock
    /// was set from it already, or the servers are being asked, ask them
    /// the time on a thread of its own, their names looked up in the
    /// network's own DNS servers.
    fn ask_time(&mut self) {
        let Some(dns) = self.running.as_ref().and_then(|r| r.lease.as_ref()).map(|h| h.lease.dns.clone()) else { return };
        if !self.sought.online() {
            return;
        }
        let back = self.back.clone();
        thread::spawn(move || back.tell(Inbox::Time(sntp::query(&dns))));
    }

    /// The servers gave the time, which the system clock is set to and
    /// the screen told of, or gave none: they are asked again when a
    /// network is next found to reach the internet, and at once where one
    /// was while they were being asked. A time got is the time whatever
    /// has become of the network since.
    fn timed(&mut self, answer: Result<Time>) {
        let set = answer.and_then(|time| {
            let stood = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let now = time.now();
            skyward_sys::clock::set(now)?;
            Ok(format!("clock set to {} ms, as {} at stratum {} gave it; it stood at {} ms", now.as_millis(), time.server, time.stratum, stood.as_millis()))
        });
        match set {
            Ok(done) => {
                let _ = skyward_sys::kmsg(&done);
                self.sought.set();
                self.tell.tell(Report::Clock);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("clock not set from the network: {e:#}"));
                if self.sought.failed() && self.online() {
                    self.ask_time();
                }
            }
        }
    }

    /// Give the address back, and stop asking for one or keeping it.
    fn unaddress(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if r.lease.take().is_some()
            && let Err(e) = iface::unconfigure(&self.cfg.interface)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        // Nothing goes over a network left, and counting starts afresh on
        // the next one.
        if r.counted.take().is_some() {
            self.tell.tell(Report::Traffic(Traffic::default()));
        }
        self.servers.lock().expect("the DNS servers are not held by a thread that panicked").clear();
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let Some(r) = &mut self.running else { return };
        if r.retry_at.is_some_and(|at| now >= at) {
            r.retry_at = None;
            return self.ask_address();
        }
        if r.asking.is_none()
            && let Some(h) = &r.lease
            && now >= h.due()
        {
            if h.phase >= 2 {
                // The lease ran out with no server to keep it.
                self.unaddress();
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::Addressing;
                }
            }
            return self.ask_address();
        }
        if now >= r.polled_at + POLL {
            self.poll_link();
        }
        if let Some(r) = &self.running
            && r.lease.is_some()
            && r.counted.is_none_or(|c| now >= c.at + TRAFFIC)
        {
            self.count(now);
        }
    }

    /// Read what has gone over the interface, and tell how fast it went
    /// since the last reading.
    fn count(&mut self, now: Instant) {
        let stats = Path::new("/sys/class/net").join(&self.cfg.interface).join("statistics");
        let read = |name: &str| -> Result<u64> {
            let path = stats.join(name);
            let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            text.trim().parse().with_context(|| format!("{} holds no count", path.display()))
        };
        let (rx, tx) = match (read("rx_bytes"), read("tx_bytes")) {
            (Ok(rx), Ok(tx)) => (rx, tx),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let Some(r) = &mut self.running else { return };
        if let Some(c) = r.counted {
            let secs = now.duration_since(c.at).as_secs_f64();
            let rate = |total: u64, before: u64| (total.saturating_sub(before) as f64 / secs).round() as u64;
            self.tell.tell(Report::Traffic(Traffic { rx: rate(rx, c.rx), tx: rate(tx, c.tx) }));
        }
        r.counted = Some(Counted { at: now, rx, tx });
    }

    /// Read the network joined for its signal and speed.
    fn poll_link(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.polled_at = Instant::now();
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        // A plain STATUS has Android's supplicant tell every listener again
        // that the network is connected; this one leaves that out.
        let (signal, status) = match (r.control.ask("SIGNAL_POLL"), r.control.ask("STATUS-NO_EVENTS")) {
            (Ok(signal), Ok(status)) => (signal, status),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let fields = supplicant::fields(&signal);
        if let Some(rssi) = fields.get("RSSI").and_then(|v| v.parse().ok()) {
            link.signal = rssi;
        }
        if let Some(f) = fields.get("FREQUENCY").and_then(|v| v.parse().ok()) {
            link.frequency = f;
        }
        link.speed = fields.get("LINKSPEED").and_then(|v| v.parse().ok());
        link.generation = supplicant::fields(&status).get("wifi_generation").and_then(|v| v.parse().ok());
    }
}

/// Load the driver where its interface is not there yet, and bring the
/// interface up.
///
/// A chip whose connectivity part has only just been started runs its
/// calibration on the first switch-on, which fails, so the switch-on is made
/// more than once where the phone asks for it. The chip's settings are
/// written by the phone's own assistant, which waits for the driver's node
/// and writes them a moment after it comes up; the switch-on waits for the
/// property it sets, so that the driver has settings to read.
/// A warm-up started as the pages come up and the switch on the WLAN
/// page are two threads of this same program. The file lock is kept for
/// programs of their own, but two threads here each open the file afresh
/// and so would take each other for one of those; the second is turned
/// away while the first still holds it. A lock of our own puts them in
/// line, so the switch waits for the warm-up and then finds the interface
/// already there rather than being told it is being brought up already.
static IN_PROGRAM: Mutex<()> = Mutex::new(());

pub(crate) fn bring_up(cfg: &Config, modules: &[PathBuf]) -> Result<()> {
    // The warm-up and the page's switch are threads of this one program, and
    // the warm-up holds this line while the chip calibrates. Wait for it:
    // once it is done bring_up_driver finds the interface already up and
    // returns at once, so the switch simply comes on instead of being told
    // the WLAN is being brought up already. A poisoned lock still carries
    // the bring-up, so recover it rather than failing the switch.
    let _line = match IN_PROGRAM.lock() {
        Ok(held) => held,
        Err(poisoned) => poisoned.into_inner(),
    };
    let _one_at_a_time = BringingUp::take()?;
    bring_up_driver(cfg, modules)
}

/// The one bring-up at a time: the WLAN page's switch and a command run
/// over adb are programs of their own, and two at once switch the chip on
/// twice over and leave one of them waiting for an interface the other
/// already made.
struct BringingUp {
    /// Held open for as long as the bring-up takes; the lock goes when it
    /// is closed.
    _kept: std::fs::File,
}

impl BringingUp {
    fn take() -> Result<BringingUp> {
        let folder = Path::new(RUN);
        fs::create_dir_all(folder).with_context(|| format!("make {}", folder.display()))?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(folder.join("wlan"))
            .context("open where the WLAN's bring-up is kept")?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!("the WLAN is being brought up already");
        }
        Ok(BringingUp { _kept: file })
    }
}

/// Load the driver where its interface is not there yet, and bring the
/// interface up, with the bring-up already this program's.
fn bring_up_driver(cfg: &Config, modules: &[PathBuf]) -> Result<()> {
    let net = Path::new("/sys/class/net").join(&cfg.interface);
    // What each stage of the switch-on took, said in the kernel log: the
    // chip's own calibration is the slow part, and telling it apart from
    // what the recovery does around it is what makes it shorter.
    let began = Instant::now();
    let since = |began: Instant| began.elapsed().as_millis();
    if !net.exists() {
        for mount in &cfg.mounts {
            let at = Path::new(&mount.at);
            if skyward_block::mount::is_mount_point(at)? {
                continue;
            }
            fs::create_dir_all(at).with_context(|| format!("make {}", at.display()))?;
            let device = Path::new(skyward_block::BY_NAME).join(&mount.partition);
            skyward_block::mount::mount_ro(&device, at).with_context(|| format!("mount {} for the WLAN", mount.partition))?;
        }
        for file in &cfg.firmware {
            place(file)?;
        }
        let loading = Instant::now();
        for path in skyward_modules::load(modules, &cfg.modules)? {
            skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
        }
        let _ = skyward_sys::kmsg(&format!("the WLAN's modules are in after {} ms", since(loading)));
        // The drivers make their nodes a moment after the modules are in,
        // and a recovery's ueventd makes them root's alone while the
        // phone's own programs run under other accounts.
        // The waiting is the handover's own, and the nodes it passes over
        // are worth saying: the chip cannot be switched on without them.
        let handing = Instant::now();
        let given = crate::handover::give(&cfg.nodes, NODE_WAIT)?;
        let _ = skyward_sys::kmsg(&format!("the WLAN's nodes are handed over after {} ms", since(handing)));
        if !given.missing.is_empty() {
            let _ = skyward_sys::kmsg(&format!("the WLAN's nodes are not there: {}", given.missing.join(", ")));
        }
        // What writes the chip's settings waits for the driver's node and
        // writes them once, so a bring-up later in the same boot finds the
        // property already set and has nothing to wait for.
        if let Some(settings) = &cfg.settings {
            let written = skyward_sys::prop(&settings.property).as_deref() == Some(settings.value.as_str());
            if !written {
                // A driver that never gets them starts with its own, which
                // is worth saying but not worth leaving the WLAN off for.
                if let Err(e) = skyward_sys::wait_prop(&settings.property, &settings.value, SETTINGS_WAIT) {
                    let _ = skyward_sys::kmsg(&format!("the chip's settings are not written yet: {e:#}"));
                }
            }
        }
        // The chip is switched on again while it is still calibrating: a
        // first switch-on during the calibration is answered with an error,
        // and waiting a whole interface's wait before asking again would let
        // the chip sit idle for as long as the wait lasts after it has
        // finished. Asked again every [`WRITE_AGAIN`] instead, the switch-on
        // lands as soon as the chip is ready, and the whole of what the phone
        // asked for stays the same.
        let until = Instant::now() + INTERFACE_WAIT * cfg.attempts.max(1);
        let mut refused = None;
        let mut asked = 0;
        while !net.exists() && Instant::now() < until {
            asked += 1;
            refused = None;
            for w in &cfg.writes {
                // A missing node is not to be made: fs::write would create
                // a plain file there, and the chip would never see the
                // write. Say it was refused so the page can show why.
                let written = fs::OpenOptions::new()
                    .write(true)
                    .open(&w.path)
                    .and_then(|mut f| f.write_all(w.value.as_bytes()));
                if let Err(e) = written {
                    // A chip that will not start answers so in its own
                    // words; the interface is waited for all the same.
                    let _ = skyward_sys::kmsg(&format!("the WLAN did not take {}: {e}", w.value));
                    refused = Some(format!("writing {} to {} was refused: {e}", w.value, w.path));
                }
            }
            let again = Instant::now() + WRITE_AGAIN;
            while !net.exists() && Instant::now() < again && Instant::now() < until {
                thread::sleep(INTERFACE_POLL);
            }
        }
        let _ = skyward_sys::kmsg(&format!(
            "{} was switched on {asked} times over {} ms",
            cfg.interface,
            since(began)
        ));
        if !net.exists() {
            match refused {
                Some(refused) => bail!("the driver made no {} in {} ms, and {refused}", cfg.interface, since(began)),
                None => bail!("the driver made no {} in {} ms", cfg.interface, since(began)),
            }
        }
    }
    // The driver makes its interface before it will take it up: on a cold
    // start it is still handing the chip its firmware, and the open answers
    // busy until that ends, seconds after the interface appears. Waiting
    // for the interface alone left the first try to fail, and the screen to
    // say so until the WLAN was asked for a second time. The kernel, too,
    // shows an interface among its files a moment before it knows it by
    // name, and answers until then that there is none.
    let until = Instant::now() + INTERFACE_WAIT;
    loop {
        match iface::set_up(&cfg.interface, true) {
            Ok(()) => return Ok(()),
            Err(e) if !still_coming_up(&e) || Instant::now() >= until => return Err(e),
            Err(_) => thread::sleep(INTERFACE_POLL),
        }
    }
}

/// Whether what was answered says the interface is there but not ready to
/// be taken up yet: busy, from the driver, or no such device, from the
/// kernel that is still putting it on its list.
fn still_coming_up(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<std::io::Error>()).any(|io| matches!(io.raw_os_error(), Some(libc::EBUSY | libc::ENODEV)))
}

/// Bring the interface up and have the phone's own supplicant look for
/// networks on it, as the WLAN page does when its switch is turned on, so
/// that a phone reached over adb can be checked without anyone touching the
/// screen. The supplicant is ended afterwards.
pub(crate) fn bring_up_and_scan(cfg: &Config, modules: &[PathBuf]) -> Result<()> {
    let _one_at_a_time = BringingUp::take()?;
    bring_up_driver(cfg, modules)?;
    let libraries = crate::secure::libraries().unwrap_or_else(|e| {
        let _ = skyward_sys::kmsg(&format!("the vendor interface's libraries are not open: {e:#}"));
        None
    });
    let mut child = start_supplicant(cfg, libraries.as_deref())?;
    let socket = Path::new(HOME).join("sockets").join(&cfg.interface);
    let scanned = (|| -> Result<Vec<Bss>> {
        let control = Control::open(&socket)?;
        ensure!(control.ask("PING")?.trim_end() == "PONG", "wpa_supplicant does not answer PING");
        // A chip still settling turns a scan away, so it is asked again now
        // and then until it takes one.
        let until = Instant::now() + SCAN_WAIT;
        loop {
            match control.order("SCAN") {
                Ok(()) => break,
                Err(e) => {
                    ensure!(Instant::now() < until, "ask for a scan: {e:#}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
        // The access points are listed a few seconds after the scan is
        // taken, so the list is asked for until one comes or the wait ends.
        let until = Instant::now() + SCAN_SETTLE;
        let answer = loop {
            let answer = control.ask("SCAN_RESULTS")?;
            if answer.lines().count() > 1 || Instant::now() >= until {
                break answer;
            }
            thread::sleep(Duration::from_millis(500));
        };
        let mut found = Vec::new();
        for line in answer.lines().skip(1) {
            let mut fields = line.split('\t');
            let (Some(bssid), Some(frequency), Some(signal), Some(flags), Some(ssid)) =
                (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            found.push(Bss {
                id: found.len() as u32,
                bssid: bssid.to_string(),
                frequency: frequency.parse().with_context(|| format!("read the frequency of {bssid}"))?,
                signal: signal.parse().with_context(|| format!("read the signal of {bssid}"))?,
                security: Security::of(flags),
                ssid: supplicant::unescape(ssid)?,
            });
        }
        Ok(found)
    })();
    end(&mut child, None);
    let networks = wlan::networks(&scanned?);
    for network in &networks {
        println!("{:>4} dBm  {}", network.signal, network.name);
    }
    println!("{} networks", networks.len());
    Ok(())
}

/// Put a file the driver asks for where the firmware loader looks. One the
/// phone may be without is passed over where the phone has none, and the
/// loader then tells the driver so, as it does in the phone's own system.
fn place(file: &Firmware) -> Result<()> {
    let to = Path::new(FIRMWARE).join(&file.name);
    let dir = to.parent().expect("a firmware file is in a folder");
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    let held = |path: &Path| match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if file.optional && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let bytes = match &file.partition {
        None => held(Path::new(&file.path)).with_context(|| format!("read {}", file.path))?,
        Some(partition) => {
            let at = Path::new(PARTITIONS).join(partition);
            fs::create_dir_all(&at).with_context(|| format!("make {}", at.display()))?;
            skyward_block::mount::mount_ro(&Path::new(skyward_block::BY_NAME).join(partition), &at)?;
            let read = held(&at.join(&file.path)).with_context(|| format!("read {} on {partition}", file.path));
            skyward_block::mount::umount(&at)?;
            read?
        }
    };
    match bytes {
        Some(bytes) => fs::write(&to, bytes).with_context(|| format!("write {}", to.display())),
        None => skyward_sys::kmsg(&format!("the phone has no {}, and the driver starts without it", file.path)),
    }
}

/// Start the supplicant on the interface, and wait for its control socket.
fn start_supplicant(cfg: &Config, libraries: Option<&Path>) -> Result<Child> {
    let home = Path::new(HOME);
    let sockets = home.join("sockets");
    fs::create_dir_all(&sockets).with_context(|| format!("make {}", sockets.display()))?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o755)).with_context(|| format!("open {} to the supplicant", home.display()))?;
    std::os::unix::fs::chown(&sockets, Some(WIFI), Some(WIFI)).with_context(|| format!("give {} to the supplicant", sockets.display()))?;
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o770)).with_context(|| format!("keep {} to the supplicant", sockets.display()))?;
    let settings = home.join("wpa_supplicant.conf");
    fs::write(&settings, format!("ctrl_interface={}\nupdate_config=0\np2p_disabled=1\npmf=1\nsae_pwe=2\n", sockets.display()))
        .with_context(|| format!("write {}", settings.display()))?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).with_context(|| format!("open {} to the supplicant", settings.display()))?;
    let socket = sockets.join(&cfg.interface);
    // One an earlier run left would answer nothing.
    if socket.exists() {
        fs::remove_file(&socket).with_context(|| format!("take away {}", socket.display()))?;
    }
    let mut path: Vec<String> = cfg.libraries.clone();
    if let Some(dir) = libraries {
        path.push(dir.to_string_lossy().into_owned());
    }
    // A system library a vendor library was loaded through may ask for
    // libdl_android.so, which the runtime APEX keeps. Where the bundle is
    // open, or a flattened build keeps it as plain files on the mounted
    // system partition, put that folder on the loader's path; a 4.14
    // kernel cannot always open the bundle itself.
    for dir in [
        "/apex/com.android.runtime/lib64/bionic",
        "/apex/com.android.runtime/lib64",
        "/mnt/system/apex/com.android.runtime/lib64/bionic",
        "/mnt/system/apex/com.android.runtime/lib64",
        "/mnt/system/system/apex/com.android.runtime/lib64/bionic",
        "/system/apex/com.android.runtime/lib64/bionic",
        "/mnt/system/bin/bootstrap/lib64",
        "/mnt/system/bin/bootstrap",
        "/mnt/system/system/lib64",
        "/system/lib64",
    ] {
        if Path::new(dir).join("libdl_android.so").is_file() {
            path.push(dir.to_string());
            break;
        }
    }
    // A supplicant built to register an AIDL service asks for a global
    // control interface and ends at once without one. Give it a socket in
    // the recovery's own folder, which it binds itself: the per-interface
    // socket the recovery reads stays the one in HOME.
    let mut arguments: Vec<String> = Vec::new();
    if let Some(global) = &cfg.global_control {
        if global.starts_with('/') && Path::new(global).exists() {
            fs::remove_file(global).with_context(|| format!("take away {global}"))?;
        }
        arguments.push(format!("-g{global}"));
    }
    arguments.extend(["-i".to_string(), cfg.interface.clone(), "-D".to_string(), "nl80211".to_string(), "-c".to_string(), settings.to_string_lossy().into_owned()]);
    let mut child = Process::new(&cfg.supplicant)
        .args(&arguments)
        .env("LD_LIBRARY_PATH", path.join(":"))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("start {}", cfg.supplicant))?;
    let until = Instant::now() + SOCKET_WAIT;
    while !socket.exists() {
        if let Some(status) = child.try_wait().context("look at wpa_supplicant")? {
            bail!("wpa_supplicant ended as it started: {status}");
        }
        if Instant::now() >= until {
            end(&mut child, None);
            bail!("wpa_supplicant opened no control socket in {} seconds", SOCKET_WAIT.as_secs());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(child)
}

/// End the supplicant: asked to, where it can be, and killed after a while.
fn end(child: &mut Child, control: Option<&Control>) {
    if let Some(c) = control {
        let _ = c.ask("TERMINATE");
        let until = Instant::now() + END_WAIT;
        while Instant::now() < until {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interface_not_ready_yet_is_waited_for_and_any_other_failure_is_told() {
        let answered = |code: i32| Err::<(), _>(std::io::Error::from_raw_os_error(code)).context("read how wlan0 stands").unwrap_err();
        assert!(still_coming_up(&answered(libc::EBUSY)), "the driver is still handing the chip its firmware");
        assert!(still_coming_up(&answered(libc::ENODEV)), "the kernel is still putting the interface on its list");
        assert!(!still_coming_up(&answered(libc::EPERM)));
    }

    #[test]
    fn an_interface_the_kernel_does_not_know_answers_as_one_to_wait_for() {
        assert!(still_coming_up(&iface::set_up("nosuchif0", true).unwrap_err()));
    }
}
