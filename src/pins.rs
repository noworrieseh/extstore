// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Pins: files and folders that are always kept on the internal drive.
//!
//! A pin is a mount-relative path: a file, or a folder and everything that
//! is or will be below it. Pins are stored in `state/pins`, one path per
//! line relative to the mount root (`#` starts a comment). They are set
//! either through the mount, with the `org.extstore.pinned` xattr, or with
//! `extstore pin` / `unpin`, which work whether or not the mount is
//! running. Both edit the file the same way: under an flock on
//! `state/pins.lock`, re-reading it first, writing a new copy and renaming
//! it into place. The mount notices edits made by the commands by checking
//! the file's identity (inode, size, mtime) before using its pins.
//!
//! Pins follow paths, not files: a tool replacing a pinned file by renaming
//! a new one over it keeps the pin; renaming a pinned file or folder through
//! the mount moves the pin; deleting it keeps the pin (`extstore pins
//! --prune` drops pins whose path exists nowhere).
//!
//! Pinned files are never evicted and do not count toward `--max-local`.
//! Drive-only files under a pin are copied to the internal drive by the
//! pinner thread (`run_pinner`) when the pin is added, when the drive is
//! connected and when one is opened, unless that would leave less than
//! `--min-free` free on the internal volume.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::fs::ExtStore;
use crate::union::{COPYUP_PREFIX, lstat};

/// Set on a path to pin it; reads back as `1` (pinned itself) or
/// `inherited` (a folder above it is pinned).
pub const PINNED_XATTR: &[u8] = b"org.extstore.pinned";
/// Read-only, on the mount root: every pin, one per line.
pub const PINS_XATTR: &[u8] = b"org.extstore.pins";
/// Value of `PINNED_XATTR` for a path that is pinned itself.
pub const VALUE_PINNED: &[u8] = b"1";
/// Value of `PINNED_XATTR` for a path inside a pinned folder.
pub const VALUE_INHERITED: &[u8] = b"inherited";
/// Default for `--min-free`.
pub const DEFAULT_MIN_FREE: &str = "1G";
/// How long to wait before trying again after copy-in was held back
/// (`EXTSTORE_PIN_RETRY_SECS` overrides it, for tests).
fn retry_after() -> Duration {
    let secs = std::env::var("EXTSTORE_PIN_RETRY_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    Duration::from_secs(secs)
}

/// xattr names that extstore answers itself. They are never stored on
/// backing files, and stray copies on backing files are not shown.
pub fn is_own_xattr(name: &[u8]) -> bool {
    name.starts_with(b"org.extstore.")
}

pub type Set = BTreeSet<Vec<u8>>;

pub fn pins_file(state: &Path) -> PathBuf {
    state.join("pins")
}

fn lock_file(state: &Path) -> PathBuf {
    state.join("pins.lock")
}

/// Canonical form of a mount-relative path: a leading '/', no trailing
/// '/', no empty or '.' components. Refuses '..', newlines and the root.
pub fn normalize(rel: &[u8]) -> Result<Vec<u8>, &'static str> {
    if rel.contains(&b'\n') || rel.contains(&0) {
        return Err("paths containing a newline cannot be pinned");
    }
    let mut out = Vec::with_capacity(rel.len() + 1);
    for comp in rel.split(|&c| c == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => return Err("path contains '..'"),
            c => {
                out.push(b'/');
                out.extend_from_slice(c);
            }
        }
    }
    if out.is_empty() {
        return Err("the mount root cannot be pinned (raise --max-local instead)");
    }
    Ok(out)
}

/// True if `p` is `dir` or below it.
pub fn under(p: &[u8], dir: &[u8]) -> bool {
    p == dir || (p.starts_with(dir) && p.get(dir.len()) == Some(&b'/'))
}

/// The pin covering `rel`: `rel` itself if it is pinned, otherwise its
/// nearest pinned ancestor.
pub fn covering<'a>(set: &'a Set, rel: &[u8]) -> Option<&'a [u8]> {
    if let Some(p) = set.get(rel) {
        return Some(p);
    }
    let mut end = rel.len();
    while let Some(i) = rel[..end].iter().rposition(|&c| c == b'/') {
        if i == 0 {
            break;
        }
        if let Some(p) = set.get(&rel[..i]) {
            return Some(p);
        }
        end = i;
    }
    None
}

/// Pins at or below `dir`.
pub fn pins_under<'a>(set: &'a Set, dir: &'a [u8]) -> impl Iterator<Item = &'a Vec<u8>> + 'a {
    set.range(dir.to_vec()..).take_while(move |p| p.starts_with(dir)).filter(move |p| under(p, dir))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    New,
    /// Already pinned itself.
    Already,
    /// Already covered by this pinned folder; nothing was added.
    Covered(Vec<u8>),
}

/// Pin `rel` (normalized). Pins below it are kept, so unpinning the folder
/// later does not drop them.
pub fn add(set: &mut Set, rel: &[u8]) -> Added {
    if set.contains(rel) {
        return Added::Already;
    }
    if let Some(p) = covering(set, rel) {
        return Added::Covered(p.to_vec());
    }
    set.insert(rel.to_vec());
    Added::New
}

#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    Done,
    /// Not pinned itself, but through this folder.
    Inherited(Vec<u8>),
    NotPinned,
}

pub fn remove(set: &mut Set, rel: &[u8]) -> Removed {
    if set.remove(rel) {
        Removed::Done
    } else if let Some(p) = covering(set, rel) {
        Removed::Inherited(p.to_vec())
    } else {
        Removed::NotPinned
    }
}

fn moved(p: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut n = to.to_vec();
    n.extend_from_slice(&p[from.len()..]);
    n
}

/// Pins at or below `from` move to `to` (a rename). With `swap`, pins below
/// `to` move to `from` as well. Returns true if anything changed.
pub fn rename(set: &mut Set, from: &[u8], to: &[u8], swap: bool) -> bool {
    let a: Vec<Vec<u8>> = pins_under(set, from).cloned().collect();
    let b: Vec<Vec<u8>> = if swap { pins_under(set, to).cloned().collect() } else { Vec::new() };
    if a.is_empty() && b.is_empty() {
        return false;
    }
    for p in a.iter().chain(&b) {
        set.remove(p);
    }
    for p in &a {
        set.insert(moved(p, from, to));
    }
    for p in &b {
        set.insert(moved(p, to, from));
    }
    true
}

pub fn parse(data: &[u8]) -> Set {
    data.split(|&c| c == b'\n')
        .filter(|l| !l.is_empty() && !l.starts_with(b"#"))
        .filter_map(|l| normalize(l).ok())
        .collect()
}

pub fn serialize(set: &Set) -> Vec<u8> {
    let mut v = b"# extstore pins: one path per line, relative to the mount point\n".to_vec();
    v.extend_from_slice(&list_value(set));
    v
}

/// Pins as shown to people: relative to the mount root, one per line.
pub fn list_value(set: &Set) -> Vec<u8> {
    let mut v = Vec::new();
    for p in set {
        v.extend_from_slice(&p[1..]);
        v.push(b'\n');
    }
    v
}

/// The pins file as it is on disk.
pub fn load(state: &Path) -> io::Result<Set> {
    match std::fs::read(pins_file(state)) {
        Ok(d) => Ok(parse(&d)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Set::new()),
        Err(e) => Err(e),
    }
}

fn store(state: &Path, set: &Set) -> io::Result<()> {
    let tmp = state.join(format!(".pins.tmp.{}", std::process::id()));
    let r = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serialize(set))?;
        f.sync_all()?;
        std::fs::rename(&tmp, pins_file(state))
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Exclusive lock on the pins file, released when dropped.
struct Lock(#[allow(dead_code)] std::fs::File);

fn lock(state: &Path) -> io::Result<Lock> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_file(state))?;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(Lock(f));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Read the pins, let `f` change them, and write them back if it did, all
/// under the lock. Returns `f`'s result and the pins as written.
pub fn edit<R>(state: &Path, f: impl FnOnce(&mut Set) -> R) -> io::Result<(R, Set)> {
    let _l = lock(state)?;
    let mut set = load(state)?;
    let before = set.clone();
    let r = f(&mut set);
    if set != before {
        store(state, &set)?;
    }
    Ok((r, set))
}

/// (dev, ino, size, mtime s, mtime ns) of the pins file, to notice changes.
type Ident = (u64, u64, u64, i64, i64);

fn ident(path: &Path) -> Option<Ident> {
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

/// Pins as the mount sees them.
pub struct Pins {
    state: PathBuf,
    /// Keep at least this much free on the internal volume when copying in
    /// (`min_free`, `set_min_free`).
    min_free: AtomicU64,
    cur: RwLock<(Set, Option<Ident>)>,
    /// Pins (or single files under pins) to copy in from the drive.
    queue: Mutex<VecDeque<Vec<u8>>>,
    queue_cv: Condvar,
    warned_low: AtomicBool,
}

impl Pins {
    pub fn min_free(&self) -> u64 {
        self.min_free.load(Ordering::Relaxed)
    }

    pub fn set_min_free(&self, v: u64) {
        self.min_free.store(v, Ordering::Relaxed);
    }

    pub fn open(state: &Path, min_free: u64) -> Self {
        let path = pins_file(state);
        let id = ident(&path);
        let set = load(state).unwrap_or_else(|e| {
            log::warn!("cannot read {}: {e}; starting with no pins", path.display());
            Set::new()
        });
        if !set.is_empty() {
            log::info!("{} pin(s)", set.len());
        }
        Pins {
            state: state.to_path_buf(),
            min_free: AtomicU64::new(min_free),
            cur: RwLock::new((set, id)),
            queue: Mutex::new(VecDeque::new()),
            queue_cv: Condvar::new(),
            warned_low: AtomicBool::new(false),
        }
    }

    /// Re-read the file if it changed on disk (`extstore pin`/`unpin`).
    /// Returns the pins added and whether any were removed.
    fn refresh(&self) -> (Vec<Vec<u8>>, bool) {
        let path = pins_file(&self.state);
        let id = ident(&path);
        if self.cur.read().unwrap().1 == id {
            return (Vec::new(), false);
        }
        let mut cur = self.cur.write().unwrap();
        if cur.1 == id {
            return (Vec::new(), false);
        }
        let new = match load(&self.state) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("cannot read {}: {e}", path.display());
                return (Vec::new(), false);
            }
        };
        let (added, removed) = diff(&cur.0, &new);
        if !added.is_empty() || removed {
            log::info!("pins changed on disk: now {}", new.len());
        }
        *cur = (new, id);
        (added, removed)
    }

    /// Change the pins (as `edit`) and adopt the result. Returns `f`'s
    /// result, the pins added (including any added on disk meanwhile) and
    /// whether any were removed.
    fn modify<R>(&self, f: impl FnOnce(&mut Set) -> R) -> io::Result<(R, Vec<Vec<u8>>, bool)> {
        let mut cur = self.cur.write().unwrap();
        let (r, new) = edit(&self.state, f)?;
        let (added, removed) = diff(&cur.0, &new);
        *cur = (new, ident(&pins_file(&self.state)));
        Ok((r, added, removed))
    }

    pub fn covering(&self, rel: &[u8]) -> Option<Vec<u8>> {
        covering(&self.cur.read().unwrap().0, rel).map(<[u8]>::to_vec)
    }

    pub fn is_pinned(&self, rel: &[u8]) -> bool {
        covering(&self.cur.read().unwrap().0, rel).is_some()
    }

    /// True if some pin is at or below `dir`.
    fn any_under(&self, dir: &[u8]) -> bool {
        pins_under(&self.cur.read().unwrap().0, dir).next().is_some()
    }

    pub fn snapshot(&self) -> Set {
        self.cur.read().unwrap().0.clone()
    }

    fn enqueue(&self, rels: impl IntoIterator<Item = Vec<u8>>) {
        let mut q = self.queue.lock().unwrap();
        let before = q.len();
        q.extend(rels);
        if q.len() > before {
            self.queue_cv.notify_one();
        }
    }

    fn wait(&self, timeout: Duration) -> Vec<Vec<u8>> {
        let q = self.queue.lock().unwrap();
        let (mut q, _) = self.queue_cv.wait_timeout_while(q, timeout, |q| q.is_empty()).unwrap();
        q.drain(..).collect()
    }
}

fn diff(old: &Set, new: &Set) -> (Vec<Vec<u8>>, bool) {
    (new.difference(old).cloned().collect(), old.difference(new).next().is_some())
}

/// Why copying in stopped early.
enum Stop {
    /// Copying more would leave less than `--min-free` free.
    LowDisk,
    /// The drive went away.
    Gone,
}

#[derive(Default)]
struct Fetched {
    files: u64,
    bytes: u64,
    failed: u64,
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

fn io_errno(e: &io::Error) -> libc::c_int {
    e.raw_os_error().unwrap_or(libc::EIO)
}

impl ExtStore {
    /// Pick up pins changed by `extstore pin`/`unpin`.
    pub fn sync_pins(&self) {
        let (added, removed) = self.pins.refresh();
        self.pins_changed(added, removed);
    }

    fn pins_changed(&self, added: Vec<Vec<u8>>, removed: bool) {
        if !added.is_empty() && self.external.is_some() {
            self.pins.enqueue(added);
        }
        if removed {
            // Unpinned files count toward the limit again.
            self.cache.kick();
        }
    }

    /// `setxattr(org.extstore.pinned)`: pin `rel`.
    pub fn pin(&self, rel: &[u8], create: bool, replace: bool) -> Result<(), libc::c_int> {
        let rel = normalize(rel).map_err(|_| libc::EPERM)?;
        let (r, added, removed) = self
            .pins
            .modify(|set| {
                let has = covering(set, &rel).is_some();
                if create && has {
                    return Err(libc::EEXIST);
                }
                if replace && !has {
                    return Err(libc::ENOATTR);
                }
                Ok(add(set, &rel))
            })
            .map_err(|e| {
                log::warn!("pinning {}: {e}", String::from_utf8_lossy(&rel));
                io_errno(&e)
            })?;
        self.pins_changed(added, removed);
        r.map(|_| ())
    }

    /// `removexattr(org.extstore.pinned)`: unpin `rel`.
    pub fn unpin(&self, rel: &[u8]) -> Result<(), libc::c_int> {
        let rel = normalize(rel).map_err(|_| libc::ENOATTR)?;
        let (r, added, removed) = self.pins.modify(|set| remove(set, &rel)).map_err(|e| {
            log::warn!("unpinning {}: {e}", String::from_utf8_lossy(&rel));
            io_errno(&e)
        })?;
        self.pins_changed(added, removed);
        match r {
            Removed::Done => Ok(()),
            Removed::Inherited(_) | Removed::NotPinned => Err(libc::ENOATTR),
        }
    }

    /// Value of `org.extstore.pinned` for `rel`, if it has one.
    pub fn pinned_value(&self, rel: &[u8]) -> Option<&'static [u8]> {
        let rel = normalize(rel).ok()?;
        let p = self.pins.covering(&rel)?;
        Some(if p == rel { VALUE_PINNED } else { VALUE_INHERITED })
    }

    /// A rename through the mount: pins below `from` move along.
    pub fn pins_renamed(&self, from: &[u8], to: &[u8], swap: bool) {
        let (Ok(from), Ok(to)) = (normalize(from), normalize(to)) else { return };
        if !self.pins.any_under(&from) && !(swap && self.pins.any_under(&to)) {
            return;
        }
        match self.pins.modify(|set| rename(set, &from, &to, swap)) {
            Ok((_, added, removed)) => self.pins_changed(added, removed),
            Err(e) => log::warn!(
                "moving pins from {} to {}: {e}",
                String::from_utf8_lossy(&from),
                String::from_utf8_lossy(&to)
            ),
        }
    }

    /// A drive-only file under a pin was opened: copy it in now.
    pub fn pinned_file_opened(&self, rel: &[u8]) {
        self.pins.enqueue([rel.to_vec()]);
    }

    /// Bytes available to unprivileged writers on the internal volume.
    fn local_free(&self) -> Option<u64> {
        let c = CString::new(self.local_root().as_os_str().as_bytes()).ok()?;
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
            log::debug!("statfs on the local tree: errno {}", errno());
            return None;
        }
        Some(s.f_bavail.saturating_mul(s.f_bsize as u64))
    }

    /// Copy whatever under `pin` is only on the drive to the local tree.
    fn fetch_pinned(&self, pin: &[u8], done: &mut Fetched) -> Result<(), Stop> {
        let present = || self.external.as_ref().is_some_and(|e| e.is_present());
        let mut stack = vec![pin.to_vec()];
        while let Some(rel) = stack.pop() {
            if !present() {
                return Err(Stop::Gone);
            }
            let Some((ep, est)) = self.external_stat(&rel) else { continue };
            let local = match self.local_stat(&rel) {
                Ok(l) => l.map(|(_, st)| st),
                Err(e) => {
                    log::debug!("pinned {}: local lstat errno {e}", String::from_utf8_lossy(&rel));
                    done.failed += 1;
                    continue;
                }
            };
            match est.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {
                    match local {
                        Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {}
                        Some(_) => continue, // something local shadows it
                        None => {
                            if let Err(e) = self.copy_up(&rel, false) {
                                if !present() {
                                    return Err(Stop::Gone);
                                }
                                log::debug!("pinned {}: mkdir errno {e}", String::from_utf8_lossy(&rel));
                                done.failed += 1;
                                continue;
                            }
                        }
                    }
                    let path = Path::new(std::ffi::OsStr::from_bytes(ep.to_bytes()));
                    let Ok(rd) = std::fs::read_dir(path) else { continue };
                    for e in rd.flatten() {
                        let name = e.file_name();
                        if name.as_bytes().starts_with(COPYUP_PREFIX) {
                            continue;
                        }
                        let mut child = rel.clone();
                        child.push(b'/');
                        child.extend_from_slice(name.as_bytes());
                        stack.push(child);
                    }
                }
                libc::S_IFREG | libc::S_IFLNK => {
                    if local.is_some() {
                        continue;
                    }
                    let size = est.st_size.max(0) as u64;
                    if est.st_mode & libc::S_IFMT == libc::S_IFREG {
                        match self.local_free() {
                            Some(free) if free >= size.saturating_add(self.pins.min_free()) => {}
                            Some(_) => return Err(Stop::LowDisk),
                            None => {}
                        }
                    }
                    match self.copy_up(&rel, false) {
                        Ok(_) => {
                            done.files += 1;
                            done.bytes += size;
                        }
                        Err(e) => {
                            if !present() {
                                return Err(Stop::Gone);
                            }
                            log::debug!("pinned {}: copy errno {e}", String::from_utf8_lossy(&rel));
                            done.failed += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Pinner thread: copies drive-only files under pins to the local tree
    /// when a pin is added, when the drive connects, when such a file is
    /// opened, and again a minute after copying was held back. Never
    /// returns.
    pub fn run_pinner(&'static self) {
        let Some(ext) = &self.external else { return };
        let mut was_present = false;
        let mut retry_at: Option<Instant> = None;
        let mut todo: Vec<Vec<u8>> = Vec::new();
        loop {
            {
                // A reload holds the pins lock that lookups take.
                let _fg = crate::darwin::Foreground::new();
                self.sync_pins();
            }
            todo.extend(self.pins.wait(Duration::from_secs(1)));
            let present = ext.is_present();
            if present && !was_present {
                todo.extend(self.pins.snapshot());
            }
            was_present = present;
            if retry_at.is_some_and(|t| Instant::now() >= t) {
                retry_at = None;
                todo.extend(self.pins.snapshot());
            }
            if !present {
                // Everything is looked at again when the drive returns.
                todo.clear();
                continue;
            }
            if todo.is_empty() {
                continue;
            }
            todo.sort();
            todo.dedup();
            // Walking a folder covers everything below it.
            let mut walk: Vec<Vec<u8>> = Vec::new();
            for p in todo.drain(..) {
                if walk.last().is_some_and(|w| under(&p, w)) {
                    continue;
                }
                walk.push(p);
            }

            let mut done = Fetched::default();
            let mut low = false;
            for p in &walk {
                if !self.pins.is_pinned(p) {
                    continue; // unpinned meanwhile
                }
                match self.fetch_pinned(p, &mut done) {
                    Ok(()) => {}
                    Err(Stop::Gone) => break,
                    Err(Stop::LowDisk) => {
                        low = true;
                        break;
                    }
                }
            }
            if done.files > 0 {
                log::info!("copied {} pinned file(s), {} MB, to the internal drive", done.files, done.bytes >> 20);
            }
            if low {
                if !self.pins.warned_low.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "pinned files are waiting: copying them in would leave less than {} MB free on the internal drive (--min-free)",
                        self.pins.min_free() >> 20
                    );
                }
            } else if done.failed == 0 {
                self.pins.warned_low.store(false, Ordering::Relaxed);
            }
            if low || done.failed > 0 {
                if done.failed > 0 {
                    log::warn!(
                        "{} pinned file(s) could not be copied in; retrying in {}s",
                        done.failed,
                        retry_after().as_secs()
                    );
                }
                retry_at = Some(Instant::now() + retry_after());
            }
            log::debug!(target: "progress", "pinner pass done");
        }
    }
}

/// Whether anything exists at `p` (without following a final symlink).
pub fn exists(p: &Path) -> bool {
    CString::new(p.as_os_str().as_bytes()).ok().is_some_and(|c| matches!(lstat(&c), Ok(Some(_))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> Set {
        v.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    #[test]
    fn normalizing() {
        assert_eq!(normalize(b"a/b/").unwrap(), b"/a/b");
        assert_eq!(normalize(b"//a/./b").unwrap(), b"/a/b");
        assert_eq!(normalize(b"/a").unwrap(), b"/a");
        assert!(normalize(b"/").is_err());
        assert!(normalize(b"").is_err());
        assert!(normalize(b"a/../b").is_err());
        assert!(normalize(b"a\nb").is_err());
    }

    #[test]
    fn covering_and_under() {
        let s = set(&["/a/b", "/c"]);
        assert_eq!(covering(&s, b"/a/b"), Some(&b"/a/b"[..]));
        assert_eq!(covering(&s, b"/a/b/x/y"), Some(&b"/a/b"[..]));
        assert_eq!(covering(&s, b"/a/bc"), None);
        assert_eq!(covering(&s, b"/a"), None);
        assert_eq!(covering(&s, b"/c/d"), Some(&b"/c"[..]));
        assert!(under(b"/a/b", b"/a") && under(b"/a", b"/a") && !under(b"/ab", b"/a"));
        let s = set(&["/a", "/a/b", "/a-b", "/ab", "/b"]);
        let u: Vec<&Vec<u8>> = pins_under(&s, b"/a").collect();
        assert_eq!(u, vec![&b"/a".to_vec(), &b"/a/b".to_vec()]);
    }

    #[test]
    fn add_and_remove() {
        let mut s = Set::new();
        assert_eq!(add(&mut s, b"/a/b"), Added::New);
        assert_eq!(add(&mut s, b"/a/b"), Added::Already);
        assert_eq!(add(&mut s, b"/a"), Added::New, "a folder above a pin");
        assert_eq!(add(&mut s, b"/a/c"), Added::Covered(b"/a".to_vec()));
        assert_eq!(remove(&mut s, b"/a"), Removed::Done);
        assert_eq!(s, set(&["/a/b"]), "pins below an unpinned folder stay");
        assert_eq!(remove(&mut s, b"/a/b/c"), Removed::Inherited(b"/a/b".to_vec()));
        assert_eq!(remove(&mut s, b"/x"), Removed::NotPinned);
    }

    #[test]
    fn renames_move_pins() {
        let mut s = set(&["/a", "/a/b/c", "/ab", "/z"]);
        assert!(rename(&mut s, b"/a", b"/q/r", false));
        assert_eq!(s, set(&["/q/r", "/q/r/b/c", "/ab", "/z"]));
        assert!(!rename(&mut s, b"/nothing", b"/else", false));
        assert!(rename(&mut s, b"/ab", b"/z", true));
        assert_eq!(s, set(&["/q/r", "/q/r/b/c", "/z", "/ab"]));
        let mut s = set(&["/x/1", "/y/2"]);
        assert!(rename(&mut s, b"/x", b"/y", true));
        assert_eq!(s, set(&["/y/1", "/x/2"]));
    }

    #[test]
    fn file_format_round_trips() {
        let s = set(&["/a b", "/c/d"]);
        let data = serialize(&s);
        assert!(data.starts_with(b"#"));
        assert_eq!(parse(&data), s);
        assert_eq!(list_value(&s), b"a b\nc/d\n");
        assert_eq!(parse(b"x/\n\n# note\n/y\n../z\n/\n"), set(&["/x", "/y"]), "bad lines are skipped");
    }

    #[test]
    fn edits_go_through_the_file() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("testdata/unit/pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (r, s) = edit(&dir, |s| add(s, b"/a")).unwrap();
        assert_eq!(r, Added::New);
        assert_eq!(s, set(&["/a"]));
        assert_eq!(load(&dir).unwrap(), s);

        let p = Pins::open(&dir, 0);
        assert!(p.is_pinned(b"/a/x"));
        // Another process edits the file: the mount sees it.
        std::thread::sleep(Duration::from_millis(10));
        edit(&dir, |s| add(s, b"/b")).unwrap();
        let (added, removed) = p.refresh();
        assert_eq!((added, removed), (vec![b"/b".to_vec()], false));
        let (_, added, removed) = p.modify(|s| remove(s, b"/a")).unwrap();
        assert!(added.is_empty() && removed);
        assert_eq!(load(&dir).unwrap(), set(&["/b"]));
        assert_eq!(p.refresh(), (Vec::new(), false), "own edits are not seen twice");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
