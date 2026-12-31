use crate::fs_utils::sha256_file_streaming;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const VALID_CATEGORIES: &[&str] = &[
    "compute", "vision", "media", "io", "protocol", "storage", "ui", "runtime",
];

pub const MIDDLE_DOT: char = '\u{00B7}';

/// Detects local machine absolute paths (Unix `/dir/...`, Windows `C:\...` / `C:/...`,
/// UNC `\\server\...`, or `file:///...`) inside a comment-stripped manifest/build line.
/// Ignores relative paths (`./`, `../`), scoped npm packages (`@scope/pkg`), remote URLs
/// (`https://`, `ssh://`, `git://`), and `/dev/null`.
pub fn find_forbidden_local_path(line: &str) -> Option<String> {
    // 1. Inspect double- and single-quoted string contents first
    for segment in extract_quoted_segments(line) {
        if let Some(hit) = check_segment_for_abs_path(segment) {
            return Some(hit);
        }
    }

    // 2. Inspect unquoted whitespace tokens (e.g. justfile or CI scripts)
    for token in line.split_whitespace() {
        let trimmed = token.trim_matches(|c| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '>' | '<'
            )
        });
        if let Some(hit) = check_token_for_abs_path(trimmed) {
            return Some(hit);
        }
    }

    None
}

fn extract_quoted_segments(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            let start = i + 1;
            i += 1;
            let mut escaped = false;
            while i < len {
                let b = bytes[i];
                if escaped {
                    escaped = false;
                } else if q == b'"' && b == b'\\' {
                    escaped = true;
                } else if b == q {
                    out.push(&line[start..i]);
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn check_segment_for_abs_path(segment: &str) -> Option<String> {
    let trimmed = segment.trim();
    if let Some(hit) = check_token_for_abs_path(trimmed) {
        return Some(hit);
    }
    for tok in trimmed.split_whitespace() {
        let clean = tok.trim_matches(|c| matches!(c, ',' | ';' | '(' | ')' | '>' | '<'));
        if let Some(hit) = check_token_for_abs_path(clean) {
            return Some(hit);
        }
    }
    None
}

fn check_token_for_abs_path(token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    if is_forbidden_path_atom(token) {
        return Some(token.to_string());
    }
    if token.contains('=') {
        for rhs in token.split('=').skip(1) {
            let clean = rhs.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
            if is_forbidden_path_atom(clean) {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn is_forbidden_path_atom(atom: &str) -> bool {
    if atom.is_empty() {
        return false;
    }

    // Handle `file://...` and `file:...` schemes explicitly
    if let Some(rest) = atom
        .strip_prefix("file://")
        .or_else(|| atom.strip_prefix("file:"))
    {
        return is_unix_abs_path(rest) || is_windows_abs_path(rest);
    }

    // Allow remote URLs (https://, http://, ssh://, git://, etc.)
    if atom.contains("://") {
        return false;
    }

    is_unix_abs_path(atom) || is_windows_abs_path(atom)
}

fn is_unix_abs_path(s: &str) -> bool {
    if s == "/dev/null" {
        return false;
    }
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'/' {
        return false;
    }
    // Require a real path segment starting with ASCII alnum or '_' (ignores "/", "/*", "/ ")
    let second = bytes[1];
    if !(second.is_ascii_alphanumeric() || second == b'_') {
        return false;
    }
    // Require either a second slash (`/dir/sub`) or a known top-level unix root segment (`/opt`, `/tmp`, `/home`, etc.)
    // Actually any `/segment` in Cargo.toml/package.json/build.rs is an absolute Unix path;
    // avoid false positives on regex/flag tokens like `/a` by requiring either a nested `/` or len >= 3.
    s[1..].contains('/') || bytes.len() >= 3
}

fn is_windows_abs_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    // Drive-letter absolute path: C:\... or C:/... (also escaped JSON/Rust C:\\...)
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    // UNC path: \\server\share or JSON/Rust-escaped \\\\server\\share
    if let Some(rest) = s.strip_prefix("\\\\\\\\").or_else(|| s.strip_prefix("\\\\")) {
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

pub fn validate_category(category: &str) -> Result<()> {
    if VALID_CATEGORIES.contains(&category) {
        Ok(())
    } else {
        bail!(
            "invalid category '{}': expected one of [{}]",
            category,
            VALID_CATEGORIES.join(", ")
        )
    }
}

pub fn validate_kebab_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!(
            "invalid component name '{}': length must be 1..=64 characters",
            name
        );
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        bail!(
            "invalid component name '{}': must start with a lowercase ASCII letter (kebab-case)",
            name
        );
    }
    if bytes[bytes.len() - 1] == b'-' {
        bail!(
            "invalid component name '{}': must not end with '-'",
            name
        );
    }
    let mut prev_dash = false;
    for &ch in bytes {
        let valid = ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-';
        if !valid {
            bail!(
                "invalid component name '{}': only lowercase ASCII letters, digits, and '-' are allowed",
                name
            );
        }
        if ch == b'-' && prev_dash {
            bail!(
                "invalid component name '{}': consecutive '--' is not allowed",
                name
            );
        }
        prev_dash = ch == b'-';
    }
    Ok(())
}

pub fn should_skip_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | "dist" | ".cache" | ".lico"
    )
}

pub fn is_component_dir(path: &Path) -> bool {
    path.is_dir()
        && (path.join("contract").is_dir()
            || path.join("impl").is_dir()
            || path.join("tests").is_dir())
}

pub fn is_workspace_root(path: &Path) -> bool {
    path.is_dir() && (path.join("COMPONENTS.toml").is_file() || path.join("Cargo.toml").is_file())
}

/// Discovers all component directories under `<workspace_root>/<category>/<name>`.
pub fn discover_components(workspace_root: &Path) -> Result<Vec<PathBuf>> {
    let mut components = Vec::new();
    for category in VALID_CATEGORIES {
        let category_dir = workspace_root.join(category);
        if !category_dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&category_dir)
            .with_context(|| format!("failed to read category dir {}", category_dir.display()))?;
        for entry_res in entries {
            let entry = entry_res.with_context(|| {
                format!("failed to read entry in {}", category_dir.display())
            })?;
            let path = entry.path();
            if is_component_dir(&path) {
                components.push(path);
            }
        }
    }
    components.sort();
    Ok(components)
}

/// Infers `<category>/<name>` and version from a component directory.
pub fn read_component_identity(component_dir: &Path) -> (String, String) {
    let canon = component_dir
        .canonicalize()
        .unwrap_or_else(|_| component_dir.to_path_buf());
    let name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let category = canon
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let component_id = if VALID_CATEGORIES.contains(&category) {
        format!("{category}/{name}")
    } else {
        name.to_string()
    };

    let version = read_manifest_version(&canon.join("contract"))
        .or_else(|| read_manifest_version(&canon.join("impl")))
        .unwrap_or_else(|| "0.0.1".to_string());

    (component_id, version)
}

fn read_manifest_version(part_dir: &Path) -> Option<String> {
    let cargo_path = part_dir.join("Cargo.toml");
    if cargo_path.is_file() {
        if let Ok(content) = fs::read_to_string(&cargo_path) {
            if let Ok(parsed) = content.parse::<toml::Value>() {
                if let Some(version) = parsed
                    .get("package")
                    .and_then(|pkg| pkg.get("version"))
                    .and_then(|v| v.as_str())
                {
                    return Some(version.to_string());
                }
            }
        }
    }
    let pkg_json = part_dir.join("package.json");
    if pkg_json.is_file() {
        if let Ok(content) = fs::read_to_string(&pkg_json) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(version) = parsed.get("version").and_then(|v| v.as_str()) {
                    return Some(version.to_string());
                }
            }
        }
    }
    None
}

/// Computes a deterministic SHA-256 over a component part (`contract`, `impl`, or `tests`):
/// hashes sorted manifest files (`Cargo.toml`, `package.json`, `tsconfig.json`, `build.rs`)
/// plus all files under `src/`.
pub fn hash_component_part(part_dir: &Path) -> Result<String> {
    if !part_dir.is_dir() {
        bail!("component part directory does not exist: {}", part_dir.display());
    }

    let mut candidate_files: BTreeSet<PathBuf> = BTreeSet::new();
    for manifest_name in ["Cargo.toml", "package.json", "tsconfig.json", "build.rs"] {
        let manifest_path = part_dir.join(manifest_name);
        if manifest_path.is_file() {
            candidate_files.insert(manifest_path);
        }
    }

    let src_dir = part_dir.join("src");
    if src_dir.is_dir() {
        for entry in WalkDir::new(&src_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.file_type().is_dir() {
                    let name = e.file_name().to_str().unwrap_or("");
                    return !should_skip_dir_name(name);
                }
                true
            })
        {
            let entry = entry.with_context(|| {
                format!("failed walking {} for hashing", src_dir.display())
            })?;
            if entry.file_type().is_file() {
                candidate_files.insert(entry.into_path());
            }
        }
    }

    let mut agg = Sha256::new();
    for file_path in candidate_files {
        let rel = file_path
            .strip_prefix(part_dir)
            .unwrap_or(&file_path)
            .to_string_lossy()
            .replace('\\', "/");
        let (file_hash, _bytes) = sha256_file_streaming(&file_path)?;
        agg.update(rel.as_bytes());
        agg.update(b"\0");
        agg.update(file_hash.as_bytes());
        agg.update(b"\n");
    }

    Ok(format!("{:x}", agg.finalize()))
}

/// Counts non-empty, non-comment-only source lines across `contract/src/` and `impl/src/`.
pub fn count_non_test_loc(component_dir: &Path) -> Result<u64> {
    let mut total_lines = 0u64;
    for part_name in ["contract", "impl"] {
        let src_dir = component_dir.join(part_name).join("src");
        if !src_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&src_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.file_type().is_dir() {
                    let name = e.file_name().to_str().unwrap_or("");
                    return !should_skip_dir_name(name);
                }
                true
            })
        {
            let entry = entry
                .with_context(|| format!("failed walking {} for LOC", src_dir.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !is_source_code_file(path) {
                continue;
            }
            let content = fs::read_to_string(path)
                .with_context(|| format!("failed reading {} for LOC", path.display()))?;
            total_lines += count_code_lines(&content);
        }
    }
    Ok(total_lines)
}

pub fn is_source_code_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("rs" | "ts" | "tsx" | "js" | "mjs" | "cu" | "cuh" | "s" | "S")
    )
}

fn count_code_lines(content: &str) -> u64 {
    let mut loc = 0u64;
    let mut block_depth: usize = 0;

    for raw_line in content.lines() {
        let mut chars = raw_line.chars().peekable();
        let mut has_code = false;

        while let Some(ch) = chars.next() {
            if block_depth > 0 {
                if ch == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    block_depth += 1;
                } else if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    block_depth -= 1;
                }
                continue;
            }

            if ch.is_whitespace() {
                continue;
            }
            if ch == '/' && chars.peek() == Some(&'/') {
                break;
            }
            if ch == '/' && chars.peek() == Some(&'*') {
                chars.next();
                block_depth += 1;
                continue;
            }
            has_code = true;
            break;
        }

        if has_code {
            loc += 1;
        }
    }

    loc
}

pub fn has_hot_kernels(component_dir: &Path) -> bool {
    let kernels_dir = component_dir.join("impl").join("src").join("kernels");
    if kernels_dir.is_dir() {
        return true;
    }
    let impl_src = component_dir.join("impl").join("src");
    if !impl_src.is_dir() {
        return false;
    }
    for entry in WalkDir::new(&impl_src).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_string_lossy();
            if name.ends_with(".hot.rs") || name.ends_with(".hot.ts") {
                return true;
            }
        }
    }
    false
}

/// Checks if a file under `impl/src/` is inside an allowed unsafe kernel scope:
/// `impl/src/kernels/**` or `*.hot.rs`.
pub fn is_allowed_unsafe_rust_path(component_dir: &Path, file_path: &Path) -> bool {
    let impl_src = component_dir.join("impl").join("src");
    let Ok(rel) = file_path.strip_prefix(&impl_src) else {
        return false;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.starts_with("kernels/") {
        return true;
    }
    file_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|name| name.ends_with(".hot.rs"))
        .unwrap_or(false)
}

/// Finds the enclosing workspace root for a component directory if `Cargo.toml` with `[workspace]` exists.
pub fn find_cargo_workspace_root(start_dir: &Path) -> Option<PathBuf> {
    let canon = start_dir.canonicalize().ok()?;
    let mut cursor: Option<&Path> = Some(canon.as_path());
    while let Some(dir) = cursor {
        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            if let Ok(content) = fs::read_to_string(&cargo_toml) {
                if content.contains("[workspace]") {
                    return Some(dir.to_path_buf());
                }
            }
        }
        cursor = dir.parent();
    }
    None
}

/// Detects the current host target triple via `rustc -vV`, falling back to compile-time constants.
pub fn detect_target_triple() -> String {
    if let Ok(output) = std::process::Command::new("rustc").arg("-vV").output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                if let Some(host) = line.strip_prefix("host:") {
                    return host.trim().to_string();
                }
            }
        }
    }
    format!(
        "{}-unknown-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}
