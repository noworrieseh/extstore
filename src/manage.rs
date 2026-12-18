// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `extstore add | remove | start | stop | restart | status`: the config
//! file plus, when the supervisor is running, its control socket.
//!
//! The config (`conf.rs`) is the record of what should be mounted. Commands
//! change it and then ask the supervisor to act; with no supervisor running
//! they only change the config (and `status` reads files).

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::commands::{self, MountState};
use crate::conf::{self, Config, MountConf};
use crate::control::{self, MountStatus, Reply, Request};
use crate::journal::Journal;
use crate::{
    AddArgs, AgentArgs, AgentCmd, NameArgs, RemoveArgs, SetupArgs, StatusArgs, StopArgs, agent, config, external, pins,
    restore,
};

/// How long `start` and `restart` wait for the mount to come up.
const START_WAIT: Duration = Duration::from_secs(60);
/// `stop` waits for the supervisor's own escalation (15 s) and a little more.
const STOP_WAIT: Duration = Duration::from_secs(30);

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::FAILURE
}

fn home() -> Result<PathBuf, ExitCode> {
    commands::home().map_err(fail)
}

/// Ask the supervisor; `Ok(None)` when it is not running.
fn ask(home: &Path, req: Request, timeout: Option<Duration>) -> Result<Option<Reply>, ExitCode> {
    control::request(home, &req, timeout).map_err(|e| fail(format!("talking to the supervisor: {e}")))
}

fn set_enabled(home: &Path, name: &str, on: bool) -> Result<(), String> {
    conf::edit(home, |doc| {
        let i = conf::find_mount(doc, name, home).ok_or_else(|| format!("no mount named '{name}' in the config"))?;
        let t = conf::mount_table(doc, i);
        if on {
            t.remove("enabled");
        } else {
            t["enabled"] = toml_edit::value(false);
        }
        Ok(())
    })
    .map(|_| ())
}

// ------------------------------------------------------------------ add

pub fn add(a: AddArgs) -> ExitCode {
    let start = !a.no_start;
    add_with(&a, start)
}

/// `add`, then make sure the agent is installed and running. If the
/// supervisor is not running yet, loading the agent starts it, and it
/// mounts the new entry from the config.
pub fn setup(a: SetupArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    let running = matches!(control::request(&home, &Request::Status, Some(Duration::from_secs(5))), Ok(Some(_)));
    let code = add_with(&a.add, running && !a.add.no_start);
    if code != ExitCode::SUCCESS {
        return code;
    }
    match agent_install(&home, a.no_load) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

pub fn agent(a: AgentArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    let r = match a.cmd {
        AgentCmd::Install { no_load } => agent_install(&home, no_load),
        AgentCmd::Uninstall { no_load } => agent_uninstall(&home, no_load),
        AgentCmd::Restart => agent::restart(&agent::plist_path(&home))
            .map(|_| println!("supervisor restarted"))
            .map_err(|e| format!("launchctl: {e}")),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

fn agent_install(home: &Path, no_load: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("cannot find my own executable: {e}"))?;
    let path = agent::plist_path(home);
    let stderr = config::support_root(home).join("supervisor.stderr");
    let written =
        agent::write(&path, &agent::plist(&exe, home, &stderr)).map_err(|e| format!("{}: {e}", path.display()))?;
    match written {
        agent::Written::Created => println!("installed {} (runs {} daemon)", path.display(), exe.display()),
        agent::Written::Updated => println!("updated {} (runs {} daemon)", path.display(), exe.display()),
        agent::Written::Unchanged => {}
    }
    if no_load {
        if !agent::is_loaded() {
            println!("not loaded (--no-load); load it with: launchctl bootstrap gui/$(id -u) {}", path.display());
        }
        return Ok(());
    }
    if agent::is_loaded() {
        if written == agent::Written::Updated {
            println!("the supervisor is running an older setup; restart it with: extstore agent restart");
        }
        return Ok(());
    }
    agent::load(&path).map_err(|e| format!("launchctl bootstrap: {e}"))?;
    println!("supervisor started; it also starts at login");
    Ok(())
}

fn agent_uninstall(home: &Path, no_load: bool) -> Result<(), String> {
    let path = agent::plist_path(home);
    if !no_load && agent::is_loaded() {
        // SIGTERM: the supervisor stops every mount, then exits.
        agent::unload_and_wait().map_err(|e| format!("launchctl bootout: {e}"))?;
        println!("supervisor stopped");
    }
    match std::fs::remove_file(&path) {
        Ok(()) => println!("removed {}", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => println!("no agent at {}", path.display()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    println!("the config and every mount's data are left in place");
    Ok(())
}

fn add_with(a: &AddArgs, start: bool) -> ExitCode {
    let m = &a.mount;
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    let Some(ext) = &m.external else { return fail("add needs --external DIR") };
    let ext = match std::path::absolute(ext) {
        Ok(e) => e,
        Err(e) => return fail(format!("{}: {e}", ext.display())),
    };
    let mp = match commands::absolute(m.mountpoint()) {
        Ok(p) => p,
        Err(e) => return fail(format!("{}: {e}", m.mountpoint().display())),
    };
    match commands::mount_state(&mp) {
        MountState::NotMounted => {}
        MountState::Stale => {
            return fail(format!("{} is a dead mount; run `umount -f {}` first", mp.display(), mp.display()));
        }
        MountState::Live(from) => return fail(format!("{} is mounted ({from}); unmount it first", mp.display())),
    }
    match std::fs::symlink_metadata(&mp) {
        Ok(md) if md.is_dir() || md.file_type().is_symlink() => {}
        Ok(_) => return fail(format!("{} exists and is not a folder", mp.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return fail(format!("{}: {e}", mp.display())),
    }
    // The canonical form, as it will be after a symlink is replaced.
    let mp = match mp.parent().map(|p| p.canonicalize()) {
        Some(Ok(parent)) => parent.join(mp.file_name().unwrap_or_default()),
        _ => mp,
    };
    let p = commands::resolve(m, &home, mp.clone());

    // The config entry, checked against the rest of the config before
    // anything on disk changes.
    let entry = entry_table(m, &p, &ext);
    let check = || -> Result<(), String> {
        let text = std::fs::read_to_string(conf::path_in(&home)).unwrap_or_default();
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("config: {e}"))?;
        if conf::find_mount(&doc, &p.name, &home).is_some() {
            return Err(format!("there is already a mount named '{}'", p.name));
        }
        conf::append_mount(&mut doc, entry.clone());
        Config::parse(&doc.to_string(), &home).map(|_| ())
    };
    if let Err(e) = check() {
        return fail(e);
    }

    // Take over the mount point: replace a symlink (the usual way of
    // pointing a cache at another drive), create it if missing.
    match std::fs::symlink_metadata(&mp) {
        Ok(md) if md.file_type().is_symlink() => {
            let target = std::fs::read_link(&mp).unwrap_or_default();
            if let Err(e) = std::fs::remove_file(&mp).and_then(|_| std::fs::create_dir(&mp)) {
                return fail(format!("replacing symlink {}: {e}", mp.display()));
            }
            println!(
                "{} was a symlink to {}; it is now a folder. Nothing in {} was touched.",
                mp.display(),
                target.display(),
                target.display()
            );
        }
        Ok(_) => {}
        Err(_) => {
            if let Err(e) = std::fs::create_dir_all(&mp) {
                return fail(format!("creating {}: {e}", mp.display()));
            }
        }
    }
    for dir in [&p.local, &p.state] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return fail(format!("creating {}: {e}", dir.display()));
        }
    }
    if p.default_local {
        crate::exclude_from_backups(&p.local);
    }
    let journal = match Journal::open(&p.state.join("journal.log")) {
        Ok(j) => j,
        Err(e) => return fail(format!("journal: {e}")),
    };
    let moved = match commands::adopt_into_local(&mp, &p.local, Some(&journal)) {
        Ok(n) => n,
        Err(e) => return fail(format!("moving existing contents: {e}")),
    };
    drop(journal);
    if let Err(e) = commands::remember_mountpoint(&p.state, &mp) {
        return fail(format!("writing state: {e}"));
    }
    let mut info_args = m.clone();
    info_args.external = Some(ext.clone());
    if let Err(e) = commands::write_mount_info(&p, &info_args) {
        return fail(format!("writing state: {e}"));
    }
    if let Err(e) = conf::edit(&home, |doc| {
        conf::append_mount(doc, entry);
        Ok(())
    }) {
        return fail(e);
    }

    println!("mount '{}' added:", p.name);
    println!("  mount point     {}", mp.display());
    println!(
        "  internal copy   {}{}",
        p.local.display(),
        if moved > 0 { format!(" ({moved} existing entries moved in)") } else { String::new() }
    );
    println!("  external        {}", ext.display());
    if let Some(l) = m.max_local {
        println!("  limit           {} MB (pinned files not counted)", l >> 20);
    }
    println!("  config          {}", conf::path_in(&home).display());
    println!("  log             {}", p.state.join("extstore.log").display());
    if moved > 0 {
        println!("the moved files are copied to the external drive in the background once it is mounted");
    }
    if a.no_start {
        println!("not started (--no-start); start it with: extstore start {}", p.name);
        return ExitCode::SUCCESS;
    }
    if !start {
        return ExitCode::SUCCESS;
    }
    start_and_report(&home, &p.name)
}

/// The `[[mount]]` table for `add`: only what differs from the defaults.
fn entry_table(m: &crate::MountArgs, p: &commands::Paths, ext: &Path) -> toml_edit::Table {
    let s = |x: &Path| x.to_string_lossy().into_owned();
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(p.name.clone());
    t["mountpoint"] = toml_edit::value(s(&p.mountpoint));
    t["external"] = toml_edit::value(s(ext));
    if let Some(u) = &m.external_uuid {
        t["external_uuid"] = toml_edit::value(external::fmt_uuid(u));
    }
    if let Some(l) = &m.local {
        t["local"] = toml_edit::value(s(&std::path::absolute(l).unwrap_or_else(|_| l.clone())));
    }
    if let Some(st) = &m.state {
        t["state"] = toml_edit::value(s(&std::path::absolute(st).unwrap_or_else(|_| st.clone())));
    }
    if let Some(l) = m.max_local {
        t["max_local"] = toml_edit::value(l as i64);
    }
    if m.min_free != config::parse_size(pins::DEFAULT_MIN_FREE).expect("default parses") {
        t["min_free"] = toml_edit::value(m.min_free as i64);
    }
    if m.evict_interval != 30 {
        t["evict_interval"] = toml_edit::value(m.evict_interval as i64);
    }
    if m.promote_after != 2 {
        t["promote_after"] = toml_edit::value(m.promote_after as i64);
    }
    if !m.options.is_empty() {
        let mut arr = toml_edit::Array::new();
        for o in &m.options {
            arr.push(o.as_str());
        }
        t["options"] = toml_edit::value(arr);
    }
    t
}

fn start_and_report(home: &Path, name: &str) -> ExitCode {
    match ask(home, Request::Start { name: name.into() }, Some(START_WAIT)) {
        Err(c) => c,
        Ok(None) => {
            println!(
                "the supervisor is not running; '{name}' mounts when it starts \
                 (`extstore agent install` starts it now and at every login)"
            );
            ExitCode::SUCCESS
        }
        Ok(Some(Reply::Ok)) => {
            println!("'{name}' is mounted");
            ExitCode::SUCCESS
        }
        Ok(Some(Reply::Error { message })) => fail(message),
        Ok(Some(r)) => fail(format!("unexpected answer: {r:?}")),
    }
}

// ------------------------------------------------------------------ start / stop / restart

pub fn start(a: NameArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    if let Err(e) = set_enabled(&home, &a.name, true) {
        return fail(e);
    }
    start_and_report(&home, &a.name)
}

pub fn stop(a: StopArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    match Config::load_default(&home) {
        Ok(c) if c.mount(&a.name).is_none() => return fail(format!("no mount named '{}' in the config", a.name)),
        Ok(_) => {}
        Err(e) => return fail(e),
    }
    match ask(&home, Request::Stop { name: a.name.clone(), force: a.force }, Some(STOP_WAIT)) {
        Err(c) => return c,
        Ok(None) => println!("the supervisor is not running"),
        Ok(Some(Reply::Ok)) => println!("'{}' is stopped", a.name),
        Ok(Some(Reply::Busy)) => {
            return fail(format!("'{}' is busy: files are open in it. Close them, or use --force", a.name));
        }
        Ok(Some(Reply::Error { message })) => return fail(message),
        Ok(Some(r)) => return fail(format!("unexpected answer: {r:?}")),
    }
    match set_enabled(&home, &a.name, false) {
        Ok(()) => {
            println!("it stays stopped until `extstore start {}`", a.name);
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

pub fn restart(a: NameArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    match ask(&home, Request::Restart { name: a.name.clone() }, Some(START_WAIT + STOP_WAIT)) {
        Err(c) => c,
        Ok(None) => fail("the supervisor is not running"),
        Ok(Some(Reply::Ok)) => {
            println!("'{}' restarted", a.name);
            ExitCode::SUCCESS
        }
        Ok(Some(Reply::Busy)) => fail(format!("'{}' is busy: files are open in it; it was not restarted", a.name)),
        Ok(Some(Reply::Error { message })) => fail(message),
        Ok(Some(r)) => fail(format!("unexpected answer: {r:?}")),
    }
}

pub fn reload() -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    match ask(&home, Request::Reload, Some(Duration::from_secs(30))) {
        Err(c) => c,
        Ok(None) => fail("the supervisor is not running"),
        Ok(Some(Reply::Reloaded { changes })) => {
            if changes.is_empty() {
                println!("reloaded; nothing changed");
            }
            for c in changes {
                println!("{c}");
            }
            ExitCode::SUCCESS
        }
        Ok(Some(Reply::Error { message })) => fail(format!("the config was not applied: {message}")),
        Ok(Some(r)) => fail(format!("unexpected answer: {r:?}")),
    }
}

// ------------------------------------------------------------------ remove

fn journal_pending(state: &Path) -> usize {
    std::fs::read(state.join("journal.log")).map(|v| v.iter().filter(|&&c| c == b'\n').count()).unwrap_or(0)
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / (1 << 20) as f64)
}

/// Make sure nothing is mounted at the mount point (the supervisor stopped
/// it, or it was never mounted). A stale mount is cleared; a live one that
/// is not ours is an error.
fn ensure_unmounted(m: &MountConf) -> Result<(), String> {
    match commands::mount_state(&m.mountpoint) {
        MountState::NotMounted => Ok(()),
        MountState::Stale => commands::clear_stale(&m.mountpoint).map_err(|e| format!("clearing a dead mount: {e}")),
        MountState::Live(from) => Err(format!("{} is still mounted ({from})", m.mountpoint.display())),
    }
}

pub fn remove(a: RemoveArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    let cfg = match Config::load_default(&home) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let Some(m) = cfg.mount(&a.name).cloned() else {
        return fail(format!("no mount named '{}' in the config", a.name));
    };
    let restore = !a.keep_data && m.restore_on_remove;
    if a.delete_external && !restore {
        return fail("--delete-external only makes sense when the data is moved back (not with --keep-data)");
    }
    let (local, state) = (m.local_dir(&home), m.state_dir(&home));

    if m.removing {
        println!("carrying on with an unfinished remove of '{}'", m.name);
    } else {
        let status = match ask(&home, Request::Status, Some(Duration::from_secs(10))) {
            Ok(s) => s,
            Err(c) => return c,
        };
        let running = match &status {
            Some(Reply::Status { mounts, .. }) => mounts.iter().any(|s| s.name == m.name && s.pid.is_some()),
            _ => false,
        };
        if restore {
            // 1. Everything must be reachable: the drive connected and
            //    every pending change on it.
            if let Some(ext) = &m.external {
                if !ext.is_dir() {
                    return fail(format!(
                        "the drive is not connected ({} is missing); connect it, or use --keep-data",
                        ext.display()
                    ));
                }
                if running {
                    println!("writing pending changes to the drive...");
                    match ask(&home, Request::Drain { name: m.name.clone() }, None) {
                        Err(c) => return c,
                        Ok(Some(Reply::Ok)) => {}
                        Ok(Some(Reply::DriveAbsent)) => {
                            return fail("the drive went away; connect it and try again, or use --keep-data");
                        }
                        Ok(Some(Reply::Error { message })) => return fail(message),
                        Ok(other) => return fail(format!("unexpected answer: {other:?}")),
                    }
                } else if journal_pending(&state) > 0 {
                    return fail(format!(
                        "{} change(s) are not on the drive yet and '{}' is not running to write them; \
                         start it (`extstore start {}`) and try again, or use --keep-data",
                        journal_pending(&state),
                        m.name,
                        m.name
                    ));
                }
                // 2. Room for the files that are only on the drive.
                let (n, need) = match restore::drive_only(&local, ext) {
                    Ok(x) => x,
                    Err(e) => return fail(format!("reading {}: {e}", ext.display())),
                };
                let free = restore::free_bytes(&local).unwrap_or(0);
                if need + m.min_free > free {
                    return fail(format!(
                        "not enough space: {n} file(s), {}, are only on the drive, and {} is free \
                         (keeping {} free); make room, or use --keep-data",
                        mb(need),
                        mb(free),
                        mb(m.min_free)
                    ));
                }
                println!("{n} file(s), {}, will be copied back from the drive", mb(need));
            }
        }
        // 3. Stop it.
        if running {
            match ask(&home, Request::Stop { name: m.name.clone(), force: false }, Some(STOP_WAIT)) {
                Err(c) => return c,
                Ok(Some(Reply::Ok)) => println!("unmounted {}", m.mountpoint.display()),
                Ok(Some(Reply::Busy)) => {
                    return fail(format!("files are open in {}; close them and try again", m.mountpoint.display()));
                }
                Ok(Some(Reply::Error { message })) => return fail(message),
                Ok(other) => return fail(format!("unexpected answer: {other:?}")),
            }
        }
        if let Err(e) = ensure_unmounted(&m) {
            return fail(e);
        }
        if restore
            && let Err(e) = conf::edit(&home, |doc| {
                let i = conf::find_mount(doc, &m.name, &home).ok_or("the mount vanished from the config")?;
                conf::mount_table(doc, i)["removing"] = toml_edit::value(true);
                Ok(())
            })
        {
            return fail(e);
        }
    }

    // 4. Move the data back.
    if restore {
        if let Err(e) = ensure_unmounted(&m) {
            return fail(e);
        }
        if let Err(e) = std::fs::create_dir_all(&m.mountpoint) {
            return fail(format!("{}: {e}", m.mountpoint.display()));
        }
        let ext = m.external.as_deref().filter(|e| e.is_dir());
        if m.external.is_some() && ext.is_none() {
            return fail("the drive is not connected; connect it and run `extstore remove` again to finish");
        }
        match restore::restore(&m.mountpoint, &local, ext) {
            Ok(t) => println!(
                "moved {} entries from the internal copy and copied {} file(s), {}, from the drive into {}",
                t.moved,
                t.copied,
                mb(t.copied_bytes),
                m.mountpoint.display()
            ),
            Err(e) => {
                return fail(format!(
                    "moving the data back stopped: {e}\nfix that and run `extstore remove {}` again to finish",
                    m.name
                ));
            }
        }
    }

    // 5. Forget it.
    if let Err(e) = conf::edit(&home, |doc| {
        if let Some(i) = conf::find_mount(doc, &m.name, &home) {
            conf::remove_mount(doc, i);
        }
        Ok(())
    }) {
        return fail(e);
    }
    let _ = ask(&home, Request::Forget { name: m.name.clone() }, Some(Duration::from_secs(10)));
    if restore {
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&local);
        let base = config::support_root(&home).join(&m.name);
        let _ = std::fs::remove_dir(&base); // only if empty
        match (&m.external, a.delete_external) {
            (Some(ext), true) => match std::fs::remove_dir_all(ext) {
                Ok(()) => println!("deleted {}", ext.display()),
                Err(e) => return fail(format!("deleting {}: {e}", ext.display())),
            },
            (Some(ext), false) => {
                println!("the drive folder {} was kept; delete it when you no longer need it", ext.display())
            }
            _ => {}
        }
        println!("'{}' removed; {} is an ordinary folder again", m.name, m.mountpoint.display());
    } else {
        println!("'{}' removed.", m.name);
        println!("  internal copy   {} (left in place)", local.display());
        if let Some(ext) = &m.external {
            println!("  external        {} (left in place; evicted files live only there)", ext.display());
        }
        println!("{} is now an ordinary empty folder.", m.mountpoint.display());
    }
    ExitCode::SUCCESS
}

// ------------------------------------------------------------------ status

#[derive(serde::Serialize)]
struct StatusOut {
    name: String,
    mountpoint: String,
    enabled: bool,
    mounted: bool,
    external: Option<String>,
    drive_connected: Option<bool>,
    internal: String,
    /// From the mount's running total (`usage.rs`): live through the
    /// supervisor, else as last saved; `None` until first counted.
    internal_bytes: Option<u64>,
    internal_files: Option<u64>,
    /// The saved numbers are from a run that did not unmount cleanly.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    internal_unclean: bool,
    max_local: Option<u64>,
    pending: u64,
    log: String,
    /// From the supervisor, when it is running.
    supervisor: Option<MountStatus>,
}

pub fn status(a: StatusArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(c) => return c,
    };
    let (live, config_error): (Option<Vec<MountStatus>>, Option<String>) =
        match ask(&home, Request::Status, Some(Duration::from_secs(10))) {
            Ok(Some(Reply::Status { mounts, config_error })) => (Some(mounts), config_error),
            Ok(_) => (None, None),
            Err(c) => return c,
        };
    let cfg = match Config::load_default(&home) {
        Ok(c) => c,
        // A broken config file: still show what the supervisor is running.
        Err(e) => match live {
            Some(mounts) if !a.json => {
                println!("supervisor: running");
                println!("config:     NOT APPLIED, the mounts run with the last valid one: {e}");
                for s in mounts.iter().filter(|s| a.name.as_ref().is_none_or(|n| *n == s.name)) {
                    println!("{}", s.name);
                    println!(
                        "  state           {}{}",
                        s.state,
                        s.pid.map(|p| format!(", pid {p}")).unwrap_or_default()
                    );
                    println!("  mount point     {}", s.mountpoint);
                }
                return ExitCode::SUCCESS;
            }
            _ => return fail(e),
        },
    };
    let mounts: Vec<&MountConf> = cfg.mounts.iter().filter(|m| a.name.as_ref().is_none_or(|n| *n == m.name)).collect();
    if let Some(n) = &a.name
        && mounts.is_empty()
    {
        return fail(format!("no mount named '{n}' in the config"));
    }
    let out: Vec<StatusOut> = mounts
        .iter()
        .map(|m| {
            let (local, state) = (m.local_dir(&home), m.state_dir(&home));
            let sup = live.as_ref().and_then(|l| l.iter().find(|s| s.name == m.name).cloned());
            // The size is never counted here: walking a large cache took
            // minutes. Live numbers first, then the saved ones.
            let saved = crate::usage::read(&state);
            let (bytes, files, unclean) = match sup.as_ref().map(|s| (s.local_bytes, s.local_files)) {
                Some((Some(b), f)) => (Some(b), f.or(saved.map(|s| s.files)), false),
                _ => match saved {
                    Some(s) => (Some(s.bytes), Some(s.files), !s.clean),
                    None => (None, None, false),
                },
            };
            StatusOut {
                name: m.name.clone(),
                mountpoint: m.mountpoint.to_string_lossy().into_owned(),
                enabled: m.enabled,
                mounted: matches!(commands::mount_state(&m.mountpoint), MountState::Live(f) if f == format!("extstore:{}", m.name)),
                external: m.external.as_ref().map(|e| e.to_string_lossy().into_owned()),
                drive_connected: m.external.as_ref().map(|e| e.is_dir()),
                internal: local.to_string_lossy().into_owned(),
                internal_bytes: bytes,
                internal_files: files,
                internal_unclean: unclean,
                max_local: m.max_local,
                pending: journal_pending(&state) as u64,
                log: state.join("extstore.log").to_string_lossy().into_owned(),
                supervisor: sup,
            }
        })
        .collect();

    if a.json {
        println!("{}", serde_json::to_string_pretty(&out).expect("status serializes"));
        return ExitCode::SUCCESS;
    }
    let agent_path = agent::plist_path(&home);
    let runs = agent::read_args(&agent_path)
        .ok()
        .and_then(|a| a.first().cloned())
        .map(|exe| {
            let missing =
                if Path::new(&exe).exists() { "" } else { ", which is missing: run `extstore agent install` again" };
            format!(", runs {exe}{missing}")
        })
        .unwrap_or_default();
    let agent_state = match (agent_path.exists(), agent::is_loaded()) {
        (true, true) => format!("agent loaded{runs}"),
        (true, false) => format!("agent installed but not loaded{runs}"),
        (false, true) => "agent loaded but its plist is gone".to_string(),
        (false, false) => "no agent: `extstore agent install` starts it at login".to_string(),
    };
    match &live {
        Some(_) => println!("supervisor: running ({agent_state})"),
        None => println!("supervisor: not running ({agent_state})"),
    }
    if let Some(e) = &config_error {
        println!("config:     NOT APPLIED, the mounts run with the last valid one: {e}");
    }
    if out.is_empty() {
        println!("no mounts in {}", conf::path_in(&home).display());
    }
    for (o, m) in out.iter().zip(&mounts) {
        let state = match &o.supervisor {
            Some(s) => {
                let mut t = s.state.clone();
                if let Some(pid) = s.pid {
                    t += &format!(", pid {pid}");
                }
                if let Some(u) = s.uptime_secs {
                    t += &format!(", up {u}s");
                }
                if let Some(d) = &s.detail {
                    t += &format!(" ({d})");
                }
                t
            }
            None if !o.enabled => "disabled".into(),
            None => "-".into(),
        };
        println!("{}", o.name);
        println!("  state           {state}");
        println!("  mount point     {}  (mounted: {})", o.mountpoint, if o.mounted { "yes" } else { "no" });
        if let Some(e) = &o.external {
            let c = if o.drive_connected == Some(true) { "connected" } else { "not connected" };
            println!("  external        {e}  ({c})");
        }
        let limit = o.max_local.map(|l| format!(" of {} MB limit", l >> 20)).unwrap_or_default();
        let size = match (o.internal_bytes, o.internal_files) {
            (Some(b), Some(f)) => format!("{f} files, {} MB{limit}", b >> 20),
            (Some(b), None) => format!("{} MB{limit}", b >> 20),
            _ if o.mounted => "still being counted".into(),
            _ => "not counted yet: counted when it is next mounted".into(),
        };
        let unclean = if o.internal_unclean && !o.mounted {
            "; saved before an unclean exit, recounted when it is next mounted"
        } else {
            ""
        };
        println!("  internal copy   {}  ({size}{unclean})", o.internal);
        println!("  pending         {} change(s) not yet on the drive", o.pending);
        let (local, state) = (m.local_dir(&home), m.state_dir(&home));
        if let Some(s) = crate::pincmd::summary(&state, &local, m.external.as_deref()) {
            println!("  pins            {s}");
        }
        println!("  log             {}", o.log);
    }
    ExitCode::SUCCESS
}
