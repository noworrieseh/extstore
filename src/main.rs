// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

mod adopt;
mod agent;
mod commands;
mod conf;
mod config;
mod control;
mod daemon;
mod darwin;
mod diskarb;
mod external;
mod fs;
mod fuse_sys;
mod handle;
mod journal;
mod logfile;
mod lru;
mod manage;
mod ops;
mod pincmd;
mod pins;
mod protocol;
mod restore;
mod supervised;
mod union;
mod usage;
mod writeback;

use std::ffi::CString;
use std::os::raw::c_char;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use commands::MountState;

/// Layered cache filesystem: serves a directory from the internal drive,
/// backed by a directory on an external drive that may come and go.
///
/// `extstore [OPTIONS] MOUNTPOINT` (or `extstore mount ...`) mounts;
/// `extstore setup` moves an existing folder in and installs a LaunchAgent
/// that mounts it at login.
///
/// By default the internal copy of a mount named NAME lives in
/// ~/Library/Application Support/extstore/NAME/data and extstore's own
/// bookkeeping in .../NAME/state.
#[derive(Parser, Debug)]
#[command(version, about, args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    #[command(flatten)]
    mount: MountArgs,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Mount (the same as giving no subcommand).
    Mount(MountArgs),
    /// Take over a folder: move its contents into the internal copy, add it
    /// to config.toml and, if the supervisor is running, mount it.
    Add(AddArgs),
    /// `add`, plus installing and starting the LaunchAgent that runs the
    /// supervisor at login, if it is not installed yet.
    Setup(SetupArgs),
    /// The LaunchAgent that runs the supervisor (`extstore daemon`) at login.
    Agent(AgentArgs),
    /// Stop a mount and take it out of the config. By default its data is
    /// moved back into the mount point (internal copy plus everything only
    /// on the drive), so the folder is as it was before `add`.
    Remove(RemoveArgs),
    /// Start a mount (and enable it in the config).
    Start(NameArgs),
    /// Stop a mount (and disable it in the config until `start`).
    Stop(StopArgs),
    /// Stop and start a mount, e.g. to run a newly installed binary.
    Restart(NameArgs),
    /// Show the configured mounts and their state.
    Status(StatusArgs),
    /// Make the supervisor re-read config.toml now (it also notices edits
    /// on its own, and on SIGHUP). Only mounts whose entry changed are
    /// started, stopped or restarted.
    Reload,
    /// Always keep files or folders on the internal drive (the same as
    /// `xattr -w org.extstore.pinned 1 PATH`). A pinned folder covers
    /// everything below it, including files created later. Pinned files are
    /// never evicted and do not count toward --max-local.
    Pin(PinArgs),
    /// Remove pins (the same as `xattr -d org.extstore.pinned PATH`).
    Unpin(PinArgs),
    /// List pins: their size on the internal drive and what is still to be
    /// copied in from the external drive.
    Pins(PinsArgs),
    /// Run the supervisor: mount everything in config.toml, each as its own
    /// process, and restart mounts that crash (what the LaunchAgent runs).
    Daemon(DaemonArgs),
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    /// Configuration file [default: ~/Library/Application Support/extstore/config.toml].
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

#[derive(Args, Debug, Clone)]
pub struct MountArgs {
    /// Name of this mount (default: derived from the mount point,
    /// e.g. ~/.cache -> "cache").
    #[arg(long, value_name = "NAME", value_parser = config::parse_name)]
    pub name: Option<String>,

    /// Internal backing directory [default: .../extstore/NAME/data].
    #[arg(long, value_name = "DIR")]
    pub local: Option<PathBuf>,

    /// Directory for extstore's state [default: .../extstore/NAME/state].
    #[arg(long, value_name = "DIR")]
    pub state: Option<PathBuf>,

    /// Backing directory on the external drive (e.g. /Volumes/External/cache).
    /// May be unplugged.
    #[arg(long, value_name = "DIR")]
    pub external: Option<PathBuf>,

    /// Only accept the external drive if its volume UUID matches
    /// (see `diskutil info`). Without it, the first volume seen is trusted
    /// and remembered in the state directory.
    #[arg(long, value_name = "UUID", value_parser = external::parse_uuid)]
    pub external_uuid: Option<[u8; 16]>,

    /// Limit for data kept on the internal drive, e.g. 20G. Least recently
    /// used files that are already on the external drive are removed from
    /// the internal copy to stay under it. Without it nothing is removed.
    #[arg(long, value_name = "SIZE", value_parser = config::parse_size)]
    pub max_local: Option<u64>,

    /// Keep at least this much free on the internal drive when copying
    /// pinned files in from the external drive.
    #[arg(long, value_name = "SIZE", value_parser = config::parse_size, default_value = pins::DEFAULT_MIN_FREE)]
    pub min_free: u64,

    /// Seconds between checks of the limit (it is also checked after
    /// writes).
    #[arg(long, value_name = "SECS", default_value_t = 30)]
    pub evict_interval: u64,

    /// Copy a file that is only on the external drive to the internal copy
    /// after it has been opened this many times (0 = never). Needs
    /// --max-local; files over a tenth of the limit are never copied.
    #[arg(long, value_name = "N", default_value_t = 2)]
    pub promote_after: u32,

    /// Stay in the foreground (use this under launchd).
    #[arg(short, long)]
    pub foreground: bool,

    /// Print libfuse request tracing (implies --foreground).
    #[arg(short, long)]
    pub debug: bool,

    /// Extra mount options passed to macFUSE, e.g. `-o backend=fskit`.
    #[arg(short = 'o', value_name = "OPT[,OPT...]")]
    pub options: Vec<String>,

    /// Where to mount (e.g. ~/.cache).
    #[arg(required = true)]
    mountpoint: Option<PathBuf>,
}

impl MountArgs {
    /// Always present: clap requires it whenever MountArgs is in use.
    pub fn mountpoint(&self) -> &Path {
        self.mountpoint.as_deref().expect("mount point is required")
    }
}

#[derive(Args, Debug)]
pub struct AddArgs {
    #[command(flatten)]
    pub mount: MountArgs,

    /// Add it to the config but do not mount it now.
    #[arg(long)]
    pub no_start: bool,
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    #[command(flatten)]
    pub add: AddArgs,

    /// Write the LaunchAgent but do not load it (no launchctl).
    #[arg(long)]
    pub no_load: bool,
}

#[derive(Args, Debug)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub cmd: AgentCmd,
}

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Write ~/Library/LaunchAgents/local.extstore.plist and load it.
    Install {
        /// Write it but do not load it.
        #[arg(long)]
        no_load: bool,
    },
    /// Unload it (the supervisor stops every mount) and delete it.
    Uninstall {
        /// Only delete the file; do not call launchctl.
        #[arg(long)]
        no_load: bool,
    },
    /// Restart the supervisor, e.g. after installing a new binary.
    Restart,
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    /// Name of the mount (see `extstore status`).
    pub name: String,

    /// Leave the data where it is (internal copy and drive folder) and the
    /// mount point empty, instead of moving it back.
    #[arg(long)]
    pub keep_data: bool,

    /// After moving the data back, delete the mount's folder on the drive.
    #[arg(long)]
    pub delete_external: bool,
}

#[derive(Args, Debug)]
pub struct NameArgs {
    /// Name of the mount (see `extstore status`).
    pub name: String,
}

#[derive(Args, Debug)]
pub struct StopArgs {
    /// Name of the mount (see `extstore status`).
    pub name: String,

    /// Stop even if files are open in it (they will fail).
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Only this mount.
    pub name: Option<String>,

    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct PinArgs {
    /// Files or folders inside an extstore mount (they need not exist yet).
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// State folder of the mount, if it is not in the default location and
    /// is not in the config.
    #[arg(long, value_name = "DIR")]
    pub state: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PinsArgs {
    /// A mount's name, mount point, or a folder in it (only pins there are
    /// listed). Default: every mount.
    pub target: Option<String>,

    /// State folder of the mount, if it is not in the default location and
    /// is not in the config.
    #[arg(long, value_name = "DIR")]
    pub state: Option<PathBuf>,

    /// Print only the pinned paths (absolute), one per line.
    #[arg(long)]
    pub paths: bool,

    /// With --paths: separate paths with NUL instead of newlines.
    #[arg(short = '0', long = "null", requires = "paths")]
    pub null: bool,

    /// Print the listing as JSON.
    #[arg(long, conflicts_with = "paths")]
    pub json: bool,

    /// Remove pins whose path exists on neither drive (the external drive
    /// must be connected).
    #[arg(long, conflicts_with_all = ["paths", "json"])]
    pub prune: bool,
}

/// Exclude `dir` from Time Machine (sticky, like `tmutil addexclusion`).
pub fn exclude_from_backups(dir: &Path) {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return };
    if let Err(e) = darwin::exclude_from_backups(&c) {
        log::warn!("cannot exclude {} from Time Machine: {}", dir.display(), std::io::Error::from_raw_os_error(e));
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(Cmd::Daemon(a)) = cli.cmd {
        // The supervisor sets up its own (rotated) log.
        return daemon::run(a);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match cli.cmd {
        Some(Cmd::Daemon(_)) => unreachable!(),
        None => run_mount(cli.mount),
        Some(Cmd::Mount(a)) => run_mount(a),
        Some(Cmd::Add(a)) => manage::add(a),
        Some(Cmd::Setup(a)) => manage::setup(a),
        Some(Cmd::Agent(a)) => manage::agent(a),
        Some(Cmd::Remove(a)) => manage::remove(a),
        Some(Cmd::Start(a)) => manage::start(a),
        Some(Cmd::Stop(a)) => manage::stop(a),
        Some(Cmd::Restart(a)) => manage::restart(a),
        Some(Cmd::Status(a)) => manage::status(a),
        Some(Cmd::Reload) => manage::reload(),
        Some(Cmd::Pin(a)) => pincmd::pin(a, true),
        Some(Cmd::Unpin(a)) => pincmd::pin(a, false),
        Some(Cmd::Pins(a)) => pincmd::pins(a),
    }
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::FAILURE
}

/// The mount cannot start as configured; retrying will not help.
fn fail_config(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::from(protocol::EXIT_CONFIG)
}

/// The mount cannot start yet (mount point busy or still mounted).
fn fail_later(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("extstore: {msg}");
    ExitCode::from(protocol::EXIT_TEMPFAIL)
}

fn run_mount(cli: MountArgs) -> ExitCode {
    // Before anything starts a thread: it edits the environment.
    let supervisor_fd = match supervised::take_fd() {
        Ok(fd) => fd,
        Err(e) => return fail_config(e),
    };
    let home = match commands::home() {
        Ok(h) => h,
        Err(e) => return fail_config(e),
    };
    let mp = match commands::absolute(cli.mountpoint()) {
        Ok(p) => p,
        Err(e) => return fail_config(format!("{}: {e}", cli.mountpoint().display())),
    };
    match commands::mount_state(&mp) {
        MountState::NotMounted => {}
        MountState::Stale => {
            // Left behind by a crashed instance (e.g. before launchd
            // restarted us).
            match commands::clear_stale(&mp) {
                Ok(()) => log::warn!("cleared a dead mount at {} left by an earlier run", mp.display()),
                Err(e) => return fail_later(format!("{} is a dead mount and cannot be cleared: {e}", mp.display())),
            }
        }
        MountState::Live(from) => return fail_later(format!("{} is already mounted ({from})", mp.display())),
    }
    let mountpoint = match mp.canonicalize() {
        Ok(p) if p.is_dir() => p,
        _ => return fail_config(format!("mount point {} is not a directory", cli.mountpoint().display())),
    };
    let p = commands::resolve(&cli, &home, mountpoint.clone());
    let name = p.name.clone();

    for dir in [&p.local, &p.state] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return fail_config(format!("cannot create {}: {e}", dir.display()));
        }
    }
    let local_c = p.local.canonicalize().unwrap_or_else(|_| p.local.clone());
    if local_c.starts_with(&mountpoint) || mountpoint.starts_with(&local_c) {
        return fail_config("the local directory and the mount point must not contain each other");
    }
    if p.default_local {
        // Cached bulk data does not belong in hourly backups; the state
        // directory (journal) stays backed up.
        exclude_from_backups(&p.local);
    }

    // Files in the mount point were written while we were not mounted
    // (tools keep using ~/.cache regardless). Adopt them if this is our mount
    // point; refuse to hide the contents of a folder we do not know.
    let non_empty = std::fs::read_dir(&mountpoint).map(|mut d| d.next().is_some()).unwrap_or(false);
    let known = commands::is_known_mountpoint(&p.state, &mountpoint);
    if non_empty && !known {
        return fail_config(format!(
            "{} is not empty; use `extstore setup` to move its contents in, or empty it",
            mountpoint.display()
        ));
    }
    if let Err(e) = commands::remember_mountpoint(&p.state, &mountpoint) {
        return fail(format!("writing state: {e}"));
    }
    if let Err(e) = commands::write_mount_info(&p, &cli) {
        return fail(format!("writing state: {e}"));
    }
    log::info!("mount '{name}' at {} (local {}, state {})", mountpoint.display(), p.local.display(), p.state.display());

    if cli.max_local.is_some() && cli.external.is_none() {
        return fail_config("--max-local needs --external (evicted files must have somewhere to live)");
    }
    if let Some(fd) = supervisor_fd
        && let Err(e) = supervised::attach(fd, &mountpoint, &p.state.join("extstore.log"))
    {
        return fail(format!("supervisor socket: {e}"));
    }
    let cache =
        lru::Cache::new(cli.max_local, std::time::Duration::from_secs(cli.evict_interval.max(1)), cli.promote_after);
    let pins = pins::Pins::open(&p.state, cli.min_free);
    let fs_state = match fs::ExtStore::new(&p.local, cli.external.as_deref(), cli.external_uuid, &p.state, cache, pins)
    {
        Ok(s) => s,
        Err(e) => return fail_config(format!("local dir {}: {e}", p.local.display())),
    };
    if non_empty {
        match commands::adopt_into_local(&mountpoint, &p.local, fs_state.journal.as_ref()) {
            Ok(n) => {
                log::info!(
                    "moved {n} entries written to {} while it was not mounted into the internal copy",
                    mountpoint.display()
                );
                if n > 0 {
                    fs_state.usage.invalidate();
                }
            }
            Err(e) => return fail(format!("moving stray files out of {}: {e}", mountpoint.display())),
        }
    }
    if let Some(ext) = &fs_state.external {
        ext.refresh();
    } else {
        log::info!("no --external given: plain passthrough");
    }
    fs::install(fs_state);

    // argv for fuse_main: prog, mountpoint, options.
    let mut args: Vec<CString> = vec![
        CString::new("extstore").unwrap(),
        CString::new(mountpoint.as_os_str().as_bytes()).expect("mount point contains NUL"),
        CString::new("-o").unwrap(),
        CString::new(format!("fsname=extstore:{name},volname={name}")).unwrap(),
    ];
    for o in &cli.options {
        args.push(CString::new("-o").unwrap());
        args.push(CString::new(o.as_str()).expect("option contains NUL"));
    }
    if cli.foreground || cli.debug {
        args.push(CString::new("-f").unwrap());
    }
    if cli.debug {
        args.push(CString::new("-d").unwrap());
    }
    let mut argv: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr() as *mut c_char).collect();
    argv.push(std::ptr::null_mut());

    // Modes from the kernel already have the caller's umask applied.
    unsafe { libc::umask(0) };

    let ops = ops::operations();
    let rc =
        unsafe { fuse_sys::extstore_fuse_main((argv.len() - 1) as _, argv.as_mut_ptr(), &ops, std::ptr::null_mut()) };
    if rc == 0 { ExitCode::SUCCESS } else { ExitCode::from(rc.clamp(1, 255) as u8) }
}
