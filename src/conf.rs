// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The supervisor's configuration: `~/Library/Application Support/extstore/config.toml`.
//!
//! ```toml
//! [supervisor]                  # optional
//! log_max_size = "10M"          # rotate a log when it passes this size
//! log_keep = 5                  # rotated files kept per log
//!
//! [defaults]                    # optional; any mount can override any of these
//! min_free = "1G"
//! evict_interval = 30
//! promote_after = 2
//! crash_loop_limit = 5          # crashes within crash_loop_window ...
//! crash_loop_window = "10m"     # ... mark the mount failed
//! restart_backoff_max = "5m"    # cap on the restart back-off
//! restore_on_remove = true      # remove moves the data back into the mount point
//!
//! [[mount]]
//! name = "cache"                # optional; derived from mountpoint
//! mountpoint = "~/.cache"
//! external = "/Volumes/TestDrive/cache"
//! external_uuid = "..."         # optional
//! max_local = "20G"
//! options = []                  # extra -o options
//! enabled = true
//! # local, state: optional overrides
//! ```
//!
//! A mount's own value wins over `[defaults]`, which wins over the built-in
//! default. Unknown keys are errors, so a typo is not silently ignored.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::{config, external, pins};

pub const FILE_NAME: &str = "config.toml";

const SUPERVISOR_KEYS: &[&str] = &["log_max_size", "log_keep"];
const OPTION_KEYS: &[&str] = &[
    "min_free",
    "evict_interval",
    "promote_after",
    "max_local",
    "crash_loop_limit",
    "crash_loop_window",
    "restart_backoff_max",
    "restore_on_remove",
];
const MOUNT_KEYS: &[&str] =
    &["name", "mountpoint", "external", "external_uuid", "local", "state", "options", "enabled", "removing"];

/// How the supervisor treats a mount that keeps crashing.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// This many crashes within `crash_loop_window` mark the mount failed.
    pub crash_loop_limit: u32,
    pub crash_loop_window: Duration,
    /// Cap on the restart back-off (1 s, doubling).
    pub backoff_max: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MountConf {
    pub name: String,
    pub mountpoint: PathBuf,
    pub external: Option<PathBuf>,
    pub external_uuid: Option<[u8; 16]>,
    /// Overrides; `None` means the default under the support folder.
    pub local: Option<PathBuf>,
    pub state: Option<PathBuf>,
    pub max_local: Option<u64>,
    pub min_free: u64,
    pub evict_interval: u64,
    pub promote_after: u32,
    pub options: Vec<String>,
    pub enabled: bool,
    /// Set by `extstore remove` while it moves the data back; the
    /// supervisor never starts such a mount.
    pub removing: bool,
    pub policy: Policy,
    pub restore_on_remove: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub log_max_size: u64,
    pub log_keep: u32,
    pub mounts: Vec<MountConf>,
}

/// A size or a duration may be written as a number or a string.
#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
enum NumOrStr {
    N(u64),
    S(String),
}

#[derive(Deserialize, Default, Debug, Clone)]
struct RawOpts {
    min_free: Option<NumOrStr>,
    evict_interval: Option<u64>,
    promote_after: Option<u32>,
    max_local: Option<NumOrStr>,
    crash_loop_limit: Option<u32>,
    crash_loop_window: Option<NumOrStr>,
    restart_backoff_max: Option<NumOrStr>,
    restore_on_remove: Option<bool>,
}

#[derive(Deserialize, Default)]
struct RawSupervisor {
    log_max_size: Option<NumOrStr>,
    log_keep: Option<u32>,
}

#[derive(Deserialize)]
struct RawMount {
    name: Option<String>,
    mountpoint: String,
    external: Option<String>,
    external_uuid: Option<String>,
    local: Option<String>,
    state: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    enabled: Option<bool>,
    removing: Option<bool>,
    #[serde(flatten)]
    opts: RawOpts,
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    supervisor: RawSupervisor,
    #[serde(default)]
    defaults: RawOpts,
    #[serde(default)]
    mount: Vec<RawMount>,
}

fn size(v: &NumOrStr) -> Result<u64, String> {
    match v {
        NumOrStr::N(n) => Ok(*n),
        NumOrStr::S(s) => config::parse_size(s),
    }
}

/// `90`, `"90"`, `"90s"`, `"10m"`, `"2h"`, `"1d"`.
pub fn parse_duration(v: &str) -> Result<Duration, String> {
    let s = v.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().map_err(|_| format!("invalid duration '{v}'"))?;
    let mult = match unit.trim() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        u => return Err(format!("unknown duration unit '{u}' in '{v}' (use s, m, h or d)")),
    };
    Ok(Duration::from_secs(n * mult))
}

fn duration(v: &NumOrStr) -> Result<Duration, String> {
    match v {
        NumOrStr::N(n) => Ok(Duration::from_secs(*n)),
        NumOrStr::S(s) => parse_duration(s),
    }
}

/// `~` and `~/…` relative to `home`; the result must be absolute.
fn path(s: &str, home: &Path, what: &str) -> Result<PathBuf, String> {
    let p = if s == "~" {
        home.to_path_buf()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(s)
    };
    if !p.is_absolute() {
        return Err(format!("{what} '{s}' must be absolute (or start with ~/)"));
    }
    Ok(p)
}

fn check_keys(t: &toml::Table, allowed: &[&[&str]], where_: &str) -> Result<(), String> {
    for k in t.keys() {
        if !allowed.iter().any(|set| set.contains(&k.as_str())) {
            return Err(format!("unknown key `{k}` in {where_}"));
        }
    }
    Ok(())
}

/// Unknown keys anywhere are errors.
fn check_all_keys(text: &str) -> Result<(), String> {
    let t: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    for (k, v) in &t {
        match (k.as_str(), v) {
            ("supervisor", toml::Value::Table(s)) => check_keys(s, &[SUPERVISOR_KEYS], "[supervisor]")?,
            ("defaults", toml::Value::Table(d)) => check_keys(d, &[OPTION_KEYS], "[defaults]")?,
            ("mount", toml::Value::Array(ms)) => {
                for (i, m) in ms.iter().enumerate() {
                    if let toml::Value::Table(m) = m {
                        check_keys(m, &[MOUNT_KEYS, OPTION_KEYS], &format!("[[mount]] #{}", i + 1))?;
                    }
                }
            }
            ("supervisor" | "defaults" | "mount", _) => {} // wrong type: serde says so
            _ => return Err(format!("unknown section or key `{k}`")),
        }
    }
    Ok(())
}

impl Config {
    /// Parse and validate. `home` expands `~`.
    pub fn parse(text: &str, home: &Path) -> Result<Config, String> {
        check_all_keys(text)?;
        let raw: RawFile = toml::from_str(text).map_err(|e| e.to_string())?;
        let d = &raw.defaults;
        let log_max_size = raw.supervisor.log_max_size.as_ref().map(size).transpose()?.unwrap_or(10 << 20);
        let log_keep = raw.supervisor.log_keep.unwrap_or(5);
        if log_max_size < 1024 {
            return Err("[supervisor] log_max_size must be at least 1K".into());
        }

        let mut mounts = Vec::new();
        for (i, m) in raw.mount.iter().enumerate() {
            let at = |e: String| format!("[[mount]] #{}: {e}", i + 1);
            let mountpoint = path(&m.mountpoint, home, "mountpoint").map_err(at)?;
            let name = match &m.name {
                Some(n) => config::parse_name(n).map_err(at)?,
                None => config::derive_name(&mountpoint, home),
            };
            let at = |e: String| format!("mount '{name}': {e}");
            // A mount's value, else [defaults], else built in.
            let o = |mine: &Option<NumOrStr>, def: &Option<NumOrStr>| mine.clone().or_else(|| def.clone());
            let min_free = match o(&m.opts.min_free, &d.min_free) {
                Some(v) => size(&v).map_err(at)?,
                None => config::parse_size(pins::DEFAULT_MIN_FREE).expect("default parses"),
            };
            let max_local = o(&m.opts.max_local, &d.max_local).map(|v| size(&v)).transpose().map_err(at)?;
            let policy = Policy {
                crash_loop_limit: m.opts.crash_loop_limit.or(d.crash_loop_limit).unwrap_or(5),
                crash_loop_window: match o(&m.opts.crash_loop_window, &d.crash_loop_window) {
                    Some(v) => duration(&v).map_err(at)?,
                    None => Duration::from_secs(600),
                },
                backoff_max: match o(&m.opts.restart_backoff_max, &d.restart_backoff_max) {
                    Some(v) => duration(&v).map_err(at)?,
                    None => Duration::from_secs(300),
                },
            };
            if policy.crash_loop_limit == 0 {
                return Err(at("crash_loop_limit must be at least 1".into()));
            }
            if policy.backoff_max < Duration::from_secs(1) {
                return Err(at("restart_backoff_max must be at least 1s".into()));
            }
            let external = m.external.as_deref().map(|s| path(s, home, "external")).transpose().map_err(at)?;
            if max_local.is_some() && external.is_none() {
                return Err(at("max_local needs external (evicted files must have somewhere to live)".into()));
            }
            mounts.push(MountConf {
                mountpoint,
                external,
                external_uuid: m.external_uuid.as_deref().map(external::parse_uuid).transpose().map_err(at)?,
                local: m.local.as_deref().map(|s| path(s, home, "local")).transpose().map_err(at)?,
                state: m.state.as_deref().map(|s| path(s, home, "state")).transpose().map_err(at)?,
                max_local,
                min_free,
                evict_interval: m.opts.evict_interval.or(d.evict_interval).unwrap_or(30).max(1),
                promote_after: m.opts.promote_after.or(d.promote_after).unwrap_or(2),
                options: m.options.clone(),
                enabled: m.enabled.unwrap_or(true),
                removing: m.removing.unwrap_or(false),
                policy,
                restore_on_remove: m.opts.restore_on_remove.or(d.restore_on_remove).unwrap_or(true),
                name,
            });
        }

        let mut names = HashSet::new();
        for m in &mounts {
            if !names.insert(m.name.as_str()) {
                return Err(format!("two mounts are named '{}'", m.name));
            }
        }
        // No mount point, internal folder or state folder may contain another.
        let mut places: Vec<(String, PathBuf)> = Vec::new();
        for m in &mounts {
            places.push((format!("mount point of '{}'", m.name), m.mountpoint.clone()));
            places.push((format!("internal folder of '{}'", m.name), m.local_dir(home)));
            places.push((format!("state folder of '{}'", m.name), m.state_dir(home)));
        }
        for (i, (wa, a)) in places.iter().enumerate() {
            for (wb, b) in &places[i + 1..] {
                if a.starts_with(b) || b.starts_with(a) {
                    return Err(format!("the {wa} ({}) and the {wb} ({}) overlap", a.display(), b.display()));
                }
            }
        }
        Ok(Config { log_max_size, log_keep, mounts })
    }

    pub fn load(file: &Path, home: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        Config::parse(&text, home).map_err(|e| format!("{}: {e}", file.display()))
    }

    /// The config at the default location; no file means no mounts.
    pub fn load_default(home: &Path) -> Result<Config, String> {
        let f = path_in(home);
        if f.exists() { Config::load(&f, home) } else { Config::parse("", home) }
    }

    pub fn mount(&self, name: &str) -> Option<&MountConf> {
        self.mounts.iter().find(|m| m.name == name)
    }
}

/// `~/Library/Application Support/extstore/config.toml`
pub fn path_in(home: &Path) -> PathBuf {
    config::support_root(home).join(FILE_NAME)
}

/// Change the config file: under `config.lock`, read it, let `f` change the
/// document (comments and layout are kept), validate the result as a whole,
/// and replace the file atomically. Nothing is written if `f` or the
/// validation fails.
pub fn edit(home: &Path, f: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>) -> Result<Config, String> {
    use std::os::fd::AsRawFd;
    let root = config::support_root(home);
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("config.lock"))
        .map_err(|e| format!("config.lock: {e}"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("config.lock: {}", std::io::Error::last_os_error()));
    }
    let file = path_in(home);
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{}: {e}", file.display()))?;
    f(&mut doc)?;
    let new = doc.to_string();
    let cfg = Config::parse(&new, home).map_err(|e| format!("the change would make the config invalid: {e}"))?;
    let tmp = root.join(format!(".config.toml.{}", std::process::id()));
    std::fs::write(&tmp, &new)
        .and_then(|_| std::fs::rename(&tmp, &file))
        .map_err(|e| format!("writing {}: {e}", file.display()))?;
    Ok(cfg)
}

/// Index of the `[[mount]]` named `name` (explicitly or by derivation).
pub fn find_mount(doc: &toml_edit::DocumentMut, name: &str, home: &Path) -> Option<usize> {
    let arr = doc.get("mount")?.as_array_of_tables()?;
    arr.iter().position(|t| match t.get("name").and_then(|v| v.as_str()) {
        Some(n) => n == name,
        None => t
            .get("mountpoint")
            .and_then(|v| v.as_str())
            .and_then(|mp| path(mp, home, "mountpoint").ok())
            .is_some_and(|mp| config::derive_name(&mp, home) == name),
    })
}

/// The `[[mount]]` table at `i`.
pub fn mount_table(doc: &mut toml_edit::DocumentMut, i: usize) -> &mut toml_edit::Table {
    doc["mount"].as_array_of_tables_mut().and_then(|a| a.get_mut(i)).expect("index from find_mount")
}

/// Append a `[[mount]]` table.
pub fn append_mount(doc: &mut toml_edit::DocumentMut, t: toml_edit::Table) {
    if doc.get("mount").and_then(|m| m.as_array_of_tables()).is_none() {
        doc.insert("mount", toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    }
    doc["mount"].as_array_of_tables_mut().expect("just made").push(t);
}

/// Remove the `[[mount]]` at `i`.
pub fn remove_mount(doc: &mut toml_edit::DocumentMut, i: usize) {
    if let Some(a) = doc.get_mut("mount").and_then(|m| m.as_array_of_tables_mut()) {
        a.remove(i);
    }
}

impl MountConf {
    fn base(&self, home: &Path) -> PathBuf {
        config::support_root(home).join(&self.name)
    }

    pub fn local_dir(&self, home: &Path) -> PathBuf {
        self.local.clone().unwrap_or_else(|| self.base(home).join("data"))
    }

    pub fn state_dir(&self, home: &Path) -> PathBuf {
        self.state.clone().unwrap_or_else(|| self.base(home).join("state"))
    }

    /// The `extstore mount` arguments for this entry (without the program).
    pub fn child_args(&self) -> Vec<String> {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let mut v = vec!["mount".to_string(), "--name".into(), self.name.clone()];
        if let Some(l) = &self.local {
            v.extend(["--local".into(), s(l)]);
        }
        if let Some(st) = &self.state {
            v.extend(["--state".into(), s(st)]);
        }
        if let Some(e) = &self.external {
            v.extend(["--external".into(), s(e)]);
        }
        if let Some(u) = &self.external_uuid {
            v.extend(["--external-uuid".into(), external::fmt_uuid(u)]);
        }
        if let Some(m) = self.max_local {
            v.extend(["--max-local".into(), m.to_string()]);
        }
        v.extend(["--min-free".into(), self.min_free.to_string()]);
        v.extend(["--evict-interval".into(), self.evict_interval.to_string()]);
        v.extend(["--promote-after".into(), self.promote_after.to_string()]);
        for o in &self.options {
            v.extend(["-o".into(), o.clone()]);
        }
        v.extend(["-f".into(), s(&self.mountpoint)]);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/Users/u")
    }

    fn parse(t: &str) -> Result<Config, String> {
        Config::parse(t, &home())
    }

    #[test]
    fn minimal_and_defaults() {
        let c = parse("[[mount]]\nmountpoint = \"~/.cache\"\n").unwrap();
        assert_eq!(c.log_max_size, 10 << 20);
        assert_eq!(c.log_keep, 5);
        let m = &c.mounts[0];
        assert_eq!(m.name, "cache");
        assert_eq!(m.mountpoint, PathBuf::from("/Users/u/.cache"));
        assert_eq!(m.min_free, 1 << 30);
        assert_eq!((m.evict_interval, m.promote_after), (30, 2));
        assert_eq!(
            m.policy,
            Policy {
                crash_loop_limit: 5,
                crash_loop_window: Duration::from_secs(600),
                backoff_max: Duration::from_secs(300)
            }
        );
        assert!(m.enabled && m.restore_on_remove);
        assert_eq!(m.local_dir(&home()), PathBuf::from("/Users/u/Library/Application Support/extstore/cache/data"));
        assert_eq!(m.state_dir(&home()), PathBuf::from("/Users/u/Library/Application Support/extstore/cache/state"));
        assert!(parse("").unwrap().mounts.is_empty());
    }

    #[test]
    fn precedence() {
        let c = parse(
            "[supervisor]\nlog_max_size = \"2K\"\nlog_keep = 2\n\
             [defaults]\ncrash_loop_limit = 3\ncrash_loop_window = \"1m\"\nrestart_backoff_max = 20\nmin_free = \"2G\"\nrestore_on_remove = false\n\
             [[mount]]\nmountpoint = \"/a\"\n\
             [[mount]]\nmountpoint = \"/b\"\ncrash_loop_limit = 9\nmin_free = 4096\nexternal = \"/Volumes/X/b\"\nmax_local = \"1G\"\n",
        )
        .unwrap();
        assert_eq!((c.log_max_size, c.log_keep), (2048, 2));
        let (a, b) = (&c.mounts[0], &c.mounts[1]);
        assert_eq!(a.policy.crash_loop_limit, 3);
        assert_eq!(a.policy.crash_loop_window, Duration::from_secs(60));
        assert_eq!(a.policy.backoff_max, Duration::from_secs(20));
        assert_eq!(a.min_free, 2 << 30);
        assert!(!a.restore_on_remove);
        assert_eq!(b.policy.crash_loop_limit, 9);
        assert_eq!(b.min_free, 4096);
        assert_eq!(b.max_local, Some(1 << 30));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert!(parse_duration("5 weeks").is_err());
        assert!(parse_duration("m").is_err());
    }

    #[test]
    fn rejects() {
        let bad = [
            ("[[mount]]\nmountpoint = \"/a\"\nmax_locl = 1\n", "unknown key `max_locl`"),
            ("[defaults]\nlog_keep = 1\n", "unknown key `log_keep` in [defaults]"),
            ("[other]\n", "unknown section"),
            ("[[mount]]\nmountpoint = \"rel/a\"\n", "must be absolute"),
            (
                "[[mount]]\nmountpoint = \"/a\"\n[[mount]]\nmountpoint = \"/b/a\"\nname = \"a\"\n",
                "two mounts are named 'a'",
            ),
            ("[[mount]]\nmountpoint = \"/a\"\n[[mount]]\nmountpoint = \"/a/b\"\n", "overlap"),
            ("[[mount]]\nmountpoint = \"/a\"\nlocal = \"/a/data\"\n", "overlap"),
            ("[[mount]]\nmountpoint = \"/a\"\nmax_local = \"1G\"\n", "max_local needs external"),
            ("[[mount]]\nmountpoint = \"/a\"\ncrash_loop_limit = 0\n", "at least 1"),
            ("[[mount]]\nmountpoint = \"/a\"\nname = \"x/y\"\n", "invalid name"),
            ("[[mount]]\nmountpoint = \"/a\"\nexternal_uuid = \"nope\"\n", "invalid volume UUID"),
            ("[supervisor]\nlog_max_size = 10\n", "at least 1K"),
            ("[[mount]]\n", "mountpoint"),
        ];
        for (text, want) in bad {
            let e = parse(text).expect_err(text);
            assert!(e.contains(want), "{text:?}: {e}");
        }
    }

    #[test]
    fn edits_keep_comments_and_validate() {
        let home =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("testdata/unit/conf-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let f = path_in(&home);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(
            &f,
            "# my mounts\n[defaults]\nmin_free = \"2G\" # keep room\n\n[[mount]]\nmountpoint = \"~/.cache\"\n",
        )
        .unwrap();

        let cfg = edit(&home, |doc| {
            let mut t = toml_edit::Table::new();
            t["name"] = toml_edit::value("b");
            t["mountpoint"] = toml_edit::value("/b");
            append_mount(doc, t);
            let i = find_mount(doc, "cache", &home).ok_or("no cache")?;
            mount_table(doc, i)["enabled"] = toml_edit::value(false);
            Ok(())
        })
        .unwrap();
        assert_eq!(cfg.mounts.len(), 2);
        assert!(!cfg.mount("cache").unwrap().enabled);
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("# my mounts") && text.contains("# keep room"), "{text}");

        // An edit that breaks the config is not written.
        let e = edit(&home, |doc| {
            let mut t = toml_edit::Table::new();
            t["mountpoint"] = toml_edit::value("/b/inside");
            append_mount(doc, t);
            Ok(())
        })
        .unwrap_err();
        assert!(e.contains("overlap"), "{e}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);

        edit(&home, |doc| {
            let i = find_mount(doc, "b", &home).ok_or("no b")?;
            remove_mount(doc, i);
            Ok(())
        })
        .unwrap();
        assert!(Config::load_default(&home).unwrap().mount("b").is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn child_args_round_trip_through_clap() {
        use clap::Parser;
        let c = parse(
            "[[mount]]\nmountpoint = \"/m\"\nexternal = \"/Volumes/A b/c\"\n\
             external_uuid = \"6F1C2A4B-0D3E-4F5A-8B9C-0123456789AB\"\nmax_local = \"20G\"\n\
             local = \"/l\"\nstate = \"/s\"\noptions = [\"backend=fskit\"]\n",
        )
        .unwrap();
        let args = c.mounts[0].child_args();
        let cli = crate::Cli::try_parse_from(std::iter::once("extstore".to_string()).chain(args)).unwrap();
        let Some(crate::Cmd::Mount(m)) = cli.cmd else { panic!("not a mount command") };
        assert_eq!(m.name.as_deref(), Some("m"));
        assert_eq!(m.external.as_deref(), Some(Path::new("/Volumes/A b/c")));
        assert_eq!(m.max_local, Some(20 << 30));
        assert_eq!(m.local.as_deref(), Some(Path::new("/l")));
        assert_eq!(m.options, vec!["backend=fskit".to_string()]);
        assert!(m.foreground);
        assert_eq!(m.mountpoint(), Path::new("/m"));
    }
}
