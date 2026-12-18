// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Moving files into the local tree: the contents of an existing directory
//! when `extstore setup` takes it over, and files written into the bare
//! mount point while extstore was not running (tools keep writing to
//! `~/.cache` whether or not it is mounted).
//!
//! Entries are moved with rename(2), so both trees must be on the same
//! volume. Directories are merged; on a name clash the incoming entry wins
//! (it is the newer one: written after the local tree was last mounted, or
//! being migrated on purpose).

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Move everything in `from` into `to`. Returns the mount-relative paths
/// (starting with '/') of every moved entry, parents before children, so
/// they can be queued for write-back.
pub fn adopt(from: &Path, to: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    merge(from, to, b"", &mut out)?;
    Ok(out)
}

fn child_rel(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut r = prefix.to_vec();
    r.push(b'/');
    r.extend_from_slice(name);
    r
}

/// Every path in the tree at `path` (itself first).
fn collect(path: &Path, rel: Vec<u8>, out: &mut Vec<Vec<u8>>) {
    let is_dir = fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false);
    out.push(rel.clone());
    if is_dir && let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            collect(&e.path(), child_rel(&rel, e.file_name().as_bytes()), out);
        }
    }
}

fn merge(src_dir: &Path, dst_dir: &Path, prefix: &[u8], out: &mut Vec<Vec<u8>>) -> io::Result<()> {
    for e in fs::read_dir(src_dir)? {
        let e = e?;
        let name = e.file_name();
        let (src, dst) = (src_dir.join(&name), dst_dir.join(&name));
        let rel = child_rel(prefix, name.as_bytes());
        let src_is_dir = e.file_type()?.is_dir();
        match fs::symlink_metadata(&dst) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::rename(&src, &dst)?;
                collect(&dst, rel, out);
            }
            Err(err) => return Err(err),
            Ok(d) if d.is_dir() && src_is_dir => {
                out.push(rel.clone());
                merge(&src, &dst, &rel, out)?;
                let _ = fs::remove_dir(&src);
            }
            Ok(d) => {
                // Clash of different kinds, or two files: the incoming one wins.
                if d.is_dir() {
                    fs::remove_dir_all(&dst)?;
                } else if src_is_dir {
                    fs::remove_file(&dst)?;
                }
                fs::rename(&src, &dst)?;
                collect(&dst, rel, out);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_with_incoming_winning() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("testdata/unit/adopt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (from, to) = (base.join("from"), base.join("to"));
        fs::create_dir_all(from.join("d/sub")).unwrap();
        fs::create_dir_all(to.join("d")).unwrap();
        fs::write(from.join("new.txt"), "new").unwrap();
        fs::write(from.join("d/clash.txt"), "incoming").unwrap();
        fs::write(to.join("d/clash.txt"), "old").unwrap();
        fs::write(to.join("d/keep.txt"), "keep").unwrap();
        fs::write(from.join("d/sub/x"), "x").unwrap();
        fs::create_dir(to.join("was-dir")).unwrap();
        fs::write(to.join("was-dir/y"), "y").unwrap();
        fs::write(from.join("was-dir"), "now a file").unwrap();

        let mut rels: Vec<String> =
            adopt(&from, &to).unwrap().iter().map(|r| String::from_utf8_lossy(r).into_owned()).collect();
        rels.sort();
        assert_eq!(rels, ["/d", "/d/clash.txt", "/d/sub", "/d/sub/x", "/new.txt", "/was-dir"]);
        assert_eq!(fs::read_to_string(to.join("d/clash.txt")).unwrap(), "incoming");
        assert_eq!(fs::read_to_string(to.join("d/keep.txt")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(to.join("d/sub/x")).unwrap(), "x");
        assert_eq!(fs::read_to_string(to.join("was-dir")).unwrap(), "now a file");
        assert_eq!(fs::read_dir(&from).unwrap().count(), 0, "source emptied");
        let _ = fs::remove_dir_all(&base);
    }
}
