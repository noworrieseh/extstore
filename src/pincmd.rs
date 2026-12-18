// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `extstore pin`, `unpin` and `pins`.
//!
//! The commands edit a mount's `state/pins` directly (see `pins.rs`), so
//! they work whether or not the mount is running; a running mount picks the
//! change up within a second. A mount is found from a path by matching it
//! against the mount point each known mount recorded in its state folder:
//! mounts in the default location, and mounts with a LaunchAgent. Others
//! need `--state`.

use std::ffi::{CString, OsStr};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use crate::commands::{self, MountState};
use crate::pins::{self, Added, Removed, Set};
use crate::union::COPYUP_PREFIX;
use crate::{PinArgs, PinsArgs, config};

/// A mount as the commands see it, from its state folder.
pub struct MountRef {
    pub name: String,
    pub state: PathBuf,
    pub mountpoint: PathBuf,
    pub local: PathBuf,
    pub external: Option<PathBuf>,
    pub min_free: u64,
    pub max_local: Option<u64>,
}

impl MountRef {
    fn abs(&self, rel: &[u8]) -> PathBuf {
        join_rel(&self.mountpoint, rel)
    }

    fn live(&self) -> bool {
        matches!(commands::mount_state(&self.mountpoint), MountState::Live(f) if f == format!("extstore:{}", self.name))
    }
}

/// `root` + mount-relative `rel` ("/a/b").
fn join_rel(root: &Path, rel: &[u8]) -> PathBuf {
    let r = rel.strip_prefix(b"/").unwrap_or(rel);
    if r.is_empty() { root.to_path_buf() } else { root.join(OsStr::from_bytes(r)) }
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::FAILURE
}

/// The mount whose state folder is `state`, if it has been mounted.
pub fn read_mount(state: &Path) -> Option<MountRef> {
    let mp = std::fs::read(commands::mountpoint_marker(state)).ok()?;
    let mountpoint = PathBuf::from(OsStr::from_bytes(mp.trim_ascii_end()));
    let info = std::fs::read_to_string(commands::mount_info_file(state)).unwrap_or_default();
    let get = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=').map(str::to_string));
    let base = state.parent().unwrap_or(state);
    Some(MountRef {
        name: get("name").unwrap_or_else(|| base.file_name().unwrap_or_default().to_string_lossy().into_owned()),
        local: get("local").map(PathBuf::from).unwrap_or_else(|| base.join("data")),
        external: get("external").map(PathBuf::from),
        min_free: get("min-free").and_then(|v| v.parse().ok()).unwrap_or(1 << 30),
        max_local: get("max-local").and_then(|v| v.parse().ok()),
        state: state.to_path_buf(),
        mountpoint,
    })
}

/// Every mount the commands can find: those in the default location and
/// those with a LaunchAgent.
pub fn known_mounts(home: &Path) -> Vec<MountRef> {
    let mut states: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(config::support_root(home)) {
        for e in rd.flatten() {
            states.push(e.path().join("state"));
        }
    }
    // Mounts in the config whose state folder is elsewhere.
    if let Ok(cfg) = crate::conf::Config::load_default(home) {
        for m in &cfg.mounts {
            states.push(m.state_dir(home));
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<MountRef> = states
        .into_iter()
        .filter(|s| seen.insert(s.canonicalize().unwrap_or_else(|_| s.clone())))
        .filter_map(|s| read_mount(&s))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Absolute path with symlinks resolved as far as it exists.
fn lenient_canonical(p: &Path) -> io::Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    let mut existing = abs.clone();
    let mut rest = Vec::new();
    loop {
        if let Ok(mut c) = existing.canonicalize() {
            for r in rest.iter().rev() {
                c.push(r);
            }
            return Ok(c);
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent.to_path_buf();
            }
            _ => return Ok(abs),
        }
    }
}

/// The mount `path` is in, and `path` relative to its root ("" for the root).
fn locate(home: &Path, path: &Path, state: Option<&Path>) -> Result<(MountRef, Vec<u8>), String> {
    let abs = lenient_canonical(path).map_err(|e| e.to_string())?;
    let m = match state {
        Some(s) => read_mount(s).ok_or_else(|| format!("{} is not the state folder of a mount", s.display()))?,
        None => known_mounts(home)
            .into_iter()
            .filter(|m| abs.starts_with(&m.mountpoint))
            .max_by_key(|m| m.mountpoint.as_os_str().len())
            .ok_or("not inside an extstore mount (use --state for a mount that is not in the config and not in the default location)")?,
    };
    let rest = abs.strip_prefix(&m.mountpoint).map_err(|_| format!("not inside {}", m.mountpoint.display()))?;
    let mut rel = Vec::new();
    for c in rest.components() {
        match c {
            Component::Normal(n) => {
                rel.push(b'/');
                rel.extend_from_slice(n.as_bytes());
            }
            _ => return Err("path contains '..'".into()),
        }
    }
    Ok((m, rel))
}

pub fn pin(a: PinArgs, on: bool) -> ExitCode {
    let home = match commands::home() {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let mut ok = true;
    for p in &a.paths {
        let r = locate(&home, p, a.state.as_deref()).and_then(|(m, rel)| {
            let rel = pins::normalize(&rel).map_err(str::to_string)?;
            let io = |e: io::Error| format!("{}: {e}", pins::pins_file(&m.state).display());
            if on {
                match pins::edit(&m.state, |s| pins::add(s, &rel)).map_err(io)?.0 {
                    Added::New | Added::Already => {}
                    Added::Covered(by) => {
                        eprintln!("extstore: {}: already pinned through {}", p.display(), m.abs(&by).display())
                    }
                }
                Ok(())
            } else {
                match pins::edit(&m.state, |s| pins::remove(s, &rel)).map_err(io)?.0 {
                    Removed::Done => Ok(()),
                    Removed::Inherited(by) => {
                        Err(format!("pinned through {}; unpin that folder instead", m.abs(&by).display()))
                    }
                    Removed::NotPinned => Err("not pinned".into()),
                }
            }
        });
        if let Err(e) = r {
            eprintln!("extstore: {}: {e}", p.display());
            ok = false;
        }
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

// ---------------------------------------------------------------- listing

fn is_external_drive(ext: &Path, local: &Path) -> bool {
    match (std::fs::metadata(ext), std::fs::metadata(local)) {
        (Ok(e), Ok(l)) => e.is_dir() && e.dev() != l.dev(),
        _ => false,
    }
}

fn free_bytes(p: &Path) -> Option<u64> {
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some(s.f_bavail.saturating_mul(s.f_bsize as u64))
}

/// One pin, measured.
struct Entry {
    rel: Vec<u8>,
    local_exists: bool,
    /// Allocated bytes of regular files in the internal copy.
    local_bytes: u64,
    /// None when the drive is not connected.
    drive: Option<DriveOnly>,
}

#[derive(Default)]
struct DriveOnly {
    exists: bool,
    files: u64,
    bytes: u64,
    smallest: u64,
}

/// Allocated bytes of regular files at or below `p`, and whether `p` exists.
fn local_size(p: &Path) -> (bool, u64) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return (false, 0) };
    if md.is_file() {
        return (true, md.blocks() * 512);
    }
    let mut total = 0;
    let mut stack = if md.is_dir() { vec![p.to_path_buf()] } else { Vec::new() };
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                total += md.blocks() * 512;
            }
        }
    }
    (true, total)
}

/// Regular files at or below `rel` that are on the drive but not local.
/// (Drive entries hidden by a pending delete are counted too; the journal
/// is not consulted.)
fn drive_only(ext: &Path, local: &Path, rel: &[u8]) -> DriveOnly {
    let mut d = DriveOnly::default();
    let mut stack = vec![rel.to_vec()];
    while let Some(r) = stack.pop() {
        let ep = join_rel(ext, &r);
        let Ok(md) = std::fs::symlink_metadata(&ep) else { continue };
        if r == rel {
            d.exists = true;
        }
        if md.is_dir() {
            let Ok(rd) = std::fs::read_dir(&ep) else { continue };
            for e in rd.flatten() {
                let name = e.file_name();
                if name.as_bytes().starts_with(COPYUP_PREFIX) {
                    continue;
                }
                let mut c = r.clone();
                c.push(b'/');
                c.extend_from_slice(name.as_bytes());
                stack.push(c);
            }
        } else if md.is_file() && !pins::exists(&join_rel(local, &r)) {
            d.files += 1;
            d.bytes += md.size();
            d.smallest = if d.files == 1 { md.size() } else { d.smallest.min(md.size()) };
        }
    }
    d
}

fn measure(m: &MountRef, rel: &[u8], drive: bool) -> Entry {
    let (local_exists, local_bytes) = local_size(&join_rel(&m.local, rel));
    let drive = match (&m.external, drive) {
        (Some(ext), true) => Some(drive_only(ext, &m.local, rel)),
        _ => None,
    };
    Entry { rel: rel.to_vec(), local_exists, local_bytes, drive }
}

/// Pins not inside another pin (so sizes are not counted twice).
fn top_level(set: &Set) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for p in set {
        if !out.last().is_some_and(|t| pins::under(p, t)) {
            out.push(p.clone());
        }
    }
    out
}

pub fn fmt_size(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else if v < 100.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.0} {}", UNITS[i])
    }
}

fn state_of(m: &MountRef, e: &Entry, live: bool, free: Option<u64>) -> &'static str {
    let Some(d) = &e.drive else {
        return if e.local_exists { "drive absent" } else { "not local; drive absent" };
    };
    if !e.local_exists && !d.exists {
        "missing"
    } else if d.files == 0 {
        "complete"
    } else if !live {
        "waiting for mount"
    } else if free.is_some_and(|f| f < m.min_free.saturating_add(d.smallest)) {
        "waiting: low disk"
    } else {
        "copying in"
    }
}

/// One line for `extstore status`, if the mount has pins.
pub fn summary(state: &Path, local: &Path, external: Option<&Path>) -> Option<String> {
    let set = pins::load(state).ok()?;
    if set.is_empty() {
        return None;
    }
    let drive = external.is_some_and(|e| is_external_drive(e, local));
    let (mut bytes, mut waiting) = (0, 0);
    for p in top_level(&set) {
        bytes += local_size(&join_rel(local, &p)).1;
        if let (true, Some(ext)) = (drive, external) {
            waiting += drive_only(ext, local, &p).bytes;
        }
    }
    let rest = if !drive {
        String::new()
    } else if waiting > 0 {
        format!("; {} still to copy in", fmt_size(waiting))
    } else {
        "; all copied in".into()
    };
    Some(format!("{} ({} on the internal drive, not counted toward the limit{rest})", set.len(), fmt_size(bytes)))
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn rel_str(rel: &[u8]) -> String {
    String::from_utf8_lossy(rel.strip_prefix(b"/").unwrap_or(rel)).into_owned()
}

/// The mounts (and the folder within each, "" for all) to list.
fn targets(home: &Path, a: &PinsArgs) -> Result<Vec<(MountRef, Vec<u8>)>, String> {
    if let Some(s) = &a.state {
        let m = read_mount(s).ok_or_else(|| format!("{} is not the state folder of a mount", s.display()))?;
        return match &a.target {
            Some(t) => {
                let (m, rel) = locate(home, Path::new(t), Some(s))?;
                Ok(vec![(m, rel)])
            }
            None => Ok(vec![(m, Vec::new())]),
        };
    }
    match &a.target {
        None => {
            let all = known_mounts(home);
            if all.is_empty() {
                return Err("no extstore mounts found".into());
            }
            Ok(all.into_iter().map(|m| (m, Vec::new())).collect())
        }
        Some(t) if !t.contains('/') && !Path::new(t).exists() => known_mounts(home)
            .into_iter()
            .find(|m| &m.name == t)
            .map(|m| vec![(m, Vec::new())])
            .ok_or_else(|| format!("no mount named '{t}'")),
        Some(t) => Ok(vec![locate(home, Path::new(t), None)?]),
    }
}

pub fn pins(a: PinsArgs) -> ExitCode {
    let home = match commands::home() {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let targets = match targets(&home, &a) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let several = targets.len() > 1;
    let mut out = io::stdout().lock();
    let mut json = Vec::new();
    let mut ok = true;

    for (m, within) in &targets {
        let set = match pins::load(&m.state) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("extstore: {}: {e}", pins::pins_file(&m.state).display());
                ok = false;
                continue;
            }
        };
        let rels: Vec<Vec<u8>> = if within.is_empty() {
            set.iter().cloned().collect()
        } else {
            pins::pins_under(&set, within).cloned().collect()
        };

        if a.paths {
            for r in &rels {
                let _ = out.write_all(m.abs(r).as_os_str().as_bytes());
                let _ = out.write_all(if a.null { b"\0" } else { b"\n" });
            }
            continue;
        }

        let drive = m.external.as_ref().is_some_and(|e| is_external_drive(e, &m.local));
        let live = m.live();
        let free = free_bytes(&m.local);
        let entries: Vec<Entry> = rels.iter().map(|r| measure(m, r, drive)).collect();

        if a.prune {
            if !drive {
                eprintln!(
                    "extstore: {}: connect the external drive to prune (pinned folders that are only on the drive would look missing)",
                    m.name
                );
                ok = false;
                continue;
            }
            let gone: Vec<Vec<u8>> =
                entries.iter().filter(|e| state_of(m, e, live, free) == "missing").map(|e| e.rel.clone()).collect();
            if let Err(e) = pins::edit(&m.state, |s| {
                for g in &gone {
                    s.remove(g);
                }
            }) {
                eprintln!("extstore: {}: {e}", pins::pins_file(&m.state).display());
                ok = false;
                continue;
            }
            for g in &gone {
                let _ = writeln!(out, "unpinned {} (it exists on neither drive)", m.abs(g).display());
            }
            continue;
        }

        if a.json {
            for e in &entries {
                let (files, bytes) = match &e.drive {
                    Some(d) => (d.files.to_string(), d.bytes.to_string()),
                    None => ("null".into(), "null".into()),
                };
                json.push(format!(
                    "{{\"mount\":{},\"mount_point\":{},\"path\":{},\"absolute\":{},\"local_bytes\":{},\"drive_only_files\":{files},\"drive_only_bytes\":{bytes},\"state\":{}}}",
                    json_str(&m.name),
                    json_str(&m.mountpoint.to_string_lossy()),
                    json_str(&rel_str(&e.rel)),
                    json_str(&m.abs(&e.rel).to_string_lossy()),
                    e.local_bytes,
                    json_str(state_of(m, e, live, free)),
                ));
            }
            continue;
        }

        if several {
            let _ = writeln!(out, "{} ({})", m.name, m.mountpoint.display());
        }
        if entries.is_empty() {
            let _ = writeln!(
                out,
                "no pins{}",
                if several { String::new() } else { format!(" in {}", join_rel(&m.mountpoint, within).display()) }
            );
            if several {
                let _ = writeln!(out);
            }
            continue;
        }
        let rows: Vec<[String; 4]> = entries
            .iter()
            .map(|e| {
                let local = if e.local_exists { fmt_size(e.local_bytes) } else { "-".into() };
                let drive = match &e.drive {
                    None => "?".into(),
                    Some(d) if d.files == 0 => "-".into(),
                    Some(d) => {
                        format!("{} file{}, {}", d.files, if d.files == 1 { "" } else { "s" }, fmt_size(d.bytes))
                    }
                };
                [rel_str(&e.rel), local, drive, state_of(m, e, live, free).to_string()]
            })
            .collect();
        let head = ["PIN", "LOCAL", "DRIVE ONLY", "STATE"];
        let mut w = head.map(str::len);
        for r in &rows {
            for i in 0..4 {
                w[i] = w[i].max(r[i].chars().count());
            }
        }
        let line = |c: [&str; 4]| {
            format!("{:<w0$}  {:>w1$}  {:<w2$}  {}", c[0], c[1], c[2], c[3], w0 = w[0], w1 = w[1], w2 = w[2])
        };
        let _ = writeln!(out, "{}", line(head).trim_end());
        for r in &rows {
            let _ = writeln!(out, "{}", line([&r[0], &r[1], &r[2], &r[3]]).trim_end());
        }

        // Totals, without counting nested pins twice.
        let tops: Vec<&Entry> =
            entries.iter().filter(|e| !entries.iter().any(|o| o.rel != e.rel && pins::under(&e.rel, &o.rel))).collect();
        let local: u64 = tops.iter().map(|e| e.local_bytes).sum();
        let limit = match m.max_local {
            Some(l) => format!("not counted toward the {} limit", fmt_size(l)),
            None => "no limit set".into(),
        };
        let drive_part = if drive {
            let waiting: u64 = tops.iter().filter_map(|e| e.drive.as_ref()).map(|d| d.bytes).sum();
            if waiting > 0 { format!("{} still to copy in", fmt_size(waiting)) } else { "all copied in".into() }
        } else {
            "external drive not connected".into()
        };
        let _ = writeln!(
            out,
            "{} pin{} · {} local ({limit}) · {drive_part}",
            entries.len(),
            if entries.len() == 1 { "" } else { "s" },
            fmt_size(local)
        );
        let missing = entries.iter().filter(|e| state_of(m, e, live, free) == "missing").count();
        if missing > 0 {
            let _ =
                writeln!(out, "{missing} pinned path(s) exist on neither drive; `extstore pins --prune` removes them");
        }
        if several {
            let _ = writeln!(out);
        }
    }
    if a.json {
        let _ = writeln!(out, "[{}]", json.join(","));
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1023), "1023 B");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_size(340 << 20), "340 MB");
        assert_eq!(fmt_size((12.4 * (1u64 << 30) as f64) as u64), "12.4 GB");
    }

    #[test]
    fn nested_pins_are_not_counted_twice() {
        let s: Set = ["/a", "/a/b", "/ab", "/c/d"].iter().map(|p| p.as_bytes().to_vec()).collect();
        assert_eq!(top_level(&s), vec![b"/a".to_vec(), b"/ab".to_vec(), b"/c/d".to_vec()]);
    }

    #[test]
    fn json_escaping() {
        assert_eq!(json_str("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }
}
