//! The child side of the supervisor protocol (`protocol.rs`).
//!
//! Active only when the mount was started with `EXTSTORE_SUPERVISOR_FD`;
//! otherwise every function here does nothing and `extstore mount` behaves
//! as it always has.
//!
//! Once the mount is live (`op_init`), the child sends `ready`, then its
//! drive state, and `stats` every 10 s. A reader thread answers `stop` by
//! unmounting the mount point, which ends `fuse_main` and the process with
//! status 0. EOF on the socket means the supervisor is gone: the child moves
//! its stdout/stderr from the supervisor's log pipe to `state/extstore.log`
//! and unmounts, retrying every 5 s while the mount is busy, so a restarted
//! supervisor never finds a mount nobody looks after.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::external::fmt_uuid;
use crate::fs;
use crate::protocol::{self, FD_ENV, FromChild, ToChild};

/// Between `stats` messages (`EXTSTORE_STATS_INTERVAL_MS` overrides it, for tests).
const STATS_INTERVAL: Duration = Duration::from_secs(10);
/// Between unmount attempts after the supervisor went away.
const ORPHAN_RETRY: Duration = Duration::from_secs(5);

struct Link {
    out: Mutex<File>,
    input: Mutex<Option<File>>,
    mountpoint: PathBuf,
    log: PathBuf,
    /// Set once `ready` is sent; drive events before it are dropped (the
    /// state is sent right after `ready`).
    ready: AtomicBool,
}

static LINK: OnceLock<Link> = OnceLock::new();

/// Read and clear `EXTSTORE_SUPERVISOR_FD`, and make that descriptor
/// close-on-exec so nothing the mount starts inherits it. Call before any
/// thread starts (it changes the environment).
pub fn take_fd() -> Result<Option<RawFd>, String> {
    let Some(v) = std::env::var_os(FD_ENV) else { return Ok(None) };
    // SAFETY: called from main before any other thread exists.
    unsafe { std::env::remove_var(FD_ENV) };
    let fd: RawFd = v
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| format!("{FD_ENV}={}: not a file descriptor", v.to_string_lossy()))?;
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!("{FD_ENV}={fd}: {}", io::Error::last_os_error()));
    }
    unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    Ok(Some(fd))
}

/// Take ownership of the supervisor socket for the mount at `mountpoint`,
/// whose log is `log` (used if the supervisor goes away).
pub fn attach(fd: RawFd, mountpoint: &Path, log: &Path) -> io::Result<()> {
    // SAFETY: `fd` came from take_fd and is owned by nobody else.
    let out = unsafe { File::from_raw_fd(fd) };
    let input = out.try_clone()?;
    let link = Link {
        out: Mutex::new(out),
        input: Mutex::new(Some(input)),
        mountpoint: mountpoint.to_path_buf(),
        log: log.to_path_buf(),
        ready: AtomicBool::new(false),
    };
    if LINK.set(link).is_err() {
        return Err(io::Error::other("supervisor socket attached twice"));
    }
    log::info!("running under a supervisor (socket fd {fd})");
    Ok(())
}

/// Send one message; a supervisor that has gone away is not an error here
/// (the reader notices EOF and deals with it).
fn send(m: &FromChild) {
    let Some(l) = LINK.get() else { return };
    let line = protocol::encode(m);
    let mut out = l.out.lock().unwrap();
    if let Err(e) = out.write_all(line.as_bytes()) {
        log::debug!("supervisor socket: {e}");
    }
}

/// The mount is live: announce it and start the reader and stats threads.
/// Called from `op_init`.
pub fn mounted() {
    let Some(l) = LINK.get() else { return };
    let fs = fs::get();
    let ext = fs.external.as_ref();
    send(&FromChild::Ready {
        mountpoint: l.mountpoint.to_string_lossy().into_owned(),
        external_uuid: ext.and_then(|e| e.expected_uuid()).map(|u| fmt_uuid(&u)),
    });
    l.ready.store(true, Ordering::Release);
    if let Some(e) = ext {
        send(&FromChild::Drive { present: e.is_present() });
    }
    send_stats();

    if let Some(input) = l.input.lock().unwrap().take() {
        std::thread::Builder::new()
            .name("extstore-supervisor".into())
            .spawn(move || reader(input))
            .expect("spawning supervisor reader");
    }
    std::thread::Builder::new()
        .name("extstore-stats".into())
        .spawn(|| {
            let every = std::env::var("EXTSTORE_STATS_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .map(Duration::from_millis)
                .unwrap_or(STATS_INTERVAL);
            loop {
                std::thread::sleep(every);
                send_stats();
            }
        })
        .expect("spawning stats sender");
}

/// The drive became usable or went away. Called by `External::refresh`.
pub fn drive_changed(present: bool) {
    if LINK.get().is_some_and(|l| l.ready.load(Ordering::Acquire)) {
        send(&FromChild::Drive { present });
    }
}

fn send_stats() {
    let fs = fs::get();
    let cache = &fs.cache;
    send(&FromChild::Stats {
        journal_pending: fs.journal.as_ref().map_or(0, |j| j.len() as u64),
        local_bytes: cache.limit.map(|_| {
            cache.usage.load(Ordering::Relaxed) + cache.pinned_usage.load(Ordering::Relaxed)
        }),
    });
}

fn reader(input: File) {
    let mut r = BufReader::new(input);
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => handle(&line),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                log::warn!("supervisor socket: {e}");
                break;
            }
        }
    }
    orphaned();
}

fn handle(line: &str) {
    match protocol::decode::<ToChild>(line) {
        Ok(ToChild::Stop) => match unmount_self() {
            Ok(()) => {
                log::info!("unmounting at the supervisor's request");
                send(&FromChild::Ok);
            }
            Err(libc::EBUSY) => {
                log::info!("supervisor asked to stop, but the mount is busy");
                send(&FromChild::Busy);
            }
            Err(e) => send(&FromChild::Error {
                message: format!("unmount: {}", io::Error::from_raw_os_error(e)),
            }),
        },
        Ok(ToChild::Drain) => {
            // Can take a while (large files): answer from its own thread so
            // a `stop` meanwhile is still read.
            std::thread::Builder::new()
                .name("extstore-drain".into())
                .spawn(|| send(&drain()))
                .expect("spawning drain");
        }
        Err(e) => {
            log::warn!("ignoring message from the supervisor: {e}: {}", line.trim_end());
            send(&FromChild::Error { message: format!("not understood: {e}") });
        }
    }
}

/// Wait until the write-back worker has applied every journal entry.
fn drain() -> FromChild {
    let fs = fs::get();
    let (Some(journal), Some(ext)) = (fs.journal.as_ref(), fs.external.as_ref()) else {
        return FromChild::Drained; // no drive configured: nothing to apply
    };
    log::info!("draining {} pending change(s) to the drive", journal.len());
    loop {
        if !ext.is_present() {
            log::info!("cannot drain: the drive is not connected");
            return FromChild::DriveAbsent;
        }
        if journal.len() == 0 {
            log::info!("drained: everything is on the drive");
            return FromChild::Drained;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `unmount(2)` of our own mount point, without force. On success
/// `fuse_main` returns and the process exits 0.
fn unmount_self() -> Result<(), i32> {
    let Some(l) = LINK.get() else { return Err(libc::EINVAL) };
    let c = CString::new(l.mountpoint.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
    if unsafe { libc::unmount(c.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
    }
}

/// The supervisor is gone (EOF). Log to our own file from now on and
/// unmount as soon as nothing holds the mount busy.
fn orphaned() {
    let Some(l) = LINK.get() else { return };
    redirect_output(&l.log);
    log::warn!("the supervisor went away; unmounting {}", l.mountpoint.display());
    let mut said_busy = false;
    loop {
        match unmount_self() {
            Ok(()) => return,
            Err(libc::EBUSY) => {
                if !said_busy {
                    log::warn!("mount is busy; still serving it and retrying every {}s", ORPHAN_RETRY.as_secs());
                    said_busy = true;
                }
            }
            Err(e @ (libc::EINVAL | libc::ENOENT)) => {
                log::info!("not unmounting: {}", io::Error::from_raw_os_error(e));
                return;
            }
            Err(e) => log::warn!("unmount failed: {}; retrying", io::Error::from_raw_os_error(e)),
        }
        std::thread::sleep(ORPHAN_RETRY);
    }
}

/// Point stdout and stderr at `log` (append), replacing the pipe to the
/// supervisor's log writer, which nobody reads any more.
fn redirect_output(log: &Path) {
    match std::fs::OpenOptions::new().create(true).append(true).open(log) {
        Ok(f) => unsafe {
            libc::dup2(f.as_raw_fd(), libc::STDOUT_FILENO);
            libc::dup2(f.as_raw_fd(), libc::STDERR_FILENO);
        },
        Err(e) => log::warn!("cannot open {} for logging: {e}", log.display()),
    }
}
