//! LaunchAgent that mounts at login: `~/Library/LaunchAgents/local.extstore.<name>.plist`.
//!
//! Unused until milestone 11, when `extstore setup` installs the single
//! agent (`local.extstore`, running `extstore daemon`).
#![allow(dead_code)]
//!
//! The agent runs the same `extstore` binary in the foreground with the
//! options given to `extstore setup`. launchd restarts it if it crashes, but
//! not after a clean exit (e.g. `umount`), and logs go to
//! `<state>/extstore.log`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn label(name: &str) -> String {
    format!("local.extstore.{name}")
}

pub fn plist_path(home: &Path, name: &str) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{}.plist", label(name)))
}

/// Write the agent's plist.
pub fn write_plist(path: &Path, name: &str, args: &[String], log: &Path) -> io::Result<()> {
    use plist::{Dictionary, Value};
    let mut d = Dictionary::new();
    d.insert("Label".into(), Value::String(label(name)));
    d.insert("ProgramArguments".into(), Value::Array(args.iter().cloned().map(Value::String).collect()));
    d.insert("RunAtLoad".into(), Value::Boolean(true));
    // Restart after a crash, not after a clean unmount.
    let mut keep = Dictionary::new();
    keep.insert("SuccessfulExit".into(), Value::Boolean(false));
    d.insert("KeepAlive".into(), Value::Dictionary(keep));
    let mut env = Dictionary::new();
    env.insert("RUST_LOG".into(), Value::String("info".into()));
    d.insert("EnvironmentVariables".into(), Value::Dictionary(env));
    let log = log.to_string_lossy().into_owned();
    d.insert("StandardOutPath".into(), Value::String(log.clone()));
    d.insert("StandardErrorPath".into(), Value::String(log));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Value::Dictionary(d).to_file_xml(path).map_err(io::Error::other)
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

/// The value following `opt` in an argument list.
pub fn arg_value<'a>(args: &'a [String], opt: &str) -> Option<&'a str> {
    args.iter().position(|a| a == opt).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

/// `launchctl bootstrap gui/<uid> <plist>`: load and start the agent.
pub fn load(path: &Path) -> io::Result<()> {
    let out = Command::new("/bin/launchctl").arg("bootstrap").arg(gui_domain()).arg(path).output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }
}

/// `launchctl bootout gui/<uid>/<label>`: stop and unload the agent.
pub fn unload(name: &str) -> io::Result<()> {
    let out = Command::new("/bin/launchctl")
        .arg("bootout")
        .arg(format!("{}/{}", gui_domain(), label(name)))
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_round_trip() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("agent-{}.plist", std::process::id()));
        let args: Vec<String> = ["/x/extstore", "--name", "cache", "--external", "/Volumes/A b/c&d", "-f", "/Users/u/.cache"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        write_plist(&p, "cache", &args, Path::new("/tmp/log")).unwrap();
        assert_eq!(read_args(&p).unwrap(), args);
        assert_eq!(arg_value(&args, "--external"), Some("/Volumes/A b/c&d"));
        assert_eq!(arg_value(&args, "--max-local"), None);
        let _ = std::fs::remove_file(&p);
        assert_eq!(label("cache"), "local.extstore.cache");
    }
}
