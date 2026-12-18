// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Helpers shared by mount, add and remove: paths, mount state, adoption.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::adopt::adopt;
use crate::journal::Journal;
use crate::{MountArgs, config};

/// Where a mount's pieces live.
pub struct Paths {
    pub mountpoint: PathBuf,
    pub name: String,
    pub local: PathBuf,
    pub state: PathBuf,
    pub default_local: bool,
}

pub fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| "HOME is not set".to_string())
}

/// Absolute form of `p` with its parent resolved, without following `p`
/// itself (it may be a symlink, a dead mount, or not exist yet).
pub fn absolute(p: &Path) -> io::Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => Ok(parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf()).join(name)),
        _ => Ok(abs),
    }
}

pub fn resolve(a: &MountArgs, home: &Path, mountpoint: PathBuf) -> Paths {
    let name = a.name.clone().unwrap_or_else(|| config::derive_name(&mountpoint, home));
    let base = config::support_root(home).join(&name);
    Paths {
        default_local: a.local.is_none(),
        local: a.local.clone().unwrap_or_else(|| base.join("data")),
        state: a.state.clone().unwrap_or_else(|| base.join("state")),
        mountpoint,
        name,
    }
}

/// statfs: (mounted-on, mounted-from) for the filesystem containing `p`.
fn statfs_names(p: &Path) -> Result<(PathBuf, String), i32> {
    let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
    }
    let on = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
    let from = unsafe { CStr::from_ptr(s.f_mntfromname.as_ptr()) };
    Ok((PathBuf::from(std::ffi::OsStr::from_bytes(on.to_bytes())), from.to_string_lossy().into_owned()))
}

/// What is at a mount point right now.
#[derive(Debug, PartialEq, Eq)]
pub enum MountState {
    NotMounted,
    /// A working filesystem is mounted there (from: its source name).
    Live(String),
    /// A dead FUSE mount left by a crashed daemon.
    Stale,
}

pub fn mount_state(mp: &Path) -> MountState {
    match statfs_names(mp) {
        Ok((on, from)) if on == mp => match std::fs::read_dir(mp) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENXIO) | Some(libc::ENOTCONN) | Some(libc::EIO)) => {
                MountState::Stale
            }
            _ => MountState::Live(from),
        },
        Ok(_) => MountState::NotMounted,
        Err(libc::ENXIO) | Err(libc::ENOTCONN) => MountState::Stale,
        Err(_) => MountState::NotMounted,
    }
}

/// Force-unmount a dead mount left by a crashed instance.
pub fn clear_stale(mp: &Path) -> io::Result<()> {
    let c = CString::new(mp.as_os_str().as_bytes()).map_err(io::Error::other)?;
    if unsafe { libc::unmount(c.as_ptr(), libc::MNT_FORCE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// File in the state directory recording which mount point the local tree
/// belongs to. Stray files in that mount point are adopted at mount time.
pub fn mountpoint_marker(state: &Path) -> PathBuf {
    state.join("mountpoint")
}

pub fn is_known_mountpoint(state: &Path, mp: &Path) -> bool {
    std::fs::read(mountpoint_marker(state)).map(|v| v.trim_ascii_end() == mp.as_os_str().as_bytes()).unwrap_or(false)
}

pub fn remember_mountpoint(state: &Path, mp: &Path) -> io::Result<()> {
    let mut v = mp.as_os_str().as_bytes().to_vec();
    v.push(b'\n');
    std::fs::write(mountpoint_marker(state), v)
}

/// `state/mount-info`: how the mount was last started, for `extstore pin`
/// and `pins` (which find a mount from a path, not from its agent).
pub fn mount_info_file(state: &Path) -> PathBuf {
    state.join("mount-info")
}

pub fn write_mount_info(p: &Paths, a: &MountArgs) -> io::Result<()> {
    let mut s = format!("name={}\nlocal={}\n", p.name, absolute(&p.local)?.display());
    if let Some(e) = &a.external {
        s += &format!("external={}\n", absolute(e)?.display());
    }
    s += &format!("min-free={}\n", a.min_free);
    if let Some(m) = a.max_local {
        s += &format!("max-local={m}\n");
    }
    std::fs::write(mount_info_file(&p.state), s)
}

fn dir_is_empty(p: &Path) -> bool {
    std::fs::read_dir(p).map(|mut d| d.next().is_none()).unwrap_or(true)
}

/// Move whatever is in `mp` into the local tree and queue it for the drive.
/// Both must be on the same volume. Returns how many entries were moved.
pub fn adopt_into_local(mp: &Path, local: &Path, journal: Option<&Journal>) -> io::Result<usize> {
    if dir_is_empty(mp) {
        return Ok(0);
    }
    let (a, b) = (std::fs::metadata(mp)?, std::fs::metadata(local)?);
    if a.dev() != b.dev() {
        return Err(io::Error::other(format!(
            "{} and {} are on different volumes; move the contents yourself",
            mp.display(),
            local.display()
        )));
    }
    let rels = adopt(mp, local)?;
    if let Some(j) = journal {
        for r in &rels {
            j.push(r);
        }
    }
    Ok(rels.len())
}
