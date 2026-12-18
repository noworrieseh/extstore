// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The local copy's size, kept as a running total so nothing has to walk
//! the tree to report it (`extstore status` did, which took about a minute
//! for 730,000 files).
//!
//! **What is counted:** regular files in the local tree, by allocated
//! blocks (as eviction measures them), each inode once however many hard
//! links it has. Copy-in temp files, folders and symlinks are not counted.
//!
//! **Who counts:** only the mount process, at each place the local tree
//! changes (see `ops.rs`, `union::copy_up`, `lru.rs`): a new file, a file
//! copied in, the release of a written file (its blocks now minus its
//! blocks at first open), a truncate by path, the last link of a file
//! going away, and eviction.
//!
//! **Saved** in `state/usage` every few seconds when it has changed, and
//! marked clean on unmount. A mount that starts with a clean file loads it
//! and marks it unclean at once, so a crash leaves it unclean.
//!
//! **Recounted** by a background walk when the file is missing or unclean,
//! after files were adopted from the bare mount point, and once a day to
//! correct drift; a difference is logged. Until the first count finishes
//! the total is unknown. Changes made while a walk runs may be missed
//! until the next one.

use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::union::COPYUP_PREFIX;

/// File name in the state folder.
pub const FILE: &str = "usage";
const SAVE_EVERY: Duration = Duration::from_secs(5);
const RECOUNT_EVERY: Duration = Duration::from_secs(24 * 3600);

/// The contents of `state/usage`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Saved {
    pub bytes: u64,
    pub files: u64,
    /// Written at a clean unmount: the numbers are exact.
    pub clean: bool,
}

impl Saved {
    pub fn parse(text: &str) -> Option<Saved> {
        let (mut bytes, mut files, mut clean) = (None, None, false);
        for line in text.lines() {
            match line.split_once('=') {
                Some(("bytes", v)) => bytes = v.trim().parse().ok(),
                Some(("files", v)) => files = v.trim().parse().ok(),
                Some(("clean", v)) => clean = v.trim() == "1",
                _ => {}
            }
        }
        Some(Saved { bytes: bytes?, files: files?, clean })
    }

    pub fn render(&self) -> String {
        format!("bytes={}\nfiles={}\nclean={}\n", self.bytes, self.files, u8::from(self.clean))
    }
}

/// The saved numbers of the mount whose state folder is `state`, if any.
pub fn read(state: &Path) -> Option<Saved> {
    Saved::parse(&std::fs::read_to_string(state.join(FILE)).ok()?)
}

fn env_ms(var: &str, default: Duration) -> Duration {
    std::env::var(var).ok().and_then(|s| s.parse().ok()).map_or(default, Duration::from_millis)
}

/// Allocated bytes and number of the regular files under `root`, each inode
/// once, skipping copy-in temp files.
pub fn count(root: &Path) -> (u64, u64) {
    let (mut bytes, mut files) = (0u64, 0u64);
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.file_name().as_bytes().starts_with(COPYUP_PREFIX) {
                continue;
            }
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                if md.nlink() > 1 && !linked.insert((md.dev(), md.ino())) {
                    continue;
                }
                bytes += md.blocks() * 512;
                files += 1;
            }
        }
    }
    (bytes, files)
}

pub struct Usage {
    path: PathBuf,
    bytes: AtomicI64,
    files: AtomicI64,
    /// The total is known (loaded or counted).
    known: AtomicBool,
    /// Ask the background thread for a recount.
    recount: AtomicBool,
    /// A recount is walking the tree right now.
    counting: AtomicBool,
    /// Bumped on every change, so the saver can tell when to write.
    generation: AtomicU64,
    /// One writer of the file at a time.
    file: Mutex<()>,
}

impl Usage {
    /// Load the saved total from the state folder `state`. A clean one is
    /// used and marked unclean; anything else is recounted by `run`.
    pub fn open(state: &Path) -> Usage {
        let u = Usage {
            path: state.join(FILE),
            bytes: AtomicI64::new(0),
            files: AtomicI64::new(0),
            known: AtomicBool::new(false),
            recount: AtomicBool::new(true),
            counting: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            file: Mutex::new(()),
        };
        match read(state) {
            Some(s) if s.clean => {
                u.bytes.store(s.bytes as i64, Ordering::Relaxed);
                u.files.store(s.files as i64, Ordering::Relaxed);
                u.known.store(true, Ordering::Relaxed);
                u.recount.store(false, Ordering::Relaxed);
                u.save(false);
            }
            Some(_) => log::info!("local usage was not saved cleanly last time: recounting"),
            None => log::info!("no saved local usage: counting"),
        }
        u
    }

    /// Change the total by `bytes` and `files` (either may be negative).
    pub fn add(&self, bytes: i64, files: i64) {
        if bytes == 0 && files == 0 {
            return;
        }
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.files.fetch_add(files, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// A regular file appeared in the local tree.
    pub fn added(&self, st: &libc::stat) {
        if st.st_mode & libc::S_IFMT == libc::S_IFREG {
            self.add(st.st_blocks * 512, 1);
        }
    }

    /// Bytes and files, if known.
    pub fn get(&self) -> Option<(u64, u64)> {
        self.known.load(Ordering::Relaxed).then(|| {
            (self.bytes.load(Ordering::Relaxed).max(0) as u64, self.files.load(Ordering::Relaxed).max(0) as u64)
        })
    }

    /// The total cannot be trusted (files were moved in behind our back):
    /// recount it.
    pub fn invalidate(&self) {
        self.recount.store(true, Ordering::Relaxed);
    }

    /// Write the total to the state folder, if it is known. It is only
    /// marked clean when no recount is due or running: a total waiting to
    /// be corrected must not be trusted at the next start.
    pub fn save(&self, clean: bool) {
        let Some((bytes, files)) = self.get() else { return };
        let clean = clean && !self.recount.load(Ordering::Relaxed) && !self.counting.load(Ordering::Relaxed);
        let _g = self.file.lock().unwrap();
        let tmp = self.path.with_extension("tmp");
        let text = Saved { bytes, files, clean }.render();
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &self.path)) {
            log::warn!("saving {}: {e}", self.path.display());
        }
    }

    /// Walk `root` and replace the total with what it finds.
    pub fn recount_now(&self, root: &Path) {
        let t0 = Instant::now();
        let before = self.get();
        self.counting.store(true, Ordering::Relaxed);
        let (bytes, files) = count(root);
        self.bytes.store(bytes as i64, Ordering::Relaxed);
        self.files.store(files as i64, Ordering::Relaxed);
        self.known.store(true, Ordering::Relaxed);
        self.counting.store(false, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Relaxed);
        let secs = t0.elapsed().as_secs_f64();
        match before {
            Some((b, f)) if (b, f) != (bytes, files) => log::warn!(
                "local usage recounted in {secs:.1}s: {files} files, {} MB (the running total said {f} files, {} MB)",
                bytes >> 20,
                b >> 20
            ),
            _ => log::info!("local usage counted in {secs:.1}s: {files} files, {} MB", bytes >> 20),
        }
    }

    /// Background thread: counts when needed, saves when changed, and
    /// recounts once a day. Never returns.
    pub fn run(&self, root: &Path) {
        let save_every = env_ms("EXTSTORE_USAGE_SAVE_MS", SAVE_EVERY);
        let recount_every = env_ms("EXTSTORE_USAGE_RECOUNT_MS", RECOUNT_EVERY);
        let mut saved = u64::MAX;
        let mut counted = Instant::now();
        loop {
            if self.recount.swap(false, Ordering::Relaxed) || counted.elapsed() >= recount_every {
                self.recount_now(root);
                counted = Instant::now();
            }
            let g = self.generation.load(Ordering::Relaxed);
            if g != saved {
                self.save(false);
                saved = g;
            }
            std::thread::sleep(save_every);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("testdata/unit/usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn file_format_round_trips() {
        let s = Saved { bytes: 5 << 30, files: 732_057, clean: true };
        assert_eq!(Saved::parse(&s.render()), Some(s));
        assert_eq!(Saved::parse("bytes=1\nfiles=2\n"), Some(Saved { bytes: 1, files: 2, clean: false }));
        assert_eq!(Saved::parse("bytes=1\n"), None, "files missing");
        assert_eq!(Saved::parse("bytes=x\nfiles=2\n"), None);
        assert_eq!(Saved::parse(""), None);
    }

    #[test]
    fn counts_each_inode_once_and_skips_temp_files() {
        let d = tmpdir("count");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/one"), vec![1u8; 10_000]).unwrap();
        std::fs::write(d.join("a/b/two"), b"x").unwrap();
        std::fs::hard_link(d.join("a/one"), d.join("a/b/one-again")).unwrap();
        std::os::unix::fs::symlink("one", d.join("a/link")).unwrap();
        let mut tmp = COPYUP_PREFIX.to_vec();
        tmp.extend_from_slice(b"1.2");
        std::fs::write(d.join(std::ffi::OsStr::from_bytes(&tmp)), vec![0u8; 50_000]).unwrap();

        let alloc = |p: &str| std::fs::metadata(d.join(p)).unwrap().blocks() * 512;
        assert_eq!(count(&d), (alloc("a/one") + alloc("a/b/two"), 2));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn open_uses_only_a_clean_file_and_marks_it_unclean() {
        let d = tmpdir("open");
        let u = Usage::open(&d);
        assert_eq!(u.get(), None, "nothing saved: unknown until counted");
        assert!(u.recount.load(Ordering::Relaxed));

        std::fs::write(d.join(FILE), Saved { bytes: 4096, files: 3, clean: false }.render()).unwrap();
        let u = Usage::open(&d);
        assert_eq!(u.get(), None, "unclean: recounted");

        std::fs::write(d.join(FILE), Saved { bytes: 4096, files: 3, clean: true }.render()).unwrap();
        let u = Usage::open(&d);
        assert_eq!(u.get(), Some((4096, 3)));
        assert!(!u.recount.load(Ordering::Relaxed));
        assert_eq!(read(&d), Some(Saved { bytes: 4096, files: 3, clean: false }), "marked unclean while mounted");

        u.add(-8192, -1);
        assert_eq!(u.get(), Some((0, 2)), "never below zero");
        u.add(8192 + 512, 1);
        u.save(true);
        assert_eq!(read(&d), Some(Saved { bytes: 4608, files: 3, clean: true }));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recount_replaces_the_total() {
        let d = tmpdir("recount");
        let state = d.join("state");
        let root = d.join("root");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f"), vec![1u8; 9000]).unwrap();
        let u = Usage::open(&state);
        u.add(1, 1); // before the first count: replaced by it
        u.recount_now(&root);
        assert_eq!(u.get(), Some(count(&root)));
        let _ = std::fs::remove_dir_all(&d);
    }
}
