use crate::commands::doctor::{Finding, Severity};
use crate::commands::repo::{
    infer_default_topic, normalize_repo_url, read_index, IndexRow, RepoConfig, RepoStatus,
};
use crate::registry::{
    atomic_write, expand_tilde, load_domain_registry, RuntimeContext,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const THIRD_PARTY_SCHEMA_VERSION: u32 = 1;
pub const THIRD_PARTY_JSON_FILENAME: &str = "third_party.json";

const MAX_READ_BYTES: u64 = 16 * 1024;
const MAX_GIT_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_SUMMARY_CHARS: usize = 300;
const MAX_PROJECT_SCAN_DEPTH: usize = 3;

const CATEGORY_BUCKETS: [&str; 5] = ["codes", "apps", "concepts", "papers", "youtubes"];

const SKIP_DIR_NAMES: [&str; 12] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".cargo",
    ".cache",
    "dist",
    "build",
    ".hg",
    ".svn",
];

const MODEL_DATASET_EXTENSIONS: [&str; 5] = [
    "safetensors",
    "gguf",
    "ckpt",
    "pt",
    "parquet",
];

const PREBUILT_APP_EXTENSIONS: [&str; 8] = [
    "exe",
    "appimage",
    "msi",
    "dmg",
    "deb",
    "rpm",
    "pkg",
    "apk",
];

const SOURCE_MARKER_FILES: [&str; 8] = [
    "Cargo.toml",
    "package.json",
    "CMakeLists.txt",
    "pyproject.toml",
    "Makefile",
    "go.mod",
    "setup.py",
    "meson.build",
];

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum ThirdPartyKind {
    #[value(name = "git_repo", alias = "git-repo")]
    GitRepo,
    #[value(name = "vendored_source", alias = "vendored-source")]
    VendoredSource,
    #[value(name = "prebuilt_app", alias = "prebuilt-app")]
    PrebuiltApp,
    #[value(name = "concept_doc", alias = "concept-doc")]
    ConceptDoc,
    #[value(name = "paper")]
    Paper,
    #[value(name = "video_note", alias = "video-note")]
    VideoNote,
    #[value(name = "model_or_dataset", alias = "model-or-dataset")]
    ModelOrDataset,
    #[value(name = "other")]
    Other,
}

impl ThirdPartyKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GitRepo => "git_repo",
            Self::VendoredSource => "vendored_source",
            Self::PrebuiltApp => "prebuilt_app",
            Self::ConceptDoc => "concept_doc",
            Self::Paper => "paper",
            Self::VideoNote => "video_note",
            Self::ModelOrDataset => "model_or_dataset",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for ThirdPartyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    ValueEnum,
    Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ThirdPartyLifecycle {
    #[value(name = "adopted")]
    Adopted,
    #[value(name = "cherry_pick", alias = "cherry-pick")]
    CherryPick,
    #[value(name = "study")]
    Study,
    #[value(name = "eval")]
    Eval,
    #[value(name = "archived")]
    Archived,
    #[default]
    #[value(name = "untracked")]
    Untracked,
}

impl ThirdPartyLifecycle {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Adopted => "adopted",
            Self::CherryPick => "cherry_pick",
            Self::Study => "study",
            Self::Eval => "eval",
            Self::Archived => "archived",
            Self::Untracked => "untracked",
        }
    }

    pub fn parse_flexible(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "adopted" | "active" | "in_use" | "in-use" => Some(Self::Adopted),
            "cherry_pick" | "cherry-pick" | "cherrypick" => Some(Self::CherryPick),
            "study" | "reference" | "ref" | "research" => Some(Self::Study),
            "eval" | "evaluating" | "evaluate" | "testing" => Some(Self::Eval),
            "archived" | "archive" | "skip" | "deprecated" | "retired" => Some(Self::Archived),
            "untracked" | "unknown" => Some(Self::Untracked),
            _ => None,
        }
    }

    fn from_repo_status(status: RepoStatus) -> Self {
        match status {
            RepoStatus::Adopted => Self::Adopted,
            RepoStatus::CherryPick => Self::CherryPick,
            RepoStatus::Study => Self::Study,
            RepoStatus::Skip => Self::Archived,
        }
    }

    fn to_repo_cli_status(self) -> &'static str {
        match self {
            Self::Adopted => "adopted",
            Self::CherryPick => "cherry-pick",
            Self::Study | Self::Eval | Self::Untracked => "study",
            Self::Archived => "skip",
        }
    }
}

impl fmt::Display for ThirdPartyLifecycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyCounts {
    pub total: usize,
    pub git_repo: usize,
    pub vendored_source: usize,
    pub prebuilt_app: usize,
    pub concept_doc: usize,
    pub paper: usize,
    pub video_note: usize,
    pub model_or_dataset: usize,
    pub other: usize,
    pub symlinked: usize,
    pub untracked_local: usize,
    pub duplicate_groups: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyEntry {
    pub id: String,
    pub name: String,
    pub kind: ThirdPartyKind,
    pub domain: String,
    pub category: String,
    pub path: String,
    #[serde(default)]
    pub is_symlink: bool,
    #[serde(default)]
    pub symlink_target: Option<String>,
    #[serde(default)]
    pub symlink_broken: bool,
    #[serde(default)]
    pub git_origin_url: Option<String>,
    #[serde(default)]
    pub git_head: Option<String>,
    #[serde(default)]
    pub lifecycle_status: ThirdPartyLifecycle,
    #[serde(default)]
    pub used_by: Vec<String>,
    #[serde(default)]
    pub duplicate_group: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyRegistryDoc {
    pub schema_version: u32,
    pub generated_at: String,
    pub counts: ThirdPartyCounts,
    pub entries: Vec<ThirdPartyEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct ThirdPartyScanOptions {
    pub apply: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThirdPartyScanReport {
    pub applied: bool,
    pub json_path: PathBuf,
    pub registry: ThirdPartyRegistryDoc,
}

#[derive(Debug, Clone, Default)]
pub struct ThirdPartyListFilter {
    pub kind: Option<ThirdPartyKind>,
    pub status: Option<ThirdPartyLifecycle>,
    pub domain: Option<String>,
    pub query: Option<String>,
    pub duplicates_only: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThirdPartyListResult {
    pub loaded_from_cache: bool,
    pub generated_at: String,
    pub total_entries: usize,
    pub matches: Vec<ThirdPartyEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThirdPartyAuditSeverity {
    Error,
    Warn,
}

impl ThirdPartyAuditSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyAuditFinding {
    pub severity: ThirdPartyAuditSeverity,
    pub code: String,
    pub path: String,
    pub message: String,
    pub recommendation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyAuditReport {
    pub generated_at: String,
    pub total_entries: usize,
    pub error_count: usize,
    pub warn_count: usize,
    pub findings: Vec<ThirdPartyAuditFinding>,
}

#[derive(Debug, Clone, Default)]
pub struct ThirdPartyPromoteOptions {
    pub target: String,
    pub status: Option<ThirdPartyLifecycle>,
    pub category: Option<String>,
    pub summary: Option<String>,
    pub tags: Vec<String>,
    pub topic: Option<String>,
    pub scope: Option<String>,
    pub apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThirdPartyPromoteReport {
    pub applied: bool,
    pub registry_path: String,
    pub matched_id: String,
    pub previous_status: ThirdPartyLifecycle,
    pub entry: ThirdPartyEntry,
    pub already_centralized: bool,
    pub recommended_commands: Vec<String>,
    pub notes: Vec<String>,
}

pub fn third_party_json_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(THIRD_PARTY_JSON_FILENAME)
}

pub fn load_third_party_registry(ctx: &RuntimeContext) -> Result<Option<ThirdPartyRegistryDoc>> {
    let path = third_party_json_path(ctx);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let doc: ThirdPartyRegistryDoc = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(Some(doc))
}

pub fn load_or_scan_third_party(ctx: &RuntimeContext) -> Result<(ThirdPartyRegistryDoc, bool)> {
    if let Some(doc) = load_third_party_registry(ctx)? {
        return Ok((doc, true));
    }
    let doc = scan_third_party_document(ctx)?;
    Ok((doc, false))
}

pub fn run_third_party_scan(
    ctx: &RuntimeContext,
    opts: &ThirdPartyScanOptions,
) -> Result<ThirdPartyScanReport> {
    let mut doc = scan_third_party_document(ctx)?;
    let json_path = third_party_json_path(ctx);

    // Preserve explicit promotions previously recorded in third_party.json when scanning again.
    if let Ok(Some(existing)) = load_third_party_registry(ctx) {
        merge_promoted_metadata(&mut doc, &existing);
    }

    if opts.apply {
        let json_text = serde_json::to_string_pretty(&doc)
            .context("failed to serialize third_party.json")?;
        atomic_write(&json_path, format!("{}\n", json_text).as_bytes())?;
    }

    Ok(ThirdPartyScanReport {
        applied: opts.apply,
        json_path,
        registry: doc,
    })
}

pub fn run_third_party_list(
    ctx: &RuntimeContext,
    filter: &ThirdPartyListFilter,
) -> Result<ThirdPartyListResult> {
    let (doc, loaded_from_cache) = load_or_scan_third_party(ctx)?;
    let total_entries = doc.entries.len();
    let domain_lc = filter
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let query_tokens: Vec<String> = filter
        .query
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let mut matches: Vec<ThirdPartyEntry> = doc
        .entries
        .into_iter()
        .filter(|e| filter.kind.is_none_or(|k| e.kind == k))
        .filter(|e| filter.status.is_none_or(|s| e.lifecycle_status == s))
        .filter(|e| {
            domain_lc
                .as_deref()
                .is_none_or(|d| e.domain.eq_ignore_ascii_case(d))
        })
        .filter(|e| !filter.duplicates_only || e.duplicate_group.is_some())
        .filter(|e| matches_query_tokens(e, &query_tokens))
        .collect();

    if let Some(limit) = filter.limit {
        matches.truncate(limit);
    }

    Ok(ThirdPartyListResult {
        loaded_from_cache,
        generated_at: doc.generated_at,
        total_entries,
        matches,
    })
}

pub fn run_third_party_audit(ctx: &RuntimeContext) -> Result<ThirdPartyAuditReport> {
    let mut doc = scan_third_party_document(ctx)?;
    if let Ok(Some(existing)) = load_third_party_registry(ctx) {
        merge_promoted_metadata(&mut doc, &existing);
    }
    Ok(build_audit_report(&doc))
}

/// Returns third_party audit findings from cached `third_party.json` when available,
/// avoiding a full filesystem walk during fast checks (`dcue doctor`, `dcue tree`).
/// Falls back to a live scan when `third_party.json` has not been created yet.
pub fn run_third_party_audit_cached(ctx: &RuntimeContext) -> Result<ThirdPartyAuditReport> {
    if let Some(doc) = load_third_party_registry(ctx)? {
        return Ok(build_audit_report(&doc));
    }
    run_third_party_audit(ctx)
}

pub fn collect_third_party_doctor_findings(ctx: &RuntimeContext) -> Result<Vec<Finding>> {
    let report = run_third_party_audit_cached(ctx)?;
    let findings = report
        .findings
        .into_iter()
        .map(|f| Finding {
            severity: match f.severity {
                ThirdPartyAuditSeverity::Error => Severity::Error,
                ThirdPartyAuditSeverity::Warn => Severity::Warn,
            },
            category: format!("third_party.{}", f.code),
            message: format!("{} ({})", f.message, f.recommendation),
        })
        .collect();
    Ok(findings)
}

pub fn run_third_party_promote(
    ctx: &RuntimeContext,
    opts: &ThirdPartyPromoteOptions,
) -> Result<ThirdPartyPromoteReport> {
    let target = opts.target.trim();
    if target.is_empty() {
        bail!("promote target cannot be empty");
    }

    let json_path = third_party_json_path(ctx);
    let mut doc = match load_third_party_registry(ctx)? {
        Some(existing) => {
            if find_target_indices(&existing.entries, target).is_empty() {
                let mut scanned = scan_third_party_document(ctx)?;
                merge_promoted_metadata(&mut scanned, &existing);
                scanned
            } else {
                existing
            }
        }
        None => scan_third_party_document(ctx)?,
    };

    let matched = find_target_indices(&doc.entries, target);
    if matched.is_empty() {
        bail!(
            "no third_party entry matched '{}' (run `dcue third-party scan` or `dcue third-party list` to inspect entries)",
            target
        );
    }
    if matched.len() > 1 {
        let candidates: Vec<String> = matched
            .iter()
            .map(|&idx| format!("{} ({})", doc.entries[idx].id, doc.entries[idx].path))
            .collect();
        bail!(
            "ambiguous third_party target '{}' matched {} entries; specify an exact id or path: {}",
            target,
            matched.len(),
            candidates.join(", ")
        );
    }

    let idx = matched[0];
    let mut updated = doc.entries[idx].clone();
    let previous_status = updated.lifecycle_status;

    if let Some(status) = opts.status {
        updated.lifecycle_status = status;
    } else if updated.lifecycle_status == ThirdPartyLifecycle::Untracked {
        updated.lifecycle_status = ThirdPartyLifecycle::Adopted;
    }

    if let Some(ref cat) = opts.category {
        let trimmed = cat.trim();
        if !trimmed.is_empty() {
            updated.category = sanitize_text(trimmed);
        }
    }

    if let Some(ref summary) = opts.summary {
        let trimmed = summary.trim();
        if !trimmed.is_empty() {
            updated.summary = truncate_chars(&sanitize_text(trimmed), MAX_SUMMARY_CHARS);
        }
    }

    if !opts.tags.is_empty() {
        let mut tag_set: BTreeSet<String> = updated.tags.iter().cloned().collect();
        for t in &opts.tags {
            let clean = sanitize_text(t.trim());
            if !clean.is_empty() {
                tag_set.insert(clean);
            }
        }
        updated.tags = tag_set.into_iter().collect();
    }

    let repos_roots = discover_repos_roots(ctx);
    let already_centralized = is_centralized_entry(&updated, &repos_roots);
    let (recommended_commands, notes) =
        build_promotion_plan(ctx, &updated, already_centralized, opts);

    if opts.apply {
        doc.entries[idx] = updated.clone();
        doc.generated_at = Utc::now().to_rfc3339();
        assign_duplicate_groups(&mut doc.entries);
        doc.counts = compute_counts(&doc.entries);
        let json_text = serde_json::to_string_pretty(&doc)
            .context("failed to serialize third_party.json")?;
        atomic_write(&json_path, format!("{}\n", json_text).as_bytes())?;
    }

    Ok(ThirdPartyPromoteReport {
        applied: opts.apply,
        registry_path: json_path.to_string_lossy().to_string(),
        matched_id: updated.id.clone(),
        previous_status,
        entry: updated,
        already_centralized,
        recommended_commands,
        notes,
    })
}

pub fn print_third_party_scan_report(
    report: &ThirdPartyScanReport,
    json_output: bool,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report.registry)?);
        return Ok(());
    }
    let c = &report.registry.counts;
    println!(
        "=== dcue third-party scan ({}) ===",
        if report.applied { "APPLIED" } else { "DRY-RUN" }
    );
    println!(
        "Discovered {} entries: git_repo={} vendored_source={} prebuilt_app={} concept_doc={} paper={} video_note={} model_or_dataset={} other={}",
        c.total,
        c.git_repo,
        c.vendored_source,
        c.prebuilt_app,
        c.concept_doc,
        c.paper,
        c.video_note,
        c.model_or_dataset,
        c.other
    );
    println!(
        "Hygiene: symlinked={} untracked_local={} duplicate_groups={}",
        c.symlinked, c.untracked_local, c.duplicate_groups
    );
    if report.applied {
        println!("Wrote JSON: {}", report.json_path.display());
    } else {
        println!(
            "Dry-run only. Re-run with `--apply` to write {}",
            report.json_path.display()
        );
    }
    Ok(())
}

pub fn print_third_party_list_result(
    res: &ThirdPartyListResult,
    json_output: bool,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(res)?);
        return Ok(());
    }
    if res.matches.is_empty() {
        println!(
            "No third_party entries matched (total={}, source={}).",
            res.total_entries,
            if res.loaded_from_cache {
                "third_party.json"
            } else {
                "live-scan"
            }
        );
        return Ok(());
    }
    let source = if res.loaded_from_cache {
        "third_party.json"
    } else {
        "live-scan"
    };
    println!(
        "=== dcue third-party list ({} shown / {} total, source={}) ===",
        res.matches.len(),
        res.total_entries,
        source
    );
    println!("KIND\tSTATUS\tDOMAIN\tCATEGORY\tNAME\tLINK\tDUP\tPATH\tSUMMARY");
    for e in &res.matches {
        let link_col = if e.is_symlink {
            if e.symlink_broken {
                "broken"
            } else {
                "symlink"
            }
        } else {
            "local"
        };
        let dup_col = e.duplicate_group.as_deref().unwrap_or("-");
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            e.kind,
            e.lifecycle_status,
            e.domain,
            e.category,
            e.name,
            link_col,
            dup_col,
            e.path,
            e.summary
        );
    }
    Ok(())
}

pub fn print_third_party_audit_report(
    report: &ThirdPartyAuditReport,
    json_output: bool,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "=== dcue third-party audit ({} entries checked) ===",
        report.total_entries
    );
    if report.findings.is_empty() {
        println!("OK: zero third_party issues found.");
        return Ok(());
    }
    for f in &report.findings {
        let sev = match f.severity {
            ThirdPartyAuditSeverity::Error => "ERROR",
            ThirdPartyAuditSeverity::Warn => "WARN ",
        };
        println!("  [{}] ({}) {}", sev, f.code, f.message);
        if !f.recommendation.is_empty() {
            println!("         hint: {}", f.recommendation);
        }
    }
    println!(
        "Summary: {} error(s), {} warning(s).",
        report.error_count, report.warn_count
    );
    Ok(())
}

pub fn print_third_party_promote_report(
    report: &ThirdPartyPromoteReport,
    json_output: bool,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "=== dcue third-party promote ({}) ===",
        if report.applied { "APPLIED" } else { "DRY-RUN" }
    );
    println!("Entry ID: {}", report.matched_id);
    println!("Path:     {}", report.entry.path);
    println!("Kind:     {}", report.entry.kind);
    println!(
        "Status:   {} -> {}",
        report.previous_status, report.entry.lifecycle_status
    );
    println!("Category: {}", report.entry.category);
    if !report.entry.summary.is_empty() {
        println!("Summary:  {}", report.entry.summary);
    }
    if !report.entry.tags.is_empty() {
        println!("Tags:     {}", report.entry.tags.join(", "));
    }
    if report.applied {
        println!("Updated registry: {}", report.registry_path);
    } else {
        println!(
            "Dry-run only. Re-run with `--apply` to persist {}",
            report.registry_path
        );
    }
    if !report.recommended_commands.is_empty() {
        println!("Recommended centralization plan (safe, manual execution):");
        for (i, cmd) in report.recommended_commands.iter().enumerate() {
            println!("  {}. {}", i + 1, cmd);
        }
    }
    for note in &report.notes {
        println!("Note: {}", note);
    }
    Ok(())
}

// ============================================================================
// Internal discovery, parsing, classification, duplicate detection, and audit
// ============================================================================

#[derive(Debug, Clone)]
struct ProjectScanRoot {
    path: PathBuf,
    domain: String,
    project_label: String,
}

#[derive(Debug, Clone)]
struct ThirdPartyContainer {
    path: PathBuf,
    domain: String,
    project_label: String,
}

#[derive(Debug, Clone, Default)]
struct InventoryRecord {
    url: Option<String>,
    status: Option<ThirdPartyLifecycle>,
    notes: Option<String>,
    used_by: Vec<String>,
    tags: Vec<String>,
}

struct RestrictedChecker {
    roots: Vec<String>,
}

impl RestrictedChecker {
    fn from_ctx(ctx: &RuntimeContext) -> Self {
        let mut set: BTreeSet<String> = BTreeSet::new();
        let mut add_path = |p: &Path| {
            set.insert(normalize_path_key(p));
            if let Ok(canon) = p.canonicalize() {
                set.insert(normalize_path_key(&canon));
            }
        };

        add_path(&ctx.warm_root.join("shared").join("datasets").join("restricted"));
        add_path(&ctx.hot_root.join("shared").join("datasets").join("restricted"));

        for spec in &ctx.policy.catalog.restricted_dataset_dirs {
            if !spec.path.trim().is_empty() {
                add_path(&ctx.resolve_warm_path(&spec.path));
            }
        }
        for zone in &ctx.policy.catalog.archive_zones {
            if zone.metadata_only && !zone.zone.trim().is_empty() {
                let p = Path::new(&zone.zone);
                if p.is_absolute() {
                    add_path(p);
                } else {
                    add_path(&ctx.warm_root.join("archive").join(&zone.zone));
                }
            }
        }
        for domain in ctx.domains() {
            if let Ok(reg) = load_domain_registry(&ctx.registry_dir, &domain) {
                for proj in reg.projects {
                    if ctx.is_restricted_sensitivity(proj.sensitivity.as_ref()) {
                        if let Some(hp) = proj.hot_path.as_deref() {
                            add_path(Path::new(hp));
                        }
                        if let Some(wp) = proj.warm_path.as_deref() {
                            add_path(Path::new(wp));
                        }
                        if let Some(cp) = proj.code_repo.as_deref() {
                            add_path(Path::new(cp));
                        }
                    }
                }
            }
        }

        Self {
            roots: set.into_iter().collect(),
        }
    }

    fn is_restricted(&self, path: &Path) -> bool {
        let raw_key = normalize_path_key(path);
        if self.matches_key(&raw_key) {
            return true;
        }
        if let Ok(canon) = path.canonicalize() {
            let canon_key = normalize_path_key(&canon);
            if self.matches_key(&canon_key) {
                return true;
            }
        }
        false
    }

    /// Fast restricted check for `WalkDir` (`follow_links(false)`): compares `raw_key` in memory
    /// and only invokes `canonicalize()` when the directory entry itself is a symlink.
    fn is_restricted_entry(&self, path: &Path, is_symlink: bool) -> bool {
        let raw_key = normalize_path_key(path);
        if self.matches_key(&raw_key) {
            return true;
        }
        if is_symlink {
            if let Ok(canon) = path.canonicalize() {
                let canon_key = normalize_path_key(&canon);
                if self.matches_key(&canon_key) {
                    return true;
                }
            }
        }
        false
    }

    fn matches_key(&self, key: &str) -> bool {
        self.roots.iter().any(|root| {
            key == root || (key.starts_with(root) && key.as_bytes().get(root.len()) == Some(&b'/'))
        })
    }
}

struct RepoIndexLookup {
    by_path: HashMap<String, usize>,
    by_url_key: HashMap<String, usize>,
    by_name: HashMap<String, usize>,
    rows: Vec<IndexRow>,
    repos_roots: Vec<PathBuf>,
}

impl RepoIndexLookup {
    fn load(ctx: &RuntimeContext) -> Self {
        let repos_roots = discover_repos_roots(ctx);
        let mut rows: Vec<IndexRow> = Vec::new();
        let mut seen_index_paths: HashSet<String> = HashSet::new();

        for root in &repos_roots {
            let idx_path = root.join("INDEX.tsv");
            let key = normalize_path_key(&idx_path);
            if !seen_index_paths.insert(key) {
                continue;
            }
            if idx_path.is_file() {
                if let Ok(mut parsed) = read_index(&idx_path) {
                    rows.append(&mut parsed);
                }
            }
        }

        let mut by_path = HashMap::new();
        let mut by_url_key = HashMap::new();
        let mut by_name = HashMap::new();

        for (idx, row) in rows.iter().enumerate() {
            by_path.insert(normalize_path_key(&row.path), idx);
            if let Ok(canon) = row.path.canonicalize() {
                by_path.insert(normalize_path_key(&canon), idx);
            }
            if let Ok(norm) = normalize_repo_url(&row.url) {
                by_url_key.insert(norm.key.to_ascii_lowercase(), idx);
            }
            by_name.insert(row.name.to_ascii_lowercase(), idx);
            if let Some((_, short)) = row.name.split_once("__") {
                by_name.entry(short.to_ascii_lowercase()).or_insert(idx);
            }
        }

        Self {
            by_path,
            by_url_key,
            by_name,
            rows,
            repos_roots,
        }
    }

    fn match_entry(
        &self,
        entry_path: &Path,
        symlink_target: Option<&Path>,
        git_origin_url: Option<&str>,
        entry_name: &str,
        points_into_repos: bool,
    ) -> Option<&IndexRow> {
        if let Some(target) = symlink_target {
            if let Some(&idx) = self.by_path.get(&normalize_path_key(target)) {
                return self.rows.get(idx);
            }
            if let Ok(canon) = target.canonicalize() {
                if let Some(&idx) = self.by_path.get(&normalize_path_key(&canon)) {
                    return self.rows.get(idx);
                }
            }
        }
        if let Some(&idx) = self.by_path.get(&normalize_path_key(entry_path)) {
            return self.rows.get(idx);
        }
        if let Some(url) = git_origin_url {
            if let Ok(norm) = normalize_repo_url(url) {
                if let Some(&idx) = self.by_url_key.get(&norm.key.to_ascii_lowercase()) {
                    return self.rows.get(idx);
                }
            }
        }
        if points_into_repos {
            if let Some(target) = symlink_target {
                if let Some(fname) = target.file_name().and_then(|n| n.to_str()) {
                    if let Some(&idx) = self.by_name.get(&fname.to_ascii_lowercase()) {
                        return self.rows.get(idx);
                    }
                }
            }
            if let Some(&idx) = self.by_name.get(&entry_name.to_ascii_lowercase()) {
                return self.rows.get(idx);
            }
        }
        None
    }

    fn target_is_in_repos(&self, target: &Path) -> bool {
        let target_norm = normalize_path_key(target);
        for root in &self.repos_roots {
            let root_norm = normalize_path_key(root);
            if path_starts_with_key(&target_norm, &root_norm) {
                return true;
            }
            if let Ok(root_canon) = root.canonicalize() {
                let root_canon_norm = normalize_path_key(&root_canon);
                if path_starts_with_key(&target_norm, &root_canon_norm) {
                    return true;
                }
                if let Ok(target_canon) = target.canonicalize() {
                    if path_starts_with_key(&normalize_path_key(&target_canon), &root_canon_norm) {
                        return true;
                    }
                }
            }
        }
        // Fallback path segment check for broken or relative symlinks pointing into a `repos/` tree
        target.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("repos"))
        })
    }
}

fn discover_repos_roots(ctx: &RuntimeContext) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let warm_repos = ctx.warm_root.join("repos");
    roots.push(warm_repos);
    let cfg = RepoConfig::from_runtime(ctx, None, None, None);
    if !roots.iter().any(|r| normalize_path_key(r) == normalize_path_key(&cfg.repos_root)) {
        roots.push(cfg.repos_root);
    }
    roots
}

fn scan_third_party_document(ctx: &RuntimeContext) -> Result<ThirdPartyRegistryDoc> {
    let restricted = RestrictedChecker::from_ctx(ctx);
    let repo_index = RepoIndexLookup::load(ctx);
    let project_roots = discover_project_roots(ctx, &restricted);
    let containers = discover_third_party_containers(&project_roots, &restricted);

    let mut entries: Vec<ThirdPartyEntry> = Vec::new();
    let mut seen_entry_paths: HashMap<String, usize> = HashMap::new();

    for container in &containers {
        let root_inventory = parse_inventory_md(&container.path.join("INVENTORY.md"));
        let Ok(read_dir) = fs::read_dir(&container.path) else {
            continue;
        };

        let mut children: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
        children.sort();

        for child in children {
            if restricted.is_restricted(&child) {
                continue;
            }
            let Some(child_name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_ignored_item_name(child_name) {
                continue;
            }

            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            let is_symlink = meta.file_type().is_symlink();
            let lower_name = child_name.to_ascii_lowercase();

            if !is_symlink && meta.is_dir() && CATEGORY_BUCKETS.contains(&lower_name.as_str()) {
                let bucket_inv = parse_inventory_md(&child.join("INVENTORY.md"));
                let Ok(bucket_rd) = fs::read_dir(&child) else {
                    continue;
                };
                let mut bucket_children: Vec<PathBuf> =
                    bucket_rd.flatten().map(|e| e.path()).collect();
                bucket_children.sort();

                for item_path in bucket_children {
                    if restricted.is_restricted(&item_path) {
                        continue;
                    }
                    let Some(item_name) = item_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if is_ignored_item_name(item_name) {
                        continue;
                    }
                    if let Some(entry) = inspect_item(
                        &item_path,
                        item_name,
                        container,
                        Some(lower_name.as_str()),
                        &ScanItemContext {
                            root_inventory: &root_inventory,
                            bucket_inventory: Some(&bucket_inv),
                            repo_index: &repo_index,
                            restricted: &restricted,
                        },
                    ) {
                        insert_or_merge_entry(&mut entries, &mut seen_entry_paths, entry);
                    }
                }
            } else if let Some(entry) = inspect_item(
                &child,
                child_name,
                container,
                None,
                &ScanItemContext {
                    root_inventory: &root_inventory,
                    bucket_inventory: None,
                    repo_index: &repo_index,
                    restricted: &restricted,
                },
            ) {
                insert_or_merge_entry(&mut entries, &mut seen_entry_paths, entry);
            }
        }
    }

    // Disambiguate any duplicate IDs deterministically, sort, assign duplicate groups, and count
    entries.sort_by(|a, b| {
        a.domain
            .cmp(&b.domain)
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    ensure_unique_ids(&mut entries);
    assign_duplicate_groups(&mut entries);
    let counts = compute_counts(&entries);

    Ok(ThirdPartyRegistryDoc {
        schema_version: THIRD_PARTY_SCHEMA_VERSION,
        generated_at: Utc::now().to_rfc3339(),
        counts,
        entries,
    })
}

fn discover_project_roots(
    ctx: &RuntimeContext,
    restricted: &RestrictedChecker,
) -> Vec<ProjectScanRoot> {
    let mut roots: Vec<ProjectScanRoot> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_root = |path: PathBuf, domain: String, label: String| {
        if !path.is_dir() || restricted.is_restricted(&path) {
            return;
        }
        let key = canonical_or_normalized_key(&path);
        if seen.insert(key) {
            roots.push(ProjectScanRoot {
                path,
                domain,
                project_label: label,
            });
        }
    };

    // 1. policy.toml code_trees
    for tree in &ctx.policy.catalog.code_trees {
        if tree.path.trim().is_empty() {
            continue;
        }
        let base = ctx.resolve_warm_path(&tree.path);
        if !base.is_dir() || restricted.is_restricted(&base) {
            continue;
        }
        if tree.single_entry {
            let label = tree.name.clone().unwrap_or_else(|| {
                base.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("root")
                    .to_string()
            });
            push_root(base, tree.domain.clone(), label);
        } else {
            // Also allow third_party directly under the tree root itself
            if base.join("third_party").is_dir() || base.join("src").join("third_party").is_dir() {
                let label = base
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&tree.category)
                    .to_string();
                push_root(base.clone(), tree.domain.clone(), label);
            }
            for child in list_child_dirs(&base, restricted) {
                let label = child
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project")
                    .to_string();
                push_root(child, tree.domain.clone(), label);
            }
        }
    }

    // 2. policy.toml code_roots
    for raw in &ctx.policy.catalog.code_roots {
        if raw.trim().is_empty() {
            continue;
        }
        let base = expand_tilde(raw.trim());
        if !base.is_dir() || restricted.is_restricted(&base) {
            continue;
        }
        let fallback_dom = infer_domain_from_path(&base, &ctx.domains());
        if base.join("third_party").is_dir() || base.join("src").join("third_party").is_dir() {
            let label = base
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("code")
                .to_string();
            push_root(base.clone(), fallback_dom.clone(), label);
        }
        for child in list_child_dirs(&base, restricted) {
            let label = child
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_string();
            let dom = infer_domain_from_path(&child, &ctx.domains());
            push_root(child, dom, label);
        }
    }

    // 3. Domain registry entries
    for domain in ctx.domains() {
        let Ok(reg) = load_domain_registry(&ctx.registry_dir, &domain) else {
            continue;
        };
        for proj in reg.projects {
            if ctx.is_restricted_sensitivity(proj.sensitivity.as_ref()) {
                continue;
            }
            let dom_str = proj.domain.as_str().to_string();
            for p in [proj.code_repo, proj.warm_path, proj.hot_path]
                .into_iter()
                .flatten()
            {
                if !p.trim().is_empty() {
                    push_root(PathBuf::from(p), dom_str.clone(), proj.id.clone());
                }
            }
        }
    }

    // 4. warm_root/work/<domain>/* and hot_root/work/<domain>/*
    for domain in ctx.domains() {
        let dom_str = domain.as_str().to_string();
        for base in [
            ctx.warm_root.join("work").join(&dom_str),
            ctx.hot_root.join("work").join(&dom_str),
        ] {
            for child in list_child_dirs(&base, restricted) {
                let label = child
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project")
                    .to_string();
                push_root(child, dom_str.clone(), label);
            }
        }
    }

    // 5. Central warm_root/third_party or hot_root/third_party or policy.repo_link_scan_roots
    for root_base in [&ctx.warm_root, &ctx.hot_root] {
        if root_base.join("third_party").is_dir() {
            push_root(
                root_base.to_path_buf(),
                "shared".to_string(),
                "workspace".to_string(),
            );
        }
    }
    for raw in &ctx.policy.catalog.repo_link_scan_roots {
        if raw.trim().is_empty() {
            continue;
        }
        let p = ctx.resolve_warm_path(raw);
        if p.is_dir() && !restricted.is_restricted(&p) {
            let dom = infer_domain_from_path(&p, &ctx.domains());
            let label = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("hub")
                .to_string();
            push_root(p, dom, label);
        }
    }

    roots
}

fn discover_third_party_containers(
    project_roots: &[ProjectScanRoot],
    restricted: &RestrictedChecker,
) -> Vec<ThirdPartyContainer> {
    let mut containers: Vec<ThirdPartyContainer> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for proj in project_roots {
        if proj
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("third_party"))
        {
            let key = canonical_or_normalized_key(&proj.path);
            if seen.insert(key) {
                containers.push(ThirdPartyContainer {
                    path: proj.path.clone(),
                    domain: proj.domain.clone(),
                    project_label: proj.project_label.clone(),
                });
            }
            continue;
        }

        // Direct checks for `<proj>/third_party` and `<proj>/src/third_party`,
        // plus bounded depth-3 scan (without descending into already-found third_party dirs).
        let mut iter = WalkDir::new(&proj.path)
            .max_depth(MAX_PROJECT_SCAN_DEPTH)
            .follow_links(false)
            .into_iter();

        while let Some(Ok(entry)) = iter.next() {
            let path = entry.path();
            if entry.depth() == 0 {
                continue;
            }
            if !entry.file_type().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            if name.starts_with('.')
                || SKIP_DIR_NAMES
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip))
                || restricted.is_restricted_entry(path, entry.path_is_symlink())
            {
                iter.skip_current_dir();
                continue;
            }

            if name.eq_ignore_ascii_case("third_party") {
                let key = canonical_or_normalized_key(path);
                if seen.insert(key) {
                    containers.push(ThirdPartyContainer {
                        path: path.to_path_buf(),
                        domain: proj.domain.clone(),
                        project_label: proj.project_label.clone(),
                    });
                }
                // Do not descend into a discovered third_party dir looking for nested third_party dirs
                iter.skip_current_dir();
            }
        }
    }

    containers.sort_by(|a, b| a.path.cmp(&b.path));
    containers
}

struct ScanItemContext<'a> {
    root_inventory: &'a HashMap<String, InventoryRecord>,
    bucket_inventory: Option<&'a HashMap<String, InventoryRecord>>,
    repo_index: &'a RepoIndexLookup,
    restricted: &'a RestrictedChecker,
}

fn inspect_item(
    item_path: &Path,
    item_name: &str,
    container: &ThirdPartyContainer,
    bucket: Option<&str>,
    scan_ctx: &ScanItemContext<'_>,
) -> Option<ThirdPartyEntry> {
    let root_inventory = scan_ctx.root_inventory;
    let bucket_inventory = scan_ctx.bucket_inventory;
    let repo_index = scan_ctx.repo_index;
    let restricted = scan_ctx.restricted;
    let meta = fs::symlink_metadata(item_path).ok()?;
    let is_symlink = meta.file_type().is_symlink();

    let (symlink_target_raw, resolved_target_path, symlink_broken) = if is_symlink {
        let raw_target = fs::read_link(item_path).ok();
        let resolved = raw_target.as_ref().map(|t| {
            if t.is_absolute() {
                t.clone()
            } else {
                item_path
                    .parent()
                    .map(|p| p.join(t))
                    .unwrap_or_else(|| t.clone())
            }
        });
        let broken = fs::metadata(item_path).is_err();
        (
            raw_target.map(|t| t.to_string_lossy().to_string()),
            resolved,
            broken,
        )
    } else {
        (None, None, false)
    };

    // Never read contents of a symlink whose target resolves inside a restricted zone.
    if let Some(ref resolved) = resolved_target_path {
        if restricted.is_restricted(resolved) {
            return None;
        }
    }

    let inspect_path: &Path = if is_symlink && !symlink_broken {
        resolved_target_path.as_deref().unwrap_or(item_path)
    } else {
        item_path
    };

    let points_into_repos = resolved_target_path
        .as_deref()
        .is_some_and(|t| repo_index.target_is_in_repos(t));

    // Read pure-Rust git metadata if the item is a directory with .git
    let (mut git_origin_url, mut git_head, has_git) = if !symlink_broken && inspect_path.is_dir() {
        read_git_metadata(inspect_path)
    } else {
        (None, None, false)
    };

    // Match INVENTORY.md metadata (bucket-level takes precedence over container-level)
    let inv_record = lookup_inventory(item_name, bucket_inventory)
        .or_else(|| lookup_inventory(item_name, Some(root_inventory)));

    if git_origin_url.is_none() {
        if let Some(url) = inv_record.and_then(|r| r.url.as_ref()) {
            if looks_like_git_or_repo_url(url) || bucket == Some("codes") {
                git_origin_url = Some(url.clone());
            }
        }
    }

    // Match repos/INDEX.tsv
    let index_row = repo_index.match_entry(
        item_path,
        resolved_target_path.as_deref(),
        git_origin_url.as_deref(),
        item_name,
        points_into_repos,
    );

    if let Some(row) = index_row {
        if git_origin_url.is_none() && !row.url.is_empty() {
            git_origin_url = Some(row.url.clone());
        }
        if git_head.is_none() && !row.head.is_empty() {
            git_head = Some(row.head.clone());
        }
    }

    // Classify item kind
    let kind = classify_item(
        item_path,
        inspect_path,
        bucket,
        has_git,
        points_into_repos,
        index_row.is_some(),
        symlink_broken,
    );

    // Lifecycle status resolution: INVENTORY.md -> repos/INDEX.tsv -> Untracked
    let lifecycle_status = inv_record
        .and_then(|r| r.status)
        .or_else(|| index_row.map(|r| ThirdPartyLifecycle::from_repo_status(r.status)))
        .unwrap_or(ThirdPartyLifecycle::Untracked);

    // Category resolution
    let category = if let Some(b) = bucket {
        b.to_string()
    } else if let Some(row) = index_row {
        if !row.topic.is_empty() {
            row.topic.clone()
        } else {
            "third_party".to_string()
        }
    } else {
        "third_party".to_string()
    };

    // Summary extraction
    let mut summary = extract_summary(inspect_path, kind, symlink_broken);
    if summary.is_empty() {
        if let Some(notes) = inv_record.and_then(|r| r.notes.as_ref()) {
            summary = truncate_chars(&sanitize_text(notes), MAX_SUMMARY_CHARS);
        }
    } else if let Some(notes) = inv_record.and_then(|r| r.notes.as_ref()) {
        if kind != ThirdPartyKind::ConceptDoc {
            let clean_notes = sanitize_text(notes);
            if !clean_notes.is_empty() {
                summary = truncate_chars(&clean_notes, MAX_SUMMARY_CHARS);
            }
        }
    }

    // Used-by projects
    let mut used_by_set: BTreeSet<String> = BTreeSet::new();
    let owner_ref = format!("{}/{}", container.domain, container.project_label);
    used_by_set.insert(owner_ref);
    if let Some(row) = index_row {
        for r in &row.refs {
            let trimmed = r.trim();
            if !trimmed.is_empty() {
                used_by_set.insert(trimmed.to_string());
            }
        }
    }
    if let Some(inv) = inv_record {
        for u in &inv.used_by {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                used_by_set.insert(trimmed.to_string());
            }
        }
    }

    // Tags
    let mut tag_set: BTreeSet<String> = BTreeSet::new();
    if let Some(b) = bucket {
        tag_set.insert(b.to_string());
    }
    if is_symlink {
        tag_set.insert("symlink".to_string());
    }
    if symlink_broken {
        tag_set.insert("broken-symlink".to_string());
    }
    if index_row.is_some() || points_into_repos {
        tag_set.insert("central-repo".to_string());
    }
    if let Some(row) = index_row {
        if !row.topic.is_empty() {
            tag_set.insert(row.topic.clone());
        }
    }
    if inv_record.is_some() {
        tag_set.insert("inventory".to_string());
    }
    if let Some(inv) = inv_record {
        for t in &inv.tags {
            let clean = sanitize_text(t.trim());
            if !clean.is_empty() {
                tag_set.insert(clean);
            }
        }
    }

    let id = format!(
        "{}/{}/{}/{}",
        slug_segment(&container.domain),
        slug_segment(&container.project_label),
        slug_segment(&category),
        slug_segment(item_name)
    );

    Some(ThirdPartyEntry {
        id,
        name: item_name.to_string(),
        kind,
        domain: container.domain.clone(),
        category,
        path: item_path.to_string_lossy().to_string(),
        is_symlink,
        symlink_target: symlink_target_raw,
        symlink_broken,
        git_origin_url,
        git_head,
        lifecycle_status,
        used_by: used_by_set.into_iter().collect(),
        duplicate_group: None,
        summary,
        tags: tag_set.into_iter().collect(),
    })
}

fn classify_item(
    item_path: &Path,
    inspect_path: &Path,
    bucket: Option<&str>,
    has_git: bool,
    points_into_repos: bool,
    matched_in_repo_index: bool,
    symlink_broken: bool,
) -> ThirdPartyKind {
    // 1. Explicit categorized bucket rules first
    if let Some(b) = bucket {
        match b {
            "concepts" => return ThirdPartyKind::ConceptDoc,
            "papers" => return ThirdPartyKind::Paper,
            "youtubes" => return ThirdPartyKind::VideoNote,
            "apps" => return ThirdPartyKind::PrebuiltApp,
            _ => {}
        }
    }

    // 2. Single-file extension rules
    let ext_lc = item_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    if let Some(ref ext) = ext_lc {
        if ext == "md" || ext == "markdown" {
            return ThirdPartyKind::ConceptDoc;
        }
        if ext == "pdf" {
            return ThirdPartyKind::Paper;
        }
        if MODEL_DATASET_EXTENSIONS.contains(&ext.as_str()) {
            return ThirdPartyKind::ModelOrDataset;
        }
        if PREBUILT_APP_EXTENSIONS.contains(&ext.as_str()) {
            return ThirdPartyKind::PrebuiltApp;
        }
    }

    // 3. Git repositories (or symlinks pointing into repos/)
    if has_git || points_into_repos || matched_in_repo_index {
        return ThirdPartyKind::GitRepo;
    }

    if symlink_broken {
        return ThirdPartyKind::Other;
    }

    // 4. Inspect single file without known extension (e.g. ELF executable binary)
    if inspect_path.is_file() {
        if has_binary_executable_magic(inspect_path) {
            return ThirdPartyKind::PrebuiltApp;
        }
        return ThirdPartyKind::Other;
    }

    // 5. Directory inspection (bounded depth, no symlink following)
    if inspect_path.is_dir() {
        if dir_contains_model_or_dataset(inspect_path) {
            return ThirdPartyKind::ModelOrDataset;
        }
        let has_source_markers = dir_has_source_markers(inspect_path);
        if !has_source_markers && dir_contains_prebuilt_executable(inspect_path) {
            return ThirdPartyKind::PrebuiltApp;
        }
        if has_source_markers {
            return ThirdPartyKind::VendoredSource;
        }
        if dir_contains_only_extension(inspect_path, "pdf") {
            return ThirdPartyKind::Paper;
        }
        if dir_contains_only_extension(inspect_path, "md") {
            return ThirdPartyKind::ConceptDoc;
        }
    }

    ThirdPartyKind::Other
}

fn dir_contains_model_or_dataset(dir: &Path) -> bool {
    for entry in WalkDir::new(dir)
        .max_depth(2)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_file() {
            if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
                if MODEL_DATASET_EXTENSIONS
                    .iter()
                    .any(|m| ext.eq_ignore_ascii_case(m))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn dir_has_source_markers(dir: &Path) -> bool {
    for marker in &SOURCE_MARKER_FILES {
        if dir.join(marker).is_file() {
            return true;
        }
    }
    dir.join("src").is_dir()
}

fn dir_contains_prebuilt_executable(dir: &Path) -> bool {
    for entry in WalkDir::new(dir)
        .max_depth(2)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if PREBUILT_APP_EXTENSIONS
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))
            {
                return true;
            }
        }
        if has_binary_executable_magic(path) {
            return true;
        }
    }
    false
}

fn dir_contains_only_extension(dir: &Path, target_ext: &str) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut found = false;
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_file() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(target_ext))
        {
            found = true;
        } else {
            return false;
        }
    }
    found
}

fn has_binary_executable_magic(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    let Ok(n) = f.read(&mut magic) else {
        return false;
    };
    if n < 2 {
        return false;
    }
    // ELF (\x7fELF)
    if n >= 4 && magic == [0x7F, b'E', b'L', b'F'] {
        return true;
    }
    // Mach-O (32/64 big/little endian)
    if n >= 4
        && matches!(
            magic,
            [0xFE, 0xED, 0xFA, 0xCE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xCF, 0xFA, 0xED, 0xFE]
        )
    {
        return true;
    }
    // PE/MZ executable (only when extension is executable-like or empty to avoid false positives)
    if magic[0] == b'M' && magic[1] == b'Z' {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        return matches!(ext.as_str(), "exe" | "dll" | "com" | "");
    }
    false
}

/// Pure-Rust `.git/config` + `.git/HEAD` reader (supports both `.git/` dir and `.git` gitdir file).
fn read_git_metadata(dir: &Path) -> (Option<String>, Option<String>, bool) {
    let dot_git = dir.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return (None, None, false);
    };

    let git_dir = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let Some(raw) = read_bounded_string(&dot_git, 4096) else {
            return (None, None, true);
        };
        let Some(rel) = raw
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))
            .map(str::trim)
        else {
            return (None, None, true);
        };
        let p = PathBuf::from(rel);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    } else {
        return (None, None, false);
    };

    let common_dir = read_bounded_string(&git_dir.join("commondir"), 1024)
        .map(|s| {
            let p = PathBuf::from(s.trim());
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        })
        .unwrap_or_else(|| git_dir.clone());

    let origin_url = read_git_origin_url(&git_dir.join("config"))
        .or_else(|| read_git_origin_url(&common_dir.join("config")));
    let head = read_git_head(&git_dir, &common_dir);

    (origin_url, head, true)
}

fn read_git_origin_url(config_path: &Path) -> Option<String> {
    let text = read_bounded_string(config_path, MAX_GIT_CONFIG_BYTES)?;
    let mut in_origin = false;
    let mut in_any_remote = false;
    let mut fallback_url: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = &line[1..line.len() - 1].trim();
            in_origin = section.eq_ignore_ascii_case("remote \"origin\"");
            in_any_remote = section.to_ascii_lowercase().starts_with("remote \"");
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case("url") {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                if in_origin {
                    return Some(val.to_string());
                }
                if in_any_remote && fallback_url.is_none() {
                    fallback_url = Some(val.to_string());
                }
            }
        }
    }

    fallback_url
}

fn read_git_head(git_dir: &Path, common_dir: &Path) -> Option<String> {
    let raw = read_bounded_string(&git_dir.join("HEAD"), 1024)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ref_name) = trimmed.strip_prefix("ref:") {
        let ref_rel = ref_name.trim();
        for base in [git_dir, common_dir] {
            if let Some(hash) = read_bounded_string(&base.join(ref_rel), 256) {
                let h = hash.trim();
                if !h.is_empty() {
                    return Some(h.to_string());
                }
            }
        }
        for base in [git_dir, common_dir] {
            if let Some(packed) = read_bounded_string(&base.join("packed-refs"), MAX_GIT_CONFIG_BYTES)
            {
                for line in packed.lines() {
                    let l = line.trim();
                    if l.is_empty() || l.starts_with('#') || l.starts_with('^') {
                        continue;
                    }
                    let mut parts = l.split_whitespace();
                    if let (Some(hash), Some(rname)) = (parts.next(), parts.next()) {
                        if rname == ref_rel {
                            return Some(hash.to_string());
                        }
                    }
                }
            }
        }
        return None;
    }

    trimmed.split_whitespace().next().map(String::from)
}

fn extract_summary(inspect_path: &Path, kind: ThirdPartyKind, symlink_broken: bool) -> String {
    if symlink_broken {
        return "Broken symlink target".to_string();
    }
    if inspect_path.is_file() {
        let is_md = inspect_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"));
        if is_md {
            return extract_markdown_summary(inspect_path);
        }
        return String::new();
    }
    if !inspect_path.is_dir() {
        return String::new();
    }

    // Look for README.md (or first .md file for concept/video/paper directories)
    for readme_name in ["README.md", "readme.md", "INDEX.md"] {
        let p = inspect_path.join(readme_name);
        if p.is_file() {
            let s = extract_markdown_summary(&p);
            if !s.is_empty() {
                return s;
            }
        }
    }

    if matches!(
        kind,
        ThirdPartyKind::ConceptDoc | ThirdPartyKind::VideoNote | ThirdPartyKind::Paper
    ) {
        if let Ok(rd) = fs::read_dir(inspect_path) {
            let mut md_files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                })
                .collect();
            md_files.sort();
            for md in md_files {
                let s = extract_markdown_summary(&md);
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }

    String::new()
}

fn extract_markdown_summary(path: &Path) -> String {
    let Some(content) = read_bounded_string(path, MAX_READ_BYTES) else {
        return String::new();
    };
    let mut title: Option<String> = None;
    let mut body_parts: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut in_frontmatter = false;

    for (idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if idx == 0 && line == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        if line.starts_with("![") || line.starts_with("---") || line.starts_with("===") {
            continue;
        }
        if let Some(heading) = line.strip_prefix('#') {
            let clean = sanitize_text(heading.trim_start_matches('#').trim());
            if !clean.is_empty() && title.is_none() {
                title = Some(clean);
            }
            continue;
        }
        if line.starts_with('|') {
            continue;
        }
        let stripped = line
            .trim_start_matches(['-', '*', '>'])
            .trim();
        let clean = sanitize_text(stripped);
        if !clean.is_empty() {
            body_parts.push(clean);
            if body_parts.iter().map(String::len).sum::<usize>() >= MAX_SUMMARY_CHARS {
                break;
            }
        }
    }

    let combined = match (title, body_parts.is_empty()) {
        (Some(t), false) => format!("{} - {}", t, body_parts.join(" ")),
        (Some(t), true) => t,
        (None, false) => body_parts.join(" "),
        (None, true) => String::new(),
    };

    truncate_chars(&combined, MAX_SUMMARY_CHARS)
}

fn parse_inventory_md(path: &Path) -> HashMap<String, InventoryRecord> {
    let mut out = HashMap::new();
    let Some(content) = read_bounded_string(path, MAX_GIT_CONFIG_BYTES) else {
        return out;
    };

    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0usize;
    while i + 1 < lines.len() {
        let header_line = lines[i].trim();
        let sep_line = lines[i + 1].trim();
        if header_line.contains('|') && is_md_table_separator(sep_line) {
            let headers: Vec<String> = split_md_row(header_line)
                .into_iter()
                .map(|h| {
                    h.trim_matches(|c: char| c == '`' || c == '*' || c == '_')
                        .trim()
                        .to_ascii_lowercase()
                })
                .collect();

            let col_name = find_col_idx(
                &headers,
                &["name", "item", "repo", "project", "entry", "title", "id", "path"],
            );
            let col_url = find_col_idx(
                &headers,
                &["url", "source", "link", "origin", "repo_url", "git_url", "upstream"],
            );
            let col_status = find_col_idx(
                &headers,
                &["status", "lifecycle", "state", "stage", "disposition"],
            );
            let col_notes = find_col_idx(
                &headers,
                &["notes", "summary", "description", "purpose", "desc", "comment"],
            );
            let col_used_by = find_col_idx(
                &headers,
                &["used_by", "used by", "projects", "refs", "consumers"],
            );
            let col_tags = find_col_idx(&headers, &["tags", "keywords", "labels"]);

            i += 2;
            while i < lines.len() {
                let row_line = lines[i].trim();
                if !row_line.contains('|') || row_line.is_empty() {
                    break;
                }
                let cells = split_md_row(row_line);
                if let Some(name_idx) = col_name {
                    if let Some(raw_name) = cells.get(name_idx) {
                        let (clean_name, link_in_name) = strip_md_cell(raw_name);
                        if !clean_name.is_empty() {
                            let url = col_url
                                .and_then(|c| cells.get(c))
                                .and_then(|raw| extract_url_from_cell(raw))
                                .or(link_in_name);
                            let status = col_status
                                .and_then(|c| cells.get(c))
                                .and_then(|raw| {
                                    let (s, _) = strip_md_cell(raw);
                                    ThirdPartyLifecycle::parse_flexible(&s)
                                });
                            let notes = col_notes.and_then(|c| cells.get(c)).and_then(|raw| {
                                let (s, _) = strip_md_cell(raw);
                                if s.is_empty() || s == "-" {
                                    None
                                } else {
                                    Some(sanitize_text(&s))
                                }
                            });
                            let used_by = col_used_by
                                .and_then(|c| cells.get(c))
                                .map(|raw| {
                                    let (s, _) = strip_md_cell(raw);
                                    s.split([',', ';'])
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty() && *v != "-")
                                        .map(String::from)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let tags = col_tags
                                .and_then(|c| cells.get(c))
                                .map(|raw| {
                                    let (s, _) = strip_md_cell(raw);
                                    s.split([',', ';'])
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty() && *v != "-")
                                        .map(sanitize_text)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();

                            let record = InventoryRecord {
                                url,
                                status,
                                notes,
                                used_by,
                                tags,
                            };

                            let key_full = clean_name.to_ascii_lowercase();
                            out.insert(key_full.clone(), record.clone());
                            if let Some(base) = Path::new(&clean_name)
                                .file_name()
                                .and_then(|n| n.to_str())
                            {
                                out.entry(base.to_ascii_lowercase())
                                    .or_insert_with(|| record.clone());
                            }
                            if let Some(stem) = Path::new(&clean_name)
                                .file_stem()
                                .and_then(|n| n.to_str())
                            {
                                out.entry(stem.to_ascii_lowercase()).or_insert(record);
                            }
                        }
                    }
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    out
}

fn lookup_inventory<'a>(
    item_name: &str,
    map: Option<&'a HashMap<String, InventoryRecord>>,
) -> Option<&'a InventoryRecord> {
    let m = map?;
    let lower = item_name.to_ascii_lowercase();
    if let Some(r) = m.get(&lower) {
        return Some(r);
    }
    if let Some(stem) = Path::new(item_name).file_stem().and_then(|s| s.to_str()) {
        if let Some(r) = m.get(&stem.to_ascii_lowercase()) {
            return Some(r);
        }
    }
    None
}

fn is_md_table_separator(line: &str) -> bool {
    if !line.contains('|') || !line.contains('-') {
        return false;
    }
    let cells = split_md_row(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')
        })
}

fn split_md_row(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_start_matches('|').trim_end_matches('|');
    trimmed.split('|').map(|c| c.trim().to_string()).collect()
}

fn find_col_idx(headers: &[String], candidates: &[&str]) -> Option<usize> {
    for cand in candidates {
        if let Some(idx) = headers.iter().position(|h| h == cand) {
            return Some(idx);
        }
    }
    None
}

fn strip_md_cell(raw: &str) -> (String, Option<String>) {
    let t = raw.trim();
    if let (Some(lb), Some(rb_lp), Some(rp)) = (t.find('['), t.find("]("), t.rfind(')')) {
        if lb < rb_lp && rb_lp + 2 < rp {
            let label = t[lb + 1..rb_lp]
                .trim_matches(|c: char| c == '`' || c == '*' || c == '_')
                .trim()
                .to_string();
            let href = t[rb_lp + 2..rp].trim().to_string();
            return (
                label,
                if href.is_empty() { None } else { Some(href) },
            );
        }
    }
    let clean = t
        .trim_matches(|c: char| c == '`' || c == '*' || c == '_')
        .trim()
        .to_string();
    (clean, None)
}

fn extract_url_from_cell(raw: &str) -> Option<String> {
    let (text, href) = strip_md_cell(raw);
    if let Some(h) = href {
        if !h.is_empty() && h != "-" {
            return Some(h);
        }
    }
    if text.is_empty() || text == "-" {
        return None;
    }
    let clean = text.trim_matches(|c| c == '<' || c == '>').trim();
    if clean.starts_with("http://")
        || clean.starts_with("https://")
        || clean.starts_with("git@")
        || clean.starts_with("ssh://")
        || clean.starts_with("file://")
    {
        Some(clean.to_string())
    } else {
        None
    }
}

fn looks_like_git_or_repo_url(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    l.starts_with("git@")
        || l.starts_with("ssh://")
        || l.starts_with("file://")
        || l.contains("github.com")
        || l.contains("gitlab.com")
        || l.contains("huggingface.co")
        || l.ends_with(".git")
}

fn insert_or_merge_entry(
    entries: &mut Vec<ThirdPartyEntry>,
    seen_paths: &mut HashMap<String, usize>,
    entry: ThirdPartyEntry,
) {
    let key = normalize_path_key(Path::new(&entry.path));
    if let Some(&idx) = seen_paths.get(&key) {
        let existing = &mut entries[idx];
        let mut used: BTreeSet<String> = existing.used_by.iter().cloned().collect();
        for u in entry.used_by {
            used.insert(u);
        }
        existing.used_by = used.into_iter().collect();

        let mut tags: BTreeSet<String> = existing.tags.iter().cloned().collect();
        for t in entry.tags {
            tags.insert(t);
        }
        existing.tags = tags.into_iter().collect();

        if existing.git_origin_url.is_none() {
            existing.git_origin_url = entry.git_origin_url;
        }
        if existing.git_head.is_none() {
            existing.git_head = entry.git_head;
        }
        if existing.summary.is_empty() {
            existing.summary = entry.summary;
        }
        if existing.lifecycle_status == ThirdPartyLifecycle::Untracked {
            existing.lifecycle_status = entry.lifecycle_status;
        }
    } else {
        let idx = entries.len();
        seen_paths.insert(key, idx);
        entries.push(entry);
    }
}

fn ensure_unique_ids(entries: &mut [ThirdPartyEntry]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries.iter_mut() {
        let base = entry.id.clone();
        let n = counts.entry(base.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            entry.id = format!("{}#{}", base, *n);
        }
    }
}

fn assign_duplicate_groups(entries: &mut [ThirdPartyEntry]) {
    for e in entries.iter_mut() {
        e.duplicate_group = None;
    }

    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let Some(key) = duplicate_key_for_entry(entry) {
            groups.entry(key).or_default().push(idx);
        }
    }

    for (key, indices) in groups {
        if indices.len() < 2 {
            continue;
        }
        let mut distinct_underlying: HashSet<String> = HashSet::new();
        let mut non_symlink_count = 0usize;

        for &idx in &indices {
            let e = &entries[idx];
            if !e.is_symlink {
                non_symlink_count += 1;
                distinct_underlying.insert(canonical_or_normalized_key(Path::new(&e.path)));
            } else if !e.symlink_broken {
                if let Some(ref target) = e.symlink_target {
                    let target_path = resolve_target_for_entry(Path::new(&e.path), target);
                    distinct_underlying.insert(canonical_or_normalized_key(&target_path));
                } else {
                    distinct_underlying.insert(normalize_path_key(Path::new(&e.path)));
                }
            } else {
                distinct_underlying.insert(normalize_path_key(Path::new(&e.path)));
            }
        }

        // Duplicate when >= 2 distinct underlying copies exist (ignoring shared symlinks to the same central repo)
        if distinct_underlying.len() >= 2 && non_symlink_count >= 1 {
            for &idx in &indices {
                entries[idx].duplicate_group = Some(key.clone());
            }
        }
    }
}

fn duplicate_key_for_entry(entry: &ThirdPartyEntry) -> Option<String> {
    if let Some(ref url) = entry.git_origin_url {
        if let Ok(norm) = normalize_repo_url(url) {
            return Some(format!("url:{}", norm.key.to_ascii_lowercase()));
        }
    }
    let norm_name = normalize_item_name(&entry.name);
    if norm_name.is_empty() {
        return None;
    }
    let kind_bucket = match entry.kind {
        ThirdPartyKind::GitRepo | ThirdPartyKind::VendoredSource => "code",
        other => other.as_str(),
    };
    Some(format!("{}:{}", kind_bucket, norm_name))
}

fn normalize_item_name(name: &str) -> String {
    let trimmed = name.trim().trim_end_matches(".git");
    let base = trimmed.rsplit("__").next().unwrap_or(trimmed);
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn compute_counts(entries: &[ThirdPartyEntry]) -> ThirdPartyCounts {
    let mut c = ThirdPartyCounts {
        total: entries.len(),
        ..ThirdPartyCounts::default()
    };
    let mut dup_groups: HashSet<&str> = HashSet::new();

    for e in entries {
        match e.kind {
            ThirdPartyKind::GitRepo => c.git_repo += 1,
            ThirdPartyKind::VendoredSource => c.vendored_source += 1,
            ThirdPartyKind::PrebuiltApp => c.prebuilt_app += 1,
            ThirdPartyKind::ConceptDoc => c.concept_doc += 1,
            ThirdPartyKind::Paper => c.paper += 1,
            ThirdPartyKind::VideoNote => c.video_note += 1,
            ThirdPartyKind::ModelOrDataset => c.model_or_dataset += 1,
            ThirdPartyKind::Other => c.other += 1,
        }
        if e.is_symlink {
            c.symlinked += 1;
        } else if e.lifecycle_status == ThirdPartyLifecycle::Untracked {
            c.untracked_local += 1;
        }
        if let Some(ref g) = e.duplicate_group {
            dup_groups.insert(g.as_str());
        }
    }
    c.duplicate_groups = dup_groups.len();
    c
}

fn merge_promoted_metadata(fresh: &mut ThirdPartyRegistryDoc, existing: &ThirdPartyRegistryDoc) {
    let by_path: HashMap<String, &ThirdPartyEntry> = existing
        .entries
        .iter()
        .map(|e| (normalize_path_key(Path::new(&e.path)), e))
        .collect();

    for entry in &mut fresh.entries {
        let key = normalize_path_key(Path::new(&entry.path));
        if let Some(prev) = by_path.get(&key) {
            if entry.lifecycle_status == ThirdPartyLifecycle::Untracked
                && prev.lifecycle_status != ThirdPartyLifecycle::Untracked
            {
                entry.lifecycle_status = prev.lifecycle_status;
            }
            if entry.summary.is_empty() && !prev.summary.is_empty() {
                entry.summary = prev.summary.clone();
            }
            if prev.category != "third_party" && entry.category == "third_party" {
                entry.category = prev.category.clone();
            }
            if !prev.tags.is_empty() {
                let mut tags: BTreeSet<String> = entry.tags.iter().cloned().collect();
                for t in &prev.tags {
                    tags.insert(t.clone());
                }
                entry.tags = tags.into_iter().collect();
            }
        }
    }
    assign_duplicate_groups(&mut fresh.entries);
    fresh.counts = compute_counts(&fresh.entries);
}

fn build_audit_report(doc: &ThirdPartyRegistryDoc) -> ThirdPartyAuditReport {
    let mut findings: Vec<ThirdPartyAuditFinding> = Vec::new();
    let mut dup_buckets: BTreeMap<&str, Vec<&ThirdPartyEntry>> = BTreeMap::new();

    for entry in &doc.entries {
        if entry.is_symlink && entry.symlink_broken {
            let target = entry
                .symlink_target
                .as_deref()
                .unwrap_or("<unknown>");
            findings.push(ThirdPartyAuditFinding {
                severity: ThirdPartyAuditSeverity::Error,
                code: "broken_symlink".to_string(),
                path: entry.path.clone(),
                message: format!(
                    "broken third_party symlink {} -> {}",
                    entry.path, target
                ),
                recommendation:
                    "re-link via `dcue repo add` or remove the dangling symlink".to_string(),
            });
        }

        if !entry.is_symlink
            && matches!(
                entry.kind,
                ThirdPartyKind::GitRepo | ThirdPartyKind::VendoredSource
            )
            && entry.lifecycle_status == ThirdPartyLifecycle::Untracked
        {
            findings.push(ThirdPartyAuditFinding {
                severity: ThirdPartyAuditSeverity::Warn,
                code: "untracked_local".to_string(),
                path: entry.path.clone(),
                message: format!(
                    "untracked local {} inside third_party: {}",
                    entry.kind, entry.path
                ),
                recommendation: format!(
                    "run `dcue third-party promote {} --apply` or centralize via `dcue repo add`",
                    entry.id
                ),
            });
        }

        if entry.kind == ThirdPartyKind::ModelOrDataset {
            findings.push(ThirdPartyAuditFinding {
                severity: ThirdPartyAuditSeverity::Warn,
                code: "misplaced_model_or_dataset".to_string(),
                path: entry.path.clone(),
                message: format!(
                    "model or dataset weight misplaced inside third_party: {}",
                    entry.path
                ),
                recommendation:
                    "move weights to shared/models or shared/datasets and reference via shared.toml"
                        .to_string(),
            });
        }

        let has_inventory = entry.tags.iter().any(|t| t == "inventory");
        if !entry.symlink_broken
            && matches!(
                entry.kind,
                ThirdPartyKind::VendoredSource | ThirdPartyKind::GitRepo
            )
            && entry.git_origin_url.is_none()
            && !has_inventory
        {
            findings.push(ThirdPartyAuditFinding {
                severity: ThirdPartyAuditSeverity::Warn,
                code: "missing_metadata".to_string(),
                path: entry.path.clone(),
                message: format!(
                    "missing git_origin_url and INVENTORY.md metadata for {} at {}",
                    entry.kind, entry.path
                ),
                recommendation:
                    "document origin URL and status in INVENTORY.md or run `dcue third-party promote`"
                        .to_string(),
            });
        }

        if let Some(ref group) = entry.duplicate_group {
            dup_buckets.entry(group.as_str()).or_default().push(entry);
        }
    }

    for (group, group_entries) in dup_buckets {
        let paths: Vec<&str> = group_entries.iter().map(|e| e.path.as_str()).collect();
        let primary_path = paths.first().copied().unwrap_or("").to_string();
        findings.push(ThirdPartyAuditFinding {
            severity: ThirdPartyAuditSeverity::Warn,
            code: "duplicate_copy".to_string(),
            path: primary_path,
            message: format!(
                "duplicate third_party copies for '{}' across {} locations: {}",
                group,
                paths.len(),
                paths.join(", ")
            ),
            recommendation:
                "consolidate into central repos/ and link each project via `dcue repo add`"
                    .to_string(),
        });
    }

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.path.cmp(&b.path))
    });

    let error_count = findings
        .iter()
        .filter(|f| f.severity == ThirdPartyAuditSeverity::Error)
        .count();
    let warn_count = findings
        .iter()
        .filter(|f| f.severity == ThirdPartyAuditSeverity::Warn)
        .count();

    ThirdPartyAuditReport {
        generated_at: doc.generated_at.clone(),
        total_entries: doc.entries.len(),
        error_count,
        warn_count,
        findings,
    }
}

fn find_target_indices(entries: &[ThirdPartyEntry], target: &str) -> Vec<usize> {
    let target_trim = target.trim();
    // 1. Exact ID match
    let by_id: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.id == target_trim)
        .map(|(i, _)| i)
        .collect();
    if !by_id.is_empty() {
        return by_id;
    }

    // 2. Exact normalized path match (do not follow final symlink)
    let target_norm = normalize_path_key(Path::new(target_trim));
    let by_exact_path: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| normalize_path_key(Path::new(&e.path)) == target_norm)
        .map(|(i, _)| i)
        .collect();
    if !by_exact_path.is_empty() {
        return by_exact_path;
    }

    // 3. Parent-canonicalized path match (handles relative paths or symlinked parents without
    // collapsing distinct entry symlinks that point to the same central repo)
    if let Some(target_parent_canon) = canonical_parent_with_name(Path::new(target_trim)) {
        let by_parent_canon: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                canonical_parent_with_name(Path::new(&e.path))
                    .is_some_and(|p| p == target_parent_canon)
            })
            .map(|(i, _)| i)
            .collect();
        if !by_parent_canon.is_empty() {
            return by_parent_canon;
        }
    }

    // 4. Case-insensitive name match
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.name.eq_ignore_ascii_case(target_trim))
        .map(|(i, _)| i)
        .collect()
}

fn canonical_parent_with_name(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let name = path.file_name()?;
    let canon_parent = parent.canonicalize().ok()?;
    Some(normalize_path_key(&canon_parent.join(name)))
}

fn is_centralized_entry(entry: &ThirdPartyEntry, repos_roots: &[PathBuf]) -> bool {
    if !entry.is_symlink || entry.symlink_broken {
        return false;
    }
    if let Some(ref target) = entry.symlink_target {
        let resolved = resolve_target_for_entry(Path::new(&entry.path), target);
        let resolved_key = canonical_or_normalized_key(&resolved);
        for root in repos_roots {
            let root_key = canonical_or_normalized_key(root);
            if path_starts_with_key(&resolved_key, &root_key) {
                return true;
            }
        }
    }
    false
}

fn build_promotion_plan(
    ctx: &RuntimeContext,
    entry: &ThirdPartyEntry,
    already_centralized: bool,
    opts: &ThirdPartyPromoteOptions,
) -> (Vec<String>, Vec<String>) {
    let mut cmds = Vec::new();
    let mut notes = Vec::new();

    if entry.kind == ThirdPartyKind::GitRepo && !already_centralized {
        let topic = opts
            .topic
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| infer_default_topic(&entry.name).to_string());
        let scope = opts
            .scope
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if entry.domain.is_empty() {
                    "shared".to_string()
                } else {
                    entry.domain.clone()
                }
            });
        let status_arg = entry.lifecycle_status.to_repo_cli_status();
        let project_root = infer_project_root_from_entry_path(Path::new(&entry.path));

        if let Some(ref url) = entry.git_origin_url {
            cmds.push(format!("git -C \"{}\" status --short", entry.path));
            let add_cmd = if let Some(ref proj) = project_root {
                format!(
                    "dcue repo add {} {} --scope {} --status {} --project \"{}\" --alias \"{}\"",
                    topic,
                    url,
                    scope,
                    status_arg,
                    proj.display(),
                    entry.name
                )
            } else {
                format!(
                    "dcue repo add {} {} --scope {} --status {}",
                    topic, url, scope, status_arg
                )
            };
            cmds.push(add_cmd);
            notes.push(
                "Promotion never deletes local files; after verifying the centralized clone, move the old local directory aside before replacing it with the symlink.".to_string(),
            );
        } else {
            notes.push(format!(
                "No git origin URL detected for '{}'; configure an upstream remote before running `dcue repo add {} <url> --scope {}`.",
                entry.name, topic, scope
            ));
        }
    } else if entry.kind == ThirdPartyKind::ModelOrDataset {
        notes.push(format!(
            "Model/dataset weights should live under {} or {} rather than third_party/.",
            ctx.warm_root.join("shared").join("models").display(),
            ctx.hot_root.join("shared").join("models").display()
        ));
    } else if already_centralized {
        notes.push("Already centralized via symlink into repos/.".to_string());
    }

    (cmds, notes)
}

fn infer_project_root_from_entry_path(entry_path: &Path) -> Option<PathBuf> {
    let mut cur = entry_path.parent()?;
    loop {
        if cur
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("third_party"))
        {
            let parent = cur.parent()?;
            if parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
            {
                return parent.parent().map(Path::to_path_buf);
            }
            return Some(parent.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

fn matches_query_tokens(entry: &ThirdPartyEntry, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let haystacks = [
        entry.id.to_ascii_lowercase(),
        entry.name.to_ascii_lowercase(),
        entry.kind.as_str().to_string(),
        entry.domain.to_ascii_lowercase(),
        entry.category.to_ascii_lowercase(),
        entry.path.to_ascii_lowercase(),
        entry
            .git_origin_url
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase(),
        entry.summary.to_ascii_lowercase(),
        entry
            .duplicate_group
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase(),
        entry.tags.join(" ").to_ascii_lowercase(),
        entry.used_by.join(" ").to_ascii_lowercase(),
    ];
    tokens
        .iter()
        .all(|tok| haystacks.iter().any(|h| h.contains(tok)))
}

fn list_child_dirs(base: &Path, restricted: &RestrictedChecker) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.')
            || SKIP_DIR_NAMES
                .iter()
                .any(|skip| name.eq_ignore_ascii_case(skip))
        {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_symlink() && meta.is_dir() && !restricted.is_restricted(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn infer_domain_from_path(path: &Path, domains: &[crate::schema::Domain]) -> String {
    for comp in path.components() {
        let seg = comp.as_os_str().to_string_lossy();
        if let Some(d) = domains.iter().find(|d| d.as_str().eq_ignore_ascii_case(&seg)) {
            return d.as_str().to_string();
        }
    }
    "shared".to_string()
}

fn is_ignored_item_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "inventory.md" | "readme.md" | "index.md" | "thumbs.db"
        )
}

fn read_bounded_string(path: &Path, max_bytes: u64) -> Option<String> {
    let f = File::open(path).ok()?;
    let mut buf = String::new();
    f.take(max_bytes).read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn resolve_target_for_entry(entry_path: &Path, raw_target: &str) -> PathBuf {
    let p = PathBuf::from(raw_target);
    if p.is_absolute() {
        p
    } else {
        entry_path
            .parent()
            .map(|parent| parent.join(&p))
            .unwrap_or(p)
    }
}

fn normalize_path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() && !s.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn canonical_or_normalized_key(path: &Path) -> String {
    path.canonicalize()
        .map(|p| normalize_path_key(&p))
        .unwrap_or_else(|_| normalize_path_key(path))
}

fn path_starts_with_key(path_key: &str, root_key: &str) -> bool {
    path_key == root_key
        || (path_key.starts_with(root_key)
            && path_key.as_bytes().get(root_key.len()) == Some(&b'/'))
}

fn slug_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('-');
            prev_sep = true;
        }
    }
    let clean = out.trim_matches('-').to_string();
    if clean.is_empty() {
        "item".to_string()
    } else {
        clean
    }
}

fn sanitize_text(raw: &str) -> String {
    let replaced = raw.replace('\u{00B7}', "/");
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}
