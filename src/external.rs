// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! External drive presence.
//!
//! The drive is accepted only if
//! * the external root exists and is a directory,
//! * it is on a different device from the local backing tree (so an empty
//!   folder left at the mount path on the internal disk is ignored), and
//! * its volume UUID matches the pinned one (`--external-uuid`), or the one
//!   remembered in `<state>/external-uuid`. With neither, the first volume
//!   seen is trusted and remembered there. To switch to a new drive, delete
//!   that file (or pass `--external-uuid`).
//!
//! A background thread re-probes once a second and flips an atomic flag
//! that every lookup checks. DiskArbitration callbacks can replace the
//! polling later (and allow delaying an eject while write-back is copying).

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::darwin;
use crate::fs::join;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Present([u8; 16]),
    Absent,
    /// Root is on the same device as the local tree.
    SameDevice,
    /// A volume is mounted there, but not ours.
    Mismatch {
        found: [u8; 16],
        expected: [u8; 16],
    },
    /// Mounted, but its UUID could not be read.
    NoUuid,
}

pub struct External {
    root: PathBuf,
    root_bytes: Vec<u8>,
    local_dev: libc::dev_t,
    /// Where a learned UUID is remembered (None when pinned on the command line).
    uuid_file: Option<PathBuf>,
    expected: Mutex<Option<[u8; 16]>>,
    last: Mutex<Option<Probe>>,
    present: AtomicBool,
    /// Called (from the monitor thread) when the drive stops being usable.
    on_lost: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Between probes of the monitor thread (slower when the supervisor
    /// reports volume changes; see `set_poll_interval`).
    poll_ms: std::sync::atomic::AtomicU64,
}

impl External {
    /// `pinned` comes from `--external-uuid`; otherwise the UUID is read
    /// from (and, once learned, written to) `uuid_file`.
    pub fn new(root: &Path, local_dev: libc::dev_t, pinned: Option<[u8; 16]>, uuid_file: Option<PathBuf>) -> Self {
        let mut root_bytes = root.as_os_str().as_bytes().to_vec();
        while root_bytes.len() > 1 && root_bytes.ends_with(b"/") {
            root_bytes.pop();
        }
        let (expected, uuid_file) = match pinned {
            Some(u) => (Some(u), None),
            None => {
                let remembered = uuid_file.as_deref().and_then(|f| {
                    let s = std::fs::read_to_string(f).ok()?;
                    match parse_uuid(s.trim()) {
                        Ok(u) => Some(u),
                        Err(e) => {
                            log::warn!("{}: {e}; ignoring it", f.display());
                            None
                        }
                    }
                });
                (remembered, uuid_file)
            }
        };
        External {
            root: root.to_path_buf(),
            root_bytes,
            local_dev,
            uuid_file,
            expected: Mutex::new(expected),
            last: Mutex::new(None),
            present: AtomicBool::new(false),
            on_lost: OnceLock::new(),
            poll_ms: std::sync::atomic::AtomicU64::new(1000),
        }
    }

    /// Register what to do when the drive goes away (once).
    pub fn set_on_lost(&self, f: Box<dyn Fn() + Send + Sync>) {
        let _ = self.on_lost.set(f);
    }

    fn remember(&self, u: &[u8; 16]) {
        let Some(f) = &self.uuid_file else { return };
        let res = f
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(f, format!("{}\n", fmt_uuid(u))));
        match res {
            Ok(()) => log::info!("remembered drive volume {} in {}", fmt_uuid(u), f.display()),
            Err(e) => log::warn!("cannot write {}: {e}", f.display()),
        }
    }

    pub fn is_present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }

    /// The drive's volume UUID, if pinned or learned.
    pub fn expected_uuid(&self) -> Option<[u8; 16]> {
        *self.expected.lock().unwrap()
    }

    /// Backing path on the external drive, if it is currently present.
    pub fn path(&self, rel: &[u8]) -> Option<CString> {
        if self.is_present() { join(&self.root_bytes, rel).ok() } else { None }
    }

    fn probe(&self) -> Probe {
        let Ok(root) = CString::new(self.root_bytes.clone()) else {
            return Probe::Absent;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(root.as_ptr(), &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Probe::Absent;
        }
        if st.st_dev == self.local_dev {
            return Probe::SameDevice;
        }
        let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(root.as_ptr(), &mut sfs) } != 0 {
            return Probe::Absent;
        }
        let mnt = unsafe { CStr::from_ptr(sfs.f_mntonname.as_ptr()) };
        let Some(found) = darwin::volume_uuid(mnt) else {
            return Probe::NoUuid;
        };
        let mut expected = self.expected.lock().unwrap();
        match *expected {
            Some(e) if e != found => Probe::Mismatch { found, expected: e },
            Some(_) => Probe::Present(found),
            None => {
                *expected = Some(found);
                self.remember(&found);
                Probe::Present(found)
            }
        }
    }

    /// Probe now, update the presence flag and log any change.
    pub fn refresh(&self) -> bool {
        let p = self.probe();
        let present = matches!(p, Probe::Present(_));
        let was = self.present.swap(present, Ordering::AcqRel);
        if was
            && !present
            && let Some(f) = self.on_lost.get()
        {
            f();
        }
        if was != present {
            crate::supervised::drive_changed(present);
        }

        let mut last = self.last.lock().unwrap();
        if last.as_ref() != Some(&p) {
            let root = self.root.display();
            match &p {
                Probe::Present(u) => {
                    log::info!("external drive connected: {root} (volume {})", fmt_uuid(u))
                }
                Probe::Absent => log::info!("external drive not available: {root}"),
                Probe::SameDevice => {
                    log::warn!("ignoring {root}: it is on the internal drive, not an external volume")
                }
                Probe::Mismatch { found, expected } => {
                    let hint = match &self.uuid_file {
                        Some(f) => format!(" (delete {} if the drive was replaced)", f.display()),
                        None => String::new(),
                    };
                    log::warn!(
                        "ignoring {root}: volume {} is not the expected {}{hint}",
                        fmt_uuid(found),
                        fmt_uuid(expected)
                    )
                }
                Probe::NoUuid => log::warn!("ignoring {root}: cannot read its volume UUID"),
            }
            *last = Some(p);
        }
        present
    }

    /// Re-probe every `interval` on a background thread. Call after
    /// fuse_main has daemonised (i.e. from `init`), since fork() does not
    /// carry threads over.
    pub fn start_monitor(&'static self, interval: Duration) {
        self.set_poll_interval(interval);
        std::thread::Builder::new()
            .name("extstore-external".into())
            .spawn(move || {
                loop {
                    self.refresh();
                    // In short steps, so a shorter interval applies at once.
                    let mut slept = Duration::ZERO;
                    while slept < Duration::from_millis(self.poll_ms.load(Ordering::Relaxed)) {
                        std::thread::sleep(Duration::from_millis(250));
                        slept += Duration::from_millis(250);
                    }
                }
            })
            .expect("spawning external drive monitor");
    }

    /// How often the monitor thread probes the drive.
    pub fn set_poll_interval(&self, interval: Duration) {
        self.poll_ms.store(interval.as_millis().max(250) as u64, Ordering::Relaxed);
    }
}

pub fn fmt_uuid(u: &[u8; 16]) -> String {
    let h: Vec<String> = u.iter().map(|b| format!("{b:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        h[0..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..16].concat()
    )
}

pub fn parse_uuid(s: &str) -> Result<[u8; 16], String> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid volume UUID '{s}'"));
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_round_trip() {
        let s = "6F1C2A4B-0D3E-4F5A-8B9C-0123456789AB";
        assert_eq!(fmt_uuid(&parse_uuid(s).unwrap()), s);
        assert!(parse_uuid("nope").is_err());
    }
}
