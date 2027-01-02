use crate::schema::{FileChecksum, IoPolicy};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

const STREAM_BUF_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct DiskUsage {
    pub mount_target: String,
    pub filesystem: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub avail_bytes: u64,
    pub use_pct: f64,
}

/// Reads mount disk usage quickly via `df -P -B1 <path>` (zero recursive walk, zero unsafe FFI).
pub fn query_disk_usage(path: &Path) -> Result<DiskUsage> {
    let out = Command::new("df")
        .args(["-P", "-B1"])
        .arg(path)
        .output()
        .with_context(|| format!("failed to invoke df for {}", path.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("df failed for {}: {}", path.display(), stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("unexpected df output for {}", path.display()))?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 6 {
        bail!("unexpected df row format: '{}'", line);
    }
    let filesystem = cols[0].to_string();
    let total_bytes: u64 = cols[1].parse().context("failed to parse total bytes")?;
    let used_bytes: u64 = cols[2].parse().context("failed to parse used bytes")?;
    let avail_bytes: u64 = cols[3].parse().context("failed to parse avail bytes")?;
    let mount_target = cols[5..].join(" ");
    let use_pct = if total_bytes > 0 {
        (used_bytes as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };

    Ok(DiskUsage {
        mount_target,
        filesystem,
        total_bytes,
        used_bytes,
        avail_bytes,
        use_pct,
    })
}

/// Computes SHA256 hex digest of a single file using bounded 64KB streaming I/O.
pub fn sha256_file_streaming(path: &Path) -> Result<(String, u64)> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut reader = BufReader::with_capacity(STREAM_BUF_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("failed reading {} for hashing", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = format!("{:x}", hasher.finalize());
    Ok((digest, total))
}

/// Streams through files under `root` in deterministic lexical order, hashing each file with
/// bounded memory and computing an aggregate SHA256 over `relative_path + sha256`.
pub fn hash_directory_streaming(root: &Path) -> Result<(Vec<FileChecksum>, u64, String)> {
    let mut files = Vec::new();
    let mut total_bytes = 0u64;

    if root.is_file() {
        let (digest, bytes) = sha256_file_streaming(root)?;
        let rel = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        files.push(FileChecksum {
            relative_path: rel.clone(),
            bytes,
            sha256: digest.clone(),
        });
        let mut agg = Sha256::new();
        agg.update(rel.as_bytes());
        agg.update(b":");
        agg.update(digest.as_bytes());
        agg.update(b"\n");
        return Ok((files, bytes, format!("{:x}", agg.finalize())));
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.with_context(|| format!("failed walking {}", root.display()))?;
        if entry.file_type().is_file() {
            paths.push(entry.into_path());
        }
    }
    paths.sort();

    let mut agg = Sha256::new();
    for path in paths {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let (digest, bytes) = sha256_file_streaming(&path)?;
        total_bytes += bytes;
        agg.update(rel.as_bytes());
        agg.update(b":");
        agg.update(digest.as_bytes());
        agg.update(b"\n");
        files.push(FileChecksum {
            relative_path: rel,
            bytes,
            sha256: digest,
        });
    }

    Ok((files, total_bytes, format!("{:x}", agg.finalize())))
}

/// Parses human-readable `du -h` sizes like `1.6T`, `250G`, `139M`, `208K`, `4.0K`, `512B`, `0`.
pub fn parse_human_size(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        bail!("empty size string");
    }
    let last = trimmed.chars().last().unwrap();
    let (num_part, mult): (&str, f64) = match last {
        'K' | 'k' => (&trimmed[..trimmed.len() - 1], 1024.0),
        'M' | 'm' => (&trimmed[..trimmed.len() - 1], 1024.0_f64.powi(2)),
        'G' | 'g' => (&trimmed[..trimmed.len() - 1], 1024.0_f64.powi(3)),
        'T' | 't' => (&trimmed[..trimmed.len() - 1], 1024.0_f64.powi(4)),
        'P' | 'p' => (&trimmed[..trimmed.len() - 1], 1024.0_f64.powi(5)),
        'B' | 'b' => (&trimmed[..trimmed.len() - 1], 1.0),
        c if c.is_ascii_digit() => (trimmed, 1.0),
        _ => bail!("unrecognized size unit in '{}'", trimmed),
    };
    let val: f64 = num_part
        .parse()
        .with_context(|| format!("invalid numeric size '{}'", trimmed))?;
    if !val.is_finite() || val < 0.0 {
        bail!("invalid negative or non-finite size '{}'", trimmed);
    }
    Ok((val * mult).round() as u64)
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

/// Builds a `Command` wrapped with `nice -n <nice> ionice -c <class> <program>`.
pub fn throttled_command(io: &IoPolicy, program: &str) -> Command {
    let mut cmd = Command::new("nice");
    cmd.args([
        "-n",
        &io.nice.to_string(),
        "ionice",
        "-c",
        &io.ionice_class.to_string(),
        program,
    ]);
    cmd
}

/// Returns age in whole days based on SystemTime vs `now`.
pub fn age_days(mtime: SystemTime, now: SystemTime) -> u64 {
    now.duration_since(mtime)
        .unwrap_or(Duration::ZERO)
        .as_secs()
        / 86_400
}

/// Estimates directory size and latest mtime with bounded depth & streaming walk.
/// Never follows symlinks.
pub fn dir_size_and_latest_mtime(path: &Path, max_depth: usize) -> (u64, Option<SystemTime>) {
    let mut total_bytes = 0u64;
    let mut latest: Option<SystemTime> = None;

    for entry in WalkDir::new(path).max_depth(max_depth).follow_links(false) {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if let Ok(mtime) = meta.modified() {
            latest = Some(match latest {
                Some(prev) if prev >= mtime => prev,
                _ => mtime,
            });
        }
        if meta.is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    (total_bytes, latest)
}

/// Strictly validates that `candidate` is a strict descendant of `approved_parent`,
/// with no `..` traversal components and no symlink escape.
pub fn is_safe_strict_child(candidate: &Path, approved_parent: &Path) -> bool {
    // Reject any raw `..` components first
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }

    let Ok(parent_canon) = approved_parent.canonicalize() else {
        return false;
    };

    // For symlinks themselves, check parent directory canonical path rather than following target
    let candidate_parent = match candidate.parent() {
        Some(p) => p,
        None => return false,
    };
    let Ok(cand_parent_canon) = candidate_parent.canonicalize() else {
        return false;
    };
    let Some(file_name) = candidate.file_name() else {
        return false;
    };
    let resolved = cand_parent_canon.join(file_name);

    // Must be strictly inside parent_canon (not equal to parent_canon itself)
    resolved.starts_with(&parent_canon) && resolved != parent_canon
}

/// Normalizes a filesystem path string into a cross-platform comparison key:
/// strips Windows verbatim `\\?\` prefix, converts `\` to `/`, collapses duplicate slashes,
/// trims trailing slashes, and lowercases on Windows.
pub fn normalize_path_key(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    if s != "/" {
        let trimmed = s.trim_end_matches('/');
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            s = format!("{}/", trimmed);
        } else {
            s = trimmed.to_string();
        }
    }
    #[cfg(windows)]
    {
        s = s.to_ascii_lowercase();
    }
    s
}

/// Creates a path symlink cross-platform. On Windows, falls back to an unprivileged
/// NTFS Directory Junction (`mklink /J`) when `symlink_dir` returns `ERROR_PRIVILEGE_NOT_HELD` (1314).
#[cfg(unix)]
pub fn create_path_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
pub fn create_path_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(1314) => create_windows_junction(target, link),
            Err(err) => Err(err),
        }
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[cfg(windows)]
fn strip_win_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\")
        .unwrap_or(&s)
        .replace('/', "\\")
}

#[cfg(windows)]
fn create_windows_junction(target: &Path, link: &Path) -> std::io::Result<()> {
    let link_s = strip_win_verbatim(link);
    let target_s = strip_win_verbatim(target);
    let status = Command::new("cmd.exe")
        .args(["/C", "mklink", "/J", &link_s, &target_s])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("mklink /J failed for {} -> {}", link_s, target_s),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_human_size_units() {
        assert_eq!(parse_human_size("512B").unwrap(), 512);
        assert_eq!(parse_human_size("4.0K").unwrap(), 4096);
        assert_eq!(parse_human_size("139M").unwrap(), 139 * 1024 * 1024);
        assert_eq!(parse_human_size("1.5G").unwrap(), (1.5 * 1024.0_f64.powi(3)) as u64);
        assert!(parse_human_size("1.6T").unwrap() > 1024_u64.pow(4));
        assert!(parse_human_size("-5G").is_err());
        assert!(parse_human_size("abc").is_err());
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
    }
}
