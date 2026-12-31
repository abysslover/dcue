use super::common::{
    discover_components, find_forbidden_local_path, is_allowed_unsafe_rust_path, is_component_dir,
    is_workspace_root, should_skip_dir_name, MIDDLE_DOT,
};
use super::{CompCheckReport, CompViolation};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

pub fn run_comp_check(target_path: &Path) -> Result<CompCheckReport> {
    if !target_path.exists() {
        bail!("check target does not exist: {}", target_path.display());
    }

    let mut violations = Vec::new();
    let mut checked_components = Vec::new();

    if is_component_dir(target_path) {
        checked_components.push(target_path.to_path_buf());
        check_single_component(target_path, &mut violations)?;
    } else if is_workspace_root(target_path) {
        check_workspace_root_files(target_path, &mut violations)?;
        let components = discover_components(target_path)?;
        for component_dir in components {
            check_single_component(&component_dir, &mut violations)?;
            checked_components.push(component_dir);
        }
    } else {
        bail!(
            "path '{}' is neither a component directory (contract/impl/tests) nor a component workspace root (Cargo.toml/COMPONENTS.toml)",
            target_path.display()
        );
    }

    Ok(CompCheckReport {
        target_path: target_path.to_path_buf(),
        checked_components,
        violations,
    })
}

pub fn check_manifest_local_paths(
    file_path: &Path,
    strip_hash_comments: bool,
    strip_rust_comments: bool,
    violations: &mut Vec<CompViolation>,
) -> Result<()> {
    if !file_path.is_file() {
        return Ok(());
    }
    let content = fs::read_to_string(file_path)
        .with_context(|| format!("failed to read {}", file_path.display()))?;

    let lines_to_scan: Vec<(usize, String)> = if strip_rust_comments {
        strip_rust_comments_keep_strings(&content)
    } else {
        content
            .lines()
            .enumerate()
            .map(|(idx, line)| {
                let effective = if strip_hash_comments {
                    strip_hash_comment_outside_quotes(line)
                } else {
                    line.to_string()
                };
                (idx + 1, effective)
            })
            .collect()
    };

    for (line_no, line_text) in lines_to_scan {
        if let Some(found) = find_forbidden_local_path(&line_text) {
            violations.push(CompViolation {
                rule: "G1-no-local-path",
                path: file_path.to_path_buf(),
                line: Some(line_no),
                message: format!(
                    "forbidden local absolute path '{}' found in committed manifest/build file",
                    found
                ),
                fix_guidance: "replace local absolute paths with relative workspace paths or pinned Git tag/rev (use untracked .cargo/config.toml [patch] for local co-dev)".to_string(),
            });
        }
    }
    Ok(())
}

fn check_workspace_root_files(
    workspace_root: &Path,
    violations: &mut Vec<CompViolation>,
) -> Result<()> {
    check_manifest_local_paths(&workspace_root.join("Cargo.toml"), true, false, violations)?;
    check_manifest_local_paths(
        &workspace_root.join("package.json"),
        false,
        false,
        violations,
    )?;
    check_manifest_local_paths(&workspace_root.join("build.rs"), false, true, violations)?;
    check_manifest_local_paths(&workspace_root.join("justfile"), true, false, violations)?;
    check_manifest_local_paths(
        &workspace_root.join("xtask/Cargo.toml"),
        true,
        false,
        violations,
    )?;

    let ci_dir = workspace_root.join(".ci");
    if ci_dir.is_dir() {
        for entry in WalkDir::new(&ci_dir).max_depth(2).follow_links(false) {
            let entry = entry
                .with_context(|| format!("failed walking {}", ci_dir.display()))?;
            if entry.file_type().is_file() {
                check_manifest_local_paths(entry.path(), true, false, violations)?;
                check_middle_dot_in_file(entry.path(), violations)?;
            }
        }
    }

    for root_file in [
        "Cargo.toml",
        "COMPONENTS.toml",
        "package.json",
        "justfile",
        "xtask/Cargo.toml",
        "xtask/src/main.rs",
    ] {
        let path = workspace_root.join(root_file);
        if path.is_file() {
            check_middle_dot_in_file(&path, violations)?;
        }
    }

    Ok(())
}

fn check_single_component(
    component_dir: &Path,
    violations: &mut Vec<CompViolation>,
) -> Result<()> {
    // Rule 1: Mandatory 3-split structure (contract / impl / tests)
    for required_part in ["contract", "impl", "tests"] {
        let part_dir = component_dir.join(required_part);
        if !part_dir.is_dir() {
            violations.push(CompViolation {
                rule: "G1-three-split",
                path: part_dir,
                line: None,
                message: format!("missing required component directory '{required_part}/'"),
                fix_guidance: format!(
                    "create '{required_part}/' with Cargo.toml or package.json and src/ (or scaffold with `dcue comp new`)"
                ),
            });
            continue;
        }
        let has_manifest =
            part_dir.join("Cargo.toml").is_file() || part_dir.join("package.json").is_file();
        if !has_manifest {
            violations.push(CompViolation {
                rule: "G1-three-split",
                path: part_dir.clone(),
                line: None,
                message: format!(
                    "component part '{required_part}/' is missing Cargo.toml or package.json"
                ),
                fix_guidance: format!(
                    "add Cargo.toml or package.json inside '{required_part}/'"
                ),
            });
        }
        if !part_dir.join("src").is_dir() {
            violations.push(CompViolation {
                rule: "G1-three-split",
                path: part_dir.join("src"),
                line: None,
                message: format!("component part '{required_part}/' is missing 'src/' directory"),
                fix_guidance: format!("place source files under '{required_part}/src/'"),
            });
        }

        // Rule 3: Zero local absolute paths in manifests / build.rs
        check_manifest_local_paths(&part_dir.join("Cargo.toml"), true, false, violations)?;
        check_manifest_local_paths(&part_dir.join("package.json"), false, false, violations)?;
        check_manifest_local_paths(&part_dir.join("build.rs"), false, true, violations)?;
    }

    // Walk all files inside the component (skipping build/cache dirs)
    for entry in WalkDir::new(component_dir)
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
            .with_context(|| format!("failed walking {}", component_dir.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file_path = entry.path();

        if is_text_like_file(file_path) {
            check_middle_dot_in_file(file_path, violations)?;
        }

        let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let in_impl_src = file_path.starts_with(component_dir.join("impl").join("src"));
        let in_contract_src = file_path.starts_with(component_dir.join("contract").join("src"));

        // Rule 2 (TS): No *.test.ts / *.spec.ts inside impl/src/
        if in_impl_src {
            let file_name = file_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if file_name.ends_with(".test.ts")
                || file_name.ends_with(".spec.ts")
                || file_name.ends_with(".test.tsx")
                || file_name.ends_with(".spec.tsx")
            {
                violations.push(CompViolation {
                    rule: "G1-no-inline-tests",
                    path: file_path.to_path_buf(),
                    line: None,
                    message: "test file found inside impl/src/ (co-located tests are forbidden)"
                        .to_string(),
                    fix_guidance: "move test file into sibling tests/src/".to_string(),
                });
            }
        }

        if ext == "rs" {
            let content = fs::read_to_string(file_path)
                .with_context(|| format!("failed reading {}", file_path.display()))?;
            let stripped = strip_rust_comments_and_strings(&content);

            // Rule 2 (Rust): Zero #[cfg(test)] inside impl/src/
            if in_impl_src {
                check_rust_cfg_test(file_path, &stripped, violations);
            }

            // Rule 4: Zero `unsafe` outside impl/src/kernels/ or *.hot.rs
            if (in_contract_src || in_impl_src)
                && !is_allowed_unsafe_rust_path(component_dir, file_path)
            {
                check_rust_unsafe(file_path, &stripped, violations);
            }

            // Rule 6 (Rust): Zero #[allow(...)] without WAIVER: ADR-
            check_rust_allow_waiver(file_path, &content, &stripped, violations);
        } else if matches!(ext, "ts" | "tsx" | "js" | "mjs") {
            let content = fs::read_to_string(file_path)
                .with_context(|| format!("failed reading {}", file_path.display()))?;
            // Rule 6 (TS): Zero @ts-ignore / @ts-expect-error / eslint-disable without WAIVER: ADR-
            check_ts_suppressions(file_path, &content, violations);
        }
    }

    Ok(())
}

fn is_text_like_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some(
            "rs" | "ts"
                | "tsx"
                | "js"
                | "mjs"
                | "toml"
                | "json"
                | "yml"
                | "yaml"
                | "md"
                | "txt"
                | "sh"
                | "cu"
                | "cuh"
        )
    ) || path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|name| name == "justfile")
        .unwrap_or(false)
}

fn check_middle_dot_in_file(file_path: &Path, violations: &mut Vec<CompViolation>) -> Result<()> {
    let bytes = fs::read(file_path)
        .with_context(|| format!("failed reading {}", file_path.display()))?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(());
    };
    for (idx, line) in text.lines().enumerate() {
        if line.contains(MIDDLE_DOT) {
            violations.push(CompViolation {
                rule: "G1-no-middle-dot",
                path: file_path.to_path_buf(),
                line: Some(idx + 1),
                message: "forbidden middle dot character (U+00B7) found".to_string(),
                fix_guidance: "replace U+00B7 with '/' or '-'".to_string(),
            });
        }
    }
    Ok(())
}

fn check_rust_cfg_test(
    file_path: &Path,
    stripped_lines: &[(usize, String)],
    violations: &mut Vec<CompViolation>,
) {
    for (line_no, code_line) in stripped_lines {
        let compact: String = code_line.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("#[cfg(test)]") || compact.contains("#![cfg(test)]") {
            violations.push(CompViolation {
                rule: "G1-no-inline-tests",
                path: file_path.to_path_buf(),
                line: Some(*line_no),
                message: "inline #[cfg(test)] block found inside impl/src/".to_string(),
                fix_guidance: "move unit/contract tests into sibling tests/ crate".to_string(),
            });
        }
    }
}

fn check_rust_unsafe(
    file_path: &Path,
    stripped_lines: &[(usize, String)],
    violations: &mut Vec<CompViolation>,
) {
    for (line_no, code_line) in stripped_lines {
        if contains_identifier(code_line, "unsafe") {
            violations.push(CompViolation {
                rule: "G1-unsafe-scope",
                path: file_path.to_path_buf(),
                line: Some(*line_no),
                message: "unsafe keyword used outside impl/src/kernels/ or *.hot.rs".to_string(),
                fix_guidance: "isolate low-level unsafe/SIMD/ASM/CUDA/syscall code inside impl/src/kernels/ or *.hot.rs behind a 100% safe contract".to_string(),
            });
        }
    }
}

fn check_rust_allow_waiver(
    file_path: &Path,
    raw_content: &str,
    stripped_lines: &[(usize, String)],
    violations: &mut Vec<CompViolation>,
) {
    let raw_lines: Vec<&str> = raw_content.lines().collect();
    for (line_no, code_line) in stripped_lines {
        let compact: String = code_line.chars().filter(|c| !c.is_whitespace()).collect();
        if (compact.contains("#[allow(") || compact.contains("#![allow("))
            && !has_waiver_on_or_before(&raw_lines, *line_no)
        {
            violations.push(CompViolation {
                rule: "G1-no-suppression-without-waiver",
                path: file_path.to_path_buf(),
                line: Some(*line_no),
                message: "Rust #[allow(...)] attribute without accompanying WAIVER: ADR-<ID>"
                    .to_string(),
                fix_guidance: "fix the underlying lint warning or document a justified `// WAIVER: ADR-<ID>` on the same or preceding line".to_string(),
            });
        }
    }
}

fn check_ts_suppressions(
    file_path: &Path,
    raw_content: &str,
    violations: &mut Vec<CompViolation>,
) {
    let raw_lines: Vec<&str> = raw_content.lines().collect();
    for (idx, line) in raw_lines.iter().enumerate() {
        let line_no = idx + 1;
        let has_ts_suppress = line.contains("@ts-ignore")
            || line.contains("@ts-expect-error")
            || line.contains("eslint-disable");
        if has_ts_suppress && !has_waiver_on_or_before(&raw_lines, line_no) {
            violations.push(CompViolation {
                rule: "G1-no-suppression-without-waiver",
                path: file_path.to_path_buf(),
                line: Some(line_no),
                message: "TypeScript/ESLint suppression without accompanying WAIVER: ADR-<ID>"
                    .to_string(),
                fix_guidance: "fix the underlying type/lint error or add `WAIVER: ADR-<ID>` on the same or preceding line".to_string(),
            });
        }
    }
}

fn has_waiver_on_or_before(raw_lines: &[&str], one_based_line: usize) -> bool {
    let idx = one_based_line.saturating_sub(1);
    if let Some(current) = raw_lines.get(idx) {
        if current.contains("WAIVER: ADR-") {
            return true;
        }
    }
    let mut prev_idx = idx;
    while prev_idx > 0 {
        prev_idx -= 1;
        let prev_line = raw_lines[prev_idx].trim();
        if prev_line.is_empty() {
            continue;
        }
        return prev_line.contains("WAIVER: ADR-");
    }
    false
}

fn contains_identifier(text: &str, ident: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = ident.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let right_ok =
                i + needle.len() == bytes.len() || !is_ident_char(bytes[i + needle.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn strip_hash_comment_outside_quotes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            out.push(ch);
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            out.push(ch);
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                out.push(ch);
            }
            '\'' => {
                in_single = true;
                out.push(ch);
            }
            '#' => break,
            _ => out.push(ch),
        }
    }
    out
}

/// Strips Rust line/block comments while preserving string literals (for `build.rs` path scanning).
fn strip_rust_comments_keep_strings(source: &str) -> Vec<(usize, String)> {
    strip_rust_impl(source, false)
}

/// Strips Rust line/block comments AND string/char literals (for `unsafe` / `#[cfg(test)]` / `#[allow(` scanning).
fn strip_rust_comments_and_strings(source: &str) -> Vec<(usize, String)> {
    strip_rust_impl(source, true)
}

fn strip_rust_impl(source: &str, mask_strings: bool) -> Vec<(usize, String)> {
    let chars: Vec<char> = source.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut line_no = 1usize;
    let mut out_lines: Vec<(usize, String)> = Vec::new();
    let mut current = String::new();

    let mut block_comment_depth: usize = 0;
    let mut in_line_comment = false;

    while i < len {
        let ch = chars[i];

        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
                out_lines.push((line_no, std::mem::take(&mut current)));
                line_no += 1;
            }
            i += 1;
            continue;
        }

        if block_comment_depth > 0 {
            if ch == '\n' {
                out_lines.push((line_no, std::mem::take(&mut current)));
                line_no += 1;
                i += 1;
                continue;
            }
            if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if ch == '*' && i + 1 < len && chars[i + 1] == '/' {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        // Line comment
        if ch == '/' && i + 1 < len && chars[i + 1] == '/' {
            in_line_comment = true;
            i += 2;
            continue;
        }

        // Block comment (nested)
        if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
            block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br"...", br#"..."#
        if let Some((prefix_len, hashes)) = detect_raw_string(&chars, i) {
            if !mask_strings {
                for c in &chars[i..i + prefix_len] {
                    current.push(*c);
                }
            } else {
                current.push(' ');
            }
            i += prefix_len;
            while i < len {
                let c = chars[i];
                if c == '\n' {
                    out_lines.push((line_no, std::mem::take(&mut current)));
                    line_no += 1;
                    i += 1;
                    continue;
                }
                if !mask_strings {
                    current.push(c);
                }
                if c == '"' {
                    let mut matched_hashes = 0;
                    while matched_hashes < hashes
                        && i + 1 + matched_hashes < len
                        && chars[i + 1 + matched_hashes] == '#'
                    {
                        matched_hashes += 1;
                    }
                    if matched_hashes == hashes {
                        if !mask_strings {
                            for _ in 0..hashes {
                                current.push('#');
                            }
                        }
                        i += 1 + hashes;
                        break;
                    }
                }
                i += 1;
            }
            continue;
        }

        // Normal string literal "..." (also handles b"...")
        if ch == '"' {
            if !mask_strings {
                current.push('"');
            } else {
                current.push(' ');
            }
            i += 1;
            let mut escaped = false;
            while i < len {
                let c = chars[i];
                if c == '\n' {
                    out_lines.push((line_no, std::mem::take(&mut current)));
                    line_no += 1;
                    escaped = false;
                    i += 1;
                    continue;
                }
                if !mask_strings {
                    current.push(c);
                }
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Char literal 'a' / '\n' / '\u{...}' (avoid confusing with Rust lifetimes `'a`)
        if ch == '\'' && is_char_literal_start(&chars, i) {
            let start = i;
            i += 1;
            let mut escaped = false;
            while i < len {
                let c = chars[i];
                if c == '\n' {
                    break;
                }
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if !mask_strings {
                for c in &chars[start..i] {
                    current.push(*c);
                }
            } else {
                current.push(' ');
            }
            continue;
        }

        if ch == '\n' {
            out_lines.push((line_no, std::mem::take(&mut current)));
            line_no += 1;
        } else {
            current.push(ch);
        }
        i += 1;
    }

    if !current.is_empty() || out_lines.is_empty() {
        out_lines.push((line_no, current));
    }

    out_lines
}

fn detect_raw_string(chars: &[char], idx: usize) -> Option<(usize, usize)> {
    let len = chars.len();
    let prev_is_ident = idx > 0 && (chars[idx - 1].is_ascii_alphanumeric() || chars[idx - 1] == '_');
    if prev_is_ident {
        return None;
    }

    let r_pos = if chars[idx] == 'r' {
        idx
    } else if chars[idx] == 'b' && idx + 1 < len && chars[idx + 1] == 'r' {
        idx + 1
    } else {
        return None;
    };

    let mut pos = r_pos + 1;
    let mut hashes = 0usize;
    while pos < len && chars[pos] == '#' {
        hashes += 1;
        pos += 1;
    }
    if pos < len && chars[pos] == '"' {
        Some((pos - idx + 1, hashes))
    } else {
        None
    }
}

fn is_char_literal_start(chars: &[char], idx: usize) -> bool {
    let len = chars.len();
    if idx + 2 >= len {
        return false;
    }
    if chars[idx + 1] == '\\' {
        return true;
    }
    // Single char followed immediately by closing quote `'x'`
    chars[idx + 1] != '\'' && chars[idx + 2] == '\''
}
