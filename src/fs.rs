// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Process-wide filesystem state and mapping from mount-relative paths
//! (as libfuse hands them to us, always starting with '/') to backing
//! paths. The union rules live in `union.rs`.

use std::collections::HashSet;
use std::ffi::CString;
use std::io;
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, OnceLock};

use crate::external::External;
use crate::journal::Journal;
use crate::lru::Cache;
use crate::pins::Pins;
use crate::usage::Usage;

pub struct ExtStore {
    local_root: PathBuf,
    local_root_bytes: Vec<u8>,
    /// The external tree, if one was configured. It may be absent at any time.
    pub external: Option<External>,
    /// Changes waiting to be written back to the drive (with `external`).
    pub journal: Option<Journal>,
    /// Size limit, eviction and promotion for the local tree.
    pub cache: Cache,
    /// Paths always kept in the local tree (`pins.rs`).
    pub pins: Pins,
    /// Running total of the local tree's size (`usage.rs`).
    pub usage: Usage,
    /// extstore's own state folder.
    pub(crate) state_dir: PathBuf,
    /// Counter for unique copy-up temp names.
    pub(crate) tmp_seq: AtomicU64,
    /// Mount-relative paths the kernel may have cached that were served
    /// from the drive. When the drive goes away they are invalidated, so
    /// the next access is a fresh lookup (ENOENT) rather than a
    /// revalidation of a cached vnode, which macFUSE reports as ENXIO.
    external_seen: Mutex<HashSet<Vec<u8>>>,
    /// Write-back starts no new copy before this (an eject is coming).
    pub(crate) writeback_hold: Mutex<Option<std::time::Instant>>,
    /// A write-back entry is being applied to the drive right now.
    pub(crate) writing_back: std::sync::atomic::AtomicBool,
    /// Someone is waiting for write-back to finish (a drain before `stop`
    /// or `remove`): it runs at normal priority, not in the background.
    pub(crate) writeback_urgent: std::sync::atomic::AtomicU32,
}

static FS: OnceLock<ExtStore> = OnceLock::new();

/// Install the global state. Must happen before `fuse_main` starts threads.
pub fn install(fs: ExtStore) {
    if FS.set(fs).is_err() {
        panic!("extstore state installed twice");
    }
}

/// The global state. Callbacks only run after `install`.
pub fn get() -> &'static ExtStore {
    FS.get().expect("extstore state not installed")
}

/// `root` + mount-relative `rel` as a C path.
pub fn join(root: &[u8], rel: &[u8]) -> Result<CString, c_int> {
    let mut v = Vec::with_capacity(root.len() + rel.len() + 1);
    v.extend_from_slice(root);
    if rel != b"/" && !rel.is_empty() {
        if !rel.starts_with(b"/") {
            v.push(b'/');
        }
        v.extend_from_slice(rel);
    }
    CString::new(v).map_err(|_| libc::EINVAL)
}

impl ExtStore {
    pub fn new(
        local_root: &Path,
        external_root: Option<&Path>,
        external_uuid: Option<[u8; 16]>,
        state_dir: &Path,
        cache: Cache,
        pins: Pins,
    ) -> io::Result<Self> {
        let local_root = local_root.canonicalize()?;
        let meta = std::fs::metadata(&local_root)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", local_root.display()),
            ));
        }
        let mut local_root_bytes = local_root.as_os_str().as_bytes().to_vec();
        while local_root_bytes.len() > 1 && local_root_bytes.ends_with(b"/") {
            local_root_bytes.pop();
        }
        let external = external_root
            .map(|r| External::new(r, meta.dev() as libc::dev_t, external_uuid, Some(state_dir.join("external-uuid"))));
        let journal = match external {
            Some(_) => Some(Journal::open(&state_dir.join("journal.log"))?),
            None => None,
        };
        Ok(ExtStore {
            local_root,
            local_root_bytes,
            external,
            journal,
            cache,
            pins,
            usage: Usage::open(state_dir),
            state_dir: state_dir.to_path_buf(),
            tmp_seq: AtomicU64::new(0),
            external_seen: Mutex::new(HashSet::new()),
            writeback_hold: Mutex::new(None),
            writing_back: std::sync::atomic::AtomicBool::new(false),
            writeback_urgent: std::sync::atomic::AtomicU32::new(0),
        })
    }

    /// A local file, as `st` was just before, lost a name. If that was its
    /// last link, it leaves the usage total.
    pub fn local_unlinked(&self, st: &libc::stat) {
        if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink <= 1 {
            self.usage.add(-self.cache.forget(st), -1);
        }
    }

    /// The local file at `p`, as `before` was, may have changed size by
    /// path (not through an open handle, whose release counts it).
    pub fn local_resized(&self, before: &libc::stat, p: &std::ffi::CStr) {
        if before.st_mode & libc::S_IFMT != libc::S_IFREG || self.cache.is_open(Cache::key(before)) {
            return;
        }
        if let Ok(Some(after)) = crate::union::lstat(p)
            && Cache::key(&after) == Cache::key(before)
        {
            self.usage.add((after.st_blocks - before.st_blocks) * 512, 0);
        }
    }

    /// Queue a copy of local `rel` to the drive.
    pub fn record_push(&self, rel: &[u8]) {
        if let Some(j) = &self.journal {
            j.push(rel);
        }
    }

    /// Mount-relative path of a local backing path, if it is inside the
    /// local tree.
    pub fn rel_of_local(&self, p: &[u8]) -> Option<Vec<u8>> {
        let rest = p.strip_prefix(self.local_root_bytes.as_slice())?;
        if rest.is_empty() {
            Some(b"/".to_vec())
        } else if rest.starts_with(b"/") {
            Some(rest.to_vec())
        } else {
            None
        }
    }

    /// Record that `rel` was handed to the kernel from the drive.
    pub fn note_external(&self, rel: &[u8]) {
        let mut seen = self.external_seen.lock().unwrap();
        if !seen.contains(rel) {
            seen.insert(rel.to_vec());
        }
    }

    /// Take the recorded drive-served paths, deepest first.
    pub fn take_external_seen(&self) -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = self.external_seen.lock().unwrap().drain().collect();
        v.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        v
    }

    pub fn local_root(&self) -> &Path {
        &self.local_root
    }

    /// Backing path on the internal drive.
    pub fn local_path(&self, rel: &[u8]) -> Result<CString, c_int> {
        join(&self.local_root_bytes, rel)
    }

    /// Backing path on the external drive, if it is present.
    pub fn external_path(&self, rel: &[u8]) -> Option<CString> {
        self.external.as_ref().and_then(|e| e.path(rel))
    }
}
