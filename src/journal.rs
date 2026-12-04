//! Write-back journal.
//!
//! An ordered queue of changes still to be applied to the external drive,
//! mirrored in `<state>/journal.log` so it survives restarts:
//!
//! * `Push(p)`: make the drive's copy of `p` match the local one (file
//!   contents and metadata, directory, symlink). Recorded for every local
//!   change. Applied by copying whatever is local *at replay time*, so a
//!   push for a path that has since been deleted or renamed is a no-op.
//! * `Remove(p)`: delete `p` (recursively) from the drive. Recorded for
//!   deletions made while the drive is absent ("tombstone").
//! * `Rename(a, b)`: rename `a` to `b` on the drive. Recorded for renames made
//!   while the drive is absent, so content that only lives on the drive
//!   moves along instead of being lost.
//!
//! Ordering is preserved, pushes of the same path coalesce, and a rename
//! moves pending pushes below the old name to the new name (after the
//! rename). Until a pending `Remove` or `Rename` has been applied, the
//! affected drive paths are hidden from lookups (`is_hidden`), so deleted
//! files do not reappear when the drive comes back.
//!
//! Replay is idempotent, so re-applying entries after a crash is harmless.
//! The log is not fsynced per entry: losing the tail in a crash means a
//! file may not be copied out (it stays local and is never evicted unless
//! the drive has an identical copy) or a deleted file reappears.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq)]
pub enum Op {
    Push(Vec<u8>),
    Remove(Vec<u8>),
    Rename(Vec<u8>, Vec<u8>),
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
        match self {
            Op::Push(p) => write!(f, "push {}", s(p)),
            Op::Remove(p) => write!(f, "remove {}", s(p)),
            Op::Rename(a, b) => write!(f, "rename {} -> {}", s(a), s(b)),
        }
    }
}

struct Entry {
    id: u64,
    op: Op,
    at: Instant,
}

struct Inner {
    queue: VecDeque<Entry>,
    next_id: u64,
    /// Paths with a queued push that no later Remove/Rename has superseded.
    pending_push: HashSet<Vec<u8>>,
    /// Number of queued Push entries per path (superseded or not), sorted
    /// so "anything below this directory" is a range query.
    push_counts: BTreeMap<Vec<u8>, usize>,
    /// Drive paths hidden until a queued Remove/Rename is applied (counts).
    hidden: HashMap<Vec<u8>, usize>,
    file: Option<File>,
}

pub struct Journal {
    inner: Mutex<Inner>,
    changed: Condvar,
}

/// `p` is `prefix` or below it.
fn under(p: &[u8], prefix: &[u8]) -> bool {
    p == prefix || (p.starts_with(prefix) && (prefix == b"/" || p.get(prefix.len()) == Some(&b'/')))
}

fn reparent(p: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut v = to.to_vec();
    v.extend_from_slice(&p[from.len()..]);
    v
}

fn enc(p: &[u8], out: &mut Vec<u8>) {
    for &b in p {
        if b <= 0x20 || b == b'%' || b == 0x7f {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        } else {
            out.push(b);
        }
    }
}

fn dec(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' {
            let h = std::str::from_utf8(s.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Some(out)
}

fn encode_line(op: &Op) -> Vec<u8> {
    let mut l = Vec::new();
    match op {
        Op::Push(p) => {
            l.extend_from_slice(b"P ");
            enc(p, &mut l);
        }
        Op::Remove(p) => {
            l.extend_from_slice(b"R ");
            enc(p, &mut l);
        }
        Op::Rename(a, b) => {
            l.extend_from_slice(b"M ");
            enc(a, &mut l);
            l.push(b' ');
            enc(b, &mut l);
        }
    }
    l.push(b'\n');
    l
}

fn decode_line(l: &[u8]) -> Option<Op> {
    let mut parts = l.split(|&c| c == b' ');
    let tag = parts.next()?;
    let a = dec(parts.next()?)?;
    match tag {
        b"P" => Some(Op::Push(a)),
        b"R" => Some(Op::Remove(a)),
        b"M" => Some(Op::Rename(a, dec(parts.next()?)?)),
        _ => None,
    }
}

impl Inner {
    fn hide(&mut self, p: &[u8]) {
        *self.hidden.entry(p.to_vec()).or_default() += 1;
    }

    fn unhide(&mut self, p: &[u8]) {
        if let Some(n) = self.hidden.get_mut(p) {
            *n -= 1;
            if *n == 0 {
                self.hidden.remove(p);
            }
        }
    }

    /// Queue `op` in memory (and on disk if `log`).
    fn add(&mut self, op: Op, log: bool) {
        match &op {
            Op::Push(p) => {
                if !self.pending_push.insert(p.clone()) {
                    return; // already queued and not superseded
                }
                *self.push_counts.entry(p.clone()).or_default() += 1;
            }
            Op::Remove(p) => {
                self.pending_push.retain(|q| !under(q, p));
                self.hide(p);
            }
            Op::Rename(a, b) => {
                self.pending_push.retain(|q| !under(q, a) && !under(q, b));
                self.hide(a);
                self.hide(b);
            }
        }
        if log
            && let Some(f) = &mut self.file
            && let Err(e) = f.write_all(&encode_line(&op))
        {
            log::warn!("journal write failed: {e}");
        }
        let id = self.next_id;
        self.next_id += 1;
        self.queue.push_back(Entry { id, op, at: Instant::now() });
    }

    fn forget(&mut self, e: &Entry) {
        match &e.op {
            Op::Push(p) => {
                // Only clear if no newer push of the same path is queued.
                let left = match self.push_counts.get_mut(p) {
                    Some(n) => {
                        *n -= 1;
                        *n
                    }
                    None => 0,
                };
                if left == 0 {
                    self.push_counts.remove(p);
                    self.pending_push.remove(p);
                }
            }
            Op::Remove(p) => self.unhide(p),
            Op::Rename(a, b) => {
                self.unhide(a);
                self.unhide(b);
            }
        }
    }
}

impl Journal {
    /// Open (or create) the journal at `path`, loading any entries left by
    /// a previous run.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut inner = Inner {
            queue: VecDeque::new(),
            next_id: 1,
            pending_push: HashSet::new(),
            push_counts: BTreeMap::new(),
            hidden: HashMap::new(),
            file: None,
        };
        if let Ok(f) = File::open(path) {
            for (n, line) in BufReader::new(f).split(b'\n').enumerate() {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                match decode_line(&line) {
                    Some(op) => inner.add(op, false),
                    None => log::warn!("{}:{}: unreadable journal entry, skipped", path.display(), n + 1),
                }
            }
        }
        inner.file = Some(OpenOptions::new().create(true).append(true).open(path)?);
        if !inner.queue.is_empty() {
            log::info!("journal: {} change(s) waiting to be copied to the drive", inner.queue.len());
        }
        Ok(Journal { inner: Mutex::new(inner), changed: Condvar::new() })
    }

    /// The drive's copy of `rel` should be made to match the local one.
    pub fn push(&self, rel: &[u8]) {
        self.inner.lock().unwrap().add(Op::Push(rel.to_vec()), true);
        self.changed.notify_all();
    }

    /// `rel` was deleted while the drive was absent.
    pub fn remove(&self, rel: &[u8]) {
        self.inner.lock().unwrap().add(Op::Remove(rel.to_vec()), true);
        self.changed.notify_all();
    }

    /// `from` was renamed to `to`. Pending pushes below `from` move to `to`
    /// (after the rename). With `on_drive`, the rename itself is queued for
    /// the drive too (the drive was absent); otherwise it was already
    /// applied there.
    pub fn renamed(&self, from: &[u8], to: &[u8], on_drive: bool) {
        let mut g = self.inner.lock().unwrap();
        let moved: Vec<Vec<u8>> = g
            .pending_push
            .iter()
            .filter(|p| under(p, from))
            .map(|p| reparent(p, from, to))
            .collect();
        if on_drive {
            g.add(Op::Rename(from.to_vec(), to.to_vec()), true);
        } else {
            g.pending_push.retain(|q| !under(q, from) && !under(q, to));
        }
        // The renamed entry itself and anything that was pending below it.
        g.add(Op::Push(to.to_vec()), true);
        for p in moved {
            g.add(Op::Push(p), true);
        }
        drop(g);
        self.changed.notify_all();
    }

    /// True if the drive's copy of `rel` must be ignored for now (a pending
    /// delete or rename covers it or one of its parents).
    pub fn is_hidden(&self, rel: &[u8]) -> bool {
        let g = self.inner.lock().unwrap();
        if g.hidden.is_empty() {
            return false;
        }
        if g.hidden.contains_key(rel) {
            return true;
        }
        rel.iter()
            .enumerate()
            .skip(1)
            .any(|(i, &c)| c == b'/' && g.hidden.contains_key(&rel[..i]))
    }

    /// True if `rel` (or something below it) has changes not yet on the drive.
    #[allow(dead_code)] // eviction (milestone 4)
    pub fn is_dirty(&self, rel: &[u8]) -> bool {
        let g = self.inner.lock().unwrap();
        g.queue.iter().any(|e| match &e.op {
            Op::Push(p) | Op::Remove(p) => under(p, rel),
            Op::Rename(a, b) => under(a, rel) || under(b, rel),
        })
    }

    /// True if a push for `rel` or something below it is queued or being
    /// applied right now.
    pub fn push_pending_under(&self, rel: &[u8]) -> bool {
        let g = self.inner.lock().unwrap();
        if rel == b"/" {
            return !g.push_counts.is_empty();
        }
        if g.push_counts.contains_key(rel) {
            return true;
        }
        // Keys strictly below `rel/`: the range [rel + "/", rel + "0").
        let mut lo = rel.to_vec();
        lo.push(b'/');
        let mut hi = rel.to_vec();
        hi.push(b'/' + 1);
        g.push_counts.range(lo..hi).next().is_some()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().queue.len()
    }

    /// Wait (up to `wait`) for the oldest entry to be at least `debounce`
    /// old, and return it with its id.
    pub fn next(&self, debounce: Duration, wait: Duration) -> Option<(u64, Op)> {
        let deadline = Instant::now() + wait;
        let mut g = self.inner.lock().unwrap();
        loop {
            let now = Instant::now();
            let timeout = match g.queue.front() {
                Some(e) if now.duration_since(e.at) >= debounce => return Some((e.id, e.op.clone())),
                Some(e) => (e.at + debounce).saturating_duration_since(now),
                None => deadline.saturating_duration_since(now),
            };
            if now >= deadline {
                return None;
            }
            let t = timeout.min(deadline.saturating_duration_since(now)).max(Duration::from_millis(1));
            g = self.changed.wait_timeout(g, t).unwrap().0;
        }
    }

    /// Mark entry `id` as applied. Empties the log file once nothing is left.
    pub fn done(&self, id: u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(pos) = g.queue.iter().position(|e| e.id == id) {
            let e = g.queue.remove(pos).unwrap();
            g.forget(&e);
        }
        if g.queue.is_empty()
            && let Some(f) = &g.file
            && let Err(e) = f.set_len(0)
        {
            log::warn!("journal truncate failed: {e}");
        }
        drop(g);
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit");
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.join(format!("journal-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    fn drain(j: &Journal) -> Vec<Op> {
        let mut v = Vec::new();
        while let Some((id, op)) = j.next(Duration::ZERO, Duration::ZERO) {
            j.done(id);
            v.push(op);
        }
        v
    }

    #[test]
    fn line_encoding_round_trips() {
        for op in [
            Op::Push(b"/a b/%c\n\td".to_vec()),
            Op::Remove(b"/x".to_vec()),
            Op::Rename(b"/caf\xc3\xa9 1".to_vec(), b"/z".to_vec()),
        ] {
            let l = encode_line(&op);
            assert_eq!(decode_line(&l[..l.len() - 1]), Some(op));
        }
    }

    #[test]
    fn pushes_coalesce_and_rename_moves_them() {
        let p = tmp("coalesce");
        let j = Journal::open(&p).unwrap();
        j.push(b"/d");
        j.push(b"/d/f");
        j.push(b"/d/f");
        j.renamed(b"/d", b"/e", true);
        assert!(j.is_hidden(b"/d/f") && j.is_hidden(b"/e/x"));
        assert_eq!(
            drain(&j),
            vec![
                Op::Push(b"/d".to_vec()),
                Op::Push(b"/d/f".to_vec()),
                Op::Rename(b"/d".to_vec(), b"/e".to_vec()),
                Op::Push(b"/e".to_vec()),
                Op::Push(b"/e/f".to_vec()),
            ]
        );
        assert!(!j.is_hidden(b"/d/f"));
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0, "log emptied when drained");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn survives_reopen_and_hides_removed() {
        let p = tmp("reopen");
        {
            let j = Journal::open(&p).unwrap();
            j.remove(b"/gone");
            j.push(b"/new");
        }
        let j = Journal::open(&p).unwrap();
        assert_eq!(j.len(), 2);
        assert!(j.is_hidden(b"/gone") && j.is_hidden(b"/gone/x") && !j.is_hidden(b"/gonex"));
        assert!(j.is_dirty(b"/new") && j.is_dirty(b"/"));
        drain(&j);
        assert!(!j.is_hidden(b"/gone"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn push_after_remove_is_kept() {
        let p = tmp("pushafter");
        let j = Journal::open(&p).unwrap();
        j.push(b"/f");
        j.remove(b"/f");
        j.push(b"/f");
        assert_eq!(drain(&j).len(), 3);
        let _ = std::fs::remove_file(&p);
    }
}
