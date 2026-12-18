// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Messages between the supervisor (`extstore daemon`) and a mount it runs
//! as a child (`extstore mount -f`).
//!
//! The child inherits one end of a `socketpair(AF_UNIX, SOCK_STREAM)` and
//! finds its number in `EXTSTORE_SUPERVISOR_FD`. Both directions carry one
//! JSON object per line, tagged by `"msg"`. EOF on the socket means the
//! other side is gone. A side that receives a message it does not know
//! answers `error` (child) or logs it (supervisor), so either can be newer
//! than the other.

use serde::{Deserialize, Serialize};

/// Environment variable naming the inherited socket's file descriptor.
pub const FD_ENV: &str = "EXTSTORE_SUPERVISOR_FD";

/// Exit status: the mount cannot start as configured (sysexits `EX_CONFIG`).
/// A supervisor does not retry it until the configuration changes.
pub const EXIT_CONFIG: u8 = 78;
/// Exit status: try again later, e.g. the mount point is still mounted or
/// busy (sysexits `EX_TEMPFAIL`). A supervisor retries with back-off.
pub const EXIT_TEMPFAIL: u8 = 75;

/// Child to supervisor.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "msg", rename_all = "kebab-case")]
pub enum FromChild {
    /// The mount is live.
    Ready {
        mountpoint: String,
        /// The drive's volume UUID, once pinned or learned.
        external_uuid: Option<String>,
    },
    /// The external drive became usable (`true`) or went away (`false`).
    Drive { present: bool },
    /// Sent periodically.
    Stats {
        journal_pending: u64,
        /// Allocated bytes and number of the files in the internal copy,
        /// from the running total (`usage.rs`); `None` until first counted.
        local_bytes: Option<u64>,
        #[serde(default)]
        local_files: Option<u64>,
    },
    /// Reply: done.
    Ok,
    /// Reply to `stop`: the mount point is busy (files are open).
    Busy,
    /// Reply to `drain`: every journal entry has been applied to the drive.
    Drained,
    /// Reply to `drain`: the drive is not connected, so it cannot be.
    DriveAbsent,
    /// Reply to `prepare-eject`: nothing is being copied to the drive, and
    /// nothing new will be for a while.
    EjectOk,
    /// Reply: the request failed or was not understood.
    Error { message: String },
}

/// Supervisor to child.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "msg", rename_all = "kebab-case")]
pub enum ToChild {
    /// Unmount and exit 0; answered `ok` once unmounted, or `busy`.
    Stop,
    /// Apply the whole journal to the drive; answered `drained`, or
    /// `drive-absent` if the drive is (or goes) away first.
    Drain,
    /// The supervisor watches volumes (DiskArbitration) and will send
    /// `drive-changed`: the mount can poll for its drive less often.
    DriveWatch,
    /// A volume with this UUID appeared, went, or was mounted or unmounted:
    /// check the drive now.
    DriveChanged { uuid: String },
    /// The volume with this UUID is about to be ejected: finish the copy in
    /// progress, start no new ones, then answer `eject-ok`.
    PrepareEject { uuid: String },
    /// New limits, applied without a restart; answered `ok`. Adding or
    /// removing the limit (`max_local` from or to none) needs a restart and
    /// is answered `error`.
    SetLimits { max_local: Option<u64>, evict_interval: u64, promote_after: u32, min_free: u64 },
}

/// One message as a line, newline included.
pub fn encode<T: Serialize>(m: &T) -> String {
    let mut s = serde_json::to_string(m).expect("protocol messages always serialize");
    s.push('\n');
    s
}

/// Parse one line (with or without its newline).
pub fn decode<'a, T: Deserialize<'a>>(line: &'a str) -> Result<T, String> {
    serde_json::from_str(line.trim_end()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        assert_eq!(encode(&ToChild::Stop), "{\"msg\":\"stop\"}\n");
        assert_eq!(encode(&FromChild::Busy), "{\"msg\":\"busy\"}\n");
        assert_eq!(encode(&FromChild::Drive { present: true }), "{\"msg\":\"drive\",\"present\":true}\n");
        assert_eq!(
            encode(&FromChild::Stats { journal_pending: 3, local_bytes: None, local_files: None }),
            "{\"msg\":\"stats\",\"journal_pending\":3,\"local_bytes\":null,\"local_files\":null}\n"
        );
        // From a child without the files count (an older binary).
        assert_eq!(
            decode::<FromChild>("{\"msg\":\"stats\",\"journal_pending\":0,\"local_bytes\":5}").unwrap(),
            FromChild::Stats { journal_pending: 0, local_bytes: Some(5), local_files: None }
        );
    }

    #[test]
    fn round_trip() {
        let all = [
            FromChild::Ready {
                mountpoint: "/Users/u/.cache".into(),
                external_uuid: Some("6F1C2A4B-0D3E-4F5A-8B9C-0123456789AB".into()),
            },
            FromChild::Ready { mountpoint: "/x".into(), external_uuid: None },
            FromChild::Drive { present: false },
            FromChild::Stats { journal_pending: 0, local_bytes: Some(1 << 30), local_files: Some(12) },
            FromChild::Ok,
            FromChild::Busy,
            FromChild::Drained,
            FromChild::DriveAbsent,
            FromChild::EjectOk,
            FromChild::Error { message: "unknown message".into() },
        ];
        for m in all {
            assert_eq!(decode::<FromChild>(&encode(&m)).unwrap(), m);
        }
        for m in [
            ToChild::Stop,
            ToChild::Drain,
            ToChild::DriveWatch,
            ToChild::DriveChanged { uuid: "6F1C2A4B-0D3E-4F5A-8B9C-0123456789AB".into() },
            ToChild::PrepareEject { uuid: "6F1C2A4B-0D3E-4F5A-8B9C-0123456789AB".into() },
            ToChild::SetLimits { max_local: Some(1 << 30), evict_interval: 30, promote_after: 2, min_free: 1 << 30 },
            ToChild::SetLimits { max_local: None, evict_interval: 5, promote_after: 0, min_free: 0 },
        ] {
            assert_eq!(decode::<ToChild>(&encode(&m)).unwrap(), m);
        }
        assert_eq!(encode(&FromChild::DriveAbsent), "{\"msg\":\"drive-absent\"}\n");
    }

    #[test]
    fn unknown_or_bad_lines() {
        assert!(decode::<ToChild>("{\"msg\":\"set-limits\",\"max_local\":1}").is_err(), "missing fields");
        assert!(decode::<ToChild>("{\"msg\":\"set-everything\"}").is_err());
        assert_eq!(encode(&ToChild::PrepareEject { uuid: "U".into() }), "{\"msg\":\"prepare-eject\",\"uuid\":\"U\"}\n");
        assert!(decode::<ToChild>("not json").is_err());
        assert!(decode::<FromChild>("{}").is_err());
    }
}
