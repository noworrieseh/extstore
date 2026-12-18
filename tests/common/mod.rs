// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Test harness for mount-level tests.
//!
//! Each test gets its own directory `testdata/<name>/` inside the project:
//!
//! ```text
//! testdata/<name>/
//!   drive.sparseimage     the fake external drive (APFS, created per test)
//!   drive/                where the image is mounted (not /Volumes)
//!   local/  state/        extstore's internal tree and state
//!   mnt/                  the extstore mount
//!   home/                 fake $HOME for default-layout tests
//!   extstore*.log         daemon output
//! ```
//!
//! Nothing outside the project directory is touched. Everything is unmounted
//! and removed when the fixture is dropped (set `EXTSTORE_KEEP=1` to keep
//! the directory). Tests skip themselves when macFUSE is not installed or
//! `EXTSTORE_SKIP_MOUNT_TESTS` is set; a skipped test is reported as passed.
//! With `EXTSTORE_REQUIRE_MOUNT_TESTS=1` (as `make test` sets), a missing
//! macFUSE fails the test instead.

#![allow(dead_code)]

use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Logged by the mount when the drive goes away / becomes usable.
pub const DRIVE_LOST: &str = "external drive not available";
pub const DRIVE_FOUND: &str = "external drive connected";
/// Progress markers the mount logs for tests (target `progress`, debug).
pub const EVICT_PASS: &str = "eviction pass done";
pub const PINNER_PASS: &str = "pinner pass done";

pub const BIN: &str = env!("CARGO_BIN_EXE_extstore");

/// Mount point of the filesystem containing `p`, if `p` exists.
pub fn mount_root(p: &Path) -> Option<PathBuf> {
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let m = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(m.to_bytes())))
}

/// True if something is mounted exactly at `p`.
pub fn is_mounted(p: &Path) -> bool {
    mount_root(p).as_deref() == Some(p)
}

fn run(cmd: &mut Command) -> bool {
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// Attach `image` at `mountpoint` (retrying briefly).
pub fn hdi_attach(mountpoint: &Path, image: &Path) -> bool {
    for _ in 0..5 {
        if run(Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nobrowse", "-noverify", "-quiet", "-mountpoint"])
            .arg(mountpoint)
            .arg(image))
            && is_mounted(mountpoint)
        {
            return true;
        }
        sleep(Duration::from_millis(500));
    }
    false
}

/// Whole-disk devices (`/dev/diskN`) of attached images whose file is
/// under `root`, mounted or not.
pub fn images_under(root: &Path) -> Vec<String> {
    let Ok(out) = Command::new("/usr/bin/hdiutil").arg("info").output() else { return Vec::new() };
    // With the trailing slash, so that `testdata/wb-offline` does not take
    // `testdata/wb-offline-dirmove`'s images with it.
    let root = format!("{}/", root.to_string_lossy().trim_end_matches('/'));
    let mut devs = Vec::new();
    let mut ours = false;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(path) = line.strip_prefix("image-path") {
            let path = path.trim_start_matches([' ', ':']);
            ours = path.starts_with(&root);
        } else if ours && line.starts_with("/dev/disk") {
            devs.push(line.split_whitespace().next().unwrap().to_string());
            ours = false; // the first device listed is the whole disk
        }
    }
    devs
}

/// Force-detach whatever is attached at `mountpoint` ("yank the cable").
pub fn hdi_force_detach(mountpoint: &Path) -> bool {
    run(Command::new("/usr/bin/hdiutil").args(["detach", "-quiet", "-force"]).arg(mountpoint))
}

/// Small deterministic PRNG (xorshift64*), so failures can be replayed
/// from the printed seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in 0..n (n > 0).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// Seed from `var`, or from the clock; printed so a failure can be replayed.
pub fn seed_from_env(var: &str) -> u64 {
    let seed = std::env::var(var).ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    });
    eprintln!("{var}={seed}");
    seed
}

pub fn usize_from_env(var: &str, default: usize) -> usize {
    std::env::var(var).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn skip_reason() -> Option<&'static str> {
    if std::env::var_os("EXTSTORE_SKIP_MOUNT_TESTS").is_some() {
        return Some("EXTSTORE_SKIP_MOUNT_TESTS is set");
    }
    let missing = if !Path::new("/Library/Filesystems/macfuse.fs").exists() {
        "macFUSE is not installed"
    } else if !Path::new("/usr/bin/hdiutil").exists() {
        "hdiutil not found"
    } else {
        return None;
    };
    // A skipped test is reported as passed, so `make test` asks for every
    // mount test to run: a machine that cannot run them fails loudly.
    if std::env::var("EXTSTORE_REQUIRE_MOUNT_TESTS").is_ok_and(|v| v == "1") {
        panic!("EXTSTORE_REQUIRE_MOUNT_TESTS=1 but mount tests cannot run: {missing}");
    }
    Some(missing)
}

/// Poll `f` until it returns true or `timeout` passes.
pub fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    loop {
        if f() {
            return true;
        }
        if t0.elapsed() > timeout {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
}

/// How long write-back may take in tests.
pub const WRITEBACK: Duration = Duration::from_secs(20);

/// Contents of `p`, or None if unreadable.
pub fn try_read(p: impl AsRef<Path>) -> Option<Vec<u8>> {
    fs::read(p).ok()
}

/// Copy-up / write-back temp files anywhere under `dir`.
pub fn temp_leftovers(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy().starts_with(".extstore-copyup.") {
                out.push(p.clone());
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(p);
            }
        }
    }
    out
}

/// Read a whole file as a String (panics with the path on failure).
pub fn read(p: impl AsRef<Path>) -> String {
    let p = p.as_ref();
    fs::read_to_string(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

// ---------------------------------------------------------------- xattrs

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

/// An xattr's value as text, or None if it is not there.
pub fn getx(p: &Path, name: &str) -> Option<String> {
    let n = CString::new(name).unwrap();
    let mut buf = vec![0u8; 64 << 10];
    let r = unsafe {
        libc::getxattr(cpath(p).as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, libc::XATTR_NOFOLLOW)
    };
    if r < 0 {
        return None;
    }
    buf.truncate(r as usize);
    Some(String::from_utf8(buf).unwrap())
}

/// setxattr with `options` (e.g. `libc::XATTR_CREATE`).
pub fn setx_flags(p: &Path, name: &str, v: &str, options: i32) -> std::io::Result<()> {
    let n = CString::new(name).unwrap();
    let r = unsafe {
        libc::setxattr(
            cpath(p).as_ptr(),
            n.as_ptr(),
            v.as_ptr() as *const _,
            v.len(),
            0,
            options | libc::XATTR_NOFOLLOW,
        )
    };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

pub fn setx(p: &Path, name: &str, v: &str) -> std::io::Result<()> {
    setx_flags(p, name, v, 0)
}

pub fn rmx(p: &Path, name: &str) -> std::io::Result<()> {
    let n = CString::new(name).unwrap();
    let r = unsafe { libc::removexattr(cpath(p).as_ptr(), n.as_ptr(), libc::XATTR_NOFOLLOW) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Names of the xattrs on `p`.
pub fn listx(p: &Path) -> Vec<String> {
    let mut buf = vec![0u8; 64 << 10];
    let r = unsafe { libc::listxattr(cpath(p).as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), libc::XATTR_NOFOLLOW) };
    assert!(r >= 0, "listxattr {}: {}", p.display(), std::io::Error::last_os_error());
    buf.truncate(r as usize);
    buf.split(|&b| b == 0).filter(|n| !n.is_empty()).map(|n| String::from_utf8_lossy(n).into_owned()).collect()
}

pub fn write(p: impl AsRef<Path>, s: &str) {
    let p = p.as_ref();
    fs::write(p, s).unwrap_or_else(|e| panic!("write {}: {e}", p.display()))
}

/// Sorted names in a directory, joined by spaces.
pub fn listing(dir: impl AsRef<Path>) -> String {
    let dir = dir.as_ref();
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v.join(" ")
}

pub struct Fixture {
    pub root: PathBuf,
    pub image: PathBuf,
    pub drive: PathBuf,
    pub local: PathBuf,
    pub state: PathBuf,
    pub mnt: PathBuf,
    pub home: PathBuf,
    daemon: Option<(Child, PathBuf)>,
    pub log: PathBuf,
}

impl Fixture {
    /// Fresh `testdata/<name>/` with a new test drive image attached.
    /// Returns `None` (after printing why) if mount tests cannot run here.
    pub fn new(name: &str) -> Option<Self> {
        if let Some(why) = skip_reason() {
            eprintln!("skipping {name}: {why}");
            return None;
        }
        let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        fs::create_dir_all(&testdata).unwrap();
        let root = testdata.canonicalize().unwrap().join(name);
        Self::clear_leftovers(&root);

        let fx = Fixture {
            image: root.join("drive.sparseimage"),
            drive: root.join("drive"),
            local: root.join("local"),
            state: root.join("state"),
            mnt: root.join("mnt"),
            home: root.join("home"),
            log: root.join("extstore.log"),
            daemon: None,
            root,
        };
        for d in [&fx.drive, &fx.local, &fx.mnt, &fx.home] {
            fs::create_dir_all(d).unwrap();
        }
        fx.create_image(&fx.image);
        assert!(fx.attach(&fx.image), "cannot attach {}", fx.image.display());
        fs::create_dir_all(fx.ext()).unwrap();
        Some(fx)
    }

    /// Mount points currently under `root`.
    fn mounts_under(root: &Path) -> Vec<String> {
        let Ok(out) = Command::new("/sbin/mount").output() else { return Vec::new() };
        let prefix = format!(" on {}/", root.display());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let i = line.find(&prefix)?;
                let rest = &line[i + 4..];
                Some(rest[..rest.find(" (")?].to_string())
            })
            .collect()
    }

    /// Unmount anything a crashed earlier run left under `root`, then remove
    /// it. Never removes a directory that still has something mounted in it.
    fn clear_leftovers(root: &Path) {
        if !root.exists() {
            return;
        }
        // FUSE mounts first (they may sit on top of nothing else), then images.
        for mp in Self::mounts_under(root) {
            run(Command::new("/sbin/umount").arg(&mp));
        }
        for mp in Self::mounts_under(root) {
            run(Command::new("/usr/bin/hdiutil").args(["detach", "-force", &mp]));
            run(Command::new("/sbin/umount").arg("-f").arg(&mp));
        }
        // `umount -f` can remove a volume but leave its image attached.
        for dev in images_under(root) {
            run(Command::new("/usr/bin/hdiutil").args(["detach", "-force", "-quiet", &dev]));
        }
        let left = Self::mounts_under(root);
        if left.is_empty() {
            let _ = fs::remove_dir_all(root);
        } else {
            eprintln!("not removing {}: still mounted: {left:?}", root.display());
        }
    }

    /// The external tree: `drive/cache`.
    pub fn ext(&self) -> PathBuf {
        self.drive.join("cache")
    }

    pub fn create_image(&self, path: &Path) {
        if path.exists() {
            return;
        }
        assert!(
            run(Command::new("/usr/bin/hdiutil")
                .args(["create", "-quiet", "-size", "256m", "-type", "SPARSE", "-fs", "APFS", "-volname", "TestDrive"])
                .arg(path)),
            "hdiutil create {} failed",
            path.display()
        );
    }

    /// Attach `image` at `drive/` ("plug in").
    pub fn attach(&self, image: &Path) -> bool {
        hdi_attach(&self.drive, image)
    }

    /// Detach the drive normally ("eject"), retrying briefly in case
    /// Spotlight or fseventsd hold it for a moment.
    pub fn detach(&self) -> bool {
        for _ in 0..5 {
            if run(Command::new("/usr/bin/hdiutil").args(["detach", "-quiet"]).arg(&self.drive)) {
                return true;
            }
            sleep(Duration::from_secs(1));
        }
        false
    }

    /// One normal detach attempt, no retries.
    pub fn try_detach_once(&self) -> bool {
        run(Command::new("/usr/bin/hdiutil").args(["detach", "-quiet"]).arg(&self.drive))
    }

    pub fn force_detach(&self) -> bool {
        hdi_force_detach(&self.drive)
    }

    /// Volume UUID of whatever is attached at `drive/`.
    pub fn drive_uuid(&self) -> String {
        let out = Command::new("/usr/sbin/diskutil").arg("info").arg(&self.drive).output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.trim().strip_prefix("Volume UUID:").map(|u| u.trim().to_string()))
            .expect("no Volume UUID in diskutil output")
    }

    /// Start extstore in the foreground on `mountpoint` with `args`, plus
    /// extra environment, logging to `log`. Waits for the mount.
    pub fn start_at(&mut self, mountpoint: &Path, args: &[&str], env: &[(&str, &Path)], log: &Path) {
        let mut full: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        full.push("-f".into());
        full.push(mountpoint.to_str().unwrap().into());
        self.start_raw(&full, env, log, mountpoint);
    }

    /// Run extstore with exactly `args` (e.g. a LaunchAgent's
    /// ProgramArguments minus the program) and wait for `mountpoint`.
    pub fn start_raw(&mut self, args: &[String], env: &[(&str, &Path)], log: &Path, mountpoint: &Path) {
        self.start_raw_fd(args, env, log, mountpoint, None);
    }

    /// `start_raw`, optionally handing the mount `supervisor` as fd 3 with
    /// `EXTSTORE_SUPERVISOR_FD=3`, as the supervisor does.
    pub fn start_raw_fd(
        &mut self,
        args: &[String],
        env: &[(&str, &Path)],
        log: &Path,
        mountpoint: &Path,
        supervisor: Option<std::os::fd::RawFd>,
    ) {
        assert!(self.daemon.is_none(), "extstore already running");
        self.log = log.to_path_buf();
        let logf = fs::File::create(log).unwrap();
        let mut cmd = Command::new(BIN);
        // Progress markers let tests wait for "it ran" instead of sleeping.
        let filter = match std::env::var("RUST_LOG") {
            Ok(f) if !f.is_empty() => format!("{f},progress=debug"),
            _ => "info,progress=debug".to_string(),
        };
        cmd.args(args).env("RUST_LOG", filter).stdout(logf.try_clone().unwrap()).stderr(logf);
        for (k, v) in env {
            cmd.env(k, v);
        }
        if let Some(fd) = supervisor {
            use std::os::unix::process::CommandExt;
            cmd.env("EXTSTORE_SUPERVISOR_FD", "3");
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    // dup2 onto 3 clears close-on-exec on the copy.
                    if libc::dup2(fd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn().expect("spawn extstore");
        self.daemon = Some((child, mountpoint.to_path_buf()));
        let t0 = Instant::now();
        // A dead mount left by a killed daemon still shows in the mount
        // table, so also require the root to be readable.
        while !(is_mounted(mountpoint) && fs::read_dir(mountpoint).is_ok()) {
            if t0.elapsed() > Duration::from_secs(15) {
                panic!("mount did not appear:\n{}", fs::read_to_string(log).unwrap_or_default());
            }
            sleep(Duration::from_millis(50));
        }
    }

    /// Like `start_env`, under a fake supervisor: the mount gets one end of a
    /// socketpair as fd 3, and the test talks to it through the other.
    pub fn start_supervised(&mut self, extra: &[&str], env: &[(&str, &Path)]) -> Supervisor {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let (local, state, ext, mnt, log) =
            (self.local.clone(), self.state.clone(), self.ext(), self.mnt.clone(), self.log.clone());
        let mut args: Vec<String> = [
            "--name",
            "test",
            "--local",
            local.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--external",
            ext.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.extend(extra.iter().map(|s| s.to_string()));
        args.push("-f".into());
        args.push(mnt.to_str().unwrap().into());
        use std::os::fd::AsRawFd;
        self.start_raw_fd(&args, env, &log, &mnt, Some(theirs.as_raw_fd()));
        drop(theirs);
        Supervisor::new(ours)
    }

    /// Wait for the daemon to exit and return its status.
    pub fn wait_status(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let (c, _) = self.daemon.as_mut()?;
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if let Ok(Some(s)) = c.try_wait() {
                self.daemon = None;
                return Some(s);
            }
            sleep(Duration::from_millis(50));
        }
        None
    }

    /// Start with the standard test layout: local/, state/, drive/cache, mnt/.
    pub fn start(&mut self) {
        self.start_with(&[]);
    }

    /// Like `start`, with extra extstore arguments.
    pub fn start_with(&mut self, extra: &[&str]) {
        self.start_env(extra, &[]);
    }

    /// Like `start_with`, with extra environment for the mount.
    pub fn start_env(&mut self, extra: &[&str], env: &[(&str, &Path)]) {
        let (local, state, ext, mnt, log) =
            (self.local.clone(), self.state.clone(), self.ext(), self.mnt.clone(), self.log.clone());
        let mut args = vec![
            "--name",
            "test",
            "--local",
            local.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--external",
            ext.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        self.start_at(&mnt, &args, env, &log);
    }

    /// Allocated bytes and names of regular files in the local tree.
    pub fn local_usage(&self) -> (u64, Vec<String>) {
        use std::os::unix::fs::MetadataExt;
        let mut total = 0;
        let mut names = Vec::new();
        let mut stack = vec![self.local.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if md.is_dir() {
                    stack.push(e.path());
                } else if md.is_file() {
                    total += md.blocks() * 512;
                    names.push(e.path().strip_prefix(&self.local).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        names.sort();
        (total, names)
    }

    /// Simulate a crash: SIGKILL the daemon, leaving its mount behind.
    pub fn kill9(&mut self) {
        if let Some((mut c, _)) = self.daemon.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Wait for the daemon to exit on its own (e.g. after `extstore remove`).
    pub fn wait_exit(&mut self, timeout: Duration) -> bool {
        let Some((c, _)) = &mut self.daemon else { return true };
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if let Ok(Some(_)) = c.try_wait() {
                self.daemon = None;
                return true;
            }
            sleep(Duration::from_millis(50));
        }
        false
    }

    /// The LaunchAgent label the CLI uses in this test, never the real one.
    pub fn agent_label(&self) -> String {
        format!("local.extstore.test-{}", self.root.file_name().unwrap().to_string_lossy())
    }

    /// Run the extstore CLI (not a mount) with `HOME` set to the fake home
    /// and a LaunchAgent label of the test's own.
    pub fn cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(BIN)
            .env("HOME", &self.home)
            .env("EXTSTORE_AGENT_LABEL", self.agent_label())
            .env("RUST_LOG", "warn")
            .args(args)
            .output()
            .expect("running extstore")
    }

    pub fn daemon_alive(&mut self) -> bool {
        match &mut self.daemon {
            Some((c, _)) => c.try_wait().map(|s| s.is_none()).unwrap_or(false),
            None => false,
        }
    }

    /// Unmount and wait for the daemon to exit. Returns true if it exited
    /// on its own after the unmount.
    pub fn stop(&mut self) -> bool {
        let Some((mut child, mp)) = self.daemon.take() else { return true };
        // A normal unmount can be refused for a moment ("Resource busy",
        // e.g. while Spotlight looks at a new volume): retry for a while.
        let t0 = Instant::now();
        let mut last_err = String::new();
        while t0.elapsed() < Duration::from_secs(10) {
            if is_mounted(&mp) {
                match Command::new("/sbin/umount").arg(&mp).output() {
                    Ok(o) if !o.status.success() => last_err = String::from_utf8_lossy(&o.stderr).trim().to_string(),
                    _ => {}
                }
            }
            if let Ok(Some(_)) = child.try_wait() {
                return true;
            }
            sleep(Duration::from_millis(250));
        }
        eprintln!(
            "extstore did not exit after unmount (still mounted: {}; last umount error: {last_err:?})",
            is_mounted(&mp)
        );
        run(Command::new("/sbin/umount").arg("-f").arg(&mp));
        let _ = child.kill();
        let _ = child.wait();
        false
    }

    pub fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// How often `needle` appears in the mount's log.
    pub fn log_count(&self, needle: &str) -> usize {
        self.log_text().matches(needle).count()
    }

    /// Wait until `needle` has been logged more than `before` times.
    pub fn wait_log_after(&self, needle: &str, before: usize) {
        assert!(
            wait_for(Duration::from_secs(30), || self.log_count(needle) > before),
            "{needle:?} was not logged again (seen {before} time(s) before)\n{}",
            self.log_text()
        );
    }

    /// Wait until `needle` has been logged at all.
    pub fn wait_log(&self, needle: &str) {
        self.wait_log_after(needle, 0);
    }

    /// Wait for `n` more eviction passes than have happened so far.
    pub fn eviction_passes(&self, n: usize) {
        let base = self.log_count(EVICT_PASS);
        self.wait_log_after(EVICT_PASS, base + n - 1);
    }

    /// Eject the drive and wait until the mount has noticed.
    pub fn unplug(&self) {
        let n = self.log_count(DRIVE_LOST);
        assert!(self.detach(), "unplug");
        self.wait_log_after(DRIVE_LOST, n);
    }

    /// Yank the drive (forced detach) and wait until the mount has noticed.
    pub fn yank(&self) {
        let n = self.log_count(DRIVE_LOST);
        assert!(self.force_detach(), "yank");
        self.wait_log_after(DRIVE_LOST, n);
    }

    /// Wait until the mount's latest word on the drive is that it is
    /// connected (after a test toggled it on its own).
    pub fn wait_drive_up(&self) {
        let up = || {
            let t = self.log_text();
            match (t.rfind(DRIVE_FOUND), t.rfind(DRIVE_LOST)) {
                (Some(f), Some(l)) => f > l,
                (Some(_), None) => true,
                _ => false,
            }
        };
        assert!(wait_for(Duration::from_secs(30), up), "drive never came back\n{}", self.log_text());
    }

    /// Plug the drive back in and wait until the mount uses it.
    pub fn plug(&self) {
        let n = self.log_count(DRIVE_FOUND);
        assert!(self.attach(&self.image), "replug");
        self.wait_log_after(DRIVE_FOUND, n);
    }

    /// True once every journaled change has been written to the drive.
    pub fn journal_drained(&self) -> bool {
        fs::metadata(self.state.join("journal.log")).map(|m| m.len() == 0).unwrap_or(true)
    }

    /// Wait until the journal is drained (panics with the log if not).
    pub fn wait_drained(&self) {
        assert!(
            wait_for(WRITEBACK, || self.journal_drained()),
            "write-back did not finish; journal:\n{}\nlog:\n{}",
            fs::read_to_string(self.state.join("journal.log")).unwrap_or_default(),
            self.log_text()
        );
    }
}

/// The test's end of a mount's supervisor socket.
pub struct Supervisor {
    stream: Option<std::os::unix::net::UnixStream>,
    reader: std::io::BufReader<std::os::unix::net::UnixStream>,
}

impl Supervisor {
    fn new(stream: std::os::unix::net::UnixStream) -> Self {
        let reader = std::io::BufReader::new(stream.try_clone().unwrap());
        Supervisor { stream: Some(stream), reader }
    }

    /// Send one raw line (a newline is added).
    pub fn send(&mut self, json: &str) {
        use std::io::Write;
        let s = self.stream.as_mut().expect("socket closed");
        s.write_all(format!("{json}\n").as_bytes()).unwrap();
    }

    /// Next message, or None on EOF or timeout.
    pub fn recv(&mut self, timeout: Duration) -> Option<serde_json::Value> {
        use std::io::BufRead;
        self.reader.get_ref().set_read_timeout(Some(timeout)).unwrap();
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad line {line:?}: {e}"))),
        }
    }

    /// Skip messages until one with `msg == kind` arrives; panics after 30 s.
    pub fn expect(&mut self, kind: &str) -> serde_json::Value {
        self.expect_any(&[kind])
    }

    /// Skip messages until one whose `msg` is any of `kinds` arrives.
    /// `drive` and `stats` are skipped unless asked for.
    pub fn expect_any(&mut self, kinds: &[&str]) -> serde_json::Value {
        let t0 = Instant::now();
        let mut seen = Vec::new();
        while t0.elapsed() < Duration::from_secs(30) {
            if let Some(m) = self.recv(Duration::from_secs(1)) {
                if kinds.iter().any(|k| m["msg"] == *k) {
                    return m;
                }
                seen.push(m);
            }
        }
        panic!("none of {kinds:?}; saw {seen:?}");
    }

    /// Skip messages until a `drive` message with `present` arrives.
    pub fn expect_drive(&mut self, present: bool) {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(30) {
            let m = self.expect("drive");
            if m["present"] == present {
                return;
            }
        }
        panic!("no drive present={present} message");
    }

    /// Close our end: the mount sees EOF, as if the supervisor died.
    pub fn close(&mut self) {
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        if is_mounted(&self.drive) {
            self.force_detach();
        }
        if std::env::var_os("EXTSTORE_KEEP").is_some() {
            eprintln!("kept {}", self.root.display());
        } else {
            Self::clear_leftovers(&self.root);
        }
    }
}

// ---------------------------------------------------------------- supervisor

/// `extstore daemon` run with the fixture's HOME.
pub struct Daemon {
    child: Option<Child>,
    support: PathBuf,
    home: PathBuf,
    stderr: PathBuf,
}

pub fn support(fx: &Fixture) -> PathBuf {
    fx.home.join("Library/Application Support/extstore")
}

/// A mount named `name` with everything under the fixture root.
pub fn mount_toml(fx: &Fixture, name: &str, extra: &str) -> String {
    let r = &fx.root;
    for d in [r.join(format!("mnt-{name}")), fx.drive.join(name)] {
        fs::create_dir_all(d).unwrap();
    }
    format!(
        "[[mount]]\nname = \"{name}\"\nmountpoint = \"{mp}\"\nlocal = \"{l}\"\nstate = \"{s}\"\nexternal = \"{e}\"\n{extra}\n",
        mp = r.join(format!("mnt-{name}")).display(),
        l = r.join(name).join("local").display(),
        s = r.join(name).join("state").display(),
        e = fx.drive.join(name).display(),
    )
}

pub fn mnt(fx: &Fixture, name: &str) -> PathBuf {
    fx.root.join(format!("mnt-{name}"))
}

pub fn child_log(fx: &Fixture, name: &str) -> String {
    fs::read_to_string(fx.root.join(name).join("state/extstore.log")).unwrap_or_default()
}

pub fn mounted(p: &Path) -> bool {
    is_mounted(p) && fs::read_dir(p).is_ok()
}

impl Daemon {
    pub fn start(fx: &Fixture, config: &str, rust_log: &str) -> Daemon {
        let support = support(fx);
        fs::create_dir_all(&support).unwrap();
        fs::write(support.join("config.toml"), config).unwrap();
        Self::spawn(fx, rust_log)
    }

    /// Start with whatever config is (or is not) there.
    pub fn spawn(fx: &Fixture, rust_log: &str) -> Daemon {
        Self::spawn_env(fx, rust_log, &[])
    }

    /// `start` with extra environment (the mounts inherit it).
    pub fn start_env(fx: &Fixture, config: &str, rust_log: &str, env: &[(&str, &str)]) -> Daemon {
        let support = support(fx);
        fs::create_dir_all(&support).unwrap();
        fs::write(support.join("config.toml"), config).unwrap();
        Self::spawn_env(fx, rust_log, env)
    }

    pub fn spawn_env(fx: &Fixture, rust_log: &str, env: &[(&str, &str)]) -> Daemon {
        let stderr = fx.root.join("daemon.stderr");
        let f = fs::OpenOptions::new().create(true).append(true).open(&stderr).unwrap();
        let mut cmd = Command::new(BIN);
        cmd.arg("daemon").env("HOME", &fx.home).env("RUST_LOG", rust_log).stdout(f.try_clone().unwrap()).stderr(f);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn extstore daemon");
        Daemon { child: Some(child), support: support(fx), home: fx.home.clone(), stderr }
    }

    pub fn log(&self) -> String {
        let mut s = fs::read_to_string(self.support.join("supervisor.log")).unwrap_or_default();
        s.push_str(&fs::read_to_string(&self.stderr).unwrap_or_default());
        s
    }

    pub fn count(&self, needle: &str) -> usize {
        self.log().matches(needle).count()
    }

    pub fn wait_count(&self, needle: &str, n: usize) {
        assert!(
            wait_for(Duration::from_secs(30), || self.count(needle) >= n),
            "{needle:?} not logged {n} time(s):\n{}",
            self.log()
        );
    }

    /// The pid of the latest start of `name`.
    pub fn pid_of(&self, name: &str) -> i32 {
        let needle = format!("started '{name}' (pid ");
        let log = self.log();
        let at = log.rfind(&needle).unwrap_or_else(|| panic!("'{name}' never started:\n{log}")) + needle.len();
        log[at..].split(')').next().unwrap().parse().unwrap()
    }

    pub fn signal(&self, sig: i32) {
        let c = self.child.as_ref().expect("running");
        unsafe { libc::kill(c.id() as i32, sig) };
    }

    pub fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let c = self.child.as_mut()?;
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if let Ok(Some(s)) = c.try_wait() {
                self.child = None;
                return Some(s);
            }
            sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn term(&mut self) -> ExitStatus {
        self.signal(libc::SIGTERM);
        self.wait(Duration::from_secs(40)).unwrap_or_else(|| panic!("supervisor did not exit:\n{}", self.log()))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.signal(libc::SIGTERM);
            if self.wait(Duration::from_secs(40)).is_none()
                && let Some(mut c) = self.child.take()
            {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let _ = &self.home;
    }
}

pub fn wait_mounted(d: &Daemon, p: &Path) {
    assert!(wait_for(Duration::from_secs(30), || mounted(p)), "{} not mounted:\n{}", p.display(), d.log());
}

pub fn wait_unmounted(d: &Daemon, p: &Path) {
    assert!(wait_for(Duration::from_secs(30), || !is_mounted(p)), "{} still mounted:\n{}", p.display(), d.log());
}

pub fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}
