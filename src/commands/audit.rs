use crate::fs_utils::{format_bytes, parse_human_size};
use crate::registry::{load_domain_registry, load_shared_registry, RuntimeContext};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditClassification {
    Managed,
    Shared,
    Frozen,
    System,
    Unmanaged,
}

impl AuditClassification {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuditClassification::Managed => "MANAGED",
            AuditClassification::Shared => "SHARED",
            AuditClassification::Frozen => "FROZEN",
            AuditClassification::System => "SYSTEM",
            AuditClassification::Unmanaged => "UNMANAGED",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub name: String,
    pub full_path: PathBuf,
    pub size_bytes: Option<u64>,
    pub raw_size: Option<String>,
    pub classification: AuditClassification,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct AuditReport {
    pub root: PathBuf,
    pub source_mode: String,
    pub lines_scanned: u64,
    pub total_root_bytes: Option<u64>,
    pub entries: Vec<AuditEntry>,
    pub unmanaged_count: usize,
}

pub fn run_audit(
    ctx: &RuntimeContext,
    root: &Path,
    from_du_file: Option<&Path>,
    top: usize,
) -> Result<AuditReport> {
    let known = collect_known_paths(ctx)?;
    let frozen_anchors: HashSet<&str> = ctx
        .policy
        .catalog
        .frozen_anchors
        .iter()
        .map(String::as_str)
        .collect();

    let (raw_entries, lines_scanned, total_root_bytes, source_mode) = match from_du_file {
        Some(du_path) => {
            let (entries, lines, total) = parse_du_file_streaming(du_path, root)?;
            (
                entries,
                lines,
                total,
                format!("streaming du-file ({})", du_path.display()),
            )
        }
        None => {
            let entries = scan_shallow_depth1(root)?;
            (entries, 0, None, "shallow depth-1 listing".to_string())
        }
    };

    let mut classified: Vec<AuditEntry> = raw_entries
        .into_iter()
        .map(|(name, size_bytes, raw_size)| {
            let full_path = root.join(&name);
            let (classification, note) = classify_entry(&name, &full_path, &known, &frozen_anchors);
            AuditEntry {
                name,
                full_path,
                size_bytes,
                raw_size,
                classification,
                note,
            }
        })
        .collect();

    classified.sort_by(|a, b| {
        b.size_bytes
            .unwrap_or(0)
            .cmp(&a.size_bytes.unwrap_or(0))
            .then_with(|| a.name.cmp(&b.name))
    });

    let unmanaged_count = classified
        .iter()
        .filter(|e| e.classification == AuditClassification::Unmanaged)
        .count();

    if top > 0 && classified.len() > top {
        classified.truncate(top);
    }

    Ok(AuditReport {
        root: root.to_path_buf(),
        source_mode,
        lines_scanned,
        total_root_bytes,
        entries: classified,
        unmanaged_count,
    })
}

pub type RawAuditRow = (String, Option<u64>, Option<String>);
pub type DuParseResult = (Vec<RawAuditRow>, u64, Option<u64>);

/// Streams a potentially 100MB+ `du -h` output file line-by-line with O(top-level-dirs) memory.
pub fn parse_du_file_streaming(du_path: &Path, root: &Path) -> Result<DuParseResult> {
    let file = File::open(du_path)
        .with_context(|| format!("failed to open du file {}", du_path.display()))?;
    let reader = BufReader::with_capacity(64 * 1024, file);

    let root_norm = root.to_string_lossy().trim_end_matches('/').to_string();
    let mut depth1: HashMap<String, (u64, String)> = HashMap::new();
    let mut lines_scanned = 0u64;
    let mut total_root_bytes = None;

    for line_res in reader.lines() {
        let line = line_res.context("error reading line from du file")?;
        lines_scanned += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Split on tab first (standard `du -h`), fallback to first whitespace
        let Some((size_str, path_str)) = split_du_line(trimmed) else {
            continue;
        };
        let Ok(bytes) = parse_human_size(size_str) else {
            continue;
        };

        let clean_path = path_str.trim_end_matches('/');
        if clean_path == "." || clean_path == root_norm {
            total_root_bytes = Some(bytes);
            continue;
        }

        // Extract depth-1 name relative to "." or `root_norm`
        let rel = if let Some(rest) = clean_path.strip_prefix("./") {
            rest
        } else if !root_norm.is_empty() {
            if let Some(rest) = clean_path.strip_prefix(&format!("{}/", root_norm)) {
                rest
            } else {
                continue;
            }
        } else {
            continue;
        };

        // Keep ONLY depth-1 entries (no '/' inside `rel`)
        if !rel.is_empty() && !rel.contains('/') {
            depth1.insert(rel.to_string(), (bytes, size_str.to_string()));
        }
    }

    let out = depth1
        .into_iter()
        .map(|(name, (b, raw))| (name, Some(b), Some(raw)))
        .collect();
    Ok((out, lines_scanned, total_root_bytes))
}

fn split_du_line(line: &str) -> Option<(&str, &str)> {
    if let Some((a, b)) = line.split_once('\t') {
        return Some((a.trim(), b.trim()));
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let a = parts.next()?.trim();
    let b = parts.next()?.trim();
    if a.is_empty() || b.is_empty() {
        None
    } else {
        Some((a, b))
    }
}

fn scan_shallow_depth1(root: &Path) -> Result<Vec<RawAuditRow>> {
    let mut out = Vec::new();
    let rd = fs::read_dir(root)
        .with_context(|| format!("failed to list root directory {}", root.display()))?;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let meta = ent.metadata().ok();
        let size = meta
            .as_ref()
            .and_then(|m| if m.is_file() { Some(m.len()) } else { None });
        out.push((name, size, None));
    }
    Ok(out)
}

struct KnownPaths {
    managed_project_paths: HashSet<PathBuf>,
    shared_paths: HashSet<PathBuf>,
}

fn collect_known_paths(ctx: &RuntimeContext) -> Result<KnownPaths> {
    let mut managed_project_paths = HashSet::new();
    let mut shared_paths = HashSet::new();

    for domain in ctx.domains() {
        let reg = load_domain_registry(&ctx.registry_dir, &domain)?;
        for proj in reg.projects {
            if let Some(hp) = proj.hot_path {
                managed_project_paths.insert(PathBuf::from(hp));
            }
            if let Some(wp) = proj.warm_path {
                managed_project_paths.insert(PathBuf::from(wp));
            }
        }
    }

    let shared = load_shared_registry(&ctx.registry_dir)?;
    for ds in shared.datasets {
        shared_paths.insert(PathBuf::from(ds.warm_path));
        if let Some(hp) = ds.hot_path {
            shared_paths.insert(PathBuf::from(hp));
        }
    }
    for asset in shared.assets {
        shared_paths.insert(PathBuf::from(asset.warm_path));
        if let Some(hp) = asset.hot_path {
            shared_paths.insert(PathBuf::from(hp));
        }
    }

    Ok(KnownPaths {
        managed_project_paths,
        shared_paths,
    })
}

fn classify_entry(
    name: &str,
    full_path: &Path,
    known: &KnownPaths,
    frozen_anchors: &HashSet<&str>,
) -> (AuditClassification, String) {
    // Standard managed top-level layer roots
    if matches!(name, "work" | "shared" | "cache" | "archive" | "runtime" | "tmp" | "code") {
        return (
            AuditClassification::Managed,
            "standard managed root".to_string(),
        );
    }

    // System / filesystem entries
    if matches!(name, "lost+found" | "swapfile") {
        return (
            AuditClassification::System,
            "system / kernel file (keep)".to_string(),
        );
    }

    // Registered in shared.toml
    if known.shared_paths.contains(full_path) {
        return (
            AuditClassification::Shared,
            "registered in shared.toml".to_string(),
        );
    }

    // Registered in a domain registry
    if known.managed_project_paths.contains(full_path) {
        return (
            AuditClassification::Managed,
            "registered project root".to_string(),
        );
    }

    // Configured frozen anchor paths from policy.toml [catalog] frozen_anchors
    if frozen_anchors.contains(name) {
        return (
            AuditClassification::Frozen,
            "frozen anchor (configured in policy.toml)".to_string(),
        );
    }

    (
        AuditClassification::Unmanaged,
        "unmanaged / legacy candidate for triage".to_string(),
    )
}

pub fn print_audit_report(report: &AuditReport) {
    println!(
        "=== dcue audit {} (mode: {}) ===",
        report.root.display(),
        report.source_mode
    );
    if report.lines_scanned > 0 {
        println!(
            "Scanned {} lines | root total: {} | showing {} entries ({} unmanaged total)",
            report.lines_scanned,
            report
                .total_root_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "n/a".to_string()),
            report.entries.len(),
            report.unmanaged_count
        );
    } else {
        println!(
            "Shallow listing: showing {} entries ({} unmanaged total)",
            report.entries.len(),
            report.unmanaged_count
        );
    }
    println!();
    println!("  {:<10} {:<12} {:<32} NOTE", "STATUS", "SIZE", "ENTRY");
    println!("  {}", "-".repeat(78));
    for e in &report.entries {
        let size_str = match (&e.raw_size, e.size_bytes) {
            (Some(raw), _) => raw.clone(),
            (None, Some(b)) => format_bytes(b),
            (None, None) => "-".to_string(),
        };
        println!(
            "  {:<10} {:<12} {:<32} {}",
            e.classification.as_str(),
            size_str,
            e.name,
            e.note
        );
    }
}
