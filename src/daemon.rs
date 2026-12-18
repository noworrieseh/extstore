//! `extstore daemon`: the supervisor. Runs every enabled mount in
//! `config.toml` as a child process (`extstore mount -f`), restarts children
//! that crash, and stops them all on SIGTERM.
//!
//! One `kqueue` loop, on the main thread, reacts to everything: signals,
//! child exits, messages on each child's socket (`protocol.rs`), and a
//! 250 ms tick for deadlines (back-off, start timeout, stop escalation).
//! Children's stdout/stderr go to the log thread (`logfile::LogPump`),
//! which appends them to `state/extstore.log`; the supervisor's own log is
//! `supervisor.log` next to `config.toml`. Both rotate by size.
//!
//! Restart policy, by how a child exited:
//!
//! | exit | action |
//! |---|---|
//! | 0 (clean unmount) | `stopped`, until the next start |
//! | 78 (`EX_CONFIG`) | `failed`, not retried |
//! | 75 (`EX_TEMPFAIL`) | retried with back-off |
//! | anything else, or a signal | crash: restarted with back-off (1 s doubling, capped at `restart_backoff_max`, reset after 10 min up); `crash_loop_limit` crashes within `crash_loop_window` mark it `failed` |

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::conf::{self, Config, MountConf};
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

#[derive(Debug)]
enum State {
    /// Start (again) at this time.
    Waiting(Instant),
    Starting,
    Running,
    Stopping,
    Stopped,
    /// With the reason (`extstore status` will show it).
    #[allow(dead_code)]
    Failed(String),
}

struct Proc {
    child: Child,
    sock: UnixStream,
    sock_open: bool,
    buf: Vec<u8>,
    started: Instant,
    stop_sent: Option<Instant>,
    termed: bool,
}

struct Kid {
    conf: MountConf,
    state: State,
    proc: Option<Proc>,
    crashes: VecDeque<Instant>,
    backoff: Duration,
    drive: Option<bool>,
}

struct Supervisor {
    home: PathBuf,
    exe: PathBuf,
    kq: OwnedFd,
    pump: LogPump,
    log_max: u64,
    log_keep: u32,
    kids: Vec<Kid>,
    shutting_down: bool,
}

// ------------------------------------------------------------------ kqueue

fn kev(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> libc::kevent {
    libc::kevent { ident, filter, flags, fflags, data, udata: std::ptr::null_mut() }
}

fn kq_change(kq: &OwnedFd, ev: libc::kevent) -> io::Result<()> {
    let r = unsafe { libc::kevent(kq.as_raw_fd(), &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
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
    let config_file = args.config.clone().unwrap_or_else(|| root.join(conf::FILE_NAME));
    let cfg = if config_file.exists() {
        match Config::load(&config_file, &home) {
            Ok(c) => c,
            Err(e) => return fail(EXIT_CONFIG, e),
        }
    } else {
        // Nothing configured yet: run with no mounts.
        Config::parse("", &home).expect("empty config parses")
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
        .map(|m| Kid {
            conf: m.clone(),
            state: if m.enabled { State::Waiting(now) } else { State::Stopped },
            proc: None,
            crashes: VecDeque::new(),
            backoff: Duration::from_secs(1),
            drive: None,
        })
        .collect();
    let mut sup = Supervisor {
        home,
        exe,
        kq,
        pump,
        log_max: cfg.log_max_size,
        log_keep: cfg.log_keep,
        kids,
        shutting_down: false,
    };
    sup.run_loop();
    log::info!("all mounts stopped; supervisor exiting");
    ExitCode::SUCCESS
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
                libc::kevent(self.kq.as_raw_fd(), std::ptr::null(), 0, events.as_mut_ptr(), events.len() as _, std::ptr::null())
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
                        self.stop(i);
                    }
                }
            }
            libc::SIGHUP => log::info!("SIGHUP: configuration reload is not available yet; ignoring"),
            _ => {}
        }
    }

    fn tick(&mut self) {
        self.reap();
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
                    log::warn!("'{}' did not report ready in {}s; terminating it", k.conf.name, START_TIMEOUT.as_secs());
                    signal_child(&p.child, libc::SIGTERM);
                    p.termed = true;
                    p.stop_sent.get_or_insert(now);
                }
            }
            // Escalate a stop that is taking too long.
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
        kq_change(&self.kq, kev(ours.as_raw_fd() as usize, libc::EVFILT_READ, libc::EV_ADD, 0, 0))?;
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
            termed: false,
        })
    }

    /// Ask child `i` to stop (or forget a pending start).
    fn stop(&mut self, i: usize) {
        let k = &mut self.kids[i];
        match &mut k.proc {
            Some(p) => {
                if p.stop_sent.is_none() {
                    send(p, &ToChild::Stop);
                    p.stop_sent = Some(Instant::now());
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
            let ran = p.started.elapsed();
            self.exited(i, status, ran, p.stop_sent.is_some());
        }
    }

    fn exited(&mut self, i: usize, status: ExitStatus, ran: Duration, asked_to_stop: bool) {
        let name = self.kids[i].conf.name.clone();
        let how = match (status.code(), status.signal()) {
            (Some(c), _) => format!("exit {c}"),
            (None, Some(s)) => format!("signal {s}"),
            _ => "unknown status".into(),
        };
        log::info!("'{name}' exited ({how}) after {}s", ran.as_secs());
        let k = &mut self.kids[i];
        if self.shutting_down || (asked_to_stop && matches!(k.state, State::Stopping)) {
            k.state = State::Stopped;
            return;
        }
        match status.code() {
            Some(0) => {
                log::info!("'{name}' was unmounted; leaving it stopped");
                k.state = State::Stopped;
            }
            Some(c) if c == EXIT_CONFIG as i32 => {
                let why = format!("cannot start as configured (exit {c}); see {}", k.conf.state_dir(&self.home).join("extstore.log").display());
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

    /// Restart a crashed child with back-off, or give up on a crash loop.
    fn after_crash(&mut self, i: usize, ran: Duration) {
        let k = &mut self.kids[i];
        let now = Instant::now();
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
            k.state = State::Failed(why);
            return;
        }
        let d = next_backoff(k);
        log::warn!("'{}' crashed; restarting in {}s", k.conf.name, d.as_secs());
        k.state = State::Waiting(now + d);
    }

    fn kid_by_fd(&self, fd: RawFd) -> Option<usize> {
        self.kids.iter().position(|k| k.proc.as_ref().is_some_and(|p| p.sock_open && p.sock.as_raw_fd() == fd))
    }

    fn readable(&mut self, fd: RawFd) {
        if let Some(i) = self.kid_by_fd(fd) {
            self.drain_socket(i);
        }
    }

    /// Read and handle everything the child has sent.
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
                        let _ = kq_change(&self.kq, kev(p.sock.as_raw_fd() as usize, libc::EVFILT_READ, libc::EV_DELETE, 0, 0));
                        p.sock_open = false;
                        break;
                    }
                    Ok(n) => p.buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::warn!("'{}' socket: {e}", k.conf.name);
                        let _ = kq_change(&self.kq, kev(p.sock.as_raw_fd() as usize, libc::EVFILT_READ, libc::EV_DELETE, 0, 0));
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

    fn message(&mut self, i: usize, line: &str) {
        let k = &mut self.kids[i];
        let name = &k.conf.name;
        match protocol::decode::<FromChild>(line) {
            Ok(FromChild::Ready { mountpoint, external_uuid }) => {
                log::info!(
                    "'{name}' is mounted at {mountpoint}{}",
                    external_uuid.map(|u| format!(" (drive {u})")).unwrap_or_default()
                );
                if matches!(k.state, State::Starting) {
                    k.state = State::Running;
                }
            }
            Ok(FromChild::Drive { present }) => {
                if k.drive != Some(present) {
                    log::info!("'{name}': drive {}", if present { "connected" } else { "not available" });
                    k.drive = Some(present);
                }
            }
            Ok(FromChild::Stats { journal_pending, local_bytes }) => {
                log::debug!("'{name}': {journal_pending} change(s) pending, local {local_bytes:?} bytes");
            }
            Ok(FromChild::Ok) => log::debug!("'{name}': ok"),
            Ok(FromChild::Busy) => log::info!("'{name}' is busy (files open); waiting for it to stop"),
            Ok(FromChild::Error { message }) => log::warn!("'{name}' reported an error: {message}"),
            Err(e) => log::warn!("'{name}' sent something unexpected ({e}): {}", line.trim_end()),
        }
    }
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
