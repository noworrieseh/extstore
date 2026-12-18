// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `extstore daemon`: the supervisor. Runs every enabled mount in
//! `config.toml` as a child process (`extstore mount -f`), restarts children
//! that crash, answers the CLI on `control.sock` (`control.rs`), and stops
//! every child on SIGTERM.
//!
//! One `kqueue` loop, on the main thread, reacts to everything: signals,
//! child exits, messages on each child's socket (`protocol.rs`), control
//! connections, and a 250 ms tick for deadlines (back-off, start timeout,
//! stop escalation). Children's stdout/stderr go to the log thread
//! (`logfile::LogPump`), which appends them to `state/extstore.log`; the
//! supervisor's own log is `supervisor.log` next to `config.toml`. Both
//! rotate by size.
//!
//! The config file is checked every tick; once a change has been stable
//! for half a second (or on SIGHUP, or `extstore reload`) it is reloaded:
//! only the mounts whose entry changed are started, stopped or restarted
//! (see `reconcile`). A config that does not parse or validate is not
//! applied; the running mounts carry on and `status` shows the error.
//!
//! Restart policy, by how a child exited:
//!
//! | exit | action |
//! |---|---|
//! | 0 (clean unmount) | `stopped`, until the next start |
//! | 78 (`EX_CONFIG`) | `failed`, not retried |
//! | 75 (`EX_TEMPFAIL`) | retried with back-off |
//! | anything else, or a signal | crash: restarted with back-off (1 s doubling, capped at `restart_backoff_max`, reset after 10 min up); `crash_loop_limit` crashes within `crash_loop_window` mark it `failed` |

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::conf::{self, Config, MountConf};
use crate::control::{self, MountStatus, Reply, Request};
use crate::diskarb;
use crate::external::fmt_uuid;
use crate::logfile::{self, LogPump, RotatingFile, SharedLog};
use crate::protocol::{self, EXIT_CONFIG, EXIT_TEMPFAIL, FD_ENV, FromChild, ToChild};
use crate::{DaemonArgs, commands, config};

/// A child that has not sent `ready` by then is killed (and counts as a crash).
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// After `stop`, wait this long, then SIGTERM; then SIGKILL after `KILL_AFTER`.
const STOP_GRACE: Duration = Duration::from_secs(10);
const KILL_AFTER: Duration = Duration::from_secs(15);
/// A child that ran this long before crashing starts its back-off afresh.
const BACKOFF_RESET: Duration = Duration::from_secs(600);
const TICK_MS: isize = 250;

const SUPERVISOR_LOG: &str = "supervisor.log";
const LOCK_FILE: &str = "supervisor.lock";

#[derive(Debug, Clone)]
enum State {
    /// Start (again) at this time.
    Waiting(Instant),
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed(String),
}

/// Why a child is being stopped.
#[derive(Debug, Clone, Copy, PartialEq)]
enum StopMode {
    /// The supervisor is shutting down: escalate, never give up.
    Shutdown,
    /// `extstore stop`: a busy child stays up unless forced.
    User { force: bool },
    /// `extstore restart`: start again once it has exited.
    Restart,
    /// The config changed: a busy child stays up and the stop is retried
    /// every few seconds; once it has exited it is started again from the
    /// new entry (`then_start`) or left stopped.
    Reconfig { then_start: bool },
}

/// A control client waiting for something to happen to a mount.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wait {
    Start,
    Stop,
    Drain,
}

struct Proc {
    child: Child,
    sock: UnixStream,
    sock_open: bool,
    buf: Vec<u8>,
    started: Instant,
    stop_sent: Option<Instant>,
    stop_mode: Option<StopMode>,
    /// A config-driven stop found it busy: try again at this time.
    retry_stop: Option<Instant>,
    termed: bool,
}

struct Kid {
    conf: MountConf,
    state: State,
    proc: Option<Proc>,
    crashes: VecDeque<Instant>,
    backoff: Duration,
    drive: Option<bool>,
    /// From the child's last `stats`: journal entries pending, local bytes
    /// and files.
    stats: Option<(u64, Option<u64>, Option<u64>)>,
    waiters: Vec<(u64, Wait)>,
    /// No longer in the config: dropped once its process has exited.
    gone: bool,
    /// Its drive's volume UUID, as its `ready` reported it.
    uuid: Option<String>,
}

/// An eject DiskArbitration is waiting to approve.
struct PendingEject {
    uuid: String,
    done: std::sync::mpsc::SyncSender<()>,
    /// Mounts on that volume that have not answered `eject-ok` yet.
    waiting: Vec<String>,
    deadline: Instant,
}

impl Kid {
    fn new(conf: MountConf, state: State) -> Kid {
        Kid {
            conf,
            state,
            proc: None,
            crashes: VecDeque::new(),
            backoff: Duration::from_secs(1),
            drive: None,
            stats: None,
            waiters: Vec::new(),
            gone: false,
            uuid: None,
        }
    }
}

struct Client {
    stream: UnixStream,
    buf: Vec<u8>,
}

struct Supervisor {
    home: PathBuf,
    exe: PathBuf,
    config_file: PathBuf,
    kq: OwnedFd,
    pump: LogPump,
    log_max: u64,
    log_keep: u32,
    kids: Vec<Kid>,
    listener: UnixListener,
    socket_path: PathBuf,
    clients: HashMap<u64, Client>,
    next_client: u64,
    shutting_down: bool,
    /// The config file as last read, and a change waiting to settle.
    config_stamp: Option<Stamp>,
    pending_stamp: Option<(Option<Stamp>, Instant)>,
    /// Why the file on disk is not the config in effect.
    config_error: Option<String>,
    /// DiskArbitration events and their wake-up pipe, if watching works.
    da: Option<(std::sync::mpsc::Receiver<diskarb::Event>, OwnedFd)>,
    ejects: Vec<PendingEject>,
}

/// What identifies a version of the config file: (mtime s, ns, size, inode).
type Stamp = (i64, i64, u64, u64);

fn stamp(p: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.size(), m.ino()))
}

/// A changed config file is reloaded once it has looked the same this long
/// (so a file being written is not read half-way).
const SETTLE: Duration = Duration::from_millis(500);
/// Between attempts to stop a busy mount whose entry changed.
const RECONFIG_RETRY: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------ kqueue

fn kev(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> libc::kevent {
    libc::kevent { ident, filter, flags, fflags, data, udata: std::ptr::null_mut() }
}

fn kq_change(kq: &OwnedFd, ev: libc::kevent) -> io::Result<()> {
    let r = unsafe { libc::kevent(kq.as_raw_fd(), &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn watch_read(kq: &OwnedFd, fd: RawFd) -> io::Result<()> {
    kq_change(kq, kev(fd as usize, libc::EVFILT_READ, libc::EV_ADD, 0, 0))
}

fn unwatch_read(kq: &OwnedFd, fd: RawFd) {
    let _ = kq_change(kq, kev(fd as usize, libc::EVFILT_READ, libc::EV_DELETE, 0, 0));
}

fn new_kqueue() -> io::Result<OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

// ------------------------------------------------------------------ setup

fn fail(code: u8, msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore daemon: {msg}");
    ExitCode::from(code)
}

/// Exclusive, non-blocking lock on `path`, held as long as the file is open.
fn lock(path: &Path) -> io::Result<Option<std::fs::File>> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(e) };
    }
    Ok(Some(f))
}

/// The control socket, readable and writable by us only. We hold the
/// supervisor lock, so a socket file already there is stale.
fn listen(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

pub fn run(args: DaemonArgs) -> ExitCode {
    let home = match commands::home() {
        Ok(h) => h,
        Err(e) => return fail(EXIT_CONFIG, e),
    };
    let root = config::support_root(&home);
    if let Err(e) = std::fs::create_dir_all(&root) {
        return fail(EXIT_CONFIG, format!("{}: {e}", root.display()));
    }
    let _lock = match lock(&root.join(LOCK_FILE)) {
        Ok(Some(f)) => f,
        Ok(None) => return fail(EXIT_TEMPFAIL, "another supervisor is already running"),
        Err(e) => return fail(1, format!("{}: {e}", root.join(LOCK_FILE).display())),
    };
    let config_file = args.config.clone().unwrap_or_else(|| conf::path_in(&home));
    let config_stamp = stamp(&config_file);
    let cfg = match load_config(&config_file, &home) {
        Ok(c) => c,
        Err(e) => return fail(EXIT_CONFIG, e),
    };

    // Our own log, rotated like the children's.
    let sup_log = match RotatingFile::open(&root.join(SUPERVISOR_LOG), cfg.log_max_size, cfg.log_keep) {
        Ok(f) => SharedLog(Arc::new(Mutex::new(f))),
        Err(e) => return fail(1, format!("{}: {e}", root.join(SUPERVISOR_LOG).display())),
    };
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(sup_log)))
        .try_init();
    // launchd's capture of our stderr (anything before the logger, panics).
    logfile::rotate_if_over(&root.join("supervisor.stderr"), cfg.log_max_size, cfg.log_keep);

    let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(p) => p,
        Err(e) => return fail(1, format!("cannot find my own executable: {e}")),
    };
    let kq = match new_kqueue() {
        Ok(k) => k,
        Err(e) => return fail(1, format!("kqueue: {e}")),
    };
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // Ignored, so only kqueue sees them (EVFILT_SIGNAL still fires).
        unsafe { libc::signal(sig, libc::SIG_IGN) };
        if let Err(e) = kq_change(&kq, kev(sig as usize, libc::EVFILT_SIGNAL, libc::EV_ADD, 0, 0)) {
            return fail(1, format!("kqueue signal: {e}"));
        }
    }
    if let Err(e) = kq_change(&kq, kev(0, libc::EVFILT_TIMER, libc::EV_ADD, 0, TICK_MS)) {
        return fail(1, format!("kqueue timer: {e}"));
    }
    let pump = match LogPump::start() {
        Ok(p) => p,
        Err(e) => return fail(1, format!("log thread: {e}")),
    };
    let socket_path = control::socket_path(&home);
    let listener = match listen(&socket_path) {
        Ok(l) => l,
        Err(e) => return fail(1, format!("{}: {e}", socket_path.display())),
    };
    if let Err(e) = watch_read(&kq, listener.as_raw_fd()) {
        return fail(1, format!("kqueue: {e}"));
    }
    // Without it the mounts simply keep polling their drives every second
    // (`EXTSTORE_TEST_NO_DISKARB` turns it off, for tests).
    let da = match std::env::var_os("EXTSTORE_TEST_NO_DISKARB")
        .map_or_else(diskarb::start, |_| Err(io::Error::other("turned off by EXTSTORE_TEST_NO_DISKARB")))
    {
        Ok((rx, wake)) => match watch_read(&kq, wake.as_raw_fd()) {
            Ok(()) => Some((rx, wake)),
            Err(e) => {
                log::warn!("not watching volumes: kqueue: {e}");
                None
            }
        },
        Err(e) => {
            log::warn!("not watching volumes (DiskArbitration): {e}");
            None
        }
    };

    log::info!(
        "supervisor started (pid {}), config {}, {} mount(s)",
        std::process::id(),
        config_file.display(),
        cfg.mounts.len()
    );
    let now = Instant::now();
    let kids = cfg
        .mounts
        .iter()
        .map(|m| {
            let state = if m.removing {
                State::Failed("being removed (`extstore remove` did not finish)".into())
            } else if m.enabled {
                State::Waiting(now)
            } else {
                State::Stopped
            };
            Kid::new(m.clone(), state)
        })
        .collect();
    let mut sup = Supervisor {
        home,
        exe,
        config_file,
        kq,
        pump,
        log_max: cfg.log_max_size,
        log_keep: cfg.log_keep,
        kids,
        listener,
        socket_path,
        clients: HashMap::new(),
        next_client: 1,
        shutting_down: false,
        config_stamp,
        pending_stamp: None,
        config_error: None,
        da,
        ejects: Vec::new(),
    };
    sup.run_loop();
    let _ = std::fs::remove_file(&sup.socket_path);
    log::info!("all mounts stopped; supervisor exiting");
    ExitCode::SUCCESS
}

fn load_config(file: &Path, home: &Path) -> Result<Config, String> {
    if file.exists() { Config::load(file, home) } else { Config::parse("", home) }
}

fn describe(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(c), _) => format!("exit {c}"),
        (None, Some(s)) => format!("signal {s}"),
        _ => "unknown status".into(),
    }
}

// ------------------------------------------------------------------ loop

impl Supervisor {
    fn run_loop(&mut self) {
        let mut events: Vec<libc::kevent> = (0..32).map(|_| kev(0, 0, 0, 0, 0)).collect();
        self.tick();
        loop {
            if self.shutting_down && self.kids.iter().all(|k| k.proc.is_none()) {
                return;
            }
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as _,
                    std::ptr::null(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    log::error!("kevent: {e}");
                    std::thread::sleep(Duration::from_millis(TICK_MS as u64));
                }
                continue;
            }
            for ev in &events[..n as usize] {
                match ev.filter {
                    libc::EVFILT_SIGNAL => self.signal(ev.ident as i32),
                    libc::EVFILT_READ => self.readable(ev.ident as RawFd),
                    libc::EVFILT_PROC => self.reap(),
                    _ => {}
                }
            }
            // Deadlines, and exits a lost EVFILT_PROC would miss.
            self.tick();
        }
    }

    fn signal(&mut self, sig: i32) {
        match sig {
            libc::SIGTERM | libc::SIGINT => {
                if !self.shutting_down {
                    log::info!("signal {sig}: stopping every mount");
                    self.shutting_down = true;
                    for i in 0..self.kids.len() {
                        self.stop(i, StopMode::Shutdown);
                    }
                }
            }
            libc::SIGHUP if !self.shutting_down => {
                let _ = self.reload("SIGHUP");
            }
            _ => {}
        }
    }

    fn tick(&mut self) {
        self.reap();
        self.drop_gone();
        self.eject_deadlines();
        if !self.shutting_down {
            self.check_config_file();
        }
        let now = Instant::now();
        for i in 0..self.kids.len() {
            if !self.shutting_down && matches!(self.kids[i].state, State::Waiting(at) if now >= at) {
                self.spawn(i);
                continue;
            }
            let k = &mut self.kids[i];
            if let State::Starting = k.state {
                let p = k.proc.as_mut().expect("starting kid has a process");
                if now.duration_since(p.started) > START_TIMEOUT && !p.termed {
                    log::warn!(
                        "'{}' did not report ready in {}s; terminating it",
                        k.conf.name,
                        START_TIMEOUT.as_secs()
                    );
                    signal_child(&p.child, libc::SIGTERM);
                    p.termed = true;
                    p.stop_sent.get_or_insert(now);
                }
            }
            // Retry a config-driven stop that found the mount busy.
            let k = &mut self.kids[i];
            if let Some(p) = &mut k.proc
                && p.retry_stop.is_some_and(|t| now >= t)
            {
                p.retry_stop = None;
                p.stop_sent = Some(now);
                send(p, &ToChild::Stop);
            }
            // Escalate a stop that is taking too long. A busy mount answers
            // `busy`, which clears `stop_sent` (see `message`).
            let k = &mut self.kids[i];
            if let Some(p) = &mut k.proc
                && let Some(t) = p.stop_sent
            {
                let waited = now.duration_since(t);
                if waited > KILL_AFTER {
                    log::warn!("'{}' still running {}s after stop; killing it", k.conf.name, waited.as_secs());
                    signal_child(&p.child, libc::SIGKILL);
                } else if waited > STOP_GRACE && !p.termed {
                    log::warn!("'{}' did not stop in {}s; sending SIGTERM", k.conf.name, STOP_GRACE.as_secs());
                    signal_child(&p.child, libc::SIGTERM);
                    p.termed = true;
                }
            }
        }
    }

    /// Start child `i`.
    fn spawn(&mut self, i: usize) {
        let name = self.kids[i].conf.name.clone();
        match self.start_process(i) {
            Ok(p) => {
                log::info!("started '{name}' (pid {})", p.child.id());
                let k = &mut self.kids[i];
                k.proc = Some(p);
                k.state = State::Starting;
            }
            Err(e) => {
                log::error!("cannot start '{name}': {e}");
                self.after_crash(i, Duration::ZERO);
                self.resolve_start_failure(i, &format!("cannot start: {e}"));
            }
        }
    }

    fn start_process(&mut self, i: usize) -> io::Result<Proc> {
        let conf = &self.kids[i].conf;
        let (ours, theirs) = UnixStream::pair()?;
        let (log_r, log_w) = logfile::pipe()?;
        let their_fd = theirs.as_raw_fd();
        let mut cmd = Command::new(&self.exe);
        cmd.args(conf.child_args())
            .env(FD_ENV, "3")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_w.try_clone()?))
            .stderr(Stdio::from(log_w));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if their_fd == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0);
                } else if libc::dup2(their_fd, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // We ignore these; the mount needs libfuse's handlers.
                for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(theirs);
        drop(cmd); // closes our copies of the log pipe's write end

        let log = conf.state_dir(&self.home).join("extstore.log");
        if let Err(e) = self.pump.add(log_r, &log, self.log_max, self.log_keep) {
            log::warn!("cannot log '{}' to {}: {e}", conf.name, log.display());
        }
        ours.set_nonblocking(true)?;
        watch_read(&self.kq, ours.as_raw_fd())?;
        // If it already exited, the tick's reap catches it.
        let _ = kq_change(
            &self.kq,
            kev(child.id() as usize, libc::EVFILT_PROC, libc::EV_ADD | libc::EV_ONESHOT, libc::NOTE_EXIT, 0),
        );
        Ok(Proc {
            child,
            sock: ours,
            sock_open: true,
            buf: Vec::new(),
            started: Instant::now(),
            stop_sent: None,
            stop_mode: None,
            retry_stop: None,
            termed: false,
        })
    }

    /// Ask child `i` to stop (or forget a pending start).
    fn stop(&mut self, i: usize, mode: StopMode) {
        let k = &mut self.kids[i];
        match &mut k.proc {
            Some(p) => {
                // A shutdown overrides whatever stop was under way.
                if p.stop_mode != Some(StopMode::Shutdown) {
                    p.stop_mode = Some(mode);
                }
                if p.stop_sent.is_none() {
                    send(p, &ToChild::Stop);
                    p.stop_sent = Some(Instant::now());
                }
                if mode == (StopMode::User { force: true }) && !p.termed {
                    signal_child(&p.child, libc::SIGTERM);
                    p.termed = true;
                }
                k.state = State::Stopping;
            }
            None => {
                if matches!(k.state, State::Waiting(_)) {
                    k.state = State::Stopped;
                }
            }
        }
    }

    /// Collect every child that has exited.
    fn reap(&mut self) {
        for i in 0..self.kids.len() {
            let status = match self.kids[i].proc.as_mut().map(|p| p.child.try_wait()) {
                Some(Ok(Some(s))) => s,
                _ => continue,
            };
            self.drain_socket(i);
            let p = self.kids[i].proc.take().expect("checked above");
            self.exited(i, status, p.started.elapsed(), p.stop_mode);
        }
    }

    fn exited(&mut self, i: usize, status: ExitStatus, ran: Duration, stop_mode: Option<StopMode>) {
        let name = self.kids[i].conf.name.clone();
        let how = describe(status);
        log::info!("'{name}' exited ({how}) after {}s", ran.as_secs());
        self.eject_answered(&name);
        self.kids[i].drive = None;
        self.kids[i].stats = None;

        if self.shutting_down || matches!(stop_mode, Some(StopMode::User { .. } | StopMode::Shutdown)) {
            self.kids[i].state = State::Stopped;
        } else if matches!(stop_mode, Some(StopMode::Restart | StopMode::Reconfig { then_start: true })) {
            self.restart_now(i);
        } else if stop_mode == Some(StopMode::Reconfig { then_start: false }) {
            self.kids[i].state = State::Stopped;
        } else {
            let k = &mut self.kids[i];
            match status.code() {
                Some(0) => {
                    log::info!("'{name}' was unmounted; leaving it stopped");
                    k.state = State::Stopped;
                }
                Some(c) if c == EXIT_CONFIG as i32 => {
                    let why = format!(
                        "cannot start as configured (exit {c}); see {}",
                        k.conf.state_dir(&self.home).join("extstore.log").display()
                    );
                    log::error!("'{name}' failed: {why}");
                    k.state = State::Failed(why);
                }
                Some(c) if c == EXIT_TEMPFAIL as i32 => {
                    let d = next_backoff(k);
                    log::info!("'{name}' cannot start yet; retrying in {}s", d.as_secs());
                    k.state = State::Waiting(Instant::now() + d);
                }
                _ => self.after_crash(i, ran),
            }
        }

        // Tell whoever is waiting.
        let waiters = std::mem::take(&mut self.kids[i].waiters);
        let mut keep = Vec::new();
        for (cid, w) in waiters {
            match (w, &self.kids[i].state) {
                (Wait::Stop, _) => self.reply(cid, &Reply::Ok),
                (Wait::Drain, _) => self.reply(cid, &Reply::Error { message: format!("'{name}' exited ({how})") }),
                // Restarting: still waiting for it to come up.
                (Wait::Start, State::Waiting(_))
                    if matches!(stop_mode, Some(StopMode::Restart | StopMode::Reconfig { then_start: true })) =>
                {
                    keep.push((cid, w))
                }
                (Wait::Start, State::Failed(why)) => self.reply(cid, &Reply::Error { message: why.clone() }),
                (Wait::Start, State::Waiting(at)) => {
                    let secs = at.saturating_duration_since(Instant::now()).as_secs();
                    self.reply(cid, &Reply::Error { message: format!("'{name}' exited ({how}); retrying in {secs}s") })
                }
                (Wait::Start, _) => self.reply(cid, &Reply::Error { message: format!("'{name}' exited ({how})") }),
            }
        }
        self.kids[i].waiters.extend(keep);
    }

    /// Re-read child `i`'s entry and start it at once.
    fn restart_now(&mut self, i: usize) {
        let name = self.kids[i].conf.name.clone();
        match load_config(&self.config_file, &self.home).map(|c| c.mount(&name).cloned()) {
            Ok(Some(c)) if !c.removing => {
                let k = &mut self.kids[i];
                k.conf = c;
                k.crashes.clear();
                k.backoff = Duration::from_secs(1);
                k.state = State::Waiting(Instant::now());
            }
            Ok(_) => {
                log::warn!("'{name}' is no longer in the config; not restarting it");
                self.kids[i].state = State::Stopped;
            }
            Err(e) => {
                log::error!("not restarting '{name}': {e}");
                self.kids[i].state = State::Failed(e);
            }
        }
    }

    /// Restart a crashed child with back-off, or give up on a crash loop.
    fn after_crash(&mut self, i: usize, ran: Duration) {
        let k = &mut self.kids[i];
        k.state = crashed(k, ran, Instant::now());
    }

    fn resolve_start_failure(&mut self, i: usize, why: &str) {
        let waiters = std::mem::take(&mut self.kids[i].waiters);
        for (cid, w) in waiters {
            if w == Wait::Start {
                self.reply(cid, &Reply::Error { message: why.to_string() });
            } else {
                self.kids[i].waiters.push((cid, w));
            }
        }
    }

    fn readable(&mut self, fd: RawFd) {
        if fd == self.listener.as_raw_fd() {
            self.accept();
        } else if self.da.as_ref().is_some_and(|(_, w)| w.as_raw_fd() == fd) {
            self.volume_events();
        } else if let Some(i) =
            self.kids.iter().position(|k| k.proc.as_ref().is_some_and(|p| p.sock_open && p.sock.as_raw_fd() == fd))
        {
            self.drain_socket(i);
        } else if let Some(cid) = self.clients.iter().find(|(_, c)| c.stream.as_raw_fd() == fd).map(|(id, _)| *id) {
            self.client_readable(cid);
        }
    }

    /// Read and handle everything child `i` has sent.
    fn drain_socket(&mut self, i: usize) {
        let mut lines = Vec::new();
        {
            let k = &mut self.kids[i];
            let Some(p) = k.proc.as_mut() else { return };
            if !p.sock_open {
                return;
            }
            let mut chunk = [0u8; 4096];
            loop {
                match p.sock.read(&mut chunk) {
                    Ok(0) => {
                        // The child closed it (it is exiting): stop watching.
                        unwatch_read(&self.kq, p.sock.as_raw_fd());
                        p.sock_open = false;
                        break;
                    }
                    Ok(n) => p.buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::warn!("'{}' socket: {e}", k.conf.name);
                        unwatch_read(&self.kq, p.sock.as_raw_fd());
                        p.sock_open = false;
                        break;
                    }
                }
            }
            while let Some(pos) = p.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = p.buf.drain(..=pos).collect();
                lines.push(String::from_utf8_lossy(&line).into_owned());
            }
        }
        for l in lines {
            self.message(i, &l);
        }
    }

    /// Answer every client waiting on child `i` for `w`.
    fn resolve(&mut self, i: usize, w: Wait, r: &Reply) {
        let waiters = std::mem::take(&mut self.kids[i].waiters);
        for (cid, ww) in waiters {
            if ww == w {
                self.reply(cid, r);
            } else {
                self.kids[i].waiters.push((cid, ww));
            }
        }
    }

    fn message(&mut self, i: usize, line: &str) {
        let name = self.kids[i].conf.name.clone();
        match protocol::decode::<FromChild>(line) {
            Ok(FromChild::Ready { mountpoint, external_uuid }) => {
                let external_uuid_copy = external_uuid.clone();
                log::info!(
                    "'{name}' is mounted at {mountpoint}{}",
                    external_uuid.map(|u| format!(" (drive {u})")).unwrap_or_default()
                );
                if matches!(self.kids[i].state, State::Starting) {
                    self.kids[i].state = State::Running;
                }
                self.kids[i].uuid = external_uuid_copy;
                if self.da.is_some()
                    && let Some(p) = self.kids[i].proc.as_mut()
                {
                    send(p, &ToChild::DriveWatch);
                }
                self.resolve(i, Wait::Start, &Reply::Ok);
            }
            Ok(FromChild::Drive { present }) => {
                let k = &mut self.kids[i];
                if k.drive != Some(present) {
                    log::info!("'{name}': drive {}", if present { "connected" } else { "not available" });
                    k.drive = Some(present);
                }
            }
            Ok(FromChild::Stats { journal_pending, local_bytes, local_files }) => {
                self.kids[i].stats = Some((journal_pending, local_bytes, local_files));
            }
            Ok(FromChild::Ok) => log::debug!("'{name}': ok"),
            Ok(FromChild::Busy) => {
                let k = &mut self.kids[i];
                let Some(p) = k.proc.as_mut() else { return };
                match p.stop_mode {
                    Some(StopMode::User { force: false } | StopMode::Restart) => {
                        // Call the stop off: the mount stays up.
                        log::info!("'{name}' is busy (files open); not stopping it");
                        p.stop_mode = None;
                        p.stop_sent = None;
                        k.state = State::Running;
                        self.resolve(i, Wait::Stop, &Reply::Busy);
                        self.resolve(i, Wait::Start, &Reply::Busy);
                    }
                    Some(StopMode::Reconfig { .. }) => {
                        log::info!(
                            "'{name}' is busy (files open); its config changed, trying again in {}s",
                            RECONFIG_RETRY.as_secs()
                        );
                        p.stop_sent = None;
                        p.retry_stop = Some(Instant::now() + RECONFIG_RETRY);
                    }
                    _ => log::info!("'{name}' is busy (files open); waiting for it to stop"),
                }
            }
            Ok(FromChild::Drained) => self.resolve(i, Wait::Drain, &Reply::Ok),
            Ok(FromChild::EjectOk) => self.eject_answered(&name),
            Ok(FromChild::DriveAbsent) => self.resolve(i, Wait::Drain, &Reply::DriveAbsent),
            Ok(FromChild::Error { message }) => {
                log::warn!("'{name}' reported an error: {message}");
                self.resolve(i, Wait::Drain, &Reply::Error { message });
            }
            Err(e) => log::warn!("'{name}' sent something unexpected ({e}): {}", line.trim_end()),
        }
    }

    // -------------------------------------------------------------- control

    fn accept(&mut self) {
        loop {
            let stream = match self.listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    log::warn!("control socket: {e}");
                    return;
                }
            };
            let (mut uid, mut gid) = (0, 0);
            if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
                || uid != unsafe { libc::getuid() }
            {
                log::warn!("control socket: refusing a connection from uid {uid}");
                continue;
            }
            if stream.set_nonblocking(true).is_err() || watch_read(&self.kq, stream.as_raw_fd()).is_err() {
                continue;
            }
            let id = self.next_client;
            self.next_client += 1;
            self.clients.insert(id, Client { stream, buf: Vec::new() });
        }
    }

    fn client_readable(&mut self, cid: u64) {
        let mut lines = Vec::new();
        let mut closed = false;
        if let Some(c) = self.clients.get_mut(&cid) {
            let mut chunk = [0u8; 4096];
            loop {
                match c.stream.read(&mut chunk) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => c.buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            while let Some(pos) = c.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = c.buf.drain(..=pos).collect();
                lines.push(String::from_utf8_lossy(&line).into_owned());
            }
        }
        for l in lines {
            match serde_json::from_str::<Request>(l.trim_end()) {
                Ok(r) => self.request(cid, r),
                Err(e) => self.reply(cid, &Reply::Error { message: format!("bad request: {e}") }),
            }
        }
        if closed {
            self.drop_client(cid);
        }
    }

    fn drop_client(&mut self, cid: u64) {
        if let Some(c) = self.clients.remove(&cid) {
            unwatch_read(&self.kq, c.stream.as_raw_fd());
        }
        for k in &mut self.kids {
            k.waiters.retain(|(c, _)| *c != cid);
        }
    }

    fn reply(&mut self, cid: u64, r: &Reply) {
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let mut line = serde_json::to_string(r).expect("replies serialize");
        line.push('\n');
        // Replies are small; a client that cannot take one is dropped.
        let _ = c.stream.set_nonblocking(false);
        let _ = c.stream.set_write_timeout(Some(Duration::from_secs(2)));
        let ok = c.stream.write_all(line.as_bytes()).is_ok();
        let _ = c.stream.set_nonblocking(true);
        if !ok {
            self.drop_client(cid);
        }
    }

    fn kid(&self, name: &str) -> Option<usize> {
        self.kids.iter().position(|k| k.conf.name == name)
    }

    fn request(&mut self, cid: u64, req: Request) {
        log::debug!("control: {req:?}");
        if self.shutting_down && !matches!(req, Request::Status) {
            return self.reply(cid, &Reply::Error { message: "the supervisor is shutting down".into() });
        }
        match req {
            Request::Status => {
                let mounts = self.kids.iter().filter(|k| !k.gone || k.proc.is_some()).map(status_of).collect();
                let config_error = self.config_error.clone();
                self.reply(cid, &Reply::Status { mounts, config_error });
            }
            Request::Start { name } => self.req_start(cid, &name),
            Request::Stop { name, force } => match self.kid(&name) {
                None => self.reply(cid, &Reply::Error { message: format!("no mount named '{name}'") }),
                Some(i) if self.kids[i].proc.is_none() => {
                    self.stop(i, StopMode::User { force });
                    self.reply(cid, &Reply::Ok);
                }
                Some(i) => {
                    log::info!("stopping '{name}'{} (requested)", if force { " by force" } else { "" });
                    self.kids[i].waiters.push((cid, Wait::Stop));
                    self.stop(i, StopMode::User { force });
                }
            },
            Request::Restart { name } => match self.kid(&name) {
                Some(i) if self.kids[i].proc.is_some() => {
                    log::info!("restarting '{name}' (requested)");
                    self.kids[i].waiters.push((cid, Wait::Start));
                    self.stop(i, StopMode::Restart);
                }
                _ => self.req_start(cid, &name),
            },
            Request::Drain { name } => match self.kid(&name) {
                Some(i) if matches!(self.kids[i].state, State::Running) => {
                    self.kids[i].waiters.push((cid, Wait::Drain));
                    if let Some(p) = self.kids[i].proc.as_mut() {
                        send(p, &ToChild::Drain);
                    }
                }
                Some(_) => self.reply(cid, &Reply::Error { message: format!("'{name}' is not running") }),
                None => self.reply(cid, &Reply::Error { message: format!("no mount named '{name}'") }),
            },
            Request::Reload => match self.reload("requested") {
                Ok(changes) => self.reply(cid, &Reply::Reloaded { changes }),
                Err(message) => self.reply(cid, &Reply::Error { message }),
            },
            Request::Forget { name } => match self.kid(&name) {
                Some(i) if self.kids[i].proc.is_some() => {
                    self.reply(cid, &Reply::Error { message: format!("'{name}' is still running") })
                }
                Some(i) => {
                    log::info!("forgetting '{name}'");
                    let k = self.kids.remove(i);
                    for (c, _) in k.waiters {
                        self.reply(c, &Reply::Error { message: format!("'{name}' was removed") });
                    }
                    self.reply(cid, &Reply::Ok);
                }
                None => self.reply(cid, &Reply::Ok),
            },
        }
    }

    /// Start `name` from its current config entry; answer once it is up.
    fn req_start(&mut self, cid: u64, name: &str) {
        let conf = match load_config(&self.config_file, &self.home) {
            Ok(c) => c.mount(name).cloned(),
            Err(e) => return self.reply(cid, &Reply::Error { message: e }),
        };
        let Some(conf) = conf else {
            return self.reply(cid, &Reply::Error { message: format!("no mount named '{name}' in the config") });
        };
        if conf.removing {
            return self.reply(cid, &Reply::Error { message: format!("'{name}' is being removed") });
        }
        let i = match self.kid(name) {
            Some(i) => i,
            None => {
                self.kids.push(Kid::new(conf.clone(), State::Stopped));
                self.kids.len() - 1
            }
        };
        let k = &mut self.kids[i];
        match k.state {
            State::Running => return self.reply(cid, &Reply::Ok),
            State::Starting => {}
            State::Stopping => {
                return self
                    .reply(cid, &Reply::Error { message: format!("'{name}' is stopping; try again when it has") });
            }
            State::Waiting(_) | State::Stopped | State::Failed(_) => {
                log::info!("starting '{name}' (requested)");
                k.conf = conf;
                k.crashes.clear();
                k.backoff = Duration::from_secs(1);
                k.state = State::Waiting(Instant::now());
            }
        }
        k.waiters.push((cid, Wait::Start));
    }
}

// ------------------------------------------------------------------ volumes

impl Supervisor {
    /// Handle what the DiskArbitration thread has posted.
    fn volume_events(&mut self) {
        let mut events = Vec::new();
        if let Some((rx, wake)) = &self.da {
            let mut buf = [0u8; 256];
            unsafe { libc::read(wake.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                diskarb::Event::Changed(u) => {
                    let uuid = fmt_uuid(&u);
                    for k in &mut self.kids {
                        // Mounts that have not learned their drive yet ask too.
                        if let Some(p) = k.proc.as_mut()
                            && k.uuid.as_ref().is_none_or(|x| *x == uuid)
                        {
                            send(p, &ToChild::DriveChanged { uuid: uuid.clone() });
                        }
                    }
                }
                diskarb::Event::Unmount { uuid, done } => {
                    let uuid = fmt_uuid(&uuid);
                    let mut waiting = Vec::new();
                    for k in &mut self.kids {
                        if k.uuid.as_deref() == Some(uuid.as_str())
                            && let Some(p) = k.proc.as_mut()
                            && p.sock_open
                        {
                            send(p, &ToChild::PrepareEject { uuid: uuid.clone() });
                            waiting.push(k.conf.name.clone());
                        }
                    }
                    if waiting.is_empty() {
                        let _ = done.try_send(());
                        continue;
                    }
                    log::info!("volume {uuid} is being ejected; letting {} finish copying to it", waiting.join(", "));
                    self.ejects.push(PendingEject {
                        uuid,
                        done,
                        waiting,
                        deadline: Instant::now() + diskarb::APPROVAL_WAIT,
                    });
                }
            }
        }
    }

    /// `name` answered `eject-ok` (or exited): approve ejects it was the
    /// last one holding up.
    fn eject_answered(&mut self, name: &str) {
        for e in &mut self.ejects {
            e.waiting.retain(|n| n != name);
        }
        self.ejects.retain(|e| {
            if e.waiting.is_empty() {
                log::info!("volume {}: every mount on it is ready; the eject goes ahead", e.uuid);
                let _ = e.done.try_send(());
                false
            } else {
                true
            }
        });
    }

    fn eject_deadlines(&mut self) {
        let now = Instant::now();
        self.ejects.retain(|e| {
            if now < e.deadline {
                return true;
            }
            log::warn!("volume {}: {} did not answer in time; the eject goes ahead", e.uuid, e.waiting.join(", "));
            let _ = e.done.try_send(());
            false
        });
    }
}

// ------------------------------------------------------------------ reload

/// Whether a change from `a` to `b` needs the mount restarted: anything
/// on the child's command line except the limits it can change live
/// (`set-limits`). Adding or removing `max_local` needs a restart: it
/// decides which threads the mount runs.
fn needs_restart(a: &MountConf, b: &MountConf) -> bool {
    if a.max_local.is_some() != b.max_local.is_some() {
        return true;
    }
    let mut b2 = b.clone();
    b2.max_local = a.max_local;
    b2.min_free = a.min_free;
    b2.evict_interval = a.evict_interval;
    b2.promote_after = a.promote_after;
    a.child_args() != b2.child_args()
}

fn limits_differ(a: &MountConf, b: &MountConf) -> bool {
    (a.max_local, a.min_free, a.evict_interval, a.promote_after)
        != (b.max_local, b.min_free, b.evict_interval, b.promote_after)
}

impl Supervisor {
    /// Reload when the config file has changed and settled.
    fn check_config_file(&mut self) {
        let now_stamp = stamp(&self.config_file);
        if now_stamp == self.config_stamp {
            self.pending_stamp = None;
            return;
        }
        match self.pending_stamp {
            Some((s, since)) if s == now_stamp => {
                if since.elapsed() >= SETTLE {
                    self.pending_stamp = None;
                    let _ = self.reload("the config file changed");
                }
            }
            _ => self.pending_stamp = Some((now_stamp, Instant::now())),
        }
    }

    /// Re-read the config and apply it. Returns what changed.
    fn reload(&mut self, why: &str) -> Result<Vec<String>, String> {
        self.config_stamp = stamp(&self.config_file);
        let cfg = match load_config(&self.config_file, &self.home) {
            Ok(c) => c,
            Err(e) => {
                log::error!("reload ({why}): not applied, the running mounts are unchanged: {e}");
                self.config_error = Some(e.clone());
                return Err(e);
            }
        };
        if self.config_error.take().is_some() {
            log::info!("the config file is valid again");
        }
        self.log_max = cfg.log_max_size;
        self.log_keep = cfg.log_keep;
        let changes = self.reconcile(&cfg);
        if changes.is_empty() {
            log::info!("reload ({why}): nothing changed");
        }
        for c in &changes {
            log::info!("reload ({why}): {c}");
        }
        Ok(changes)
    }

    /// Bring the running mounts in line with `cfg`.
    fn reconcile(&mut self, cfg: &Config) -> Vec<String> {
        let mut changes = Vec::new();
        let now = Instant::now();
        // Gone from the config.
        for i in 0..self.kids.len() {
            if self.kids[i].gone || cfg.mount(&self.kids[i].conf.name).is_some() {
                continue;
            }
            self.kids[i].gone = true;
            let name = self.kids[i].conf.name.clone();
            if self.kids[i].proc.is_some() {
                changes.push(format!("'{name}': removed from the config; stopping it"));
                self.stop(i, StopMode::Reconfig { then_start: false });
            } else {
                changes.push(format!("'{name}': removed from the config"));
            }
        }
        for m in &cfg.mounts {
            let Some(i) = self.kid(&m.name).filter(|i| !self.kids[*i].gone) else {
                let state = if m.removing {
                    State::Failed("being removed (`extstore remove` did not finish)".into())
                } else if m.enabled {
                    State::Waiting(now)
                } else {
                    State::Stopped
                };
                changes.push(format!(
                    "'{}': added{}",
                    m.name,
                    if matches!(state, State::Waiting(_)) { "; starting it" } else { " (not started)" }
                ));
                // A gone kid with the same name still exiting keeps its slot.
                if let Some(j) = self.kid(&m.name) {
                    self.kids[j].gone = false;
                    self.kids[j].conf = m.clone();
                    if self.kids[j].proc.is_some() {
                        // It is stopping; start it again from the new entry.
                        if let Some(p) = self.kids[j].proc.as_mut() {
                            p.stop_mode = Some(StopMode::Reconfig { then_start: m.enabled && !m.removing });
                        }
                    } else {
                        self.kids[j].state = state;
                    }
                } else {
                    self.kids.push(Kid::new(m.clone(), state));
                }
                continue;
            };
            let old = self.kids[i].conf.clone();
            if old == *m {
                continue;
            }
            let running = self.kids[i].proc.is_some();
            let k = &mut self.kids[i];
            k.conf = m.clone();
            if m.removing {
                if !running {
                    k.state = State::Failed("being removed".into());
                }
                continue; // `extstore remove` drives the rest
            }
            if !m.enabled {
                if running {
                    changes.push(format!("'{}': disabled; stopping it", m.name));
                    self.stop(i, StopMode::Reconfig { then_start: false });
                } else {
                    if matches!(k.state, State::Waiting(_)) {
                        k.state = State::Stopped;
                    }
                    changes.push(format!("'{}': disabled", m.name));
                }
                continue;
            }
            if running {
                if needs_restart(&old, m) {
                    changes.push(format!("'{}': changed; restarting it", m.name));
                    self.stop(i, StopMode::Reconfig { then_start: true });
                } else if limits_differ(&old, m) {
                    if let Some(p) = self.kids[i].proc.as_mut() {
                        send(
                            p,
                            &ToChild::SetLimits {
                                max_local: m.max_local,
                                evict_interval: m.evict_interval,
                                promote_after: m.promote_after,
                                min_free: m.min_free,
                            },
                        );
                    }
                    changes.push(format!("'{}': limits changed; applied without a restart", m.name));
                } else {
                    changes.push(format!("'{}': updated (no restart needed)", m.name));
                }
                continue;
            }
            // Not running: an enabled mount that is stopped, failed or
            // waiting starts afresh with the new entry.
            let was = match &k.state {
                State::Failed(_) => "failed",
                State::Stopped if !old.enabled => "disabled",
                State::Stopped => "stopped",
                _ => "",
            };
            if was == "stopped" && old.enabled && !needs_restart(&old, m) {
                // Unmounted by hand or `extstore stop` raced us: leave it.
                changes.push(format!("'{}': updated", m.name));
                continue;
            }
            k.crashes.clear();
            k.backoff = Duration::from_secs(1);
            k.state = State::Waiting(now);
            changes.push(format!(
                "'{}': {}; starting it",
                m.name,
                if was.is_empty() { "changed".to_string() } else { format!("changed (was {was})") }
            ));
        }
        changes
    }

    /// Drop mounts that left the config once their process is gone.
    fn drop_gone(&mut self) {
        while let Some(i) = self.kids.iter().position(|k| k.gone && k.proc.is_none()) {
            let k = self.kids.remove(i);
            log::info!("'{}' is no longer managed", k.conf.name);
            for (c, _) in k.waiters {
                self.reply(c, &Reply::Error { message: format!("'{}' was removed from the config", k.conf.name) });
            }
        }
    }
}

fn status_of(k: &Kid) -> MountStatus {
    let (state, detail) = match &k.state {
        State::Waiting(at) => {
            ("waiting", Some(format!("starts in {}s", at.saturating_duration_since(Instant::now()).as_secs())))
        }
        State::Starting => ("starting", None),
        State::Running => ("running", None),
        State::Stopping => ("stopping", None),
        State::Stopped if !k.conf.enabled => ("stopped", Some("disabled in the config".into())),
        State::Stopped => ("stopped", None),
        State::Failed(_) if k.conf.removing => {
            ("removing", Some("`extstore remove` did not finish; run it again".into()))
        }
        State::Failed(why) => ("failed", Some(why.clone())),
    };
    MountStatus {
        name: k.conf.name.clone(),
        mountpoint: k.conf.mountpoint.to_string_lossy().into_owned(),
        state: state.into(),
        detail,
        pid: k.proc.as_ref().map(|p| p.child.id()),
        uptime_secs: k.proc.as_ref().map(|p| p.started.elapsed().as_secs()),
        drive: k.drive,
        journal_pending: k.stats.map(|s| s.0),
        local_bytes: k.stats.and_then(|s| s.1),
        local_files: k.stats.and_then(|s| s.2),
    }
}

/// What a child that crashed at `now`, after running for `ran`, does next:
/// start again after its back-off, or `Failed` once `crash_loop_limit`
/// crashes fall within `crash_loop_window`.
fn crashed(k: &mut Kid, ran: Duration, now: Instant) -> State {
    let policy = k.conf.policy.clone();
    if ran >= BACKOFF_RESET {
        k.backoff = Duration::from_secs(1);
    }
    k.crashes.push_back(now);
    while k.crashes.front().is_some_and(|t| now.duration_since(*t) > policy.crash_loop_window) {
        k.crashes.pop_front();
    }
    if k.crashes.len() as u32 >= policy.crash_loop_limit {
        let why = format!(
            "crashed {} times within {}s (crash_loop_limit {})",
            k.crashes.len(),
            policy.crash_loop_window.as_secs(),
            policy.crash_loop_limit
        );
        log::error!("'{}' failed: {why}; not restarting it", k.conf.name);
        return State::Failed(why);
    }
    let d = next_backoff(k);
    log::warn!("'{}' crashed; restarting in {}s", k.conf.name, d.as_secs());
    State::Waiting(now + d)
}

fn next_backoff(k: &mut Kid) -> Duration {
    let d = k.backoff;
    k.backoff = (k.backoff * 2).min(k.conf.policy.backoff_max);
    d.min(k.conf.policy.backoff_max)
}

fn send(p: &mut Proc, m: &ToChild) {
    if p.sock_open
        && let Err(e) = p.sock.write_all(protocol::encode(m).as_bytes())
    {
        log::debug!("writing to child: {e}");
    }
}

fn signal_child(c: &Child, sig: i32) {
    unsafe { libc::kill(c.id() as libc::pid_t, sig) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(extra: &str) -> MountConf {
        let text = format!("[[mount]]\nmountpoint = \"/m\"\nexternal = \"/Volumes/X/m\"\n{extra}\n");
        Config::parse(&text, Path::new("/Users/u")).unwrap().mounts.remove(0)
    }

    #[test]
    fn what_needs_a_restart() {
        let base = mount("max_local = \"20G\"");
        // Limits change live.
        for live in [
            "max_local = \"5G\"",
            "max_local = \"20G\"\nmin_free = \"2G\"",
            "max_local = \"20G\"\nevict_interval = 5",
            "max_local = \"20G\"\npromote_after = 0",
        ] {
            let m = mount(live);
            assert!(!needs_restart(&base, &m) && limits_differ(&base, &m), "{live}");
        }
        // The supervisor's own settings: neither.
        let m = mount("max_local = \"20G\"\ncrash_loop_limit = 9");
        assert!(!needs_restart(&base, &m) && !limits_differ(&base, &m));
        // Adding or removing the limit, or anything else on the command line.
        for restart in ["", "max_local = \"20G\"\noptions = [\"backend=fskit\"]", "max_local = \"20G\"\nlocal = \"/l\""]
        {
            assert!(needs_restart(&base, &mount(restart)), "{restart:?}");
        }
        assert!(needs_restart(&mount(""), &base));
    }

    fn kid(extra: &str) -> Kid {
        Kid::new(mount(extra), State::Running)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// The restart time a `Waiting` state asks for, relative to `now`.
    fn wait_of(s: &State, now: Instant) -> Duration {
        match s {
            State::Waiting(at) => at.duration_since(now),
            other => panic!("expected Waiting, got {other:?}"),
        }
    }

    #[test]
    fn back_off_doubles_up_to_its_cap() {
        let mut k = kid("restart_backoff_max = \"5s\"\ncrash_loop_limit = 100");
        let got: Vec<u64> = (0..6).map(|_| next_backoff(&mut k).as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 5, 5, 5]);
    }

    #[test]
    fn crashes_back_off_then_fail_at_the_limit() {
        let mut k = kid("crash_loop_limit = 3\ncrash_loop_window = \"1m\"");
        let t0 = Instant::now();
        let s = crashed(&mut k, secs(1), t0);
        assert_eq!(wait_of(&s, t0), secs(1));
        let s = crashed(&mut k, secs(1), t0 + secs(2));
        assert_eq!(wait_of(&s, t0 + secs(2)), secs(2), "doubled");
        match crashed(&mut k, secs(1), t0 + secs(5)) {
            State::Failed(why) => assert_eq!(why, "crashed 3 times within 60s (crash_loop_limit 3)"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn crashes_older_than_the_window_do_not_count() {
        let mut k = kid("crash_loop_limit = 2\ncrash_loop_window = \"10s\"");
        let t0 = Instant::now();
        crashed(&mut k, secs(1), t0);
        // 11 s later the first crash has left the window: one in it, not two.
        let s = crashed(&mut k, secs(1), t0 + secs(11));
        assert!(matches!(s, State::Waiting(_)), "{s:?}");
        assert_eq!(k.crashes.len(), 1);
        // Exactly on the window's edge it still counts.
        let s = crashed(&mut k, secs(1), t0 + secs(21));
        assert!(matches!(s, State::Failed(_)), "{s:?}");
    }

    #[test]
    fn a_long_run_starts_the_back_off_afresh() {
        let mut k = kid("crash_loop_limit = 100\nrestart_backoff_max = \"1h\"");
        let t0 = Instant::now();
        for i in 0..4 {
            crashed(&mut k, secs(1), t0 + secs(i));
        }
        assert_eq!(k.backoff, secs(16), "1, 2, 4, 8 used; 16 next");
        // Just short of the reset: carries on doubling.
        let s = crashed(&mut k, BACKOFF_RESET - secs(1), t0 + secs(10));
        assert_eq!(wait_of(&s, t0 + secs(10)), secs(16));
        // Up long enough: back to 1 s.
        let s = crashed(&mut k, BACKOFF_RESET, t0 + secs(20));
        assert_eq!(wait_of(&s, t0 + secs(20)), secs(1));
        assert_eq!(k.backoff, secs(2));
    }
}
