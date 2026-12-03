//! Pins: `org.extstore.pinned`, `extstore pin` / `unpin` / `pins`.

mod common;

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use common::{Fixture, POLL, Rng, WRITEBACK, try_read, wait_for};

const MB: usize = 1 << 20;
const PINNED: &str = "org.extstore.pinned";
const PINS: &str = "org.extstore.pins";

fn content(tag: u64, len: usize) -> Vec<u8> {
    Rng::new(tag.wrapping_mul(0x9E37_79B9) + 7).bytes(len)
}

fn c(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn getx(p: &Path, name: &str) -> Option<String> {
    let n = CString::new(name).unwrap();
    let mut buf = vec![0u8; 64 << 10];
    let r = unsafe { libc::getxattr(c(p).as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, 0) };
    if r < 0 {
        return None;
    }
    buf.truncate(r as usize);
    Some(String::from_utf8(buf).unwrap())
}

fn setx(p: &Path, name: &str, v: &str) -> io::Result<()> {
    let n = CString::new(name).unwrap();
    let r = unsafe { libc::setxattr(c(p).as_ptr(), n.as_ptr(), v.as_ptr() as *const _, v.len(), 0, 0) };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn rmx(p: &Path, name: &str) -> io::Result<()> {
    let n = CString::new(name).unwrap();
    let r = unsafe { libc::removexattr(c(p).as_ptr(), n.as_ptr(), 0) };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn listx(p: &Path) -> Vec<String> {
    let mut buf = vec![0u8; 64 << 10];
    let r = unsafe { libc::listxattr(c(p).as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0) };
    assert!(r >= 0, "listxattr {}: {}", p.display(), io::Error::last_os_error());
    buf.truncate(r as usize);
    buf.split(|&b| b == 0).filter(|n| !n.is_empty()).map(|n| String::from_utf8_lossy(n).into_owned()).collect()
}

/// Run the CLI against the fixture's state folder.
fn cli(fx: &Fixture, args: &[&str]) -> (bool, String, String) {
    let mut full: Vec<&str> = args.to_vec();
    let state = fx.state.to_str().unwrap().to_string();
    full.insert(1, "--state");
    full.insert(2, &state);
    let o = fx.cli(&full);
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn on_drive(fx: &Fixture, rel: &str, data: &[u8]) {
    let p = fx.ext().join(rel);
    assert!(wait_for(WRITEBACK, || try_read(&p).as_deref() == Some(data)), "{rel} never reached the drive\n{}", fx.log_text());
}

/// Allocated bytes of local files outside `keep/`.
fn unpinned_usage(fx: &Fixture) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fx.local_usage()
        .1
        .iter()
        .filter(|n| !n.starts_with("keep/"))
        .map(|n| fs::metadata(fx.local.join(n)).map(|m| m.blocks() * 512).unwrap_or(0))
        .sum()
}

#[test]
fn pinned_files_are_kept_and_not_counted() {
    let Some(mut fx) = Fixture::new("pins-evict") else { return };
    fx.start_with(&["--max-local", "2M", "--evict-interval", "1", "--promote-after", "0"]);
    let keep = fx.mnt.join("keep");
    fs::create_dir(&keep).unwrap();
    setx(&keep, PINNED, "1").unwrap();
    let pinned: Vec<Vec<u8>> = (0..2).map(|i| content(i, MB)).collect();
    for (i, d) in pinned.iter().enumerate() {
        fs::write(keep.join(format!("k{i}")), d).unwrap();
        on_drive(&fx, &format!("keep/k{i}"), d);
    }
    sleep(Duration::from_millis(1100)); // the pinned files are the oldest
    for i in 0..4 {
        let d = content(10 + i, MB);
        fs::write(fx.mnt.join(format!("f{i}")), &d).unwrap();
        on_drive(&fx, &format!("f{i}"), &d);
    }
    assert!(
        wait_for(WRITEBACK, || unpinned_usage(&fx) <= 2 * MB as u64),
        "unpinned files kept under the limit: {:?}\n{}",
        fx.local_usage(),
        fx.log_text()
    );
    let names = fx.local_usage().1;
    assert!(names.contains(&"keep/k0".into()) && names.contains(&"keep/k1".into()), "pinned files never evicted: {names:?}");
    assert!(fx.local_usage().0 > 2 * MB as u64, "pinned files do not count toward the limit");

    // The attribute as the mount shows it; never stored on backing files.
    assert_eq!(getx(&keep, PINNED).as_deref(), Some("1"));
    assert_eq!(getx(&keep.join("k0"), PINNED).as_deref(), Some("inherited"));
    assert_eq!(getx(&fx.mnt.join("f0"), PINNED), None);
    assert!(listx(&keep.join("k0")).contains(&PINNED.to_string()));
    assert!(!listx(&fx.mnt.join("f0")).contains(&PINNED.to_string()));
    assert!(listx(&fx.mnt).contains(&PINS.to_string()));
    assert_eq!(getx(&fx.mnt, PINS).as_deref(), Some("keep\n"));
    assert_eq!(getx(&fx.local.join("keep"), PINNED), None, "not on the internal copy");
    assert_eq!(getx(&fx.ext().join("keep"), PINNED), None, "not on the drive");
    assert!(rmx(&keep.join("k0"), PINNED).is_err(), "an inherited pin is removed on its folder");

    // Unpinned, the files count again and the limit applies to them.
    let (ok, _, err) = cli(&fx, &["unpin", s(&keep)]);
    assert!(ok, "{err}");
    assert_eq!(getx(&keep, PINNED), None);
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= 2 * MB as u64),
        "evicted once unpinned: {:?}\n{}",
        fx.local_usage(),
        fx.log_text()
    );
    for (i, d) in pinned.iter().enumerate() {
        assert!(fs::read(keep.join(format!("k{i}"))).unwrap() == *d);
    }
    assert!(fx.stop());
}

#[test]
fn pinning_copies_drive_files_in() {
    let Some(mut fx) = Fixture::new("pins-fetch") else { return };
    let (a, b, o) = (content(20, MB), content(21, 1000), content(22, 1000));
    fs::create_dir_all(fx.ext().join("models/sub")).unwrap();
    fs::write(fx.ext().join("models/a"), &a).unwrap();
    fs::write(fx.ext().join("models/sub/b"), &b).unwrap();
    fs::write(fx.ext().join("other"), &o).unwrap();
    fx.start();
    assert!(!fx.local.join("models/a").exists());

    let (ok, _, err) = cli(&fx, &["pin", s(&fx.mnt.join("models"))]);
    assert!(ok, "{err}");
    assert!(
        wait_for(WRITEBACK, || try_read(fx.local.join("models/a")).as_deref() == Some(&a[..])
            && try_read(fx.local.join("models/sub/b")).as_deref() == Some(&b[..])),
        "pinned folder copied in\n{}",
        fx.log_text()
    );
    assert!(fx.log_text().contains("copied 2 pinned file(s)"), "{}", fx.log_text());
    assert_eq!(getx(&fx.mnt.join("models"), PINNED).as_deref(), Some("1"), "the mount sees the command's pin");
    assert!(!fx.local.join("other").exists(), "unpinned files are left on the drive");
    let (_, table, _) = cli(&fx, &["pins"]);
    eprintln!("{table}");
    assert!(table.contains("models") && table.contains("complete"), "{table}");

    assert!(fx.detach(), "unplug");
    sleep(POLL);
    assert!(fs::read(fx.mnt.join("models/sub/b")).unwrap() == b, "pinned file readable without the drive");
    assert!(fs::read(fx.mnt.join("other")).is_err());

    // Pinned while the drive is away (the path is not visible now): copied
    // in when it returns.
    let (ok, _, err) = cli(&fx, &["pin", s(&fx.mnt.join("other"))]);
    assert!(ok, "{err}");
    let (_, table, _) = cli(&fx, &["pins"]);
    assert!(table.contains("drive absent"), "{table}");
    assert!(fx.attach(&fx.image.clone()), "replug");
    assert!(
        wait_for(WRITEBACK, || try_read(fx.local.join("other")).as_deref() == Some(&o[..])),
        "copied in on replug\n{}",
        fx.log_text()
    );
    assert!(fx.stop());
}

#[test]
fn pins_follow_paths() {
    let Some(mut fx) = Fixture::new("pins-paths") else { return };
    fx.start();
    let d = fx.mnt.join("d");
    fs::create_dir(&d).unwrap();
    fs::write(d.join("f"), "v1").unwrap();
    setx(&d.join("f"), PINNED, "1").unwrap();

    // A tool replacing the file by renaming a new one over it.
    fs::write(d.join(".tmp"), "v2").unwrap();
    fs::rename(d.join(".tmp"), d.join("f")).unwrap();
    assert_eq!(getx(&d.join("f"), PINNED).as_deref(), Some("1"), "pin kept after rename-over");

    // Renaming the folder moves the pin.
    let e = fx.mnt.join("e");
    fs::rename(&d, &e).unwrap();
    assert_eq!(getx(&e.join("f"), PINNED).as_deref(), Some("1"), "pin moved with the folder");
    let (_, paths, _) = cli(&fx, &["pins", "--paths"]);
    assert_eq!(paths, format!("{}\n", e.join("f").display()));
    let (_, paths0, _) = cli(&fx, &["pins", "--paths", "-0"]);
    assert_eq!(paths0, format!("{}\0", e.join("f").display()));

    // Deleting keeps the pin (tools delete and re-create); prune drops it.
    fs::remove_file(e.join("f")).unwrap();
    fx.wait_drained();
    let (_, table, _) = cli(&fx, &["pins"]);
    assert!(table.contains("missing") && table.contains("--prune"), "{table}");
    fs::write(e.join("f"), "v3").unwrap();
    assert_eq!(getx(&e.join("f"), PINNED).as_deref(), Some("1"), "re-created file is pinned");
    fs::remove_file(e.join("f")).unwrap();
    fx.wait_drained();
    let (ok, out, err) = cli(&fx, &["pins", "--prune"]);
    assert!(ok && out.contains("unpinned"), "{out}{err}");
    let (_, paths, _) = cli(&fx, &["pins", "--paths"]);
    assert_eq!(paths, "");
    assert!(fx.stop());
}

#[test]
fn command_rules_match_the_attribute() {
    let Some(mut fx) = Fixture::new("pins-rules") else { return };
    fx.start();
    fs::create_dir_all(fx.mnt.join("a/b")).unwrap();
    let (a, ab) = (fx.mnt.join("a"), fx.mnt.join("a/b"));

    let (ok, _, err) = cli(&fx, &["pin", s(&a)]);
    assert!(ok, "{err}");
    let (ok, _, err) = cli(&fx, &["pin", s(&ab)]);
    assert!(ok && err.contains("already pinned through"), "{err}");
    let (ok, _, err) = cli(&fx, &["unpin", s(&ab)]);
    assert!(!ok && err.contains("pinned through") && err.contains("unpin that folder"), "{err}");
    assert!(rmx(&ab, PINNED).is_err(), "same through the attribute");
    let (ok, _, err) = cli(&fx, &["unpin", s(&fx.mnt.join("zzz"))]);
    assert!(!ok && err.contains("not pinned"), "{err}");

    let (ok, _, err) = cli(&fx, &["pin", s(&fx.mnt)]);
    assert!(!ok && err.contains("mount root"), "{err}");
    assert!(setx(&fx.mnt, PINNED, "1").is_err(), "the root cannot be pinned through the attribute either");
    assert!(setx(&fx.mnt, PINS, "x").is_err() && rmx(&fx.mnt, PINS).is_err(), "the list is read-only");
    let (ok, _, err) = cli(&fx, &["pin", s(&fx.root)]);
    assert!(!ok && err.contains("not inside"), "{err}");

    // Several paths: each is handled, and the exit status reports failures.
    let (ok, _, _) = cli(&fx, &["pin", s(&fx.mnt.join("x")), s(&fx.mnt)]);
    assert!(!ok);
    let (_, json, _) = cli(&fx, &["pins", "--json"]);
    assert!(json.starts_with('[') && json.contains("\"path\":\"a\"") && json.contains("\"path\":\"x\""), "{json}");

    // A pin added through the attribute shows up for the command, and the
    // other way round.
    setx(&fx.mnt.join("a/b"), PINNED, "1").unwrap(); // covered: no-op
    fs::write(fx.mnt.join("y"), "y").unwrap();
    setx(&fx.mnt.join("y"), PINNED, "1").unwrap();
    let (_, paths, _) = cli(&fx, &["pins", "--paths"]);
    let want: Vec<String> = ["a", "x", "y"].iter().map(|n| fx.mnt.join(n).display().to_string()).collect();
    assert_eq!(paths.lines().collect::<Vec<_>>(), want);
    let (ok, _, err) = cli(&fx, &["unpin", s(&fx.mnt.join("y")), s(&a)]);
    assert!(ok, "{err}");
    assert_eq!(getx(&fx.mnt.join("y"), PINNED), None);
    assert_eq!(getx(&ab, PINNED), None);
    assert!(fx.stop());
}

#[test]
fn found_from_the_path_with_the_default_layout() {
    let Some(mut fx) = Fixture::new("pins-default") else { return };
    let home = fx.home.clone();
    let mp = home.join(".cache");
    fs::create_dir_all(&mp).unwrap();
    let log = fx.root.join("extstore-default.log");
    let ext = fx.ext();
    fx.start_at(&mp, &["--external", s(&ext)], &[("HOME", &home)], &log);

    let o = fx.cli(&["pin", s(&mp.join("tool"))]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    fs::create_dir(mp.join("tool")).unwrap();
    assert_eq!(getx(&mp.join("tool"), PINNED).as_deref(), Some("1"), "pinned before it existed");
    let o = fx.cli(&["pins", "cache"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("tool"), "{}", String::from_utf8_lossy(&o.stdout));

    // Not mounted: the command still works, and the mount picks it up.
    assert!(fx.stop());
    let o = fx.cli(&["pin", s(&mp.join("later"))]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let pins = fs::read_to_string(home.join("Library/Application Support/extstore/cache/state/pins")).unwrap();
    assert!(pins.lines().any(|l| l == "tool") && pins.lines().any(|l| l == "later"), "{pins}");
    fx.start_at(&mp, &["--external", s(&ext)], &[("HOME", &home)], &log);
    fs::write(mp.join("later"), "x").unwrap();
    assert_eq!(getx(&mp.join("later"), PINNED).as_deref(), Some("1"));
    assert!(fx.stop());
}

#[test]
fn copying_in_keeps_free_space() {
    let Some(mut fx) = Fixture::new("pins-minfree") else { return };
    fs::write(fx.ext().join("big"), content(30, MB)).unwrap();
    fx.start_with(&["--min-free", "1000T"]);
    let (ok, _, err) = cli(&fx, &["pin", s(&fx.mnt.join("big"))]);
    assert!(ok, "{err}");
    assert!(
        wait_for(Duration::from_secs(10), || fx.log_text().contains("pinned files are waiting")),
        "{}",
        fx.log_text()
    );
    assert!(!fx.local.join("big").exists(), "not copied in");
    let (_, table, _) = cli(&fx, &["pins"]);
    assert!(table.contains("waiting: low disk"), "{table}");
    assert!(fx.stop());
}
