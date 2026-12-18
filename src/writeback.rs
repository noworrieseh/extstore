// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Write-back worker: applies journal entries to the external drive while
//! it is present.
//!
//! * Files are copied to a hidden temp name next to the destination and then
//!   renamed into place, so the drive never holds a half-written file under
//!   the real name.
//! * If the local file changes while it is being copied, the copy is thrown
//!   away and retried (a later release will have queued another push anyway).
//! * If the drive disappears mid-way, the entry stays queued and is retried
//!   when the drive is back. Other failures are retried a few times, then
//!   logged and dropped so one bad entry cannot block the queue (eviction
//!   later queues a file again if the drive's copy is missing or differs).
//! * The temp file being copied is recorded in `state/writeback.tmp` until it
//!   is renamed into place or removed. If the drive vanishes mid-copy (or
//!   extstore is killed), the leftover temp file is removed from the drive
//!   before the next entry is applied.
//! * The worker runs in the Darwin background band (`darwin::set_thread_background`):
//!   lowest CPU priority and throttled disk I/O, so copies give way to
//!   whatever the user is doing. While a drain is waiting on it (`stop`,
//!   `remove`) it runs at normal priority, from the next entry on.

use std::ffi::{CStr, CString};
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::darwin;
use crate::fs::ExtStore;
use crate::journal::Op;
use crate::union::{COPYUP_PREFIX, lstat, parent};

/// How long an entry must sit in the queue before it is applied, so bursts
/// of changes to the same file coalesce into one copy.
pub const DEBOUNCE: Duration = Duration::from_millis(300);
const MAX_ATTEMPTS: u32 = 5;
const FULL_WAIT: Duration = Duration::from_secs(10);

enum Fail {
    /// The drive went away; keep the entry for later.
    DriveGone,
    /// Try again shortly.
    Retry(String),
    /// The drive is full (or over quota): keep the entry, in order, until
    /// there is room. Never given up on, unlike `Retry`.
    Full(String),
}

/// How long to wait before trying again on a full drive.
fn full_wait() -> Duration {
    std::env::var("EXTSTORE_TEST_FULL_WAIT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(FULL_WAIT, Duration::from_millis)
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

fn errstr(e: c_int) -> String {
    std::io::Error::from_raw_os_error(e).to_string()
}

/// (size, mtime, ctime) as a cheap "did it change" fingerprint.
fn fingerprint(st: &libc::stat) -> (i64, i64, i64, i64, i64) {
    (st.st_size, st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec)
}

/// Remove whatever is at `p` on the drive, recursively.
fn remove_tree(p: &CStr) -> Result<(), c_int> {
    match lstat(p)? {
        None => Ok(()),
        Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
            let path = std::path::Path::new(std::ffi::OsStr::from_bytes(p.to_bytes()));
            std::fs::remove_dir_all(path).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
        }
        Some(_) => {
            if unsafe { libc::unlink(p.as_ptr()) } == 0 || errno() == libc::ENOENT {
                Ok(())
            } else {
                Err(errno())
            }
        }
    }
}

/// Pause between copying the first file to the drive and renaming it into
/// place (`EXTSTORE_TEST_WRITEBACK_PAUSE_MS`; it ends early if the drive
/// goes away), so tests can pull the drive out while a temp file is on it.
/// Zero normally.
fn test_pause() -> Duration {
    static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let ms = std::env::var("EXTSTORE_TEST_WRITEBACK_PAUSE_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    if ms == 0 || PAUSED.swap(true, Ordering::Relaxed) {
        return Duration::ZERO;
    }
    Duration::from_millis(ms)
}

/// Remove `p` (a temp file on the drive). True if it is gone.
fn unlink_gone(p: &CStr) -> bool {
    (unsafe { libc::unlink(p.as_ptr()) } == 0) || errno() == libc::ENOENT
}

impl ExtStore {
    fn inflight_file(&self) -> std::path::PathBuf {
        self.state_dir.join("writeback.tmp")
    }

    /// Note the drive temp file a copy is about to write.
    fn begin_temp(&self, tmp_rel: &[u8]) {
        if let Err(e) = std::fs::write(self.inflight_file(), tmp_rel) {
            log::debug!("recording the write-back temp file: {e}");
        }
    }

    /// The temp file is no longer on the drive (renamed or removed).
    fn end_temp(&self) {
        let _ = std::fs::remove_file(self.inflight_file());
    }

    /// Remove temp file `p` from the drive. True if it is gone from the
    /// drive itself: "not found" only counts while the drive is there (an
    /// unplugged drive leaves an empty folder at its mount point).
    fn remove_temp(&self, p: &CStr) -> bool {
        unlink_gone(p) && self.external.as_ref().is_some_and(|e| e.refresh())
    }

    /// Remove a temp file left on the drive by a copy that was cut off.
    fn clean_stale_temp(&self) {
        let Ok(rel) = std::fs::read(self.inflight_file()) else { return };
        let Some(p) = self.external_path(&rel) else { return };
        if self.remove_temp(&p) {
            log::info!("removed {} left on the drive by an interrupted copy", String::from_utf8_lossy(&rel));
            self.end_temp();
        }
    }

    fn drive_path(&self, rel: &[u8]) -> Result<CString, Fail> {
        self.external_path(rel).ok_or(Fail::DriveGone)
    }

    /// Map an errno from a drive operation: if the drive is no longer
    /// usable, say so; otherwise it is a retryable failure.
    fn classify(&self, what: &str, e: c_int) -> Fail {
        let present = self.external.as_ref().is_some_and(|x| x.refresh());
        match e {
            _ if !present => Fail::DriveGone,
            libc::ENOSPC | libc::EDQUOT => Fail::Full(format!("{what}: {}", errstr(e))),
            _ => Fail::Retry(format!("{what}: {}", errstr(e))),
        }
    }

    /// Ancestors of `rel` on the drive as directories, replacing anything
    /// that is in the way (the local tree is authoritative).
    fn drive_parents(&self, rel: &[u8]) -> Result<(), Fail> {
        let anc: Vec<&[u8]> =
            rel.iter().enumerate().skip(1).filter(|(_, c)| **c == b'/').map(|(i, _)| &rel[..i]).collect();
        for dir in anc {
            let ep = self.drive_path(dir)?;
            match lstat(&ep) {
                Ok(Some(st)) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => continue,
                Ok(Some(_)) => remove_tree(&ep).map_err(|e| self.classify("replace parent", e))?,
                Ok(None) => {}
                Err(e) => return Err(self.classify("stat parent", e)),
            }
            let mode = self.local_stat(dir).ok().flatten().map_or(0o755, |(_, st)| st.st_mode & 0o7777);
            if unsafe { libc::mkdir(ep.as_ptr(), mode) } != 0 && errno() != libc::EEXIST {
                return Err(self.classify("mkdir parent", errno()));
            }
        }
        Ok(())
    }

    fn apply_push(&self, rel: &[u8]) -> Result<(), Fail> {
        let Some((lp, st)) = self.local_stat(rel).map_err(|e| Fail::Retry(errstr(e)))? else {
            return Ok(()); // deleted or renamed since; nothing to copy
        };
        self.drive_parents(rel)?;
        let ep = self.drive_path(rel)?;
        let existing = lstat(&ep).map_err(|e| self.classify("stat", e))?;
        let ftype = st.st_mode & libc::S_IFMT;

        // Anything of a different type is in the way.
        if let Some(est) = &existing
            && (est.st_mode & libc::S_IFMT != ftype || ftype == libc::S_IFLNK)
        {
            remove_tree(&ep).map_err(|e| self.classify("replace", e))?;
        }

        match ftype {
            libc::S_IFDIR => {
                let mode = st.st_mode & 0o7777;
                let rc = if existing.as_ref().is_some_and(|e| e.st_mode & libc::S_IFMT == libc::S_IFDIR) {
                    unsafe { libc::chmod(ep.as_ptr(), mode) }
                } else {
                    unsafe { libc::mkdir(ep.as_ptr(), mode) }
                };
                if rc != 0 && errno() != libc::EEXIST {
                    return Err(self.classify("mkdir", errno()));
                }
            }
            libc::S_IFLNK => {
                let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
                let n = unsafe { libc::readlink(lp.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len() - 1) };
                if n < 0 {
                    return Err(Fail::Retry(format!("readlink: {}", errstr(errno()))));
                }
                buf.truncate(n as usize);
                let target = CString::new(buf).map_err(|_| Fail::Retry("link target".into()))?;
                if unsafe { libc::symlink(target.as_ptr(), ep.as_ptr()) } != 0 {
                    return Err(self.classify("symlink", errno()));
                }
            }
            libc::S_IFREG => {
                let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
                let mut tmp_rel = parent(rel).to_vec();
                if tmp_rel != b"/" {
                    tmp_rel.push(b'/');
                }
                tmp_rel.extend_from_slice(COPYUP_PREFIX);
                tmp_rel.extend_from_slice(format!("{}.{seq}", std::process::id()).as_bytes());
                let tmp = self.drive_path(&tmp_rel)?;

                self.begin_temp(&tmp_rel);
                let rc = unsafe {
                    libc::copyfile(
                        lp.as_ptr(),
                        tmp.as_ptr(),
                        std::ptr::null_mut(),
                        darwin::COPYFILE_ALL | libc::COPYFILE_NOFOLLOW,
                    )
                };
                // Removes the temp file; forgets it only once it is gone.
                let discard = || {
                    if self.remove_temp(&tmp) {
                        self.end_temp();
                    }
                };
                if rc != 0 {
                    let e = errno();
                    discard();
                    return Err(self.classify("copy", e));
                }
                let pause = test_pause();
                if !pause.is_zero() {
                    let t0 = std::time::Instant::now();
                    while t0.elapsed() < pause && self.external.as_ref().is_some_and(|e| e.is_present()) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                // Torn copy? Then try again later.
                let after = self.local_stat(rel).ok().flatten();
                if after.as_ref().map(|(_, a)| fingerprint(a)) != Some(fingerprint(&st)) {
                    discard();
                    return Err(Fail::Retry("changed while copying".into()));
                }
                if unsafe { darwin::renamex_np(tmp.as_ptr(), ep.as_ptr(), 0) } != 0 {
                    let e = errno();
                    discard();
                    return Err(self.classify("rename into place", e));
                }
                self.end_temp();
                // Deleted or renamed locally while we were copying? Then the
                // copy we just put in place is stale: take it back out.
                if self.local_stat(rel).ok().flatten().is_none() {
                    unsafe { libc::unlink(ep.as_ptr()) };
                }
            }
            _ => {} // FIFOs, devices: nothing worth copying
        }
        Ok(())
    }

    fn apply_remove(&self, rel: &[u8]) -> Result<(), Fail> {
        let ep = self.drive_path(rel)?;
        remove_tree(&ep).map_err(|e| self.classify("remove", e))
    }

    fn apply_rename(&self, from: &[u8], to: &[u8]) -> Result<(), Fail> {
        let ef = self.drive_path(from)?;
        if lstat(&ef).map_err(|e| self.classify("stat", e))?.is_none() {
            return Ok(()); // nothing on the drive to move
        }
        self.drive_parents(to)?;
        let et = self.drive_path(to)?;
        remove_tree(&et).map_err(|e| self.classify("replace", e))?;
        if unsafe { darwin::renamex_np(ef.as_ptr(), et.as_ptr(), 0) } != 0 {
            return Err(self.classify("rename", errno()));
        }
        Ok(())
    }

    fn apply(&self, op: &Op) -> Result<(), Fail> {
        match op {
            Op::Push(p) => self.apply_push(p),
            Op::Remove(p) => self.apply_remove(p),
            Op::Rename(a, b) => self.apply_rename(a, b),
        }
    }

    /// Mark a journal entry applied. Under the journal lock that every change
    /// through the mount takes, so not at background priority.
    fn journal_done(&self, id: u64) {
        let _fg = darwin::Foreground::new();
        if let Some(j) = &self.journal {
            j.done(id);
        }
    }

    /// Worker loop; never returns.
    pub fn run_writeback(&'static self) {
        let (Some(journal), Some(ext)) = (self.journal.as_ref(), self.external.as_ref()) else { return };
        let mut attempts: (u64, u32) = (0, 0);
        // The entry a full drive is holding up, so the warning is logged once.
        let mut full_on: Option<u64> = None;
        let mut background = false;
        loop {
            let Some((id, op)) = journal.next(DEBOUNCE, Duration::from_secs(1)) else { continue };
            if !ext.is_present() {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            if self.writeback_hold.lock().unwrap().is_some_and(|t| std::time::Instant::now() < t) {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            self.writing_back.store(true, Ordering::Release);
            // An eject may have been announced between the check and now:
            // `prepare_eject` sees `writing_back` and waits for this entry.
            if self.writeback_hold.lock().unwrap().is_some_and(|t| std::time::Instant::now() < t) {
                self.writing_back.store(false, Ordering::Release);
                continue;
            }
            let want = self.writeback_urgent.load(Ordering::Acquire) == 0;
            if want != background {
                if darwin::set_thread_background(want) {
                    log::debug!("write-back now at {} priority", if want { "background" } else { "normal" });
                } else {
                    log::warn!("setting write-back priority: {}", std::io::Error::last_os_error());
                }
                background = want;
            }
            self.clean_stale_temp();
            log::debug!(target: "progress", "applying {op:?}");
            let result = self.apply(&op);
            self.writing_back.store(false, Ordering::Release);
            match result {
                Ok(()) => {
                    if full_on.take().is_some() {
                        log::info!("the drive has room again; writing back resumed");
                    }
                    log::debug!("wrote back {op:?}");
                    self.journal_done(id);
                    attempts = (0, 0);
                    // Everything is on the drive: a good moment to check the
                    // size limit.
                    if journal.len() == 0 {
                        self.cache.kick();
                    }
                }
                Err(Fail::DriveGone) => {
                    log::debug!(target: "progress", "drive gone while applying {op:?}");
                    log::debug!("drive gone while applying {op:?}; will retry when it is back");
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(Fail::Full(why)) => {
                    if full_on != Some(id) {
                        log::warn!(
                            "the drive is full; {op:?} and {} change(s) after it wait until there is room ({why})",
                            journal.len().saturating_sub(1)
                        );
                        full_on = Some(id);
                    }
                    std::thread::sleep(full_wait());
                }
                Err(Fail::Retry(why)) => {
                    if attempts.0 != id {
                        attempts = (id, 0);
                    }
                    attempts.1 += 1;
                    if attempts.1 >= MAX_ATTEMPTS {
                        log::warn!("giving up on {op:?} after {MAX_ATTEMPTS} attempts: {why}");
                        self.journal_done(id);
                        attempts = (0, 0);
                    } else {
                        log::debug!("retrying {op:?}: {why}");
                        std::thread::sleep(Duration::from_millis(200 << attempts.1));
                    }
                }
            }
        }
    }
}
