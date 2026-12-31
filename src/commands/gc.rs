use crate::fs_utils::{
    age_days, format_bytes, is_safe_strict_child, parse_human_size, throttled_command,
};
use crate::registry::RuntimeContext;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;
use walkdir::WalkDir;

const MAX_SIZE_WALK_ENTRIES: usize = 2_000;
const PROTECTED_SLOTS: [&str; 3] = ["inputs", "runs", "deliverables"];
const CARGO_LEAF_MARKERS: [&str; 5] = [
    "debug",
    "release",
    ".rustc_info.json",
    "CACHEDIR.TAG",
    ".cargo-lock",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcMode {
    CacheOnly,
    Scratch,
}

#[derive(Debug, Clone)]
pub struct GcOptions {
    pub mode: GcMode,
    pub max_age_days: Option<u64>,
    pub cap_gb: Option<u64>,
    pub from_du_file: Option<PathBuf>,
    pub exclude_today: bool,
    pub apply: bool,
    pub check_docker: bool,
}

#[derive(Debug, Clone)]
pub struct GcCandidate {
    pub kind: String,
    pub path: PathBuf,
    pub estimated_bytes: u64,
    pub size_truncated: bool,
    pub age_days: u64,
    pub reason: String,
    pub deleted: bool,
    pub skipped_live_active: bool,
}

#[derive(Debug, Clone)]
pub struct GcReport {
    pub applied: bool,
    pub mode: GcMode,
    pub max_age_days: u64,
    pub cap_gb: u64,
    pub exclude_today: bool,
    pub used_du_file: bool,
    pub candidates: Vec<GcCandidate>,
    pub kept_cargo_targets: usize,
    pub protected_today_targets: usize,
    pub total_reclaimable_bytes: u64,
    pub docker_report: Option<String>,
}

/// Strictly verifies a path is allowed to be deleted by `dcue gc`.
/// Refuses any path outside `approved_roots`, any parent traversal, or any protected slot.
pub fn validate_gc_target(
    candidate: &Path,
    approved_roots: &[PathBuf],
    allow_scratch: bool,
) -> Result<()> {
    for comp in candidate.components() {
        let s = comp.as_os_str().to_string_lossy();
        if PROTECTED_SLOTS.contains(&s.as_ref()) {
            bail!(
                "SAFETY REFUSAL: path {} is inside protected slot '{}'",
                candidate.display(),
                s
            );
        }
        if !allow_scratch && s == "scratch" {
            bail!(
                "SAFETY REFUSAL: path {} is inside scratch/ which is forbidden in --cache-only mode",
                candidate.display()
            );
        }
    }

    let ok = approved_roots
        .iter()
        .any(|root| is_safe_strict_child(candidate, root));
    if !ok {
        bail!(
            "SAFETY REFUSAL: path {} is outside approved GC roots",
            candidate.display()
        );
    }
    Ok(())
}

/// Returns true if `dir` directly contains standard Cargo target markers.
pub fn is_cargo_target_leaf(dir: &Path) -> bool {
    CARGO_LEAF_MARKERS.iter().any(|m| dir.join(m).exists())
}

/// Discovers leaf cargo target directories under `root`:
/// - Depth-1 `<proj>` when it directly contains `debug/`, `release/`, `.rustc_info.json`,
///   `CACHEDIR.TAG`, or `.cargo-lock` (or has no subdirectories).
/// - Depth-2 `<proj>/<branch>` when `<proj>` is a container of per-branch target directories.
pub fn discover_cargo_target_leaves(root: &Path) -> Vec<PathBuf> {
    let mut leaves = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return leaves;
    };
    for ent in entries.flatten() {
        let d1 = ent.path();
        if !d1.is_dir() || d1.is_symlink() {
            continue;
        }
        if is_cargo_target_leaf(&d1) {
            leaves.push(d1);
            continue;
        }

        // Check depth-2 subdirectories
        let mut child_dirs = Vec::new();
        if let Ok(sub_entries) = fs::read_dir(&d1) {
            for sub in sub_entries.flatten() {
                let d2 = sub.path();
                if d2.is_dir() && !d2.is_symlink() {
                    child_dirs.push(d2);
                }
            }
        }

        if child_dirs.is_empty() {
            // Empty or flat directory without subdirs -> treat depth-1 itself as leaf
            leaves.push(d1);
        } else {
            // Container of per-branch target dirs (e.g. <proj>/<branch>)
            leaves.extend(child_dirs);
        }
    }
    leaves.sort();
    leaves
}

/// Streams a `du -h` file line-by-line (64KB buffer) and retains ONLY exact byte sizes
/// for paths present in `wanted_rel_paths` (e.g. `"cargo-target/<proj>/<branch>"`).
/// Memory is strictly O(wanted_rel_paths.len()).
pub fn load_du_sizes_for_paths(
    du_path: &Path,
    hot_root: &Path,
    wanted_rel_paths: &HashSet<String>,
) -> Result<HashMap<String, u64>> {
    let file = File::open(du_path)
        .with_context(|| format!("failed to open du file {}", du_path.display()))?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let hot_prefix = format!("{}/", hot_root.to_string_lossy().trim_end_matches('/'));
    let mut sizes = HashMap::new();

    for line_res in reader.lines() {
        let line = line_res.context("error reading line from du file")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((size_str, path_str)) = split_du_line(trimmed) else {
            continue;
        };
        let clean = path_str.trim_end_matches('/');
        let rel = if let Some(r) = clean.strip_prefix("./") {
            r
        } else if let Some(r) = clean.strip_prefix(&hot_prefix) {
            r
        } else {
            continue;
        };
        if wanted_rel_paths.contains(rel) {
            if let Ok(bytes) = parse_human_size(size_str) {
                sizes.insert(rel.to_string(), bytes);
            }
        }
    }
    Ok(sizes)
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

/// Fast shallow mtime inspection for a cargo target leaf without walking deep deps trees.
/// Checks the leaf directory, its immediate markers/children, and `debug`/`release` + `.fingerprint` dir mtimes.
fn cargo_leaf_latest_mtime(leaf: &Path) -> Option<SystemTime> {
    let mut latest: Option<SystemTime> = fs::metadata(leaf).ok().and_then(|m| m.modified().ok());

    let mut update = |p: &Path| {
        if let Ok(m) = fs::metadata(p) {
            if let Ok(t) = m.modified() {
                latest = Some(match latest {
                    Some(prev) if prev >= t => prev,
                    _ => t,
                });
            }
        }
    };

    if let Ok(entries) = fs::read_dir(leaf) {
        for ent in entries.flatten() {
            let p = ent.path();
            update(&p);
            if p.is_dir() && !p.is_symlink() {
                let name = ent.file_name();
                let name_str = name.to_string_lossy();
                if matches!(name_str.as_ref(), "debug" | "release") {
                    update(&p.join(".fingerprint"));
                    update(&p.join("deps"));
                    update(&p.join("incremental"));
                }
            }
        }
    }

    latest
}

fn is_modified_today(mtime: SystemTime, now: SystemTime) -> bool {
    let mtime_local: DateTime<Local> = mtime.into();
    let now_local: DateTime<Local> = now.into();
    mtime_local.date_naive() == now_local.date_naive()
}

pub fn run_gc(ctx: &RuntimeContext, opts: &GcOptions) -> Result<GcReport> {
    let now = SystemTime::now();
    let max_age_days = match opts.mode {
        GcMode::CacheOnly => opts
            .max_age_days
            .unwrap_or(ctx.policy.budgets.cargo_target_max_age_days),
        GcMode::Scratch => opts
            .max_age_days
            .unwrap_or(ctx.policy.budgets.scratch_ttl_days),
    };
    let cap_gb = opts
        .cap_gb
        .unwrap_or(ctx.policy.budgets.cargo_target_max_total_gb);
    let cap_bytes = cap_gb.saturating_mul(1024 * 1024 * 1024);

    let mut approved_roots = Vec::new();
    let mut candidates = Vec::new();
    let mut kept_cargo_targets = 0usize;
    let mut protected_today_targets = 0usize;
    let mut docker_report = None;
    let used_du_file = opts.from_du_file.is_some();

    match opts.mode {
        GcMode::CacheOnly => {
            // 1. Discover leaf cargo targets across <hot_root>/cargo-target & <hot_root>/cache/cargo-target
            let cargo_roots = [
                ctx.hot_root.join("cargo-target"),
                ctx.hot_root.join("cache/cargo-target"),
            ];
            let mut leaves: Vec<PathBuf> = Vec::new();
            for root in &cargo_roots {
                if !root.exists() {
                    continue;
                }
                approved_roots.push(root.clone());
                leaves.extend(discover_cargo_target_leaves(root));
            }

            // Optional streaming du-file lookup for exact byte sizes with O(leaves) memory
            let du_sizes: HashMap<String, u64> = if let Some(du_path) = &opts.from_du_file {
                let wanted: HashSet<String> = leaves
                    .iter()
                    .filter_map(|p| p.strip_prefix(&ctx.hot_root).ok())
                    .map(|rel| rel.to_string_lossy().to_string())
                    .collect();
                load_du_sizes_for_paths(du_path, &ctx.hot_root, &wanted)?
            } else {
                HashMap::new()
            };

            let mut active_cargo: Vec<GcCandidate> = Vec::new();
            let mut protected_today_bytes: u64 = 0;

            for leaf in leaves {
                let rel_key = leaf
                    .strip_prefix(&ctx.hot_root)
                    .ok()
                    .map(|r| r.to_string_lossy().to_string());

                let (bytes, truncated, latest_mtime) =
                    if let Some(exact) = rel_key.as_deref().and_then(|k| du_sizes.get(k)).copied() {
                        (exact, false, cargo_leaf_latest_mtime(&leaf))
                    } else {
                        let (b, trunc, walk_mtime) = inspect_bounded(&leaf, 3);
                        let leaf_mtime = cargo_leaf_latest_mtime(&leaf);
                        let best_mtime = match (walk_mtime, leaf_mtime) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        };
                        (b, trunc, best_mtime)
                    };

                let age = latest_mtime.map(|m| age_days(m, now)).unwrap_or(0);
                let modified_today = latest_mtime
                    .map(|m| is_modified_today(m, now))
                    .unwrap_or(false);

                if opts.exclude_today && modified_today {
                    protected_today_targets += 1;
                    kept_cargo_targets += 1;
                    protected_today_bytes = protected_today_bytes.saturating_add(bytes);
                    continue;
                }

                let cand = GcCandidate {
                    kind: "cargo-target".to_string(),
                    path: leaf,
                    estimated_bytes: bytes,
                    size_truncated: truncated,
                    age_days: age,
                    reason: if age > max_age_days {
                        format!("unused for {}d (> {}d policy)", age, max_age_days)
                    } else {
                        String::new()
                    },
                    deleted: false,
                    skipped_live_active: false,
                };
                if age > max_age_days {
                    candidates.push(cand);
                } else {
                    active_cargo.push(cand);
                }
            }

            // Enforce cap_bytes across remaining active cargo targets (protected-today targets
            // count toward usage but are NEVER evicted when --exclude-today is set).
            let mut remaining_total: u64 = active_cargo
                .iter()
                .map(|c| c.estimated_bytes)
                .fold(protected_today_bytes, u64::saturating_add);
            if remaining_total > cap_bytes {
                // Sort oldest first (highest age_days first, then largest first)
                active_cargo.sort_by(|a, b| {
                    b.age_days
                        .cmp(&a.age_days)
                        .then_with(|| b.estimated_bytes.cmp(&a.estimated_bytes))
                });
                for mut c in active_cargo {
                    if remaining_total > cap_bytes {
                        remaining_total = remaining_total.saturating_sub(c.estimated_bytes);
                        c.reason =
                            format!("exceeds {}G cargo-target cap (age {}d)", cap_gb, c.age_days);
                        candidates.push(c);
                    } else {
                        kept_cargo_targets += 1;
                    }
                }
            } else {
                kept_cargo_targets += active_cargo.len();
            }

            // 2. Project-local `cache/` slots under <hot|warm>/work/<domain>/<proj>/cache/
            for base in [&ctx.hot_root, &ctx.warm_root] {
                for domain in ctx.domains() {
                    let dom_dir = base.join("work").join(domain.as_str());
                    let Ok(projects) = fs::read_dir(&dom_dir) else {
                        continue;
                    };
                    for proj in projects.flatten() {
                        let cache_dir = proj.path().join("cache");
                        if !cache_dir.is_dir() {
                            continue;
                        }
                        approved_roots.push(cache_dir.clone());
                        let Ok(items) = fs::read_dir(&cache_dir) else {
                            continue;
                        };
                        for item in items.flatten() {
                            let item_path = item.path();
                            let (bytes, truncated, latest_mtime) = inspect_bounded(&item_path, 3);
                            if opts.exclude_today
                                && latest_mtime
                                    .map(|m| is_modified_today(m, now))
                                    .unwrap_or(false)
                            {
                                continue;
                            }
                            let age = latest_mtime.map(|m| age_days(m, now)).unwrap_or(0);
                            if age > max_age_days {
                                candidates.push(GcCandidate {
                                    kind: "project-cache".to_string(),
                                    path: item_path,
                                    estimated_bytes: bytes,
                                    size_truncated: truncated,
                                    age_days: age,
                                    reason: format!(
                                        "project cache item age {}d (> {}d)",
                                        age, max_age_days
                                    ),
                                    deleted: false,
                                    skipped_live_active: false,
                                });
                            }
                        }
                    }
                }
            }

            // 3. Docker builder / dangling image dry-run report (never touches volumes or containers)
            if opts.check_docker {
                docker_report = Some(run_docker_gc(ctx, opts.apply));
            }
        }
        GcMode::Scratch => {
            // ONLY scratch/ slots under <hot|warm>/work/<domain>/<proj>/scratch/
            for base in [&ctx.hot_root, &ctx.warm_root] {
                for domain in ctx.domains() {
                    let dom_dir = base.join("work").join(domain.as_str());
                    let Ok(projects) = fs::read_dir(&dom_dir) else {
                        continue;
                    };
                    for proj in projects.flatten() {
                        let scratch_dir = proj.path().join("scratch");
                        if !scratch_dir.is_dir() {
                            continue;
                        }
                        approved_roots.push(scratch_dir.clone());
                        let Ok(items) = fs::read_dir(&scratch_dir) else {
                            continue;
                        };
                        for item in items.flatten() {
                            let item_path = item.path();
                            let (bytes, truncated, latest_mtime) = inspect_bounded(&item_path, 3);
                            if opts.exclude_today
                                && latest_mtime
                                    .map(|m| is_modified_today(m, now))
                                    .unwrap_or(false)
                            {
                                continue;
                            }
                            let age = latest_mtime.map(|m| age_days(m, now)).unwrap_or(0);
                            if age > max_age_days {
                                candidates.push(GcCandidate {
                                    kind: "scratch".to_string(),
                                    path: item_path,
                                    estimated_bytes: bytes,
                                    size_truncated: truncated,
                                    age_days: age,
                                    reason: format!(
                                        "scratch item age {}d (> {}d TTL)",
                                        age, max_age_days
                                    ),
                                    deleted: false,
                                    skipped_live_active: false,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let allow_scratch = opts.mode == GcMode::Scratch;
    let mut total_reclaimable_bytes = 0u64;

    for cand in &mut candidates {
        // Always enforce hard safety boundary even in dry-run
        validate_gc_target(&cand.path, &approved_roots, allow_scratch)?;

        if opts.apply {
            // Live mtime re-check immediately before deletion to protect builds that became active
            if opts.exclude_today {
                let live_now = SystemTime::now();
                let live_mtime = if cand.kind == "cargo-target" {
                    cargo_leaf_latest_mtime(&cand.path)
                } else {
                    fs::symlink_metadata(&cand.path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                };
                if live_mtime
                    .map(|m| is_modified_today(m, live_now))
                    .unwrap_or(false)
                {
                    cand.skipped_live_active = true;
                    protected_today_targets += 1;
                    kept_cargo_targets += usize::from(cand.kind == "cargo-target");
                    continue;
                }
            }

            // Strictly serial, idle-priority deletion (`nice -n 19 ionice -c 3 rm -rf -- <path>`)
            // so ext4 unlink I/O never spikes on concurrent workstation workloads.
            let out = throttled_command(&ctx.policy.io, "rm")
                .args(["-rf", "--"])
                .arg(&cand.path)
                .output()
                .with_context(|| format!("failed to run throttled rm for {}", cand.path.display()))?;
            if !out.status.success() {
                bail!(
                    "throttled rm failed for {}: {}",
                    cand.path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            cand.deleted = true;
        }

        total_reclaimable_bytes = total_reclaimable_bytes.saturating_add(cand.estimated_bytes);
    }

    Ok(GcReport {
        applied: opts.apply,
        mode: opts.mode,
        max_age_days,
        cap_gb,
        exclude_today: opts.exclude_today,
        used_du_file,
        candidates,
        kept_cargo_targets,
        protected_today_targets,
        total_reclaimable_bytes,
        docker_report,
    })
}

/// Fast, bounded-memory, bounded-entry metadata inspection so `gc` never hangs on huge trees.
fn inspect_bounded(path: &Path, max_depth: usize) -> (u64, bool, Option<SystemTime>) {
    let mut total_bytes = 0u64;
    let mut latest: Option<SystemTime> = None;
    let mut visited = 0usize;
    let mut truncated = false;

    for entry in WalkDir::new(path).max_depth(max_depth).follow_links(false) {
        visited += 1;
        if visited > MAX_SIZE_WALK_ENTRIES {
            truncated = true;
            break;
        }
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
        } else if meta.is_dir() && entry.depth() == max_depth {
            truncated = true;
        }
    }

    (total_bytes, truncated, latest)
}

fn run_docker_gc(ctx: &RuntimeContext, apply: bool) -> String {
    if !apply {
        match Command::new("docker").args(["system", "df"]).output() {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                format!(
                    "docker system df (dry-run; --apply runs `docker builder prune -f --filter until=168h` & `docker image prune -f`):\n{}",
                    text
                )
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                format!(
                    "docker system df unavailable without elevated access: {}",
                    err
                )
            }
            Err(e) => format!("docker CLI unavailable: {}", e),
        }
    } else {
        let mut lines = Vec::new();
        for args in [
            vec!["builder", "prune", "-f", "--filter", "until=168h"],
            vec!["image", "prune", "-f"],
        ] {
            match throttled_command(&ctx.policy.io, "docker")
                .args(&args)
                .output()
            {
                Ok(out) if out.status.success() => {
                    lines.push(format!(
                        "docker {}: {}",
                        args.join(" "),
                        String::from_utf8_lossy(&out.stdout).trim()
                    ));
                }
                Ok(out) => {
                    lines.push(format!(
                        "docker {} failed: {}",
                        args.join(" "),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(e) => lines.push(format!("docker {} error: {}", args.join(" "), e)),
            }
        }
        lines.join("\n")
    }
}

pub fn print_gc_report(report: &GcReport) {
    let mode_tag = if report.applied { "APPLIED" } else { "DRY-RUN" };
    let scope = match report.mode {
        GcMode::CacheOnly => "cache-only (scratch/ and project data untouched)",
        GcMode::Scratch => "scratch-only (explicit --scratch; inputs/runs/deliverables untouched)",
    };
    let size_src = if report.used_du_file {
        "exact (du-file)"
    } else {
        "shallow-bounded"
    };
    println!(
        "[{}] dcue gc | scope={} | max_age={}d | cargo_cap={}G | exclude_today={} | sizes={}",
        mode_tag, scope, report.max_age_days, report.cap_gb, report.exclude_today, size_src
    );
    if report.candidates.is_empty() {
        println!(
            "  No eligible GC candidates found (kept {} active cargo-target dir(s), {} protected today).",
            report.kept_cargo_targets, report.protected_today_targets
        );
    } else {
        for c in &report.candidates {
            let status = if c.skipped_live_active {
                "SKIPPED-TODAY"
            } else if c.deleted {
                "DELETED"
            } else {
                "WOULD-DELETE"
            };
            let approx = if c.size_truncated { ">=" } else { "" };
            println!(
                "  [{}] ({:<13}) {}{:<10} age={:>3}d  {}  [{}]",
                status,
                c.kind,
                approx,
                format_bytes(c.estimated_bytes),
                c.age_days,
                c.path.display(),
                c.reason
            );
        }
        println!(
            "  Total candidates: {} | Reclaimable: {} | Active cargo-targets kept: {} (protected today: {})",
            report.candidates.len(),
            format_bytes(report.total_reclaimable_bytes),
            report.kept_cargo_targets,
            report.protected_today_targets
        );
    }

    if let Some(doc) = &report.docker_report {
        println!();
        println!("Docker Cache Report:");
        for line in doc.lines() {
            println!("  {}", line);
        }
    }

    if !report.applied {
        println!();
        println!("Dry-run complete. Zero files deleted. Re-run with --apply to execute.");
    }
}
