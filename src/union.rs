// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Union of the local (internal drive) and external trees.
//!
//! * Lookups: local first, then external if the drive is present. An entry
//!   that exists in both is served from local ("local wins").
//! * Changing a file's contents works on a local copy. If the file only
//!   exists externally it is first copied up (`copy_up`), recreating its
//!   parent directories locally.
//! * Metadata-only changes (mode, owner, times, flags, xattrs) to an entry
//!   that only exists externally are applied to it in place (`meta_target`).
//! * Namespace changes (unlink, rmdir, rename) are applied to both trees
//!   while the drive is present: external first, then local.
//! * When the drive is absent, entries that only exist externally are
//!   simply not there (ENOENT), which cache users treat as a miss.
//!
//! Not yet handled (milestone 3, journal): new or changed local data is not
//! copied out to the drive, and deletions made while the drive is absent
//! are not remembered, so the external copy shows up again on reconnect.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, FileTypeExt};
use std::sync::atomic::Ordering;

use crate::darwin;
use crate::fs::ExtStore;

/// Prefix of temporary files created while copying up; hidden from listings.
pub const COPYUP_PREFIX: &[u8] = b".extstore-copyup.";

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// lstat that maps "not there" to `None`.
pub fn lstat(p: &CStr) -> Result<Option<libc::stat>, c_int> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(p.as_ptr(), &mut st) } == 0 {
        Ok(Some(st))
    } else {
        match errno() {
            libc::ENOENT | libc::ENOTDIR => Ok(None),
            e => Err(e),
        }
    }
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// Mount-relative parent of `rel` ("/a/b" -> "/a", "/a" -> "/").
pub fn parent(rel: &[u8]) -> &[u8] {
    match rel.iter().rposition(|&c| c == b'/') {
        Some(0) | None => b"/",
        Some(i) => &rel[..i],
    }
}

/// Ancestors of `rel` below the root, outermost first ("/a/b/c" -> "/a", "/a/b").
fn ancestors(rel: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    for (i, &c) in rel.iter().enumerate().skip(1) {
        if c == b'/' {
            out.push(&rel[..i]);
        }
    }
    out
}

#[derive(Debug)]
pub enum Found {
    Local(CString),
    External(CString),
}

impl Found {
    pub fn path(&self) -> &CString {
        match self {
            Found::Local(p) | Found::External(p) => p,
        }
    }
    pub fn is_local(&self) -> bool {
        matches!(self, Found::Local(_))
    }
}

/// One entry of a merged directory listing.
pub struct MergedEntry {
    pub name: CString,
    /// DT_* value.
    pub dtype: u8,
    pub ino: u64,
    pub local: bool,
}

impl ExtStore {
    pub fn local_stat(&self, rel: &[u8]) -> Result<Option<(CString, libc::stat)>, c_int> {
        let p = self.local_path(rel)?;
        Ok(lstat(&p)?.map(|st| (p, st)))
    }

    /// External entry, if the drive is present and the entry exists. Errors
    /// from a drive that is going away are treated as "not there".
    pub fn external_stat(&self, rel: &[u8]) -> Option<(CString, libc::stat)> {
        if self.drive_hides(rel) {
            return None;
        }
        let p = self.external_path(rel)?;
        match lstat(&p) {
            Ok(Some(st)) => Some((p, st)),
            Ok(None) => None,
            Err(e) => {
                log::debug!("external lstat {:?}: errno {e}", p);
                None
            }
        }
    }

    /// Where `rel` resolves for reading.
    pub fn lookup(&self, rel: &[u8]) -> Result<(Found, libc::stat), c_int> {
        if let Some((p, st)) = self.local_stat(rel)? {
            return Ok((Found::Local(p), st));
        }
        if let Some((p, st)) = self.external_stat(rel) {
            self.note_external(rel);
            return Ok((Found::External(p), st));
        }
        Err(libc::ENOENT)
    }

    /// True if the drive's copy of `rel` is covered by a pending delete or
    /// rename in the journal and must not be shown.
    pub fn drive_hides(&self, rel: &[u8]) -> bool {
        self.journal.as_ref().is_some_and(|j| j.is_hidden(rel))
    }

    /// Path to apply a metadata-only change (mode, owner, times, flags,
    /// xattrs) to: the local copy if there is one, otherwise the external
    /// entry in place. Copying a large file up just to change its metadata
    /// would be wasteful (macOS alone adds com.apple.provenance to files a
    /// tracked process renames). Returns whether the target is local.
    pub fn meta_target(&self, rel: &[u8]) -> Result<(CString, bool), c_int> {
        let (found, _) = self.lookup(rel)?;
        let local = found.is_local();
        Ok((found.path().clone(), local))
    }

    /// Make sure every ancestor directory of `rel` exists locally, copying
    /// modes from the external tree where the directory only exists there.
    pub fn ensure_local_parent(&self, rel: &[u8]) -> Result<(), c_int> {
        for dir in ancestors(rel) {
            match self.local_stat(dir)? {
                Some((_, st)) if is_dir(&st) => continue,
                Some(_) => return Err(libc::ENOTDIR),
                None => {}
            }
            let (_, est) = self.external_stat(dir).ok_or(libc::ENOENT)?;
            if !is_dir(&est) {
                return Err(libc::ENOTDIR);
            }
            let lp = self.local_path(dir)?;
            if unsafe { libc::mkdir(lp.as_ptr(), est.st_mode & 0o7777) } != 0 && errno() != libc::EEXIST {
                return Err(errno());
            }
        }
        Ok(())
    }

    /// Make sure every ancestor directory of `rel` exists on the external
    /// drive (used by rename when the source lives there).
    pub fn ensure_external_parent(&self, rel: &[u8]) -> Result<(), c_int> {
        for dir in ancestors(rel) {
            let ep = self.external_path(dir).ok_or(libc::ENXIO)?;
            match lstat(&ep)? {
                Some(st) if is_dir(&st) => continue,
                Some(_) => return Err(libc::ENOTDIR),
                None => {}
            }
            let mode = self.local_stat(dir)?.map(|(_, st)| st.st_mode & 0o7777).unwrap_or(0o755);
            if unsafe { libc::mkdir(ep.as_ptr(), mode) } != 0 && errno() != libc::EEXIST {
                return Err(errno());
            }
        }
        Ok(())
    }

    /// Return the local path of `rel`, copying the entry up from the
    /// external drive first if it only exists there. With `truncate`, a
    /// regular file is created empty instead of copied.
    pub fn copy_up(&self, rel: &[u8], truncate: bool) -> Result<CString, c_int> {
        let lp = self.local_path(rel)?;
        if lstat(&lp)?.is_some() {
            return Ok(lp);
        }
        let (ep, est) = self.external_stat(rel).ok_or(libc::ENOENT)?;
        self.ensure_local_parent(rel)?;
        let mode = est.st_mode & 0o7777;

        match est.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                if unsafe { libc::mkdir(lp.as_ptr(), mode) } != 0 && errno() != libc::EEXIST {
                    return Err(errno());
                }
            }
            libc::S_IFLNK => {
                let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
                let n = unsafe { libc::readlink(ep.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len() - 1) };
                if n < 0 {
                    return Err(errno());
                }
                buf.truncate(n as usize);
                let target = CString::new(buf).map_err(|_| libc::EINVAL)?;
                if unsafe { libc::symlink(target.as_ptr(), lp.as_ptr()) } != 0 && errno() != libc::EEXIST {
                    return Err(errno());
                }
            }
            libc::S_IFREG => {
                // Copy next to the destination, then move it into place
                // without clobbering a file another thread created meanwhile.
                let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
                let mut tmp_rel = parent(rel).to_vec();
                if tmp_rel != b"/" {
                    tmp_rel.push(b'/');
                }
                tmp_rel.extend_from_slice(COPYUP_PREFIX);
                tmp_rel.extend_from_slice(format!("{}.{seq}", std::process::id()).as_bytes());
                let tmp = self.local_path(&tmp_rel)?;

                let rc = if truncate {
                    let fd = unsafe {
                        libc::open(tmp.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY, mode as libc::c_uint)
                    };
                    if fd >= 0 {
                        unsafe { libc::close(fd) };
                        0
                    } else {
                        -1
                    }
                } else {
                    unsafe {
                        libc::copyfile(
                            ep.as_ptr(),
                            tmp.as_ptr(),
                            std::ptr::null_mut(),
                            darwin::COPYFILE_ALL | libc::COPYFILE_NOFOLLOW | libc::COPYFILE_EXCL,
                        )
                    }
                };
                if rc != 0 {
                    let e = errno();
                    unsafe { libc::unlink(tmp.as_ptr()) };
                    return Err(e);
                }
                if unsafe { darwin::renamex_np(tmp.as_ptr(), lp.as_ptr(), darwin::RENAME_EXCL) } != 0 {
                    let e = errno();
                    unsafe { libc::unlink(tmp.as_ptr()) };
                    if e != libc::EEXIST {
                        return Err(e);
                    }
                } else if let Ok(Some(st)) = lstat(&lp) {
                    self.usage.added(&st);
                }
                log::debug!("copied up {}", String::from_utf8_lossy(rel));
            }
            _ => return Err(libc::ENOTSUP),
        }
        Ok(lp)
    }

    /// Merged listing of directory `rel` ("." and ".." first, local wins on
    /// name clashes, copy-up temp files hidden).
    pub fn list_merged(&self, rel: &[u8]) -> Result<Vec<MergedEntry>, c_int> {
        let mut out = vec![
            MergedEntry { name: c".".into(), dtype: libc::DT_DIR, ino: 0, local: true },
            MergedEntry { name: c"..".into(), dtype: libc::DT_DIR, ino: 0, local: true },
        ];
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut found_dir = false;

        let mut add_from = |dir: &CStr, local: bool, out: &mut Vec<MergedEntry>| -> Result<(), c_int> {
            let path = std::path::Path::new(std::ffi::OsStr::from_bytes(dir.to_bytes()));
            let rd = match std::fs::read_dir(path) {
                Ok(rd) => rd,
                Err(e) => {
                    let code = e.raw_os_error().unwrap_or(libc::EIO);
                    return if matches!(code, libc::ENOENT | libc::ENOTDIR) || !local { Ok(()) } else { Err(code) };
                }
            };
            found_dir = true;
            for ent in rd.flatten() {
                let name = ent.file_name();
                let nb = name.as_bytes();
                if nb.starts_with(COPYUP_PREFIX) || !seen.insert(nb.to_vec()) {
                    continue;
                }
                let dtype = match ent.file_type() {
                    Ok(t) if t.is_dir() => libc::DT_DIR,
                    Ok(t) if t.is_file() => libc::DT_REG,
                    Ok(t) if t.is_symlink() => libc::DT_LNK,
                    Ok(t) if t.is_fifo() => libc::DT_FIFO,
                    Ok(t) if t.is_char_device() => libc::DT_CHR,
                    Ok(t) if t.is_block_device() => libc::DT_BLK,
                    Ok(t) if t.is_socket() => libc::DT_SOCK,
                    _ => libc::DT_UNKNOWN,
                };
                out.push(MergedEntry {
                    name: CString::new(nb).map_err(|_| libc::EINVAL)?,
                    dtype,
                    ino: ent.ino(),
                    local,
                });
            }
            Ok(())
        };

        let lp = self.local_path(rel)?;
        add_from(&lp, true, &mut out)?;
        if !self.drive_hides(rel)
            && let Some(ep) = self.external_path(rel)
        {
            add_from(&ep, false, &mut out)?;
        }
        if !found_dir {
            return Err(libc::ENOENT);
        }
        // Drive entries with a pending delete or rename stay hidden.
        if self.journal.as_ref().is_some_and(|j| j.len() > 0) {
            out.retain(|e| {
                e.local || {
                    let mut child = rel.to_vec();
                    if child != b"/" {
                        child.push(b'/');
                    }
                    child.extend_from_slice(e.name.to_bytes());
                    !self.drive_hides(&child)
                }
            });
        }
        // readdirplus primes the kernel's cache with these entries.
        for e in out.iter().filter(|e| !e.local) {
            let mut child = rel.to_vec();
            if child != b"/" {
                child.push(b'/');
            }
            child.extend_from_slice(e.name.to_bytes());
            self.note_external(&child);
        }
        Ok(out)
    }

    /// True if the merged directory `rel` has entries besides "." and "..".
    pub fn dir_has_entries(&self, rel: &[u8]) -> Result<bool, c_int> {
        Ok(self.list_merged(rel)?.len() > 2)
    }
}

#[cfg(test)]
mod tests {
    use super::{ancestors, parent};

    #[test]
    fn path_helpers() {
        assert_eq!(parent(b"/a/b"), b"/a");
        assert_eq!(parent(b"/a"), b"/");
        assert_eq!(ancestors(b"/a/b/c"), vec![&b"/a"[..], &b"/a/b"[..]]);
        assert!(ancestors(b"/a").is_empty());
    }
}
