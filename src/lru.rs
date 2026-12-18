// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Internal-drive size limit: eviction and promotion.
//!
//! **Eviction.** When the local tree uses more than `--max-local` (allocated
//! bytes of regular files), the least recently used files are removed from
//! it until usage is back under 90% of the limit. A file is only evicted if
//!
//! * the drive is connected,
//! * it has no pending journal entries (its latest version is on the drive),
//! * the drive's copy is a regular file of the same size and modification
//!   time (to within 2 s, for drives with coarse timestamps), and
//! * it is not open through the mount.
//!
//! Evicted files remain visible through the mount, served from the drive.
//! A local file whose drive copy differs but has no pending journal entry
//! (e.g. a journal tail lost in a crash) is queued for write-back instead of
//! being evicted.
//!
//! Recency is the latest of the file's atime, mtime and the last time it was
//! opened through the mount.
//!
//! **Promotion.** A drive-only file opened for reading `--promote-after`
//! times (and no larger than a tenth of the limit) is copied to the local
//! tree in the background, so it stays available when the drive is
//! unplugged. Promoted copies are identical to the drive's, so they are
//! evictable like any other clean file.
//!
//! Writes never fail because of the limit: dirty files and anything written
//! while the drive is unplugged stay local until written back.
//!
//! **Pins** (`pins.rs`). Pinned files are never evicted and do not count
//! toward the limit; they are copied in by the pinner, not by promotion.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fs::ExtStore;
use crate::union::{COPYUP_PREFIX, lstat};

/// Evict down to this fraction of the limit, so passes are not back to back.
const LOW_WATER: f64 = 0.9;
/// Drive copies whose mtime is within this of the local one count as equal.
const MTIME_SLACK_SECS: i64 = 2;

/// (device, inode) of a local backing file.
pub type FileKey = (u64, u64);

/// A local file open through the mount.
struct OpenFile {
    /// Open handles.
    n: u32,
    /// Allocated bytes when first opened: what the usage total counts for
    /// it until the last handle is released (`usage.rs`).
    base: i64,
    /// Its last link was removed while open: it has left the total.
    gone: bool,
}

pub struct Cache {
    /// Whether there is a limit at all (fixed at start: it decides which
    /// threads run), and its value, which can change (`set_limits`).
    has_limit: bool,
    limit: AtomicU64,
    interval_ms: AtomicU64,
    promote_after: std::sync::atomic::AtomicU32,
    /// Local files currently open through the mount, by inode.
    open: Mutex<HashMap<FileKey, OpenFile>>,
    /// Last open through the mount, by path.
    accessed: Mutex<HashMap<Vec<u8>, SystemTime>>,
    /// Opens of drive-only files, for promotion.
    hits: Mutex<HashMap<Vec<u8>, u32>>,
    promote_q: Mutex<VecDeque<Vec<u8>>>,
    promote_cv: Condvar,
    kicked: Mutex<bool>,
    kick_cv: Condvar,
    /// Allocated bytes of the unpinned files in the local tree at the last
    /// pass (what the limit applies to).
    pub usage: AtomicU64,
    /// Allocated bytes of pinned files at the last pass.
    pub pinned_usage: AtomicU64,
    warned_absent: AtomicBool,
}

impl Cache {
    pub fn new(limit: Option<u64>, interval: Duration, promote_after: u32) -> Self {
        Cache {
            has_limit: limit.is_some(),
            limit: AtomicU64::new(limit.unwrap_or(0)),
            interval_ms: AtomicU64::new(interval.as_millis() as u64),
            promote_after: std::sync::atomic::AtomicU32::new(promote_after),
            open: Mutex::new(HashMap::new()),
            accessed: Mutex::new(HashMap::new()),
            hits: Mutex::new(HashMap::new()),
            promote_q: Mutex::new(VecDeque::new()),
            promote_cv: Condvar::new(),
            kicked: Mutex::new(false),
            kick_cv: Condvar::new(),
            usage: AtomicU64::new(0),
            pinned_usage: AtomicU64::new(0),
            warned_absent: AtomicBool::new(false),
        }
    }

    /// The size limit, if there is one.
    pub fn limit(&self) -> Option<u64> {
        self.has_limit.then(|| self.limit.load(Ordering::Relaxed))
    }

    /// Change the limit's value, the check interval and the promotion
    /// threshold while running. Whether there is a limit cannot change.
    pub fn set_limits(&self, limit: u64, interval: Duration, promote_after: u32) {
        self.limit.store(limit, Ordering::Relaxed);
        self.interval_ms.store(interval.as_millis().max(1000) as u64, Ordering::Relaxed);
        self.promote_after.store(promote_after, Ordering::Relaxed);
        self.kick();
    }

    pub fn key(st: &libc::stat) -> FileKey {
        (st.st_dev as u64, st.st_ino)
    }

    /// Open a local backing file for the mount and register it as open, in
    /// one step with respect to eviction: the evictor holds the same lock
    /// while it checks and removes a file, so a file cannot be evicted
    /// between being opened and being registered.
    pub fn open_local(
        &self,
        rel: &[u8],
        path: &std::ffi::CStr,
        flags: libc::c_int,
        mode: Option<libc::c_uint>,
    ) -> Result<(libc::c_int, FileKey), libc::c_int> {
        let mut open = self.open.lock().unwrap();
        // O_TRUNC empties the file as it opens: what it held before is what
        // the usage total counts for it.
        let before = if flags & libc::O_TRUNC != 0 { lstat(path).ok().flatten() } else { None };
        let fd = unsafe {
            match mode {
                Some(m) => libc::open(path.as_ptr(), flags, m),
                None => libc::open(path.as_ptr(), flags),
            }
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let key = Cache::key(&st);
        let base = match before {
            Some(b) if Cache::key(&b) == key => b.st_blocks * 512,
            _ => st.st_blocks * 512,
        };
        open.entry(key).or_insert(OpenFile { n: 0, base, gone: false }).n += 1;
        drop(open);
        self.accessed.lock().unwrap().insert(rel.to_vec(), SystemTime::now());
        Ok((fd, key))
    }

    /// A local file opened through the mount was closed; `now` is its
    /// allocated bytes at that point. Returns the change to the usage total:
    /// at the last close, what the file grew or shrank by since it was first
    /// opened (nothing if it was removed meanwhile).
    pub fn closed_local(&self, key: FileKey, wrote: bool, now: Option<i64>) -> i64 {
        let mut open = self.open.lock().unwrap();
        let mut delta = 0;
        if let Some(f) = open.get_mut(&key) {
            f.n -= 1;
            if f.n == 0 {
                if !f.gone
                    && let Some(now) = now
                {
                    delta = now - f.base;
                }
                open.remove(&key);
            }
        }
        drop(open);
        if wrote {
            self.kick();
        }
        delta
    }

    /// A local file (as `st` was just before) lost its last link. Returns the
    /// allocated bytes the usage total counted for it: for an open file the
    /// bytes at its first open (its release then adds nothing).
    pub fn forget(&self, st: &libc::stat) -> i64 {
        let mut open = self.open.lock().unwrap();
        match open.get_mut(&Cache::key(st)) {
            Some(f) => {
                f.gone = true;
                f.base
            }
            None => st.st_blocks * 512,
        }
    }

    /// Whether the local file with this key is open through the mount.
    pub fn is_open(&self, key: FileKey) -> bool {
        self.open.lock().unwrap().contains_key(&key)
    }

    /// A drive-only file was opened for reading.
    pub fn opened_drive(&self, rel: &[u8], size: u64) {
        log::debug!(target: "progress", "opened from the drive: {}", String::from_utf8_lossy(rel));
        let Some(limit) = self.limit() else { return };
        let promote_after = self.promote_after.load(Ordering::Relaxed);
        if promote_after == 0 || size > limit / 10 {
            return;
        }
        let mut hits = self.hits.lock().unwrap();
        let n = hits.entry(rel.to_vec()).or_default();
        *n += 1;
        if *n >= promote_after {
            hits.remove(rel);
            drop(hits);
            self.promote_q.lock().unwrap().push_back(rel.to_vec());
            self.promote_cv.notify_one();
        }
    }

    /// Ask for an eviction pass soon.
    pub fn kick(&self) {
        *self.kicked.lock().unwrap() = true;
        self.kick_cv.notify_one();
    }

    fn wait_kick(&self) {
        let g = self.kicked.lock().unwrap();
        let interval = Duration::from_millis(self.interval_ms.load(Ordering::Relaxed));
        let (mut g, _) = self.kick_cv.wait_timeout_while(g, interval, |k| !*k).unwrap();
        *g = false;
    }
}

struct Candidate {
    rel: Vec<u8>,
    path: CString,
    alloc: u64,
    st: libc::stat,
    recency: SystemTime,
}

fn systime(sec: i64, nsec: i64) -> SystemTime {
    if sec >= 0 { UNIX_EPOCH + Duration::new(sec as u64, nsec.clamp(0, 999_999_999) as u32) } else { UNIX_EPOCH }
}

/// Same contents as far as size and mtime can tell.
fn same_version(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_size == b.st_size && (a.st_mtime - b.st_mtime).abs() <= MTIME_SLACK_SECS
}

impl ExtStore {
    /// Allocated bytes of the unpinned regular files in the local tree and
    /// those files (the eviction candidates), and the bytes of pinned ones.
    fn scan_local(&self) -> (u64, Vec<Candidate>, u64) {
        self.sync_pins();
        let pins = self.pins.snapshot();
        let accessed = self.cache.accessed.lock().unwrap().clone();
        let mut total = 0;
        let mut pinned = 0;
        let mut out = Vec::new();
        let root = self.local_root().to_path_buf();
        let mut stack = vec![(root, b"".to_vec())];
        while let Some((dir, rel_dir)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let name = e.file_name();
                let nb = name.as_bytes();
                if nb.starts_with(COPYUP_PREFIX) {
                    continue;
                }
                let mut rel = rel_dir.clone();
                rel.push(b'/');
                rel.extend_from_slice(nb);
                let Ok(md) = e.metadata() else { continue };
                if md.is_dir() {
                    stack.push((e.path(), rel));
                } else if md.is_file() {
                    let alloc = md.blocks() * 512;
                    if crate::pins::covering(&pins, &rel).is_some() {
                        pinned += alloc;
                        continue;
                    }
                    total += alloc;
                    let Ok(path) = CString::new(e.path().as_os_str().as_bytes()) else { continue };
                    let Ok(Some(st)) = lstat(&path) else { continue };
                    let mut recency =
                        systime(st.st_atime, st.st_atime_nsec).max(systime(st.st_mtime, st.st_mtime_nsec));
                    if let Some(t) = accessed.get(&rel) {
                        recency = recency.max(*t);
                    }
                    out.push(Candidate { rel, path, alloc, st, recency });
                }
            }
        }
        (total, out, pinned)
    }

    /// One eviction pass. Returns the local usage afterwards.
    pub fn evict_pass(&self) -> u64 {
        let Some(limit) = self.cache.limit() else { return 0 };
        let (mut total, mut cands, pinned) = self.scan_local();
        self.cache.usage.store(total, Ordering::Relaxed);
        self.cache.pinned_usage.store(pinned, Ordering::Relaxed);
        if total <= limit {
            self.cache.warned_absent.store(false, Ordering::Relaxed);
            return total;
        }
        let Some(ext) = &self.external else { return total };
        if !ext.is_present() {
            if !self.cache.warned_absent.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "local copy uses {} MB, over the {} MB limit; nothing can be evicted until the drive is connected",
                    total >> 20,
                    limit >> 20
                );
            }
            return total;
        }
        let target = (limit as f64 * LOW_WATER) as u64;
        cands.sort_by_key(|c| c.recency);
        let (mut evicted, mut freed, mut healed) = (0u64, 0u64, 0u64);
        let t0 = Instant::now();
        // Each check-and-unlink holds the open-file lock that every open
        // through the mount takes: not at background priority.
        let _fg = crate::darwin::Foreground::new();

        for c in &cands {
            if total <= target {
                break;
            }
            if !ext.is_present() {
                break;
            }
            if self.journal.as_ref().is_some_and(|j| j.push_pending_under(&c.rel)) || self.drive_hides(&c.rel) {
                continue; // latest version not on the drive yet
            }
            match self.external_stat(&c.rel) {
                Some((_, d)) if d.st_mode & libc::S_IFMT == libc::S_IFREG && same_version(&c.st, &d) => {}
                _ => {
                    // The drive does not have this version and nothing is
                    // queued to put it there: queue it now.
                    self.record_push(&c.rel);
                    healed += 1;
                    continue;
                }
            }
            // Check-and-unlink under the open-file lock, against the file as
            // it is now (it may have been rewritten since the scan).
            let open = self.cache.open.lock().unwrap();
            let Ok(Some(now)) = lstat(&c.path) else { continue };
            if open.contains_key(&Cache::key(&now))
                || Cache::key(&now) != Cache::key(&c.st)
                || !same_version(&now, &c.st)
                || now.st_mtime_nsec != c.st.st_mtime_nsec
            {
                continue;
            }
            if unsafe { libc::unlink(c.path.as_ptr()) } != 0 {
                continue;
            }
            drop(open);
            if now.st_nlink <= 1 {
                self.usage.add(-(now.st_blocks * 512), -1);
            }
            self.cache.accessed.lock().unwrap().remove(&c.rel);
            total = total.saturating_sub(c.alloc);
            freed += c.alloc;
            evicted += 1;
        }
        self.cache.usage.store(total, Ordering::Relaxed);
        if evicted > 0 || healed > 0 {
            log::info!(
                "evicted {evicted} file(s), {} MB, in {:.1}s; local copy now {} MB of {} MB{}",
                freed >> 20,
                t0.elapsed().as_secs_f64(),
                total >> 20,
                limit >> 20,
                if healed > 0 { format!("; queued {healed} file(s) the drive was missing") } else { String::new() }
            );
        }
        if total > limit {
            log::debug!(
                "still over the limit: remaining files are open, not yet written back, or newer than the drive's"
            );
        }
        total
    }

    /// Evictor thread; never returns.
    pub fn run_evictor(&'static self) {
        if let Some(limit) = self.cache.limit() {
            let (total, _, pinned) = self.scan_local();
            self.cache.usage.store(total, Ordering::Relaxed);
            self.cache.pinned_usage.store(pinned, Ordering::Relaxed);
            let pinned = if pinned > 0 { format!(" (plus {} MB pinned)", pinned >> 20) } else { String::new() };
            log::info!("local copy uses {} MB of the {} MB limit{pinned}", total >> 20, limit >> 20);
        }
        loop {
            self.cache.wait_kick();
            // Let bursts of activity settle into one pass.
            std::thread::sleep(Duration::from_millis(500));
            self.evict_pass();
            log::debug!(target: "progress", "eviction pass done");
        }
    }

    /// Promotion thread; never returns.
    pub fn run_promoter(&'static self) {
        loop {
            let rel = {
                let q = self.cache.promote_q.lock().unwrap();
                let mut q = self.cache.promote_cv.wait_while(q, |q| q.is_empty()).unwrap();
                q.pop_front().unwrap()
            };
            if self.drive_hides(&rel) || matches!(self.local_stat(&rel), Ok(Some(_))) || self.pins.is_pinned(&rel) {
                continue;
            }
            match self.copy_up(&rel, false) {
                Ok(_) => {
                    log::debug!("promoted {}", String::from_utf8_lossy(&rel));
                    self.cache.accessed.lock().unwrap().insert(rel, SystemTime::now());
                    self.cache.kick();
                }
                Err(e) => log::debug!(
                    "promoting {} failed: {}",
                    String::from_utf8_lossy(&rel),
                    std::io::Error::from_raw_os_error(e)
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(size: i64, mtime: i64) -> libc::stat {
        let mut s: libc::stat = unsafe { std::mem::zeroed() };
        s.st_size = size;
        s.st_mtime = mtime;
        s
    }

    #[test]
    fn versions() {
        assert!(same_version(&st(10, 100), &st(10, 100)));
        assert!(same_version(&st(10, 100), &st(10, 102)), "coarse drive timestamps");
        assert!(!same_version(&st(10, 100), &st(10, 103)));
        assert!(!same_version(&st(10, 100), &st(11, 100)));
    }

    #[test]
    fn promotion_threshold() {
        let c = Cache::new(Some(100 << 20), Duration::from_secs(30), 2);
        c.opened_drive(b"/a", 1 << 20);
        assert!(c.promote_q.lock().unwrap().is_empty());
        c.opened_drive(b"/a", 1 << 20);
        assert_eq!(c.promote_q.lock().unwrap().len(), 1);
        c.opened_drive(b"/big", 20 << 20);
        c.opened_drive(b"/big", 20 << 20);
        assert_eq!(c.promote_q.lock().unwrap().len(), 1, "files over a tenth of the limit are not promoted");
        let none = Cache::new(None, Duration::from_secs(30), 2);
        none.opened_drive(b"/a", 1);
        none.opened_drive(b"/a", 1);
        assert!(none.promote_q.lock().unwrap().is_empty(), "no promotion without a limit");
    }

    #[test]
    fn open_table() {
        let c = Cache::new(Some(1), Duration::from_secs(30), 2);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("lru-{}", std::process::id()));
        std::fs::write(&p, b"x").unwrap();
        let cp = CString::new(p.as_os_str().as_bytes()).unwrap();
        let (fd1, k1) = c.open_local(b"/f", &cp, libc::O_RDONLY, None).unwrap();
        let (fd2, k2) = c.open_local(b"/f", &cp, libc::O_RDONLY, None).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(c.closed_local(k1, false, Some(1 << 20)), 0, "not the last close");
        assert!(c.open.lock().unwrap().contains_key(&k1), "still open once");
        let base = c.open.lock().unwrap()[&k1].base;
        assert_eq!(c.closed_local(k2, false, Some(base + 8192)), 8192, "grew since first opened");
        assert!(!c.open.lock().unwrap().contains_key(&k1));
        unsafe {
            libc::close(fd1);
            libc::close(fd2);
        }
        let _ = std::fs::remove_file(&p);
        assert!(c.open_local(b"/f", &cp, libc::O_RDONLY, None).is_err());
    }
}
