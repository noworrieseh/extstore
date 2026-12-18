//! `extstore daemon`, the supervisor: config, starting each mount as a
//! child, the restart policy, logs and rotation, SIGTERM, and what happens
//! when the supervisor itself is killed.
//!
//! `HOME` is the fixture's `home/`, so the config, `supervisor.log` and the
//! lock live under `testdata/<test>/home/Library/Application Support/extstore`.
//! Every mount's folders, mount point and drive folder are under
//! `testdata/<test>/`; drives are the fixture's disk images.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{BIN, Fixture, is_mounted, wait_for, write};

struct Daemon {
    child: Option<Child>,
    support: PathBuf,
    home: PathBuf,
    stderr: PathBuf,
}

fn support(fx: &Fixture) -> PathBuf {
    fx.home.join("Library/Application Support/extstore")
}

/// A mount named `name` with everything under the fixture root.
fn mount_toml(fx: &Fixture, name: &str, extra: &str) -> String {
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

fn mnt(fx: &Fixture, name: &str) -> PathBuf {
    fx.root.join(format!("mnt-{name}"))
}

fn child_log(fx: &Fixture, name: &str) -> String {
    fs::read_to_string(fx.root.join(name).join("state/extstore.log")).unwrap_or_default()
}

fn mounted(p: &Path) -> bool {
    is_mounted(p) && fs::read_dir(p).is_ok()
}

impl Daemon {
    fn start(fx: &Fixture, config: &str, rust_log: &str) -> Daemon {
        let support = support(fx);
        fs::create_dir_all(&support).unwrap();
        fs::write(support.join("config.toml"), config).unwrap();
        Self::spawn(fx, rust_log)
    }

    /// Start with whatever config is (or is not) there.
    fn spawn(fx: &Fixture, rust_log: &str) -> Daemon {
        let stderr = fx.root.join("daemon.stderr");
        let f = fs::OpenOptions::new().create(true).append(true).open(&stderr).unwrap();
        let child = Command::new(BIN)
            .arg("daemon")
            .env("HOME", &fx.home)
            .env("RUST_LOG", rust_log)
            .stdout(f.try_clone().unwrap())
            .stderr(f)
            .spawn()
            .expect("spawn extstore daemon");
        Daemon { child: Some(child), support: support(fx), home: fx.home.clone(), stderr }
    }

    fn log(&self) -> String {
        let mut s = fs::read_to_string(self.support.join("supervisor.log")).unwrap_or_default();
        s.push_str(&fs::read_to_string(&self.stderr).unwrap_or_default());
        s
    }

    fn count(&self, needle: &str) -> usize {
        self.log().matches(needle).count()
    }

    fn wait_count(&self, needle: &str, n: usize) {
        assert!(
            wait_for(Duration::from_secs(30), || self.count(needle) >= n),
            "{needle:?} not logged {n} time(s):\n{}",
            self.log()
        );
    }

    /// The pid of the latest start of `name`.
    fn pid_of(&self, name: &str) -> i32 {
        let needle = format!("started '{name}' (pid ");
        let log = self.log();
        let at = log.rfind(&needle).unwrap_or_else(|| panic!("'{name}' never started:\n{log}")) + needle.len();
        log[at..].split(')').next().unwrap().parse().unwrap()
    }

    fn signal(&self, sig: i32) {
        let c = self.child.as_ref().expect("running");
        unsafe { libc::kill(c.id() as i32, sig) };
    }

    fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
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

    fn term(&mut self) -> ExitStatus {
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

fn wait_mounted(d: &Daemon, p: &Path) {
    assert!(wait_for(Duration::from_secs(30), || mounted(p)), "{} not mounted:\n{}", p.display(), d.log());
}

fn wait_unmounted(d: &Daemon, p: &Path) {
    assert!(wait_for(Duration::from_secs(30), || !is_mounted(p)), "{} still mounted:\n{}", p.display(), d.log());
}

fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn two_mounts_run_and_stop_on_sigterm() {
    let Some(fx) = Fixture::new("daemon-two") else { return };
    let cfg = mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "max_local = \"50M\"");
    let mut d = Daemon::start(&fx, &cfg, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    wait_mounted(&d, &mnt(&fx, "b"));
    d.wait_count("'a' is mounted at", 1);
    d.wait_count("'b' is mounted at", 1);
    d.wait_count("drive connected", 2);

    write(mnt(&fx, "a").join("x.txt"), "in a\n");
    write(mnt(&fx, "b").join("y.txt"), "in b\n");
    assert!(
        wait_for(Duration::from_secs(30), || fs::read_to_string(fx.drive.join("a/x.txt")).is_ok_and(|t| t == "in a\n")),
        "a's file reached its drive folder"
    );
    // Each child logs to its own state/extstore.log, through the supervisor.
    assert!(child_log(&fx, "a").contains("running under a supervisor"), "{}", child_log(&fx, "a"));
    assert!(child_log(&fx, "b").contains("running under a supervisor"));

    let status = d.term();
    assert_eq!(status.code(), Some(0), "{}", d.log());
    assert!(!is_mounted(&mnt(&fx, "a")) && !is_mounted(&mnt(&fx, "b")));
    assert!(d.log().contains("supervisor exiting"));
    assert_eq!(fs::read_to_string(fx.root.join("a/local/x.txt")).unwrap(), "in a\n");
}

#[test]
fn crashed_child_restarts_and_others_are_untouched() {
    let Some(fx) = Fixture::new("daemon-crash") else { return };
    let cfg = mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "");
    let d = Daemon::start(&fx, &cfg, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    wait_mounted(&d, &mnt(&fx, "b"));
    d.wait_count("'a' is mounted at", 1);
    let (a1, b1) = (d.pid_of("a"), d.pid_of("b"));

    unsafe { libc::kill(a1, libc::SIGKILL) };
    d.wait_count("'a' crashed; restarting in 1s", 1);
    d.wait_count("'a' is mounted at", 2);
    wait_mounted(&d, &mnt(&fx, "a"));
    assert_ne!(d.pid_of("a"), a1);
    assert_eq!(d.pid_of("b"), b1, "b was not restarted");
    assert!(pid_alive(b1));
    write(mnt(&fx, "a").join("after.txt"), "ok\n");
    assert_eq!(fs::read_to_string(mnt(&fx, "a").join("after.txt")).unwrap(), "ok\n");
}

#[test]
fn crash_loop_marks_the_mount_failed() {
    let Some(fx) = Fixture::new("daemon-loop") else { return };
    let cfg = mount_toml(&fx, "a", "crash_loop_limit = 2\ncrash_loop_window = \"1m\"") + &mount_toml(&fx, "b", "");
    let d = Daemon::start(&fx, &cfg, "info");
    d.wait_count("'a' is mounted at", 1);

    unsafe { libc::kill(d.pid_of("a"), libc::SIGKILL) };
    d.wait_count("'a' is mounted at", 2);
    unsafe { libc::kill(d.pid_of("a"), libc::SIGKILL) };
    d.wait_count("'a' failed: crashed 2 times", 1);

    // Not started again, and b carries on.
    sleep(Duration::from_secs(3));
    assert_eq!(d.count("started 'a'"), 2, "{}", d.log());
    assert!(mounted(&mnt(&fx, "b")));
}

#[test]
fn config_error_is_not_retried() {
    let Some(fx) = Fixture::new("daemon-exit78") else { return };
    let cfg = mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "");
    // A non-empty folder extstore has never mounted: the child exits 78.
    write(mnt(&fx, "a").join("someone-elses.txt"), "x\n");
    let d = Daemon::start(&fx, &cfg, "info");
    d.wait_count("'a' failed: cannot start as configured (exit 78)", 1);
    wait_mounted(&d, &mnt(&fx, "b"));
    sleep(Duration::from_secs(3));
    assert_eq!(d.count("started 'a'"), 1, "{}", d.log());
    assert!(child_log(&fx, "a").contains("is not empty"), "the reason is in a's own log:\n{}", child_log(&fx, "a"));
}

#[test]
fn disabled_mount_is_not_started() {
    let Some(fx) = Fixture::new("daemon-disabled") else { return };
    let cfg = mount_toml(&fx, "a", "enabled = false") + &mount_toml(&fx, "b", "");
    let d = Daemon::start(&fx, &cfg, "info");
    wait_mounted(&d, &mnt(&fx, "b"));
    sleep(Duration::from_secs(1));
    assert_eq!(d.count("started 'a'"), 0);
    assert!(!is_mounted(&mnt(&fx, "a")));
}

#[test]
fn logs_rotate_by_size() {
    let Some(fx) = Fixture::new("daemon-rotate") else { return };
    let cfg = "[supervisor]\nlog_max_size = \"2K\"\nlog_keep = 2\n".to_string() + &mount_toml(&fx, "a", "");
    // Debug logging makes the mount write a few lines per file.
    let d = Daemon::start(&fx, &cfg, "debug");
    wait_mounted(&d, &mnt(&fx, "a"));
    for i in 0..60 {
        write(mnt(&fx, "a").join(format!("f{i}.txt")), "x\n");
    }
    let log = fx.root.join("a/state/extstore.log");
    let n = |k: u32| PathBuf::from(format!("{}.{k}", log.display()));
    assert!(wait_for(Duration::from_secs(30), || n(2).exists()), "rotated twice");
    sleep(Duration::from_secs(1));
    assert!(!n(3).exists(), "log_keep = 2");
    for p in [log.clone(), n(1), n(2)] {
        let len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        assert!(len <= 2048, "{} is {len} bytes", p.display());
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.is_empty() || text.ends_with('\n'), "{} ends mid-line", p.display());
    }
    assert!(fs::metadata(support(&fx).join("supervisor.log")).is_ok());
}

#[test]
fn killed_supervisor_children_unmount_and_a_new_one_takes_over() {
    let Some(fx) = Fixture::new("daemon-kill9") else { return };
    let cfg = mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "");
    let mut d = Daemon::start(&fx, &cfg, "info");
    d.wait_count("'a' is mounted at", 1);
    d.wait_count("'b' is mounted at", 1);
    let (a1, b1) = (d.pid_of("a"), d.pid_of("b"));

    d.signal(libc::SIGKILL);
    d.wait(Duration::from_secs(10)).expect("killed");
    // The children see EOF, log to their own files and unmount.
    wait_unmounted(&d, &mnt(&fx, "a"));
    wait_unmounted(&d, &mnt(&fx, "b"));
    assert!(wait_for(Duration::from_secs(10), || !pid_alive(a1) && !pid_alive(b1)), "children exited");
    assert!(child_log(&fx, "a").contains("the supervisor went away"));

    drop(d);
    let d = Daemon::spawn(&fx, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    wait_mounted(&d, &mnt(&fx, "b"));
}

#[test]
fn sigterm_with_a_busy_mount_escalates() {
    let Some(fx) = Fixture::new("daemon-busy") else { return };
    let cfg = mount_toml(&fx, "a", "");
    let mut d = Daemon::start(&fx, &cfg, "info");
    d.wait_count("'a' is mounted at", 1);
    write(mnt(&fx, "a").join("open.txt"), "x\n");
    let held = fs::File::open(mnt(&fx, "a").join("open.txt")).unwrap();

    d.signal(libc::SIGTERM);
    d.wait_count("'a' is busy", 1);
    let status = d.wait(Duration::from_secs(40)).unwrap_or_else(|| panic!("supervisor did not exit:\n{}", d.log()));
    assert_eq!(status.code(), Some(0));
    assert!(d.log().contains("did not stop in 10s; sending SIGTERM"), "{}", d.log());
    drop(held);
}

#[test]
fn no_config_runs_with_nothing_and_one_instance_only() {
    let Some(fx) = Fixture::new("daemon-empty") else { return };
    let mut d = Daemon::spawn(&fx, "info");
    d.wait_count("0 mount(s)", 1);

    let second = Command::new(BIN).arg("daemon").env("HOME", &fx.home).output().unwrap();
    assert_eq!(second.status.code(), Some(75), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));

    assert_eq!(d.term().code(), Some(0));
}

#[test]
fn bad_config_exits_78() {
    let Some(fx) = Fixture::new("daemon-badconf") else { return };
    let s = support(&fx);
    fs::create_dir_all(&s).unwrap();
    fs::write(s.join("config.toml"), "[[mount]]\nmountpoint = \"/x\"\nmax_locl = 1\n").unwrap();
    let out = Command::new(BIN).arg("daemon").env("HOME", &fx.home).output().unwrap();
    assert_eq!(out.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown key `max_locl`"));
}
