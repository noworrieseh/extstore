// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The supervisor's control socket: `~/Library/Application Support/extstore/control.sock`.
//!
//! The CLI connects, sends one request (a JSON object on one line, tagged by
//! `"cmd"`) and reads one reply (tagged by `"reply"`). Some requests are
//! answered only when done: `start` once the mount is live (or has failed),
//! `stop` once the child has exited (or `busy`), `drain` once the journal is
//! applied. The socket is mode 0600 and the supervisor accepts only its own
//! user (`getpeereid`).

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config;

pub const SOCKET_NAME: &str = "control.sock";

/// `control.sock` in the support folder. A Unix socket path must fit in
/// 104 bytes, so if that one is too long (a deep `HOME`, as in the tests)
/// the socket goes in the per-user temp folder instead, named by a hash of
/// the support folder so every process for the same `HOME` agrees on it.
pub fn socket_path(home: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let root = config::support_root(home);
    let p = root.join(SOCKET_NAME);
    if p.as_os_str().len() < 100 {
        return p;
    }
    // FNV-1a: stable across builds, unlike DefaultHasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in root.as_os_str().as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    user_temp_dir().join(format!("extstore-{h:016x}.sock"))
}

/// The per-user temp folder (`/var/folders/…/T/`), which launchd agents and
/// shells agree on, unlike `$TMPDIR`, which may be unset.
fn user_temp_dir() -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 1024];
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    if n > 0 && n <= buf.len() {
        buf.truncate(n - 1);
        return PathBuf::from(std::ffi::OsStr::from_bytes(&buf));
    }
    std::env::temp_dir()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    /// (Re)read this mount's entry from the config and start it.
    Start {
        name: String,
    },
    Stop {
        name: String,
        force: bool,
    },
    Restart {
        name: String,
    },
    /// Apply the mount's journal to its drive.
    Drain {
        name: String,
    },
    /// Drop a mount that is no longer in the config (it must be stopped).
    Forget {
        name: String,
    },
    /// Re-read the config and apply what changed.
    Reload,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum Reply {
    Ok,
    Busy,
    DriveAbsent,
    Error {
        message: String,
    },
    Status {
        mounts: Vec<MountStatus>,
        /// Why the config file on disk is not the one in effect, if it is not.
        #[serde(default)]
        config_error: Option<String>,
    },
    /// Reply to `reload`: what it did, one line per mount that changed.
    Reloaded {
        changes: Vec<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MountStatus {
    pub name: String,
    pub mountpoint: String,
    /// `waiting`, `starting`, `running`, `stopping`, `stopped`, `failed`, `removing`.
    pub state: String,
    /// Why it failed, or when it will be retried.
    pub detail: Option<String>,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub drive: Option<bool>,
    pub journal_pending: Option<u64>,
    pub local_bytes: Option<u64>,
    #[serde(default)]
    pub local_files: Option<u64>,
}

/// Send `req` to the running supervisor and wait for the reply.
/// `Ok(None)`: no supervisor is running.
pub fn request(home: &Path, req: &Request, timeout: Option<Duration>) -> io::Result<Option<Reply>> {
    let path = socket_path(home);
    let mut s = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    };
    s.set_read_timeout(timeout)?;
    let mut line = serde_json::to_string(req).map_err(io::Error::other)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut r = BufReader::new(s);
    let mut answer = String::new();
    if r.read_line(&mut answer)? == 0 {
        return Err(io::Error::other("the supervisor closed the connection without answering"));
    }
    serde_json::from_str(answer.trim_end()).map(Some).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let r = Request::Stop { name: "cache".into(), force: false };
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"cmd":"stop","name":"cache","force":false}"#);
        assert_eq!(serde_json::to_string(&Reply::DriveAbsent).unwrap(), r#"{"reply":"drive-absent"}"#);
        for r in [
            Request::Status,
            Request::Start { name: "a".into() },
            Request::Restart { name: "a".into() },
            Request::Drain { name: "a".into() },
            Request::Forget { name: "a".into() },
            Request::Reload,
        ] {
            assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
        }
        let st = Reply::Status {
            mounts: vec![MountStatus {
                name: "a".into(),
                mountpoint: "/m".into(),
                state: "running".into(),
                detail: None,
                pid: Some(7),
                uptime_secs: Some(3),
                drive: Some(true),
                journal_pending: Some(0),
                local_bytes: None,
                local_files: Some(1),
            }],
            config_error: Some("bad".into()),
        };
        assert_eq!(serde_json::from_str::<Reply>(&serde_json::to_string(&st).unwrap()).unwrap(), st);
        let r = Reply::Reloaded { changes: vec!["'a': added".into()] };
        assert_eq!(serde_json::from_str::<Reply>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
        // A status from a supervisor without the field still parses.
        let old = r#"{"reply":"status","mounts":[]}"#;
        assert_eq!(serde_json::from_str::<Reply>(old).unwrap(), Reply::Status { mounts: vec![], config_error: None });
        assert_eq!(serde_json::from_str::<Reply>(&serde_json::to_string(&st).unwrap()).unwrap(), st);
    }

    #[test]
    fn long_homes_get_a_short_socket_path() {
        let short = socket_path(Path::new("/Users/u"));
        assert_eq!(short, PathBuf::from("/Users/u/Library/Application Support/extstore/control.sock"));
        let deep = Path::new("/Users/u/Projects/extstore/testdata/some-long-test-name/home");
        let p = socket_path(deep);
        assert!(p.as_os_str().len() < 104, "{}", p.display());
        assert_eq!(p, socket_path(deep), "stable");
        assert_ne!(p, socket_path(&deep.join("x")), "per home");
    }

    #[test]
    fn no_supervisor_is_none() {
        let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit/no-such-home");
        assert_eq!(request(&home, &Request::Status, Some(Duration::from_secs(1))).unwrap(), None);
    }
}
