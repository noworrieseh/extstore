//! `extstore setup`, `remove` and `status`, plus helpers shared with mount.

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::adopt::adopt;
use crate::journal::Journal;
use crate::{MountArgs, RemoveArgs, SetupArgs, StatusArgs, agent, config, external};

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
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENXIO) | Some(libc::ENOTCONN) | Some(libc::EIO)) => MountState::Stale,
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
    if unsafe { libc::unmount(c.as_ptr(), libc::MNT_FORCE) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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

/// Command line the agent runs for this mount.
fn agent_args(a: &MountArgs, p: &Paths, external: &Path) -> io::Result<Vec<String>> {
    let s = |x: &Path| x.to_string_lossy().into_owned();
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut v = vec![s(&exe), "--name".into(), p.name.clone()];
    if !p.default_local {
        v.extend(["--local".into(), s(&absolute(&p.local)?)]);
    }
    if a.state.is_some() {
        v.extend(["--state".into(), s(&absolute(&p.state)?)]);
    }
    v.extend(["--external".into(), s(external)]);
    if let Some(u) = &a.external_uuid {
        v.extend(["--external-uuid".into(), external::fmt_uuid(u)]);
    }
    if let Some(m) = a.max_local {
        v.extend(["--max-local".into(), m.to_string()]);
    }
    v.extend(["--evict-interval".into(), a.evict_interval.to_string()]);
    v.extend(["--promote-after".into(), a.promote_after.to_string()]);
    v.extend(["--min-free".into(), a.min_free.to_string()]);
    for o in &a.options {
        v.extend(["-o".into(), o.clone()]);
    }
    v.extend(["-f".into(), s(&p.mountpoint)]);
    Ok(v)
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::FAILURE
}

pub fn setup(a: SetupArgs) -> ExitCode {
    let m = &a.mount;
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let Some(ext) = &m.external else { return fail("setup needs --external DIR") };
    let ext = match std::path::absolute(ext) {
        Ok(e) => e,
        Err(e) => return fail(format!("{}: {e}", ext.display())),
    };
    let mp = match absolute(m.mountpoint()) {
        Ok(p) => p,
        Err(e) => return fail(format!("{}: {e}", m.mountpoint().display())),
    };
    match mount_state(&mp) {
        MountState::NotMounted => {}
        MountState::Stale => return fail(format!("{} is a dead mount; run `umount -f {}` first", mp.display(), mp.display())),
        MountState::Live(from) => return fail(format!("{} is mounted ({from}); unmount it first", mp.display())),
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
        Ok(md) if md.is_dir() => {}
        Ok(_) => return fail(format!("{} exists and is not a folder", mp.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Err(e) = std::fs::create_dir_all(&mp) {
                return fail(format!("creating {}: {e}", mp.display()));
            }
        }
        Err(e) => return fail(format!("{}: {e}", mp.display())),
    }
    let mp = mp.canonicalize().unwrap_or(mp);
    let p = resolve(m, &home, mp.clone());

    for dir in [&p.local, &p.state] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return fail(format!("creating {}: {e}", dir.display()));
        }
    }
    let local_c = p.local.canonicalize().unwrap_or_else(|_| p.local.clone());
    if local_c.starts_with(&mp) || mp.starts_with(&local_c) {
        return fail("the local directory and the mount point must not contain each other");
    }
    if p.default_local {
        crate::exclude_from_backups(&p.local);
    }

    let journal = match Journal::open(&p.state.join("journal.log")) {
        Ok(j) => j,
        Err(e) => return fail(format!("journal: {e}")),
    };
    let moved = match adopt_into_local(&mp, &p.local, Some(&journal)) {
        Ok(n) => n,
        Err(e) => return fail(format!("moving existing contents: {e}")),
    };
    if let Err(e) = remember_mountpoint(&p.state, &mp) {
        return fail(format!("writing state: {e}"));
    }
    let mut info_args = m.clone();
    info_args.external = Some(ext.clone());
    if let Err(e) = write_mount_info(&p, &info_args) {
        return fail(format!("writing state: {e}"));
    }

    let args = match agent_args(m, &p, &ext) {
        Ok(a) => a,
        Err(e) => return fail(format!("agent arguments: {e}")),
    };
    let plist = agent::plist_path(&home, &p.name);
    if let Err(e) = agent::write_plist(&plist, &p.name, &args, &p.state.join("extstore.log")) {
        return fail(format!("writing {}: {e}", plist.display()));
    }

    println!("mount '{}' set up:", p.name);
    println!("  mount point     {}", mp.display());
    println!("  internal copy   {}{}", p.local.display(), if moved > 0 { format!(" ({moved} existing entries moved in)") } else { String::new() });
    println!("  external        {}", ext.display());
    if let Some(l) = m.max_local {
        println!("  limit           {} MB (pinned files not counted)", l >> 20);
    }
    println!("  min free        {} MB (when copying pinned files in)", m.min_free >> 20);
    println!("  agent           {}", plist.display());
    println!("  log             {}", p.state.join("extstore.log").display());
    if a.no_load {
        println!("not started (--no-load); start it with: launchctl bootstrap gui/$(id -u) {}", plist.display());
    } else {
        match agent::load(&plist) {
            Ok(()) => println!("started; it will also start at login"),
            Err(e) => return fail(format!("launchctl bootstrap: {e}")),
        }
    }
    if moved > 0 {
        println!("the moved files are copied to the external drive in the background once it is mounted");
    }
    ExitCode::SUCCESS
}

pub fn remove(a: RemoveArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let plist = agent::plist_path(&home, &a.name);
    let args = match agent::read_args(&plist) {
        Ok(v) => v,
        Err(e) => return fail(format!("no agent for '{}' ({}: {e})", a.name, plist.display())),
    };
    let mp = PathBuf::from(args.last().cloned().unwrap_or_default());
    if !a.no_load {
        if let Err(e) = agent::unload(&a.name) {
            eprintln!("extstore: launchctl bootout: {e} (continuing)");
        }
    }
    match mount_state(&mp) {
        MountState::Live(from) if from.starts_with("extstore") => {
            let c = CString::new(mp.as_os_str().as_bytes()).unwrap();
            if unsafe { libc::unmount(c.as_ptr(), 0) } != 0 {
                return fail(format!("unmounting {}: {} (close what is using it and retry)", mp.display(), io::Error::last_os_error()));
            }
            // The daemon exits on its own once unmounted.
            println!("unmounted {}", mp.display());
        }
        MountState::Stale => {
            let _ = clear_stale(&mp);
        }
        _ => {}
    }
    if let Err(e) = std::fs::remove_file(&plist) {
        return fail(format!("removing {}: {e}", plist.display()));
    }
    let p = resolve_from_args(&home, &args);
    println!("agent '{}' removed.", a.name);
    println!("  internal copy   {} (left in place)", p.local.display());
    if let Some(ext) = agent::arg_value(&args, "--external") {
        println!("  external        {ext} (left in place; evicted files live only there)");
    }
    println!("{} is now an ordinary empty folder.", mp.display());
    ExitCode::SUCCESS
}

/// Paths of an installed agent, from its arguments.
pub fn resolve_from_args(home: &Path, args: &[String]) -> Paths {
    let name = agent::arg_value(args, "--name").unwrap_or("").to_string();
    let base = config::support_root(home).join(&name);
    let local = agent::arg_value(args, "--local").map(PathBuf::from);
    Paths {
        default_local: local.is_none(),
        local: local.unwrap_or_else(|| base.join("data")),
        state: agent::arg_value(args, "--state").map(PathBuf::from).unwrap_or_else(|| base.join("state")),
        mountpoint: PathBuf::from(args.last().cloned().unwrap_or_default()),
        name,
    }
}

fn allocated(dir: &Path) -> (u64, u64) {
    let (mut bytes, mut files) = (0, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                bytes += md.blocks() * 512;
                files += 1;
            }
        }
    }
    (bytes, files)
}

pub fn status(a: StatusArgs) -> ExitCode {
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let dir = home.join("Library/LaunchAgents");
    let names: Vec<String> = match &a.name {
        Some(n) => vec![n.clone()],
        None => std::fs::read_dir(&dir)
            .map(|rd| {
                let mut v: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| {
                        let f = e.file_name().to_string_lossy().into_owned();
                        f.strip_prefix("local.extstore.")?.strip_suffix(".plist").map(str::to_string)
                    })
                    .collect();
                v.sort();
                v
            })
            .unwrap_or_default(),
    };
    if names.is_empty() {
        println!("no extstore agents in {}", dir.display());
        return ExitCode::SUCCESS;
    }
    let mut ok = true;
    for name in names {
        let plist = agent::plist_path(&home, &name);
        let args = match agent::read_args(&plist) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{name}: cannot read {}: {e}", plist.display());
                ok = false;
                continue;
            }
        };
        let p = resolve_from_args(&home, &args);
        let mounted = match mount_state(&p.mountpoint) {
            MountState::Live(from) if from == format!("extstore:{name}") => "yes".to_string(),
            MountState::Live(from) => format!("no ({from} is mounted there)"),
            MountState::Stale => "dead mount (daemon crashed?)".to_string(),
            MountState::NotMounted => "no".to_string(),
        };
        let ext = agent::arg_value(&args, "--external").unwrap_or("-");
        let drive = if Path::new(ext).is_dir() { "connected" } else { "not connected" };
        let pending = std::fs::read(p.state.join("journal.log")).map(|v| v.iter().filter(|&&c| c == b'\n').count()).unwrap_or(0);
        let (bytes, files) = allocated(&p.local);
        let limit = agent::arg_value(&args, "--max-local")
            .and_then(|s| s.parse::<u64>().ok())
            .map(|l| format!(" of {} MB limit", l >> 20))
            .unwrap_or_default();
        println!("{name}");
        println!("  mount point     {}  (mounted: {mounted})", p.mountpoint.display());
        println!("  external        {ext}  ({drive})");
        println!("  internal copy   {}  ({files} files, {} MB{limit})", p.local.display(), bytes >> 20);
        println!("  pending         {pending} change(s) not yet on the drive");
        if let Some(s) = crate::pincmd::summary(&p.state, &p.local, Some(Path::new(ext))) {
            println!("  pins            {s}");
        }
        println!("  agent           {}", plist.display());
        println!("  log             {}", p.state.join("extstore.log").display());
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
