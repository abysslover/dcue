use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

pub const SCHEMA_VERSION: u32 = 1;
pub const STANDARD_SLOTS: [&str; 5] = ["inputs", "runs", "deliverables", "scratch", "cache"];
pub const DEFAULT_DOMAINS: [&str; 3] = ["work", "personal", "sandbox"];
pub const DEFAULT_RESTRICTED_SENSITIVITIES: [&str; 2] = ["restricted", "confidential"];

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_domains() -> Vec<String> {
    DEFAULT_DOMAINS.iter().map(|s| (*s).to_string()).collect()
}

fn default_restricted_sensitivities() -> Vec<String> {
    DEFAULT_RESTRICTED_SENSITIVITIES
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_frozen_anchors() -> Vec<String> {
    vec!["repos".to_string(), "models".to_string()]
}

fn default_model_scan_depth() -> usize {
    3
}

const RESERVED_DOMAIN_SLUGS: [&str; 6] = [
    "shared", "policy", "receipts", "catalog", "all", "default",
];

/// Validated lowercase domain slug (e.g. `work`, `personal`, `sandbox`, or custom domains in `policy.toml`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Domain(String);

impl Domain {
    pub fn parse(raw: &str) -> Result<Self> {
        let slug = raw.trim().to_ascii_lowercase();
        if slug.is_empty() || slug.len() > 64 {
            bail!("invalid domain '{}': length must be 1..=64 characters", raw);
        }
        if slug == "." || slug == ".." || slug.contains('/') || slug.contains('\\') {
            bail!("invalid domain '{}': contains illegal path characters", raw);
        }
        if RESERVED_DOMAIN_SLUGS.contains(&slug.as_str()) {
            bail!("invalid domain '{}': reserved registry name", raw);
        }
        let bytes = slug.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() {
            bail!(
                "invalid domain '{}': must start with an ASCII letter or digit",
                raw
            );
        }
        if !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            bail!(
                "invalid domain '{}': only lowercase ASCII letters, digits, '-', and '_' are allowed",
                raw
            );
        }
        Ok(Self(slug))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn default_list() -> Vec<Domain> {
        DEFAULT_DOMAINS
            .iter()
            .map(|s| Domain((*s).to_string()))
            .collect()
    }
}

impl AsRef<str> for Domain {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Domain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Domain {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Domain::parse(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProjectStatus {
    #[default]
    Active,
    Paused,
    Done,
    Archived,
}

impl ProjectStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProjectStatus::Active => "active",
            ProjectStatus::Paused => "paused",
            ProjectStatus::Done => "done",
            ProjectStatus::Archived => "archived",
        }
    }
}

impl fmt::Display for ProjectStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    #[default]
    Hot,
    Warm,
    Both,
    Cold,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Hot => "hot",
            Tier::Warm => "warm",
            Tier::Both => "both",
            Tier::Cold => "cold",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    Inputs,
    Runs,
    Deliverables,
    Scratch,
    Cache,
}

impl Slot {
    pub fn as_str(&self) -> &'static str {
        match self {
            Slot::Inputs => "inputs",
            Slot::Runs => "runs",
            Slot::Deliverables => "deliverables",
            Slot::Scratch => "scratch",
            Slot::Cache => "cache",
        }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated lowercase sensitivity classification slug (e.g. `general`, `restricted`, `personal`, `sandbox`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sensitivity(String);

impl Sensitivity {
    pub fn parse(raw: &str) -> Result<Self> {
        let slug = raw.trim().to_ascii_lowercase();
        if slug.is_empty() || slug.len() > 64 {
            bail!(
                "invalid sensitivity '{}': length must be 1..=64 characters",
                raw
            );
        }
        if !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            bail!(
                "invalid sensitivity '{}': only lowercase ASCII letters, digits, '-', and '_' are allowed",
                raw
            );
        }
        Ok(Self(slug))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Sensitivity {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Sensitivity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Sensitivity {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Sensitivity::parse(s)
    }
}

/// Flexible map of named cold-archive remotes in `policy.toml` (`[remotes]`).
pub type RemotesPolicy = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_domains")]
    pub domains: Vec<String>,
    #[serde(default)]
    pub roots: RootsPolicy,
    #[serde(default)]
    pub budgets: BudgetsPolicy,
    #[serde(default)]
    pub remotes: RemotesPolicy,
    #[serde(default)]
    pub io: IoPolicy,
    #[serde(default)]
    pub catalog: CatalogPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeTreeSpec {
    /// Directory path (absolute, `~/...`, or relative to `warm_root`).
    pub path: String,
    /// Domain label assigned to indexed projects under this tree.
    pub domain: String,
    /// Category label assigned to indexed projects under this tree.
    pub category: String,
    /// When true, index `path` itself as a single entry rather than its depth-1 child directories.
    #[serde(default)]
    pub single_entry: bool,
    /// Optional explicit entry name when `single_entry = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentRootSpec {
    /// Domain slug for this component monorepo.
    pub domain: String,
    /// Path to the component monorepo (absolute, `~/...`, or relative to `warm_root`).
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveZoneSpec {
    /// Subdirectory name under `<warm_root>/archive/` (or an explicit path).
    pub zone: String,
    /// Domain label assigned to archive entries in this zone.
    pub domain: String,
    /// When true, index directory names only and NEVER read files inside this zone.
    #[serde(default)]
    pub metadata_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedDatasetDirSpec {
    /// Directory containing metadata-only restricted sub-datasets (absolute, `~/...`, or relative to `warm_root`).
    pub path: String,
    /// Domain label assigned to discovered sub-dataset directories.
    pub domain: String,
    /// Category label (typically `restricted`).
    #[serde(default = "default_restricted_category")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

fn default_restricted_category() -> String {
    "restricted".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRootSpec {
    /// Model group prefix (e.g. `comfyui`, `image`).
    pub group: String,
    /// Storage tier: `hot` or `warm`.
    pub tier: String,
    /// Directory path (absolute, `~/...`, or relative to tier root).
    pub path: String,
    /// Domain label (default `shared`).
    #[serde(default = "default_shared_domain")]
    pub domain: String,
    /// Maximum scan depth (default 3).
    #[serde(default = "default_model_scan_depth")]
    pub max_depth: usize,
}

fn default_shared_domain() -> String {
    "shared".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPolicy {
    /// Additional shallow depth-1 code roots to index into CATALOG.md / catalog.json.
    #[serde(default)]
    pub code_roots: Vec<String>,
    /// Structured domain/category code trees (depth-1 scans or single-entry docs anchors).
    #[serde(default)]
    pub code_trees: Vec<CodeTreeSpec>,
    /// Component monorepo roots indexed by `COMPONENTS.toml` and used by `dcue comp new`.
    #[serde(default)]
    pub component_roots: Vec<ComponentRootSpec>,
    /// Local archive zones under `<warm_root>/archive/`.
    #[serde(default)]
    pub archive_zones: Vec<ArchiveZoneSpec>,
    /// Sensitivity labels treated as restricted / metadata-only / high-governance archive routing.
    #[serde(default = "default_restricted_sensitivities")]
    pub restricted_sensitivities: Vec<String>,
    /// Directories whose depth-1 child directories are indexed as restricted metadata-only sub-datasets.
    #[serde(default)]
    pub restricted_dataset_dirs: Vec<RestrictedDatasetDirSpec>,
    /// Additional model weight scan roots (merged by group + relative path across hot/warm tiers).
    #[serde(default)]
    pub model_roots: Vec<ModelRootSpec>,
    /// Extra directories to scan for live symlinks pointing into the central `repos` root.
    #[serde(default)]
    pub repo_link_scan_roots: Vec<String>,
    /// Top-level anchor names classified as `FROZEN` by `dcue audit`.
    #[serde(default = "default_frozen_anchors")]
    pub frozen_anchors: Vec<String>,
}

impl Default for CatalogPolicy {
    fn default() -> Self {
        Self {
            code_roots: Vec::new(),
            code_trees: Vec::new(),
            component_roots: Vec::new(),
            archive_zones: Vec::new(),
            restricted_sensitivities: default_restricted_sensitivities(),
            restricted_dataset_dirs: Vec::new(),
            model_roots: Vec::new(),
            repo_link_scan_roots: Vec::new(),
            frozen_anchors: default_frozen_anchors(),
        }
    }
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            domains: default_domains(),
            roots: RootsPolicy::default(),
            budgets: BudgetsPolicy::default(),
            remotes: RemotesPolicy::default(),
            io: IoPolicy::default(),
            catalog: CatalogPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootsPolicy {
    #[serde(default)]
    pub hot: String,
    #[serde(default)]
    pub warm: String,
    #[serde(default)]
    pub registry: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetsPolicy {
    #[serde(default = "default_hot_target_pct", alias = "ssd2_target_pct")]
    pub hot_target_pct: u8,
    #[serde(default = "default_cargo_max_age_days")]
    pub cargo_target_max_age_days: u64,
    #[serde(default = "default_cargo_max_total_gb")]
    pub cargo_target_max_total_gb: u64,
    #[serde(default = "default_docker_max_gb")]
    pub docker_max_gb: u64,
    #[serde(default = "default_scratch_ttl_days")]
    pub scratch_ttl_days: u64,
    #[serde(default = "default_cache_auto_gc")]
    pub cache_auto_gc: bool,
    #[serde(default = "default_scratch_auto_gc")]
    pub scratch_auto_gc: bool,
}

fn default_hot_target_pct() -> u8 {
    75
}
fn default_cargo_max_age_days() -> u64 {
    7
}
fn default_cargo_max_total_gb() -> u64 {
    250
}
fn default_docker_max_gb() -> u64 {
    150
}
fn default_scratch_ttl_days() -> u64 {
    14
}
fn default_cache_auto_gc() -> bool {
    true
}
fn default_scratch_auto_gc() -> bool {
    false
}

impl Default for BudgetsPolicy {
    fn default() -> Self {
        Self {
            hot_target_pct: default_hot_target_pct(),
            cargo_target_max_age_days: default_cargo_max_age_days(),
            cargo_target_max_total_gb: default_cargo_max_total_gb(),
            docker_max_gb: default_docker_max_gb(),
            scratch_ttl_days: default_scratch_ttl_days(),
            cache_auto_gc: default_cache_auto_gc(),
            scratch_auto_gc: default_scratch_auto_gc(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoPolicy {
    #[serde(default = "default_nice")]
    pub nice: i32,
    #[serde(default = "default_ionice_class")]
    pub ionice_class: u8,
    #[serde(default = "default_rsync_bwlimit_kbps")]
    pub rsync_bwlimit_kbps: u64,
    #[serde(default = "default_rclone_transfers")]
    pub rclone_transfers: u32,
    #[serde(default = "default_rclone_checkers")]
    pub rclone_checkers: u32,
    #[serde(default = "default_jobs")]
    pub default_jobs: usize,
}

fn default_nice() -> i32 {
    19
}
fn default_ionice_class() -> u8 {
    3
}
fn default_rsync_bwlimit_kbps() -> u64 {
    80000
}
fn default_rclone_transfers() -> u32 {
    2
}
fn default_rclone_checkers() -> u32 {
    2
}
fn default_jobs() -> usize {
    2
}

impl Default for IoPolicy {
    fn default() -> Self {
        Self {
            nice: default_nice(),
            ionice_class: default_ionice_class(),
            rsync_bwlimit_kbps: default_rsync_bwlimit_kbps(),
            rclone_transfers: default_rclone_transfers(),
            rclone_checkers: default_rclone_checkers(),
            default_jobs: default_jobs(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainRegistry {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub domain: Domain,
    #[serde(default)]
    pub projects: Vec<ProjectEntry>,
}

impl DomainRegistry {
    pub fn new(domain: Domain) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            domain,
            projects: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub id: String,
    pub domain: Domain,
    #[serde(default)]
    pub status: ProjectStatus,
    #[serde(default)]
    pub tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat_symlink: Option<String>,
    #[serde(default)]
    pub dataset_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permanent_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_delete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_upload: Option<bool>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub domain: Domain,
    #[serde(default)]
    pub status: ProjectStatus,
    #[serde(default)]
    pub tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat_symlink: Option<String>,
    #[serde(default)]
    pub dataset_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permanent_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_delete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_upload: Option<bool>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl From<&ProjectEntry> for ProjectManifest {
    fn from(entry: &ProjectEntry) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            id: entry.id.clone(),
            domain: entry.domain.clone(),
            status: entry.status,
            tier: entry.tier,
            hot_path: entry.hot_path.clone(),
            warm_path: entry.warm_path.clone(),
            code_repo: entry.code_repo.clone(),
            compat_symlink: entry.compat_symlink.clone(),
            dataset_refs: entry.dataset_refs.clone(),
            archive_target: entry.archive_target.clone(),
            sensitivity: entry.sensitivity.clone(),
            layout: entry.layout.clone(),
            archive_slot: entry.archive_slot.clone(),
            permissions: entry.permissions.clone(),
            permanent_retention: entry.permanent_retention,
            auto_delete: entry.auto_delete,
            retention_cap: entry.retention_cap.clone(),
            external_upload: entry.external_upload,
            created_at: entry.created_at.clone(),
            updated_at: entry.updated_at.clone(),
            notes: entry.notes.clone(),
        }
    }
}

impl ProjectManifest {
    pub fn to_entry(&self) -> ProjectEntry {
        ProjectEntry {
            id: self.id.clone(),
            domain: self.domain.clone(),
            status: self.status,
            tier: self.tier,
            hot_path: self.hot_path.clone(),
            warm_path: self.warm_path.clone(),
            code_repo: self.code_repo.clone(),
            compat_symlink: self.compat_symlink.clone(),
            dataset_refs: self.dataset_refs.clone(),
            archive_target: self.archive_target.clone(),
            sensitivity: self.sensitivity.clone(),
            layout: self.layout.clone(),
            archive_slot: self.archive_slot.clone(),
            permissions: self.permissions.clone(),
            permanent_retention: self.permanent_retention,
            auto_delete: self.auto_delete,
            retention_cap: self.retention_cap.clone(),
            external_upload: self.external_upload,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            notes: self.notes.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedRegistry {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub datasets: Vec<SharedDataset>,
    #[serde(default)]
    pub assets: Vec<SharedAsset>,
}

impl Default for SharedRegistry {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            datasets: Vec::new(),
            assets: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedDataset {
    pub id: String,
    pub zone: String,
    pub warm_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedAsset {
    pub id: String,
    pub kind: String,
    pub warm_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChecksum {
    pub relative_path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveReceipt {
    pub schema_version: u32,
    pub receipt_id: String,
    pub timestamp_utc: String,
    pub domain: Domain,
    pub project_id: String,
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    pub source_path: String,
    pub remote_target: String,
    pub transfer_method: String,
    pub verification_method: String,
    pub verified: bool,
    pub file_count: u64,
    pub total_bytes: u64,
    pub aggregate_sha256: String,
    pub files: Vec<FileChecksum>,
    pub local_purged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

pub fn validate_project_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 128 {
        bail!("project_id '{}' must be 1..=128 characters", id);
    }
    if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        bail!("project_id '{}' contains illegal path characters", id);
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        bail!(
            "project_id '{}' may only contain ASCII alphanumeric, '-', '_', or '.'",
            id
        );
    }
    if id.starts_with('.') {
        bail!("project_id '{}' must not start with '.'", id);
    }
    Ok(())
}

pub fn parse_project_ref(spec: &str) -> Result<(Domain, String)> {
    let mut parts = spec.split('/');
    let domain_str = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing domain in '{}'", spec))?;
    let project_id = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("expected <domain>/<project_id>, got '{}'", spec))?;
    if parts.next().is_some() {
        bail!("expected <domain>/<project_id>, got '{}'", spec);
    }
    let domain = Domain::parse(domain_str)?;
    validate_project_id(project_id)?;
    Ok((domain, project_id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_project_ref_and_validation() {
        assert_eq!(
            parse_project_ref("work/imago-v2").unwrap(),
            (Domain::parse("work").unwrap(), "imago-v2".to_string())
        );
        assert_eq!(
            parse_project_ref("PERSONAL/demo_avatar").unwrap(),
            (Domain::parse("personal").unwrap(), "demo_avatar".to_string())
        );
        assert_eq!(
            parse_project_ref("research/exp-01").unwrap(),
            (Domain::parse("research").unwrap(), "exp-01".to_string())
        );
        assert!(parse_project_ref("shared/foo").is_err());
        assert!(parse_project_ref("policy/foo").is_err());
        assert!(parse_project_ref("work/foo/bar").is_err());
        assert!(parse_project_ref("work/..").is_err());
        assert!(parse_project_ref("work").is_err());
        assert!(Domain::parse("../escape").is_err());
        assert!(Domain::parse("").is_err());
    }

    #[test]
    fn test_policy_defaults_and_toml_parse() {
        let p: PolicyConfig = toml::from_str("").unwrap();
        assert_eq!(p.schema_version, 1);
        assert_eq!(p.domains, vec!["work", "personal", "sandbox"]);
        assert!(p.roots.hot.is_empty());
        assert!(p.roots.warm.is_empty());
        assert!(p.roots.registry.is_empty());
        assert_eq!(p.budgets.hot_target_pct, 75);
        assert_eq!(p.budgets.cargo_target_max_age_days, 7);
        assert_eq!(p.budgets.cargo_target_max_total_gb, 250);
        assert_eq!(p.budgets.scratch_ttl_days, 14);
        assert!(p.budgets.cache_auto_gc);
        assert!(!p.budgets.scratch_auto_gc);
        assert!(p.remotes.is_empty());
        assert_eq!(p.io.nice, 19);
        assert_eq!(p.io.ionice_class, 3);
        assert_eq!(p.io.rsync_bwlimit_kbps, 80000);
        assert_eq!(p.io.default_jobs, 2);
        assert_eq!(
            p.catalog.restricted_sensitivities,
            vec!["restricted", "confidential"]
        );
    }
}
