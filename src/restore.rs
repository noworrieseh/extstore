// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Moving a mount's data back into its mount point (`extstore remove`).
//!
//! After the mount is stopped and its journal drained:
//!
//! 1. every top-level entry of the internal copy is `rename`d into the
//!    mount point (same volume: instant, hard links kept);
//! 2. every file on the drive with no local counterpart is copied in
//!    (`copyfile`, data and metadata) under a temp name, then renamed into
//!    place;
//! 3. extended attributes are put back the way the mount showed them:
//!    stored `org.apple.X` becomes `com.apple.X`, the backing volume's own
//!    `com.apple.*` (hidden by the mount) and `org.extstore.*` go.
//!
//! Every step skips what is already done, so running it again after an
//! interruption carries on where it stopped.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::darwin;
use crate::union::COPYUP_PREFIX;

/// Temp names used while copying a drive file into the mount point.
pub const RESTORE_PREFIX: &[u8] = b".extstore-restore.";

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Totals {
    pub moved: u64,
    pub copied: u64,
    pub copied_bytes: u64,
}

fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)
}

fn is_temp(name: &OsStr) -> bool {
    let b = name.as_bytes();
    b.starts_with(COPYUP_PREFIX) || b.starts_with(RESTORE_PREFIX)
}

fn exists_nofollow(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Sizes of the regular files on the drive that have no local counterpart:
/// what the restore will copy. (count, bytes)
pub fn drive_only(local: &Path, external: &Path) -> io::Result<(u64, u64)> {
    let (mut n, mut bytes) = (0, 0);
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(external.join(&rel))? {
            let e = e?;
            if is_temp(&e.file_name()) {
                continue;
            }
            let r = rel.join(e.file_name());
            let md = e.metadata()?;
            if md.is_dir() {
                stack.push(r);
            } else if !exists_nofollow(&local.join(&r)) {
                n += 1;
                bytes += md.len();
            }
        }
    }
    Ok((n, bytes))
}

/// Free bytes on the volume holding `p`, for an unprivileged user.
pub fn free_bytes(p: &Path) -> io::Result<u64> {
    let c = cpath(p)?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(s.f_bavail * s.f_bsize as u64)
}

/// Move `src` to `dst`, merging into an existing directory. Where both have
/// a file, `src` wins (the internal copy is authoritative).
fn merge_move(src: &Path, dst: &Path, t: &mut Totals) -> io::Result<()> {
    let s = std::fs::symlink_metadata(src)?;
    match std::fs::symlink_metadata(dst) {
        Ok(d) if d.is_dir() && s.is_dir() => {
            for e in std::fs::read_dir(src)? {
                let e = e?;
                if is_temp(&e.file_name()) {
                    std::fs::remove_file(e.path())?;
                    continue;
                }
                merge_move(&e.path(), &dst.join(e.file_name()), t)?;
            }
            std::fs::remove_dir(src)
        }
        Ok(d) if d.is_dir() => {
            std::fs::remove_dir_all(dst)?;
            std::fs::rename(src, dst).map(|_| t.moved += 1)
        }
        _ => std::fs::rename(src, dst).map(|_| t.moved += 1),
    }
}

/// Copy drive entries missing under `dst` into it.
fn copy_missing(src: &Path, dst: &Path, t: &mut Totals, fail_after: Option<u64>) -> io::Result<()> {
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        if is_temp(&name) {
            continue;
        }
        let (s, d) = (e.path(), dst.join(&name));
        let md = std::fs::symlink_metadata(&s)?;
        if md.is_dir() {
            let created = !exists_nofollow(&d);
            if created {
                std::fs::create_dir(&d)?;
            }
            copy_missing(&s, &d, t, fail_after)?;
            if created {
                // Mode, times, xattrs of the folder (best effort).
                let (cs, cd) = (cpath(&s)?, cpath(&d)?);
                unsafe {
                    libc::copyfile(
                        cs.as_ptr(),
                        cd.as_ptr(),
                        std::ptr::null_mut(),
                        darwin::COPYFILE_ALL & !libc::COPYFILE_DATA,
                    )
                };
            }
            continue;
        }
        if exists_nofollow(&d) {
            continue; // local copy, or copied by an earlier run
        }
        if fail_after.is_some_and(|n| t.copied >= n) {
            return Err(io::Error::other("stopped by EXTSTORE_TEST_RESTORE_FAIL_AFTER"));
        }
        // A short temp name: one built from the file's own name would not
        // fit for names near the 255-byte limit. Leftovers are found by the
        // prefix (`fix_tree`).
        let mut tmp_name = RESTORE_PREFIX.to_vec();
        tmp_name.extend_from_slice(format!("{}.{}", std::process::id(), t.copied).as_bytes());
        let tmp = dst.join(OsStr::from_bytes(&tmp_name));
        let (cs, ct) = (cpath(&s)?, cpath(&tmp)?);
        let r = unsafe {
            libc::copyfile(
                cs.as_ptr(),
                ct.as_ptr(),
                std::ptr::null_mut(),
                darwin::COPYFILE_ALL | libc::COPYFILE_NOFOLLOW,
            )
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            let _ = std::fs::remove_file(&tmp);
            return Err(io::Error::new(e.kind(), format!("copying {}: {e}", s.display())));
        }
        std::fs::rename(&tmp, &d)?;
        t.copied += 1;
        t.copied_bytes += md.len();
    }
    Ok(())
}

fn list_xattrs(c: &CString) -> Vec<Vec<u8>> {
    let n = unsafe { libc::listxattr(c.as_ptr(), std::ptr::null_mut(), 0, darwin::XATTR_NOFOLLOW) };
    if n <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; n as usize];
    let n = unsafe { libc::listxattr(c.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), darwin::XATTR_NOFOLLOW) };
    if n <= 0 {
        return Vec::new();
    }
    buf.truncate(n as usize);
    buf.split(|b| *b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec).collect()
}

fn get_xattr(c: &CString, name: &CString) -> Option<Vec<u8>> {
    let n = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, darwin::XATTR_NOFOLLOW) };
    if n < 0 {
        return None;
    }
    let mut v = vec![0u8; n as usize];
    let n =
        unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), v.as_mut_ptr().cast(), v.len(), 0, darwin::XATTR_NOFOLLOW) };
    if n < 0 {
        return None;
    }
    v.truncate(n as usize);
    Some(v)
}

/// Make `p`'s xattrs what the mount showed for it.
fn fix_xattrs(p: &Path) -> io::Result<()> {
    let c = cpath(p)?;
    let names = list_xattrs(&c);
    let has = |n: &[u8]| names.iter().any(|x| x == n);
    for n in &names {
        let cn = CString::new(n.clone()).map_err(io::Error::other)?;
        if let Some(rest) = n.strip_prefix(b"org.apple.") {
            let mut com = b"com.apple.".to_vec();
            com.extend_from_slice(rest);
            let ccom = CString::new(com).map_err(io::Error::other)?;
            if let Some(v) = get_xattr(&c, &cn) {
                unsafe {
                    libc::setxattr(c.as_ptr(), ccom.as_ptr(), v.as_ptr().cast(), v.len(), 0, darwin::XATTR_NOFOLLOW);
                }
            }
            unsafe { libc::removexattr(c.as_ptr(), cn.as_ptr(), darwin::XATTR_NOFOLLOW) };
        } else if n.starts_with(b"org.extstore.") {
            unsafe { libc::removexattr(c.as_ptr(), cn.as_ptr(), darwin::XATTR_NOFOLLOW) };
        } else if let Some(rest) = n.strip_prefix(b"com.apple.") {
            // The backing volume's own attribute: the mount hid it. (Some,
            // such as provenance, cannot be removed; that is harmless.)
            let mut org = b"org.apple.".to_vec();
            org.extend_from_slice(rest);
            if !has(&org) {
                unsafe { libc::removexattr(c.as_ptr(), cn.as_ptr(), darwin::XATTR_NOFOLLOW) };
            }
        }
    }
    Ok(())
}

fn fix_tree(root: &Path) -> io::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            if is_temp(&e.file_name()) {
                // Left by an interrupted earlier run.
                let _ = std::fs::remove_file(e.path());
                continue;
            }
            let p = e.path();
            fix_xattrs(&p)?;
            if std::fs::symlink_metadata(&p)?.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

/// Put the internal copy (`local`) and the drive-only files (`external`)
/// into `mountpoint`, which must not be mounted. Safe to run again.
pub fn restore(mountpoint: &Path, local: &Path, external: Option<&Path>) -> io::Result<Totals> {
    let mut t = Totals::default();
    if std::fs::metadata(mountpoint)?.dev() != std::fs::metadata(local)?.dev() {
        return Err(io::Error::other(format!(
            "{} and {} are on different volumes",
            mountpoint.display(),
            local.display()
        )));
    }
    for e in std::fs::read_dir(local)? {
        let e = e?;
        if is_temp(&e.file_name()) {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        merge_move(&e.path(), &mountpoint.join(e.file_name()), &mut t)?;
    }
    if let Some(ext) = external {
        let fail_after = std::env::var("EXTSTORE_TEST_RESTORE_FAIL_AFTER").ok().and_then(|s| s.parse().ok());
        copy_missing(ext, mountpoint, &mut t, fail_after)?;
    }
    fix_tree(mountpoint)?;
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn put(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn setx(p: &Path, n: &str, v: &str) {
        let (c, cn) = (cpath(p).unwrap(), CString::new(n).unwrap());
        assert_eq!(unsafe { libc::setxattr(c.as_ptr(), cn.as_ptr(), v.as_ptr().cast(), v.len(), 0, 0) }, 0);
    }

    fn xattrs(p: &Path) -> Vec<String> {
        let mut v: Vec<String> = list_xattrs(&cpath(p).unwrap())
            .into_iter()
            .map(|n| String::from_utf8(n).unwrap())
            .filter(|n| n != "com.apple.provenance")
            .collect();
        v.sort();
        v
    }

    /// The mount point already holds entries (written there while a remove
    /// was interrupted): folders merge, the internal copy wins clashes, and
    /// leftover copy-in temp files inside folders are dropped.
    #[test]
    fn merges_into_what_the_mount_point_already_holds() {
        let d = dir("restore-merge");
        let (mp, local) = (d.join("mp"), d.join("local"));
        put(&mp.join("dir/already.txt"), "already\n");
        put(&mp.join("dir/clash.txt"), "OLD\n");
        put(&mp.join("was-a-dir/inside.txt"), "gone\n");
        put(&local.join("dir/clash.txt"), "local\n");
        put(&local.join("dir/sub/new.txt"), "new\n");
        put(&local.join("dir/.extstore-copyup.1.2"), "temp\n");
        put(&local.join("was-a-dir"), "now a file\n");

        restore(&mp, &local, None).unwrap();
        let r = |p: &str| std::fs::read_to_string(mp.join(p)).unwrap();
        assert_eq!(r("dir/already.txt"), "already\n", "kept");
        assert_eq!(r("dir/clash.txt"), "local\n", "the internal copy wins");
        assert_eq!(r("dir/sub/new.txt"), "new\n", "merged in");
        assert!(!mp.join("dir/.extstore-copyup.1.2").exists(), "temp file dropped");
        assert_eq!(r("was-a-dir"), "now a file\n", "a file replaces a folder");
        assert_eq!(std::fs::read_dir(&local).unwrap().count(), 0, "internal copy emptied");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A drive-only file whose name is at the 255-byte limit is copied back
    /// like any other (its temp name must fit too).
    #[test]
    fn copies_back_names_at_the_length_limit() {
        let d = dir("restore-long");
        let (mp, local, ext) = (d.join("mp"), d.join("local"), d.join("ext"));
        std::fs::create_dir_all(&mp).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        let long = "n".repeat(251) + ".txt";
        put(&ext.join(&long), "long\n");
        put(&ext.join("sub").join(&long), "deeper\n");
        restore(&mp, &local, Some(&ext)).unwrap();
        assert_eq!(std::fs::read_to_string(mp.join(&long)).unwrap(), "long\n");
        assert_eq!(std::fs::read_to_string(mp.join("sub").join(&long)).unwrap(), "deeper\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Same volume for all three (the drive is just another folder here).
    #[test]
    fn merges_local_and_drive_only_and_resumes() {
        let d = dir("restore");
        let (mp, local, ext) = (d.join("mp"), d.join("local"), d.join("ext"));
        std::fs::create_dir_all(&mp).unwrap();
        put(&local.join("a.txt"), "local a\n");
        put(&local.join("dir/b.txt"), "local b\n");
        put(&local.join(".extstore-copyup.x"), "temp\n");
        put(&ext.join("a.txt"), "OLD drive a\n"); // local wins
        put(&ext.join("dir/c.txt"), "drive c\n");
        put(&ext.join("only/deep/d.txt"), "drive d\n");
        put(&ext.join("e.txt"), "drive e\n");
        setx(&local.join("a.txt"), "org.apple.metadata:kMDItemWhereFroms", "web");
        setx(&local.join("a.txt"), "user.keep", "1");
        setx(&ext.join("e.txt"), "org.apple.FinderInfo", "0123456789abcdef0123456789abcdef");

        assert_eq!(drive_only(&local, &ext).unwrap(), (3, 24));

        // Interrupted after one copied file, then run again.
        unsafe { std::env::set_var("EXTSTORE_TEST_RESTORE_FAIL_AFTER", "1") };
        assert!(restore(&mp, &local, Some(&ext)).is_err());
        unsafe { std::env::remove_var("EXTSTORE_TEST_RESTORE_FAIL_AFTER") };
        let t = restore(&mp, &local, Some(&ext)).unwrap();
        assert_eq!(t.copied, 2, "only what the first run had not copied");

        let r = |p: &str| std::fs::read_to_string(mp.join(p)).unwrap();
        assert_eq!(r("a.txt"), "local a\n");
        assert_eq!(r("dir/b.txt"), "local b\n");
        assert_eq!(r("dir/c.txt"), "drive c\n");
        assert_eq!(r("only/deep/d.txt"), "drive d\n");
        assert_eq!(r("e.txt"), "drive e\n");
        assert!(!mp.join(".extstore-copyup.x").exists());
        assert_eq!(std::fs::read_dir(&local).unwrap().count(), 0, "internal copy emptied");
        assert_eq!(xattrs(&mp.join("a.txt")), ["com.apple.metadata:kMDItemWhereFroms", "user.keep"]);
        assert_eq!(xattrs(&mp.join("e.txt")), ["com.apple.FinderInfo"]);
        let leftovers: Vec<_> = std::fs::read_dir(&mp)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().as_bytes().starts_with(RESTORE_PREFIX))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
