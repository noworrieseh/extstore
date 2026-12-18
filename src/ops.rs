// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! libfuse3 high-level callbacks (macFUSE Darwin flavour).
//!
//! Callbacks translate between libfuse and the union layer (`union.rs`):
//! reads resolve local-then-external, modifications go to a local copy,
//! namespace changes are applied to both trees. They return 0 / a byte
//! count on success and -errno on failure; panics are caught and reported
//! as EIO instead of unwinding into C.
//!
//! The Darwin specifics (birth time, setattr bitmask, positional xattrs)
//! follow macFUSE's LoopbackFS-libfuse3-C demo.

use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Duration;

use crate::darwin::{self, AttrList};
use crate::fs::{self, ExtStore};
use crate::fuse_sys::*;
use crate::handle::{DirHandle, FileHandle, Handle};
use crate::lru::Cache;
use crate::pins::{self, PINNED_XATTR, PINS_XATTR};
use crate::union::lstat;

type R = Result<c_int, c_int>;

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// Turn a libc return value into `R`.
fn check(rc: c_int) -> R {
    if rc == -1 { Err(errno()) } else { Ok(rc) }
}

/// Like `check`, but "not there" counts as `Ok(false)`.
fn check_exists(rc: c_int) -> Result<bool, c_int> {
    if rc == 0 {
        Ok(true)
    } else {
        match errno() {
            libc::ENOENT => Ok(false),
            e => Err(e),
        }
    }
}

fn wrap(f: impl FnOnce() -> R) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => -e,
        Err(_) => {
            log::error!("panic in filesystem callback");
            -libc::EIO
        }
    }
}

/// Mount-relative path bytes from libfuse.
unsafe fn rel<'a>(path: *const c_char) -> Result<&'a [u8], c_int> {
    if path.is_null() { Err(libc::EINVAL) } else { Ok(unsafe { CStr::from_ptr(path) }.to_bytes()) }
}

fn cfs() -> &'static ExtStore {
    fs::get()
}

fn ts(sec: i64, nsec: i64) -> timespec {
    timespec { tv_sec: sec as _, tv_nsec: nsec as _ }
}

fn libc_ts(t: &timespec) -> libc::timespec {
    libc::timespec { tv_sec: t.tv_sec as _, tv_nsec: t.tv_nsec as _ }
}

fn stat_to_attr(st: &libc::stat, a: &mut fuse_darwin_attr) {
    a.ino = st.st_ino as _;
    a.mode = st.st_mode as _;
    a.nlink = st.st_nlink as _;
    a.uid = st.st_uid as _;
    a.gid = st.st_gid as _;
    a.rdev = st.st_rdev as _;
    a.atimespec = ts(st.st_atime, st.st_atime_nsec);
    a.mtimespec = ts(st.st_mtime, st.st_mtime_nsec);
    a.ctimespec = ts(st.st_ctime, st.st_ctime_nsec);
    a.btimespec = ts(st.st_birthtime, st.st_birthtime_nsec);
    a.bkuptimespec = ts(0, 0);
    a.size = st.st_size as _;
    a.blocks = st.st_blocks as _;
    // 0 = let macFUSE use the mount-wide iosize.
    a.blksize = 0;
    a.flags = st.st_flags as _;
}

fn zeroed_stat() -> libc::stat {
    unsafe { MaybeUninit::<libc::stat>::zeroed().assume_init() }
}

/// `dir` + "/" + `name` as a mount-relative path.
fn child_rel(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut v = dir.to_vec();
    if v != b"/" {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    v
}

// ---------------------------------------------------------------- lifecycle

/// The libfuse handle, for cache invalidation from outside requests.
static FUSE_HANDLE: AtomicPtr<fuse> = AtomicPtr::new(ptr::null_mut());

/// Drop the kernel's cached entries for everything that was served from
/// the drive. Runs on the monitor thread when the drive goes away.
fn invalidate_external_entries() {
    let f = FUSE_HANDLE.load(Ordering::Acquire);
    if f.is_null() {
        return;
    }
    let paths = cfs().take_external_seen();
    let mut n = 0;
    for rel in &paths {
        if let Ok(c) = CString::new(rel.as_slice()) {
            // -ENOENT just means the kernel no longer has it cached.
            if unsafe { fuse_invalidate_path(f, c.as_ptr()) } == 0 {
                n += 1;
            }
        }
    }
    log::debug!("invalidated {n} of {} drive-served entries", paths.len());
}

unsafe extern "C" fn op_init(conn: *mut fuse_conn_info, cfg: *mut fuse_config) -> *mut c_void {
    unsafe {
        let ctx = fuse_get_context();
        if !ctx.is_null() {
            FUSE_HANDLE.store((*ctx).fuse, Ordering::Release);
        }
        fuse_darwin_set_feature_flag(conn, FUSE_DARWIN_CAP_SETVOLNAME as u64);
        fuse_darwin_set_feature_flag(conn, FUSE_DARWIN_CAP_THREAD_SAFE as u64);
        // Handles carry their own state, so libfuse need not keep paths
        // alive for open files, and unlinking an open file really unlinks
        // it instead of leaving .fuse_hidden* files in the backing tree.
        (*cfg).nullpath_ok = 1;
        (*cfg).hard_remove = 1;
        // Drop the kernel's cached data for a file on open if it changed
        // behind the kernel's back: through another name of a hard-linked
        // file (libfuse gives each name its own node), or by a copy-up.
        (*cfg).auto_cache = 1;
    }
    let fs = cfs();
    log::info!("mounted; local tree {}", fs.local_root().display());
    std::thread::Builder::new()
        .name("extstore-usage".into())
        .spawn(|| {
            in_background();
            let fs = fs::get();
            fs.usage.run(fs.local_root())
        })
        .expect("spawning usage counter");
    if let Some(ext) = &fs.external {
        ext.set_on_lost(Box::new(invalidate_external_entries));
        // Threads must start here, after fuse_main has daemonised.
        ext.start_monitor(Duration::from_secs(1));
        std::thread::Builder::new()
            .name("extstore-writeback".into())
            .spawn(|| fs::get().run_writeback())
            .expect("spawning write-back worker");
        std::thread::Builder::new()
            .name("extstore-pins".into())
            .spawn(|| {
                in_background();
                fs::get().run_pinner()
            })
            .expect("spawning pinner");
        if fs.cache.limit().is_some() {
            std::thread::Builder::new()
                .name("extstore-evict".into())
                .spawn(|| {
                    in_background();
                    fs::get().run_evictor()
                })
                .expect("spawning evictor");
            std::thread::Builder::new()
                .name("extstore-promote".into())
                .spawn(|| {
                    in_background();
                    fs::get().run_promoter()
                })
                .expect("spawning promoter");
        }
    }
    crate::supervised::mounted();
    ptr::null_mut()
}

/// Put the calling thread (one of extstore's own: counting, pinning,
/// evicting, promoting) in the background band, so it gives way to the user.
fn in_background() {
    if !darwin::set_thread_background(true) {
        log::warn!("running {:?} at low priority: {}", std::thread::current().name(), std::io::Error::last_os_error());
    }
}

unsafe extern "C" fn op_destroy(_private: *mut c_void) {
    FUSE_HANDLE.store(ptr::null_mut(), Ordering::Release);
    cfs().usage.save(true);
    log::info!("unmounted");
}

// ---------------------------------------------------------------- attributes

unsafe extern "C" fn op_getattr(path: *const c_char, attr: *mut fuse_darwin_attr, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        let st = match Handle::get(fi) {
            Some(Handle::File(f)) => {
                let mut st = zeroed_stat();
                check(libc::fstat(f.fd, &mut st))?;
                st
            }
            Some(Handle::Dir(d)) => cfs().lookup(&d.rel)?.1,
            None => cfs().lookup(rel(path)?)?.1,
        };
        stat_to_attr(&st, &mut *attr);
        Ok(0)
    })
}

unsafe fn set_time_attr(fd: Option<c_int>, p: Option<&CString>, which: u32, t: &timespec) -> R {
    let mut al = AttrList::common(which);
    let mut v = libc_ts(t);
    let buf = &mut v as *mut libc::timespec as *mut c_void;
    let size = std::mem::size_of::<libc::timespec>();
    unsafe {
        match (fd, p) {
            (Some(fd), _) => check(darwin::fsetattrlist(fd, &mut al, buf, size, 0)),
            (None, Some(p)) => check(darwin::setattrlist(p.as_ptr(), &mut al, buf, size, darwin::FSOPT_NOFOLLOW)),
            (None, None) => Err(libc::EINVAL),
        }
    }
}

unsafe extern "C" fn op_setattr(
    path: *const c_char,
    attr: *mut fuse_darwin_attr,
    to_set: c_int,
    fi: *mut fuse_file_info,
) -> c_int {
    wrap(|| unsafe {
        let a = &*attr;
        let to_set = to_set as u32;
        let has = |bit: u32| to_set & bit != 0;

        // A size change alters contents, so it needs a local copy. Other
        // attributes are applied wherever the entry lives (see
        // union::meta_target). An open local file is changed through its fd.
        let changes_data = has(FUSE_SET_ATTR_SIZE);
        // Path to change, and whether it is the local copy.
        let target = |r: &[u8]| -> Result<(CString, bool), c_int> {
            if changes_data {
                let truncate_only = to_set == FUSE_SET_ATTR_SIZE && a.size == 0;
                Ok((cfs().copy_up(r, truncate_only)?, true))
            } else {
                cfs().meta_target(r)
            }
        };
        // Local changes are queued for the drive (`push`).
        let (fd, p, push): (Option<c_int>, Option<CString>, Option<Vec<u8>>) = match Handle::get(fi) {
            Some(Handle::File(f)) if !f.on_external => {
                f.mark_dirty(); // queued when the handle is released
                (Some(f.fd), None, None)
            }
            Some(Handle::File(f)) => {
                let (p, local) = target(&f.rel)?;
                (None, Some(p), local.then(|| f.rel.clone()))
            }
            Some(Handle::Dir(d)) => {
                let (p, local) = target(&d.rel)?;
                (None, Some(p), local.then(|| d.rel.clone()))
            }
            None => {
                let r = rel(path)?;
                let (p, local) = target(r)?;
                (None, Some(p), local.then(|| r.to_vec()))
            }
        };
        let pp = || p.as_ref().map(|c| c.as_ptr()).unwrap();

        if has(FUSE_SET_ATTR_MODE) {
            match fd {
                Some(fd) => check(libc::fchmod(fd, a.mode as _))?,
                None => check(libc::fchmodat(libc::AT_FDCWD, pp(), a.mode as _, libc::AT_SYMLINK_NOFOLLOW))?,
            };
        }

        if has(FUSE_SET_ATTR_UID) || has(FUSE_SET_ATTR_GID) {
            let uid = if has(FUSE_SET_ATTR_UID) { a.uid as libc::uid_t } else { u32::MAX };
            let gid = if has(FUSE_SET_ATTR_GID) { a.gid as libc::gid_t } else { u32::MAX };
            match fd {
                Some(fd) => check(libc::fchown(fd, uid, gid))?,
                None => check(libc::lchown(pp(), uid, gid))?,
            };
        }

        if has(FUSE_SET_ATTR_SIZE) {
            match fd {
                Some(fd) => {
                    check(libc::ftruncate(fd, a.size as _))?;
                }
                None => {
                    // A local file changed by path (`push`: it is local)
                    // changes the usage total now; one changed through an
                    // open handle is counted at its release.
                    let before = if push.is_some() { lstat(p.as_ref().unwrap())? } else { None };
                    check(libc::truncate(pp(), a.size as _))?;
                    if let Some(b) = before {
                        cfs().local_resized(&b, p.as_ref().unwrap());
                    }
                }
            };
        }

        let atime = has(FUSE_SET_ATTR_ATIME) || has(FUSE_SET_ATTR_ATIME_NOW);
        let mtime = has(FUSE_SET_ATTR_MTIME) || has(FUSE_SET_ATTR_MTIME_NOW);
        if atime || mtime {
            let pick = |set: bool, now: bool, t: &timespec| {
                if now {
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW }
                } else if set {
                    libc_ts(t)
                } else {
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }
                }
            };
            let times = [
                pick(has(FUSE_SET_ATTR_ATIME), has(FUSE_SET_ATTR_ATIME_NOW), &a.atimespec),
                pick(has(FUSE_SET_ATTR_MTIME), has(FUSE_SET_ATTR_MTIME_NOW), &a.mtimespec),
            ];
            match fd {
                Some(fd) => check(libc::futimens(fd, times.as_ptr()))?,
                None => check(libc::utimensat(libc::AT_FDCWD, pp(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW))?,
            };
        }

        if has(FUSE_SET_ATTR_CTIME) {
            set_time_attr(fd, p.as_ref(), darwin::ATTR_CMN_CHGTIME, &a.ctimespec)?;
        }
        if has(FUSE_SET_ATTR_BTIME) {
            set_time_attr(fd, p.as_ref(), darwin::ATTR_CMN_CRTIME, &a.btimespec)?;
        }
        if has(FUSE_SET_ATTR_BKUPTIME) {
            set_time_attr(fd, p.as_ref(), darwin::ATTR_CMN_BKUPTIME, &a.bkuptimespec)?;
        }

        if has(FUSE_SET_ATTR_FLAGS) {
            match fd {
                Some(fd) => check(libc::fchflags(fd, a.flags as _))?,
                None => check(darwin::lchflags(pp(), a.flags as _))?,
            };
        }

        if let Some(r) = push {
            cfs().record_push(&r);
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_statfs(_path: *const c_char, stbuf: *mut statfs) -> c_int {
    wrap(|| unsafe {
        // Space is reported for the internal drive, where writes land.
        let p = cfs().local_path(b"/")?;
        // bindgen's `statfs` and libc's are the same SDK struct.
        check(libc::statfs(p.as_ptr(), stbuf as *mut libc::statfs))?;
        Ok(0)
    })
}

// ---------------------------------------------------------------- namespace

unsafe extern "C" fn op_readlink(path: *const c_char, buf: *mut c_char, size: usize) -> c_int {
    wrap(|| unsafe {
        if size == 0 {
            return Err(libc::EINVAL);
        }
        let (found, _) = cfs().lookup(rel(path)?)?;
        let n = libc::readlink(found.path().as_ptr(), buf, size - 1);
        if n == -1 {
            return Err(errno());
        }
        *buf.add(n as usize) = 0;
        Ok(0)
    })
}

/// Local path for a new entry at `path`, with its parents in place.
unsafe fn new_local(path: *const c_char) -> Result<CString, c_int> {
    let r = unsafe { rel(path)? };
    cfs().ensure_local_parent(r)?;
    cfs().local_path(r)
}

unsafe extern "C" fn op_mknod(path: *const c_char, mode: libc::mode_t, rdev: libc::dev_t) -> c_int {
    wrap(|| unsafe {
        let p = new_local(path)?;
        if mode & libc::S_IFMT == libc::S_IFIFO {
            check(libc::mkfifo(p.as_ptr(), mode))?;
        } else {
            check(libc::mknod(p.as_ptr(), mode, rdev))?;
            if mode & libc::S_IFMT == libc::S_IFREG {
                cfs().usage.add(0, 1);
            }
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_mkdir(path: *const c_char, mode: libc::mode_t) -> c_int {
    wrap(|| unsafe {
        let p = new_local(path)?;
        check(libc::mkdir(p.as_ptr(), mode))?;
        cfs().record_push(rel(path)?);
        Ok(0)
    })
}

unsafe extern "C" fn op_symlink(target: *const c_char, link: *const c_char) -> c_int {
    wrap(|| unsafe {
        // `target` is the link contents, not a path inside the mount.
        let p = new_local(link)?;
        check(libc::symlink(target, p.as_ptr()))?;
        cfs().record_push(rel(link)?);
        Ok(0)
    })
}

/// Outcome of trying a change directly on the drive's copy of a path.
enum Drive {
    /// No drive configured.
    None,
    /// Applied; whether the drive had the entry.
    Done(bool),
    /// Could not be applied now; the caller journals it. `visible` says
    /// whether the drive's copy was part of what the user could see (it is
    /// not when the drive is absent or the path has pending entries).
    Later { visible: bool },
}

/// Run `f` on the drive's copy of `rel`, if it can be done right now.
fn on_drive(rel: &[u8], f: impl Fn(&CStr) -> c_int) -> Result<Drive, c_int> {
    let fs = cfs();
    let Some(ext) = &fs.external else { return Ok(Drive::None) };
    if fs.drive_hides(rel) {
        return Ok(Drive::Later { visible: false }); // keep order with pending entries
    }
    let Some(ep) = fs.external_path(rel) else { return Ok(Drive::Later { visible: false }) };
    if f(&ep) == 0 {
        return Ok(Drive::Done(true));
    }
    match errno() {
        // Not there: genuinely, or because the drive vanished since the
        // last presence check. In doubt, journal it (replay is idempotent).
        libc::ENOENT if !ext.refresh() => Ok(Drive::Later { visible: true }),
        libc::ENOENT => Ok(Drive::Done(false)),
        // The merged view was empty, so only hidden leftovers can be in
        // there: remove it later, recursively.
        libc::ENOTEMPTY => Ok(Drive::Later { visible: true }),
        _ if !ext.refresh() => Ok(Drive::Later { visible: true }), // drive went away
        e => Err(e),
    }
}

/// Shared tail of unlink/rmdir: `drive` is what happened on the drive,
/// `local` whether the local copy existed.
fn finish_remove(r: &[u8], drive: Drive, local: bool) -> R {
    let existed = match drive {
        Drive::None => local,
        Drive::Done(on_drive) => {
            // A copy of this path may be on its way to the drive right now;
            // queue the delete behind it so it cannot resurrect the file.
            if let Some(j) = &cfs().journal
                && j.push_pending_under(r)
            {
                j.remove(r);
            }
            on_drive || local
        }
        Drive::Later { visible } => {
            if (local || visible)
                && let Some(j) = &cfs().journal
            {
                j.remove(r);
            }
            local || visible
        }
    };
    if existed { Ok(0) } else { Err(libc::ENOENT) }
}

unsafe extern "C" fn op_unlink(path: *const c_char) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        // Drive first, so a failure there leaves the local copy intact.
        let drive = on_drive(r, |ep| libc::unlink(ep.as_ptr()))?;
        let lp = cfs().local_path(r)?;
        let before = lstat(&lp)?;
        let local = check_exists(libc::unlink(lp.as_ptr()))?;
        if local && let Some(st) = before {
            cfs().local_unlinked(&st);
        }
        finish_remove(r, drive, local)
    })
}

unsafe extern "C" fn op_rmdir(path: *const c_char) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        if cfs().dir_has_entries(r)? {
            return Err(libc::ENOTEMPTY);
        }
        let drive = on_drive(r, |ep| libc::rmdir(ep.as_ptr()))?;
        let local = check_exists(libc::rmdir(cfs().local_path(r)?.as_ptr()))?;
        finish_remove(r, drive, local)
    })
}

/// Remove whatever is at `p` (file, link or empty directory); `local`: it
/// is in the local tree, so a file removed leaves the usage total.
fn remove_any(p: &CStr, local: bool) -> Result<(), c_int> {
    match lstat(p)? {
        None => Ok(()),
        Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => check(unsafe { libc::rmdir(p.as_ptr()) }).map(|_| ()),
        Some(st) => {
            check(unsafe { libc::unlink(p.as_ptr()) })?;
            if local {
                cfs().local_unlinked(&st);
            }
            Ok(())
        }
    }
}

unsafe extern "C" fn op_rename(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int {
    wrap(|| unsafe {
        let fs = cfs();
        let (from, to) = (rel(from)?, rel(to)?);
        // Apply to the drive directly only when it is present and neither
        // name has journal entries still pending; otherwise journal it.
        let direct =
            fs.external.as_ref().is_some_and(|e| e.is_present()) && !fs.drive_hides(from) && !fs.drive_hides(to);
        let journaled = fs.external.is_some() && !direct;

        let mut src_local = fs.local_stat(from)?;
        let src_ext = fs.external_stat(from);
        let dst_local = fs.local_stat(to)?;
        let dst_ext = fs.external_stat(to);

        if flags & darwin::RENAME_SWAP != 0 {
            let exists =
                |l: &Option<(CString, libc::stat)>, e: &Option<(CString, libc::stat)>| l.is_some() || e.is_some();
            if !exists(&src_local, &src_ext) || !exists(&dst_local, &dst_ext) {
                return Err(libc::ENOENT);
            }
            // The swap happens on the local copies, atomically, and both
            // names are then written back. A directory on the drive cannot
            // take part: its drive-only contents would have to move too.
            let is_dir = |st: &libc::stat| st.st_mode & libc::S_IFMT == libc::S_IFDIR;
            if src_ext.as_ref().is_some_and(|(_, st)| is_dir(st)) || dst_ext.as_ref().is_some_and(|(_, st)| is_dir(st))
            {
                return Err(libc::ENOTSUP);
            }
            // Files only on the drive are copied up first.
            if src_local.is_none() {
                fs.copy_up(from, false)?;
            }
            if dst_local.is_none() {
                fs.copy_up(to, false)?;
            }
            check(darwin::renamex_np(fs.local_path(from)?.as_ptr(), fs.local_path(to)?.as_ptr(), flags))?;
            fs.record_push(from);
            fs.record_push(to);
            fs.pins_renamed(from, to, true);
            return Ok(0);
        }
        if src_local.is_none() && src_ext.is_none() {
            return Err(libc::ENOENT);
        }
        let dst_exists = dst_local.is_some() || dst_ext.is_some();
        if flags & darwin::RENAME_EXCL != 0 && dst_exists {
            return Err(libc::EEXIST);
        }
        // POSIX: a directory may only replace an empty directory. Check the
        // merged view, since each tree alone may look empty.
        let dst_is_dir =
            dst_local.as_ref().or(dst_ext.as_ref()).is_some_and(|(_, st)| st.st_mode & libc::S_IFMT == libc::S_IFDIR);
        if dst_is_dir && fs.dir_has_entries(to)? {
            return Err(libc::ENOTEMPTY);
        }

        if direct {
            // Drive first.
            if let Some((ep_from, _)) = &src_ext {
                fs.ensure_external_parent(to)?;
                let ep_to = fs.external_path(to).ok_or(libc::ENXIO)?;
                check(darwin::renamex_np(ep_from.as_ptr(), ep_to.as_ptr(), 0))?;
            } else if let Some((ep_to, _)) = &dst_ext {
                // The source is local-only: drop the drive's destination so
                // it does not resurface once the local copy is evicted.
                remove_any(ep_to, false)?;
            }
        } else if journaled && src_local.is_none() {
            // Drive-only source we cannot rename on the drive right now:
            // take a local copy to rename; the queued rename moves the
            // drive's copy later.
            fs.copy_up(from, false)?;
            src_local = fs.local_stat(from)?;
        }

        if let Some((lp_from, src)) = &src_local {
            fs.ensure_local_parent(to)?;
            let lp_to = fs.local_path(to)?;
            let replaced = lstat(&lp_to)?;
            check(darwin::renamex_np(lp_from.as_ptr(), lp_to.as_ptr(), 0))?;
            // A local file renamed over loses that name.
            if let Some(old) = replaced
                && Cache::key(&old) != Cache::key(src)
            {
                fs.local_unlinked(&old);
            }
        } else if let Some((lp_to, _)) = &dst_local {
            // The source is drive-only: a local destination would shadow
            // the renamed entry.
            remove_any(lp_to, true)?;
        }

        if let Some(j) = &fs.journal {
            // If the drive vanished at any point (possibly before the last
            // presence check noticed), what we saw of it is unreliable:
            // queue the rename for the drive as well. Replaying a rename
            // that already happened is a no-op.
            let vanished = direct && fs.external.as_ref().is_some_and(|e| !e.refresh());
            // Likewise if a copy of the old name may still land on the drive.
            let racing = direct && j.push_pending_under(from);
            j.renamed(from, to, journaled || vanished || racing);
        }
        fs.pins_renamed(from, to, false);
        Ok(0)
    })
}

unsafe extern "C" fn op_link(from: *const c_char, to: *const c_char) -> c_int {
    wrap(|| unsafe {
        let f = cfs().copy_up(rel(from)?, false)?;
        let t = new_local(to)?;
        check(libc::link(f.as_ptr(), t.as_ptr()))?;
        // On the drive the new name becomes a separate copy.
        cfs().record_push(rel(to)?);
        Ok(0)
    })
}

// ---------------------------------------------------------------- directories

unsafe extern "C" fn op_opendir(path: *const c_char, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        // Only check it is a directory; the listing is taken by readdir at
        // offset 0 (see DirHandle).
        let (_, st) = cfs().lookup(r)?;
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(libc::ENOTDIR);
        }
        (*fi).fh = Handle::Dir(DirHandle { rel: r.to_vec(), entries: std::sync::Mutex::new(Vec::new()) }).into_fh();
        Ok(0)
    })
}

unsafe extern "C" fn op_readdir(
    _path: *const c_char,
    buf: *mut c_void,
    filler: fuse_darwin_fill_dir_t,
    offset: libc::off_t,
    fi: *mut fuse_file_info,
    flags: fuse_readdir_flags,
) -> c_int {
    wrap(|| unsafe {
        let filler = filler.ok_or(libc::EIO)?;
        let d = Handle::dir(fi).ok_or(libc::EBADF)?;
        // macFUSE does not ask for "plus" listings today, so this branch
        // is untested; it is kept for a macFUSE that does.
        let plus = flags & fuse_readdir_flags_FUSE_READDIR_PLUS != 0;
        let start = offset.max(0) as usize;

        let mut entries = d.entries.lock().unwrap();
        // Every listing that starts over takes a fresh snapshot.
        if start == 0 {
            *entries = cfs().list_merged(&d.rel)?;
        }

        for (i, e) in entries.iter().enumerate().skip(start) {
            let mut attr: fuse_darwin_attr = MaybeUninit::zeroed().assume_init();
            let mut fill = fuse_fill_dir_flags_FUSE_FILL_DIR_DEFAULTS;
            let name = e.name.to_bytes();
            if plus && name != b"." && name != b".." {
                let crel = child_rel(&d.rel, name);
                let p = if e.local { cfs().local_path(&crel).ok() } else { cfs().external_path(&crel) };
                if let Some(Ok(Some(st))) = p.as_deref().map(lstat) {
                    stat_to_attr(&st, &mut attr);
                    fill |= fuse_fill_dir_flags_FUSE_FILL_DIR_PLUS;
                }
            }
            if fill & fuse_fill_dir_flags_FUSE_FILL_DIR_PLUS == 0 {
                attr.ino = e.ino as _;
                attr.mode = ((e.dtype as u32) << 12) as _;
            }
            // Offset of the *next* entry; 0 is reserved for "no seeking".
            if filler(buf, e.name.as_ptr(), &attr, (i + 1) as _, fill) != 0 {
                break;
            }
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_releasedir(_path: *const c_char, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        drop(Handle::take(fi));
        Ok(0)
    })
}

// ---------------------------------------------------------------- files

unsafe extern "C" fn op_create(path: *const c_char, mode: libc::mode_t, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        let p = new_local(path)?;
        let existed = lstat(&p)?.is_some();
        let (fd, key) = cfs().cache.open_local(r, &p, (*fi).flags, Some(mode as c_uint))?;
        if !existed {
            cfs().usage.add(0, 1);
        }
        (*fi).fh = Handle::File(FileHandle::new(fd, r.to_vec(), false, true, Some(key))).into_fh();
        Ok(0)
    })
}

unsafe extern "C" fn op_open(path: *const c_char, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        let fs = cfs();
        let flags = (*fi).flags;
        let writing = flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0;
        // Opening with O_TRUNC already changed the contents.
        let dirty = flags & libc::O_TRUNC != 0;

        // The local copy can be evicted between finding it and opening it;
        // then look again (the drive copy is identical).
        for attempt in 0..3 {
            let (p, local, size) = if writing {
                (fs.copy_up(r, flags & libc::O_TRUNC != 0)?, true, 0)
            } else {
                let (found, st) = fs.lookup(r)?;
                let local = found.is_local();
                (found.path().clone(), local, st.st_size.max(0) as u64)
            };
            let h = if local {
                match fs.cache.open_local(r, &p, flags, None) {
                    Ok((fd, key)) => FileHandle::new(fd, r.to_vec(), false, dirty, Some(key)),
                    Err(libc::ENOENT) if attempt < 2 => continue,
                    Err(e) => return Err(e),
                }
            } else {
                let fd = check(libc::open(p.as_ptr(), flags))?;
                if fs.pins.is_pinned(r) {
                    fs.pinned_file_opened(r);
                } else {
                    fs.cache.opened_drive(r, size);
                }
                FileHandle::new(fd, r.to_vec(), true, dirty, None)
            };
            (*fi).fh = Handle::File(h).into_fh();
            return Ok(0);
        }
        Err(libc::ENOENT)
    })
}

unsafe extern "C" fn op_read(
    _path: *const c_char,
    buf: *mut c_char,
    size: usize,
    offset: libc::off_t,
    fi: *mut fuse_file_info,
) -> c_int {
    wrap(|| unsafe {
        let f = Handle::file(fi).ok_or(libc::EBADF)?;
        let n = libc::pread(f.fd, buf as *mut c_void, size, offset);
        if n == -1 { Err(errno()) } else { Ok(n as c_int) }
    })
}

unsafe extern "C" fn op_write(
    _path: *const c_char,
    buf: *const c_char,
    size: usize,
    offset: libc::off_t,
    fi: *mut fuse_file_info,
) -> c_int {
    wrap(|| unsafe {
        let f = Handle::file(fi).ok_or(libc::EBADF)?;
        let n = libc::pwrite(f.fd, buf as *const c_void, size, offset);
        if n == -1 {
            return Err(errno());
        }
        f.mark_dirty();
        Ok(n as c_int)
    })
}

unsafe extern "C" fn op_flush(_path: *const c_char, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        // Called on every close(2) of a descriptor for this open file; must
        // not close the handle itself.
        let f = Handle::file(fi).ok_or(libc::EBADF)?;
        let dup = check(libc::dup(f.fd))?;
        check(libc::close(dup))?;
        Ok(0)
    })
}

unsafe extern "C" fn op_release(_path: *const c_char, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        if let Some(h) = Handle::take(fi)
            && let Handle::File(f) = &*h
        {
            let fs = cfs();
            let dirty = f.dirty.load(std::sync::atomic::Ordering::Relaxed) && !f.on_external;
            if dirty {
                // Queue the file under its current name (it may have been
                // renamed while open); if it is gone, nothing to copy.
                let rel = match f.current_path() {
                    Some(p) => fs.rel_of_local(&p),
                    None => Some(f.rel.clone()),
                };
                if let Some(r) = rel {
                    fs.record_push(&r);
                }
            }
            // Only now (with any push queued) may it be evicted. What it grew
            // or shrank by while open goes into the usage total.
            if let Some(key) = f.key {
                let mut st: libc::stat = std::mem::zeroed();
                let now = (libc::fstat(f.fd, &mut st) == 0).then_some(st.st_blocks * 512);
                fs.usage.add(fs.cache.closed_local(key, dirty, now), 0);
            }
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_fsync(_path: *const c_char, _datasync: c_int, fi: *mut fuse_file_info) -> c_int {
    wrap(|| unsafe {
        let f = Handle::file(fi).ok_or(libc::EBADF)?;
        check(libc::fsync(f.fd))?;
        Ok(0)
    })
}

// ---------------------------------------------------------------- xattrs
//
// As in macFUSE's loopback demo, `com.apple.*` names are stored as
// `org.apple.*` on the backing file so the backing volume's own handling of
// those attributes (quarantine, provenance, FinderInfo) does not interfere.
//
// `org.extstore.*` names are extstore's own (pins, see pins.rs): answered
// here and never stored on a backing file.

/// Copy `v` out as an xattr value (size 0 asks for the length).
unsafe fn xattr_out(v: &[u8], value: *mut c_char, size: usize) -> R {
    if size == 0 || value.is_null() {
        return Ok(v.len() as c_int);
    }
    if v.len() > size {
        return Err(libc::ERANGE);
    }
    unsafe { ptr::copy_nonoverlapping(v.as_ptr(), value as *mut u8, v.len()) };
    Ok(v.len() as c_int)
}

fn own_setxattr(r: &[u8], name: &[u8], flags: c_int, position: u32) -> R {
    if name != PINNED_XATTR || r == b"/" {
        return Err(libc::EPERM);
    }
    if position != 0 {
        return Err(libc::EINVAL);
    }
    let fs = cfs();
    fs.lookup(r)?;
    fs.sync_pins();
    fs.pin(r, flags & libc::XATTR_CREATE != 0, flags & libc::XATTR_REPLACE != 0)?;
    Ok(0)
}

unsafe fn own_getxattr(r: &[u8], name: &[u8], value: *mut c_char, size: usize) -> R {
    let fs = cfs();
    fs.lookup(r)?;
    fs.sync_pins();
    let v: Vec<u8> = if name == PINNED_XATTR {
        fs.pinned_value(r).ok_or(libc::ENOATTR)?.to_vec()
    } else if name == PINS_XATTR && r == b"/" {
        pins::list_value(&fs.pins.snapshot())
    } else {
        return Err(libc::ENOATTR);
    };
    unsafe { xattr_out(&v, value, size) }
}

fn own_removexattr(r: &[u8], name: &[u8]) -> R {
    let fs = cfs();
    fs.lookup(r)?;
    if name == PINS_XATTR && r == b"/" {
        return Err(libc::EPERM);
    }
    if name != PINNED_XATTR {
        return Err(libc::ENOATTR);
    }
    fs.sync_pins();
    fs.unpin(r)?;
    Ok(0)
}

/// extstore's own names that `r` shows in its xattr list.
fn own_xattr_names(r: &[u8]) -> Vec<u8> {
    let fs = cfs();
    fs.sync_pins();
    let mut v = Vec::new();
    if r == b"/" {
        v.extend_from_slice(PINS_XATTR);
        v.push(0);
    } else if fs.pinned_value(r).is_some() {
        v.extend_from_slice(PINNED_XATTR);
        v.push(0);
    }
    v
}

fn backing_xattr_name(name: &CStr) -> std::borrow::Cow<'_, CStr> {
    let b = name.to_bytes();
    if let Some(rest) = b.strip_prefix(b"com.apple.") {
        let mut v = b"org.apple.".to_vec();
        v.extend_from_slice(rest);
        std::borrow::Cow::Owned(CString::new(v).expect("xattr name has no NUL"))
    } else {
        std::borrow::Cow::Borrowed(name)
    }
}

unsafe extern "C" fn op_setxattr(
    path: *const c_char,
    name: *const c_char,
    value: *const c_char,
    size: usize,
    flags: c_int,
    position: u32,
) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        let raw = CStr::from_ptr(name).to_bytes();
        if pins::is_own_xattr(raw) {
            return own_setxattr(r, raw, flags, position);
        }
        let (p, local) = cfs().meta_target(r)?;
        let n = backing_xattr_name(CStr::from_ptr(name));
        let flags = (flags | darwin::XATTR_NOFOLLOW) & !darwin::XATTR_NOSECURITY;
        check(libc::setxattr(p.as_ptr(), n.as_ptr(), value as *const c_void, size, position, flags))?;
        if local {
            cfs().record_push(r);
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_getxattr(
    path: *const c_char,
    name: *const c_char,
    value: *mut c_char,
    size: usize,
    position: u32,
) -> c_int {
    wrap(|| unsafe {
        let raw = CStr::from_ptr(name).to_bytes();
        if pins::is_own_xattr(raw) {
            return own_getxattr(rel(path)?, raw, value, size);
        }
        let (found, _) = cfs().lookup(rel(path)?)?;
        let n = backing_xattr_name(CStr::from_ptr(name));
        let r = libc::getxattr(
            found.path().as_ptr(),
            n.as_ptr(),
            value as *mut c_void,
            size,
            position,
            darwin::XATTR_NOFOLLOW,
        );
        if r == -1 { Err(errno()) } else { Ok(r as c_int) }
    })
}

/// Translate a backing-file xattr name list into what the mount shows:
/// stored `org.apple.X` becomes `com.apple.X`, and the backing volume's own
/// `com.apple.*` attributes (provenance, quarantine set on the backing file
/// itself) are hidden. Names therefore round-trip through set/list/get.
/// Stray `org.extstore.*` attributes on a backing file are hidden too: the
/// mount answers those names itself.
fn present_xattr_list(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for name in raw.split(|&c| c == 0).filter(|n| !n.is_empty()) {
        if name.starts_with(b"com.apple.") || pins::is_own_xattr(name) {
            continue;
        }
        if let Some(rest) = name.strip_prefix(b"org.apple.") {
            out.extend_from_slice(b"com.apple.");
            out.extend_from_slice(rest);
        } else {
            out.extend_from_slice(name);
        }
        out.push(0);
    }
    out
}

unsafe extern "C" fn op_listxattr(path: *const c_char, list: *mut c_char, size: usize) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        let (found, _) = cfs().lookup(r)?;
        let own = own_xattr_names(r);
        let p = found.path();
        // The list can change between the size query and the read; retry.
        for _ in 0..4 {
            let need = libc::listxattr(p.as_ptr(), ptr::null_mut(), 0, darwin::XATTR_NOFOLLOW);
            if need == -1 {
                return Err(errno());
            }
            let mut raw = vec![0u8; need as usize];
            let got = libc::listxattr(p.as_ptr(), raw.as_mut_ptr() as *mut c_char, raw.len(), darwin::XATTR_NOFOLLOW);
            if got == -1 {
                if errno() == libc::ERANGE {
                    continue;
                }
                return Err(errno());
            }
            raw.truncate(got as usize);
            let mut shown = present_xattr_list(&raw);
            shown.extend_from_slice(&own);
            if size == 0 {
                return Ok(shown.len() as c_int);
            }
            if shown.len() > size {
                return Err(libc::ERANGE);
            }
            ptr::copy_nonoverlapping(shown.as_ptr(), list as *mut u8, shown.len());
            return Ok(shown.len() as c_int);
        }
        Err(libc::EAGAIN)
    })
}

unsafe extern "C" fn op_removexattr(path: *const c_char, name: *const c_char) -> c_int {
    wrap(|| unsafe {
        let r = rel(path)?;
        let raw = CStr::from_ptr(name).to_bytes();
        if pins::is_own_xattr(raw) {
            return own_removexattr(r, raw);
        }
        let (p, local) = cfs().meta_target(r)?;
        let n = backing_xattr_name(CStr::from_ptr(name));
        check(libc::removexattr(p.as_ptr(), n.as_ptr(), darwin::XATTR_NOFOLLOW))?;
        if local {
            cfs().record_push(r);
        }
        Ok(0)
    })
}

unsafe extern "C" fn op_setvolname(_name: *const c_char) -> c_int {
    0
}

// ---------------------------------------------------------------- table

pub fn operations() -> fuse_operations {
    fuse_operations {
        init: Some(op_init),
        destroy: Some(op_destroy),
        getattr: Some(op_getattr),
        setattr: Some(op_setattr),
        statfs: Some(op_statfs),
        readlink: Some(op_readlink),
        mknod: Some(op_mknod),
        mkdir: Some(op_mkdir),
        unlink: Some(op_unlink),
        rmdir: Some(op_rmdir),
        symlink: Some(op_symlink),
        rename: Some(op_rename),
        link: Some(op_link),
        opendir: Some(op_opendir),
        readdir: Some(op_readdir),
        releasedir: Some(op_releasedir),
        create: Some(op_create),
        open: Some(op_open),
        read: Some(op_read),
        write: Some(op_write),
        flush: Some(op_flush),
        release: Some(op_release),
        fsync: Some(op_fsync),
        setxattr: Some(op_setxattr),
        getxattr: Some(op_getxattr),
        listxattr: Some(op_listxattr),
        removexattr: Some(op_removexattr),
        setvolname: Some(op_setvolname),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::present_xattr_list;

    #[test]
    fn xattr_names_round_trip() {
        let raw = b"com.apple.provenance\0org.apple.provenance\0org.apple.metadata:kMDItemWhereFroms\0user.test\0org.extstore.pinned\0";
        assert_eq!(
            present_xattr_list(raw),
            b"com.apple.provenance\0com.apple.metadata:kMDItemWhereFroms\0user.test\0".to_vec()
        );
        assert!(present_xattr_list(b"").is_empty());
    }
}
