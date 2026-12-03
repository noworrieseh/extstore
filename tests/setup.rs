//! `extstore setup` / `status` / `remove`, adopting files written while
//! unmounted, and restarting after a crash.
//!
//! Everything runs with `HOME` pointed at `testdata/<test>/home`, and setup
//! and remove always get `--no-load`, so launchctl is never called and no
//! real LaunchAgent, folder or drive is touched. Instead of launchd, the
//! tests run the agent's ProgramArguments themselves.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use common::{Fixture, WRITEBACK, is_mounted, listing, read, try_read, wait_for, write};

fn agent_args(plist: &Path) -> Vec<String> {
    let v = plist::Value::from_file(plist).expect("agent plist readable");
    v.as_dictionary()
        .and_then(|d| d.get("ProgramArguments"))
        .and_then(|a| a.as_array())
        .expect("ProgramArguments")
        .iter()
        .map(|a| a.as_string().unwrap().to_string())
        .collect()
}

fn app_dir(fx: &Fixture, name: &str) -> PathBuf {
    fx.home.join("Library/Application Support/extstore").join(name)
}

fn plist_of(fx: &Fixture, name: &str) -> PathBuf {
    fx.home.join(format!("Library/LaunchAgents/local.extstore.{name}.plist"))
}

fn ok(out: &std::process::Output) -> String {
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "command failed:\n{text}");
    text
}

fn on_drive(fx: &Fixture, rel: &str, data: &str) {
    let p = fx.ext().join(rel);
    assert!(wait_for(WRITEBACK, || try_read(&p).as_deref() == Some(data.as_bytes())), "{rel} not on the drive");
}

#[test]
fn setup_moves_existing_folder_runs_and_removes() {
    let Some(mut fx) = Fixture::new("setup-migrate") else { return };
    let mp = fx.home.join(".cache");
    fs::create_dir_all(mp.join("sub/deep")).unwrap();
    write(mp.join("top.txt"), "top\n");
    write(mp.join("sub/a.txt"), "a\n");
    write(mp.join("sub/deep/b.txt"), "b\n");
    let ext = fx.ext();

    let text = ok(&fx.cli(&["setup", "--no-load", "--external", ext.to_str().unwrap(), "--max-local", "50M", mp.to_str().unwrap()]));
    assert!(text.contains("mount 'cache' set up"), "{text}");
    assert!(text.contains("3 existing entries moved in") || text.contains("existing entries moved in"), "{text}");

    // The folder is now an empty mount point; its contents are in the internal copy.
    assert!(mp.is_dir() && listing(&mp).is_empty(), "mount point emptied");
    let data = app_dir(&fx, "cache").join("data");
    assert_eq!(read(data.join("top.txt")), "top\n");
    assert_eq!(read(data.join("sub/deep/b.txt")), "b\n");
    let journal = read(app_dir(&fx, "cache").join("state/journal.log"));
    assert!(journal.contains("P /top.txt") && journal.contains("P /sub/deep/b.txt"), "moved files queued for the drive:\n{journal}");

    // A valid agent that runs this binary with the given options.
    let plist = plist_of(&fx, "cache");
    assert!(std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&plist).status().unwrap().success());
    let args = agent_args(&plist);
    assert!(args[0].ends_with("/extstore"), "{args:?}");
    let has = |a: &str, b: &str| args.windows(2).any(|w| w[0] == a && w[1] == b);
    assert!(has("--name", "cache") && has("--external", ext.to_str().unwrap()), "{args:?}");
    assert!(has("--max-local", &(50u64 << 20).to_string()), "{args:?}");
    assert_eq!(&args[args.len() - 2..], ["-f".to_string(), mp.to_str().unwrap().to_string()]);

    // Run what launchd would run.
    let home = fx.home.clone();
    let log = fx.root.join("agent.log");
    fx.start_raw(&args[1..], &[("HOME", &home)], &log, &mp);
    assert_eq!(read(mp.join("sub/a.txt")), "a\n", "migrated files visible through the mount");
    on_drive(&fx, "top.txt", "top\n");
    on_drive(&fx, "sub/deep/b.txt", "b\n");

    let status = ok(&fx.cli(&["status"]));
    assert!(status.contains("cache") && status.contains("mounted: yes") && status.contains("(connected)"), "{status}");

    let removed = ok(&fx.cli(&["remove", "cache", "--no-load"]));
    assert!(removed.contains("unmounted"), "{removed}");
    assert!(fx.wait_exit(Duration::from_secs(10)), "daemon exits after remove");
    assert!(!is_mounted(&mp) && !plist.exists(), "unmounted and agent file deleted");
    assert_eq!(read(data.join("top.txt")), "top\n", "data left in place");
    assert!(ok(&fx.cli(&["status"])).contains("no extstore agents"));
}

#[test]
fn setup_replaces_a_symlink_to_the_drive() {
    let Some(mut fx) = Fixture::new("setup-symlink") else { return };
    let ext = fx.ext();
    write(ext.join("on-drive.txt"), "drive\n");
    let mp = fx.home.join(".cache");
    std::os::unix::fs::symlink(&ext, &mp).unwrap();

    let text = ok(&fx.cli(&["setup", "--no-load", "--external", ext.to_str().unwrap(), mp.to_str().unwrap()]));
    assert!(text.contains("was a symlink"), "{text}");
    assert!(fs::symlink_metadata(&mp).unwrap().is_dir(), "symlink replaced by a folder");
    assert_eq!(read(ext.join("on-drive.txt")), "drive\n", "symlink target untouched");

    let args = agent_args(&plist_of(&fx, "cache"));
    let (home, log) = (fx.home.clone(), fx.root.join("agent.log"));
    fx.start_raw(&args[1..], &[("HOME", &home)], &log, &mp);
    assert_eq!(read(mp.join("on-drive.txt")), "drive\n", "drive contents visible through the mount");
    assert!(fx.stop());
}

#[test]
fn setup_refuses_a_file() {
    let Some(fx) = Fixture::new("setup-refuse") else { return };
    let mp = fx.home.join(".cache");
    write(&mp, "not a folder");
    let out = fx.cli(&["setup", "--no-load", "--external", fx.ext().to_str().unwrap(), mp.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a folder"));
    assert!(!plist_of(&fx, "cache").exists());
}

#[test]
fn mount_refuses_an_unknown_non_empty_folder() {
    let Some(fx) = Fixture::new("mount-nonempty") else { return };
    write(fx.mnt.join("precious.txt"), "keep me\n");
    let out = fx.cli(&[
        "--local", fx.local.to_str().unwrap(),
        "--state", fx.state.to_str().unwrap(),
        "--external", fx.ext().to_str().unwrap(),
        "-f", fx.mnt.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not empty"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(fx.mnt.join("precious.txt")), "keep me\n", "nothing moved or hidden");
}

#[test]
fn files_written_while_unmounted_are_adopted() {
    let Some(mut fx) = Fixture::new("mount-stray") else { return };
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("a.txt"), "old\n");
    on_drive(&fx, "a.txt", "old\n");
    assert!(fx.stop());

    // extstore is not running: tools write into the bare folder.
    write(m.join("a.txt"), "newer\n");
    write(m.join("stray.txt"), "stray\n");
    fs::create_dir_all(m.join("dir/sub")).unwrap();
    write(m.join("dir/sub/x"), "x\n");

    fx.log = fx.root.join("extstore-2.log");
    fx.start();
    assert!(fx.log_text().contains("while it was not mounted"), "{}", fx.log_text());
    assert_eq!(read(m.join("a.txt")), "newer\n", "file written while unmounted wins");
    assert_eq!(read(m.join("stray.txt")), "stray\n");
    assert_eq!(read(m.join("dir/sub/x")), "x\n");
    on_drive(&fx, "a.txt", "newer\n");
    on_drive(&fx, "dir/sub/x", "x\n");
    assert!(fx.stop());
    assert!(listing(&m).is_empty(), "nothing left hidden under the mount point");
}

#[test]
fn restart_after_a_crash() {
    let Some(mut fx) = Fixture::new("mount-crash") else { return };
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("before.txt"), "before\n");
    on_drive(&fx, "before.txt", "before\n");

    fx.kill9();
    sleep(Duration::from_millis(500));
    // The dead mount may or may not still be there, depending on macFUSE.
    let was_stale = is_mounted(&m);

    fx.log = fx.root.join("extstore-2.log");
    fx.start();
    if was_stale {
        assert!(fx.log_text().contains("cleared a dead mount"), "{}", fx.log_text());
    }
    assert_eq!(read(m.join("before.txt")), "before\n");
    write(m.join("after.txt"), "after\n");
    on_drive(&fx, "after.txt", "after\n");
    assert!(fx.stop());
}
