// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The LaunchAgent that runs the supervisor at login:
//! `~/Library/LaunchAgents/local.extstore.plist`, running `extstore daemon`.
//!
//! launchd restarts the supervisor if it crashes, but not after a clean exit
//! (`KeepAlive {SuccessfulExit: false}`); its stderr goes to
//! `supervisor.stderr` next to `supervisor.log`, which catches anything
//! written before the supervisor's own log is open. `HOME` is written into
//! the plist so the supervisor finds the same config `setup` used.
//!
//! `EXTSTORE_AGENT_LABEL` overrides the label (and the plist's file name);
//! the opt-in launchd test uses it so it never touches a real agent.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "local.extstore";

pub fn label() -> String {
    std::env::var("EXTSTORE_AGENT_LABEL").unwrap_or_else(|_| LABEL.to_string())
}

pub fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{}.plist", label()))
}

/// The plist for `exe daemon`, with `home` as `HOME` and stderr in `stderr`.
pub fn plist(exe: &Path, home: &Path, stderr: &Path) -> plist::Value {
    use plist::{Dictionary, Value};
    let s = |p: &Path| Value::String(p.to_string_lossy().into_owned());
    let mut d = Dictionary::new();
    d.insert("Label".into(), Value::String(label()));
    d.insert("ProgramArguments".into(), Value::Array(vec![s(exe), Value::String("daemon".into())]));
    d.insert("RunAtLoad".into(), Value::Boolean(true));
    // Restart after a crash, not after a clean exit (SIGTERM, bootout).
    let mut keep = Dictionary::new();
    keep.insert("SuccessfulExit".into(), Value::Boolean(false));
    d.insert("KeepAlive".into(), Value::Dictionary(keep));
    let mut env = Dictionary::new();
    env.insert("RUST_LOG".into(), Value::String("info".into()));
    env.insert("HOME".into(), s(home));
    d.insert("EnvironmentVariables".into(), Value::Dictionary(env));
    d.insert("StandardOutPath".into(), s(stderr));
    d.insert("StandardErrorPath".into(), s(stderr));
    d.insert("ProcessType".into(), Value::String("Background".into()));
    Value::Dictionary(d)
}

/// What `write` would do.
#[derive(Debug, PartialEq, Eq)]
pub enum Written {
    Created,
    Updated,
    Unchanged,
}

/// Write the plist at `path` if it is missing or different.
pub fn write(path: &Path, value: &plist::Value) -> io::Result<Written> {
    let existing = plist::Value::from_file(path).ok();
    if existing.as_ref() == Some(value) {
        return Ok(Written::Unchanged);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    value.to_file_xml(path).map_err(io::Error::other)?;
    Ok(if existing.is_some() { Written::Updated } else { Written::Created })
}

/// ProgramArguments of an installed agent.
pub fn read_args(path: &Path) -> io::Result<Vec<String>> {
    let v = plist::Value::from_file(path).map_err(io::Error::other)?;
    let args = v
        .as_dictionary()
        .and_then(|d| d.get("ProgramArguments"))
        .and_then(|a| a.as_array())
        .ok_or_else(|| io::Error::other("no ProgramArguments"))?;
    Ok(args.iter().filter_map(|a| a.as_string().map(str::to_string)).collect())
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> io::Result<()> {
    let out = Command::new("/bin/launchctl").args(args).output()?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(io::Error::other(if msg.is_empty() { format!("exit {}", out.status) } else { msg }))
    }
}

/// Whether launchd has the agent loaded.
pub fn is_loaded() -> bool {
    Command::new("/bin/launchctl")
        .arg("print")
        .arg(format!("{}/{}", gui_domain(), label()))
        .output()
        .is_ok_and(|o| o.status.success())
}

/// `launchctl bootstrap gui/<uid> <plist>`: load and start the agent.
pub fn load(path: &Path) -> io::Result<()> {
    launchctl(&["bootstrap", &gui_domain(), &path.to_string_lossy()])
}

/// `launchctl bootout gui/<uid>/<label>`: stop (SIGTERM) and unload it.
/// It can return before the job is gone; see `unload_and_wait`.
pub fn unload() -> io::Result<()> {
    launchctl(&["bootout", &format!("{}/{}", gui_domain(), label())])
}

/// `unload`, then wait until launchd no longer has the job, i.e. the
/// supervisor has stopped its mounts and exited (its own escalation ends
/// within 15 s a mount).
pub fn unload_and_wait() -> io::Result<()> {
    unload()?;
    let t0 = std::time::Instant::now();
    while is_loaded() {
        if t0.elapsed() > std::time::Duration::from_secs(120) {
            return Err(io::Error::other("the supervisor did not exit within 2 minutes"));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(())
}

/// Restart it (e.g. after `make install`): `bootout`, which sends SIGTERM
/// so the supervisor stops its mounts cleanly, then `bootstrap`. `bootout`
/// can return while the old supervisor is still stopping its mounts, and
/// launchd refuses to load the job again until it has gone, so wait for
/// that (the supervisor's own stop escalation ends within 15 s a mount).
pub fn restart(path: &Path) -> io::Result<()> {
    if is_loaded() {
        unload_and_wait()?;
    }
    // launchd may still be tidying up the old job for a moment.
    let mut tries = 0;
    loop {
        match load(path) {
            Err(e) if tries < 20 => {
                tries += 1;
                log::debug!("bootstrap: {e}; retrying");
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_round_trip_and_unchanged() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("testdata/unit/agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("LaunchAgents/local.extstore.plist");
        let v = plist(Path::new("/x/extstore"), Path::new("/Users/u"), Path::new("/Users/u/s/supervisor.stderr"));
        assert_eq!(write(&p, &v).unwrap(), Written::Created);
        assert_eq!(write(&p, &v).unwrap(), Written::Unchanged);
        assert_eq!(read_args(&p).unwrap(), ["/x/extstore", "daemon"]);
        let v2 = plist(Path::new("/y/extstore"), Path::new("/Users/u"), Path::new("/Users/u/s/supervisor.stderr"));
        assert_eq!(write(&p, &v2).unwrap(), Written::Updated);
        let lint = Command::new("/usr/bin/plutil").arg("-lint").arg(&p).output().unwrap();
        assert!(lint.status.success(), "{}", String::from_utf8_lossy(&lint.stdout));
        let d = plist::Value::from_file(&p).unwrap();
        let env = d.as_dictionary().unwrap().get("EnvironmentVariables").unwrap().as_dictionary().unwrap();
        assert_eq!(env.get("HOME").unwrap().as_string(), Some("/Users/u"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
