// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Command-line value parsing and default locations.

use std::path::{Component, Path, PathBuf};

/// Parse a byte size such as `512M`, `20G`, `1.5T` or a plain byte count.
/// Suffixes are binary (K = 1024).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().map_err(|_| format!("invalid size '{s}'"))?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        other => return Err(format!("unknown size unit '{other}' in '{s}'")),
    };
    let bytes = num * mult as f64;
    if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err(format!("size out of range: '{s}'"));
    }
    Ok(bytes as u64)
}

/// Validate a mount name: one path component of safe characters.
pub fn parse_name(s: &str) -> Result<String, String> {
    if !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        Ok(s.to_string())
    } else {
        Err(format!("invalid name '{s}' (use letters, digits, '.', '_', '-')"))
    }
}

/// `~/Library/Application Support/extstore`
pub fn support_root(home: &Path) -> PathBuf {
    home.join("Library/Application Support/extstore")
}

/// Default mount name, derived from the mount point: the path relative to
/// $HOME (or /), with leading dots dropped from each component, joined by
/// '-'. `~/.cache` -> `cache`, `~/Library/Developer/Xcode/DerivedData` ->
/// `Library-Developer-Xcode-DerivedData`, `/opt/data` -> `opt-data`.
pub fn derive_name(mountpoint: &Path, home: &Path) -> String {
    let rel = mountpoint.strip_prefix(home).unwrap_or(mountpoint);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().trim_start_matches('.').to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
        })
        .collect();
    if parts.is_empty() { "home".to_string() } else { parts.join("-") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("20G").unwrap(), 20 << 30);
        assert_eq!(parse_size("20GiB").unwrap(), 20 << 30);
        assert_eq!(parse_size("1.5T").unwrap(), 3 << 39);
        assert!(parse_size("12Q").is_err());
        assert!(parse_size("G").is_err());
    }

    #[test]
    fn names() {
        let home = Path::new("/Users/a");
        assert_eq!(derive_name(Path::new("/Users/a/.cache"), home), "cache");
        assert_eq!(
            derive_name(Path::new("/Users/a/Library/Developer/Xcode/DerivedData"), home),
            "Library-Developer-Xcode-DerivedData"
        );
        assert_eq!(derive_name(Path::new("/opt/my data"), home), "opt-my_data");
        assert_eq!(derive_name(home, home), "home");
        assert!(parse_name("cache").is_ok());
        assert!(parse_name("a/b").is_err());
        assert!(parse_name("..").is_err());
    }
}
