use crate::commands::catalog::{
    build_catalog_document, catalog_json_path, load_or_build_catalog, CatalogCounts,
    CatalogDocument, CatalogEntry, CatalogKind,
};
use crate::commands::doctor::{run_doctor, DoctorReport, Severity};
use crate::commands::status::{run_status, StatusTierFilter};
use crate::fs_utils::format_bytes;
use crate::registry::{load_domain_registry, RuntimeContext};
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const TREE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default)]
pub struct TreeOptions {
    pub domain: Option<String>,
    pub kind: Option<CatalogKind>,
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyChildEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_human: Option<String>,
    pub restricted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyDirListing {
    pub path: String,
    pub total: usize,
    pub entries: Vec<LazyChildEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeTierStatus {
    pub id: String,
    pub label: String,
    pub path: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub avail_bytes: u64,
    pub used_pct: f64,
    pub budget_pct: Option<u8>,
    pub over_budget: bool,
    pub used_human: String,
    pub total_human: String,
    pub avail_human: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDoctorFinding {
    pub severity: String,
    pub category: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDoctorSummary {
    pub checked_roots: usize,
    pub checked_projects: usize,
    pub errors: usize,
    pub warnings: usize,
    pub ok: bool,
    pub findings: Vec<TreeDoctorFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeItemNode {
    pub id: String,
    pub kind: CatalogKind,
    pub domain: String,
    pub category: String,
    pub name: String,
    pub primary_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    pub is_git: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<String>,
    pub restricted: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_workspaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_components: Vec<String>,
    pub health: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeCategoryNode {
    pub name: String,
    pub total_items: usize,
    pub items: Vec<TreeItemNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDomainNode {
    pub name: String,
    pub total_items: usize,
    pub code_count: usize,
    pub workspace_count: usize,
    pub active_count: usize,
    pub warning_count: usize,
    pub categories: Vec<TreeCategoryNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeRelationEdge {
    pub source_id: String,
    pub target_id: String,
    pub relation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeSnapshot {
    pub schema_version: u32,
    pub version: String,
    pub generated_at: String,
    pub catalog_source: String,
    pub warm_root: String,
    pub hot_root: String,
    pub registry_dir: String,
    pub tiers: Vec<TreeTierStatus>,
    pub doctor: TreeDoctorSummary,
    pub counts: CatalogCounts,
    pub filtered_total: usize,
    pub domains: Vec<TreeDomainNode>,
    pub relations: Vec<TreeRelationEdge>,
}

struct RegistryMeta {
    status: String,
    tier: String,
    sensitivity: Option<String>,
}

/// Lightweight cached-only `TreeSnapshot` loader for immediate first-frame paint (`--embed`).
/// Reads `catalog.json` directly if present; never runs `build_catalog_document`, `run_status`
/// (`df`), `run_doctor`, or `repos/INDEX.tsv` scans.
pub fn run_tree_cached_only(ctx: &RuntimeContext) -> Result<TreeSnapshot> {
    let json_path = catalog_json_path(ctx);
    let empty_doctor = TreeDoctorSummary {
        checked_roots: 0,
        checked_projects: 0,
        errors: 0,
        warnings: 0,
        ok: true,
        findings: Vec::new(),
    };
    if json_path.exists() {
        if let Ok(raw) = fs::read_to_string(&json_path) {
            if let Ok(catalog_doc) = serde_json::from_str::<CatalogDocument>(&raw) {
                return assemble_tree_snapshot(
                    ctx,
                    &TreeOptions::default(),
                    catalog_doc,
                    "catalog.json (loading)".to_string(),
                    Vec::new(),
                    empty_doctor,
                    Vec::new(),
                );
            }
        }
    }
    Ok(TreeSnapshot {
        schema_version: TREE_SCHEMA_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
        generated_at: Utc::now().to_rfc3339(),
        catalog_source: "loading".to_string(),
        warm_root: ctx.warm_root.display().to_string(),
        hot_root: ctx.hot_root.display().to_string(),
        registry_dir: ctx.registry_dir.display().to_string(),
        tiers: Vec::new(),
        doctor: empty_doctor,
        counts: CatalogCounts::default(),
        filtered_total: 0,
        domains: Vec::new(),
        relations: Vec::new(),
    })
}

pub fn run_tree(ctx: &RuntimeContext, opts: &TreeOptions) -> Result<TreeSnapshot> {
    let (catalog_doc, loaded_from_cache): (CatalogDocument, bool) = if opts.refresh {
        (build_catalog_document(ctx)?, false)
    } else {
        load_or_build_catalog(ctx)?
    };

    let status_report = run_status(ctx, StatusTierFilter::All)?;
    let doctor_report = run_doctor(ctx)?;

    // Build tier storage summary
    let tiers: Vec<TreeTierStatus> = status_report
        .tiers
        .into_iter()
        .enumerate()
        .map(|(idx, t)| {
            let id = if t.label.starts_with("hot") {
                "hot".to_string()
            } else if t.label.starts_with("warm") {
                "warm".to_string()
            } else {
                format!("tier-{}", idx)
            };
            match t.usage {
                Some(u) => {
                    let used_pct = u.use_pct;
                    let over_budget = t.budget_pct.is_some_and(|b| used_pct > b as f64);
                    TreeTierStatus {
                        id,
                        label: t.label,
                        path: t.path,
                        used_bytes: u.used_bytes,
                        total_bytes: u.total_bytes,
                        avail_bytes: u.avail_bytes,
                        used_pct: (used_pct * 10.0).round() / 10.0,
                        budget_pct: t.budget_pct,
                        over_budget,
                        used_human: format_bytes(u.used_bytes),
                        total_human: format_bytes(u.total_bytes),
                        avail_human: format_bytes(u.avail_bytes),
                        error: t.error,
                    }
                }
                None => TreeTierStatus {
                    id,
                    label: t.label,
                    path: t.path,
                    used_bytes: 0,
                    total_bytes: 0,
                    avail_bytes: 0,
                    used_pct: 0.0,
                    budget_pct: t.budget_pct,
                    over_budget: false,
                    used_human: "0 B".to_string(),
                    total_human: "0 B".to_string(),
                    avail_human: "0 B".to_string(),
                    error: t.error,
                },
            }
        })
        .collect();

    let doctor = build_doctor_summary(&doctor_report);

    // Read repos/INDEX.tsv metadata (never reads inner restricted dirs) to wire repo <-> project edges
    let repo_ref_links = load_repo_ref_links(&ctx.warm_root);
    let catalog_source = if loaded_from_cache {
        "catalog.json".to_string()
    } else {
        "live-scan".to_string()
    };

    assemble_tree_snapshot(
        ctx,
        opts,
        catalog_doc,
        catalog_source,
        tiers,
        doctor,
        repo_ref_links,
    )
}

fn assemble_tree_snapshot(
    ctx: &RuntimeContext,
    opts: &TreeOptions,
    catalog_doc: CatalogDocument,
    catalog_source: String,
    tiers: Vec<TreeTierStatus>,
    doctor: TreeDoctorSummary,
    repo_ref_links: Vec<(String, Vec<String>)>,
) -> Result<TreeSnapshot> {

    // Load domain project metadata (<domain>.toml) for status/tier/sensitivity enrichment
    let mut project_meta_by_id: HashMap<String, RegistryMeta> = HashMap::new();
    let mut project_meta_by_path: HashMap<String, RegistryMeta> = HashMap::new();
    for domain in ctx.domains() {
        if let Ok(reg) = load_domain_registry(&ctx.registry_dir, &domain) {
            for proj in reg.projects {
                let meta = RegistryMeta {
                    status: proj.status.as_str().to_string(),
                    tier: proj.tier.as_str().to_string(),
                    sensitivity: proj.sensitivity.as_ref().map(|s| s.as_str().to_string()),
                };
                if let Some(ref cr) = proj.code_repo {
                    project_meta_by_path.insert(
                        norm_path(cr),
                        RegistryMeta {
                            status: meta.status.clone(),
                            tier: meta.tier.clone(),
                            sensitivity: meta.sensitivity.clone(),
                        },
                    );
                }
                if let Some(ref hp) = proj.hot_path {
                    project_meta_by_path.insert(
                        norm_path(hp),
                        RegistryMeta {
                            status: meta.status.clone(),
                            tier: meta.tier.clone(),
                            sensitivity: meta.sensitivity.clone(),
                        },
                    );
                }
                if let Some(ref wp) = proj.warm_path {
                    project_meta_by_path.insert(
                        norm_path(wp),
                        RegistryMeta {
                            status: meta.status.clone(),
                            tier: meta.tier.clone(),
                            sensitivity: meta.sensitivity.clone(),
                        },
                    );
                }
                project_meta_by_id.insert(format!("workspace/{}/{}", domain.as_str(), proj.id), meta);
            }
        }
    }

    // Index workspace paths -> workspace catalog IDs for code-to-workspace edges
    let mut workspace_by_path: HashMap<String, String> = HashMap::new();
    let mut components_by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &catalog_doc.entries {
        if e.kind == CatalogKind::Workspace {
            for p in [
                Some(e.primary_path.as_str()),
                e.hot_path.as_deref(),
                e.warm_path.as_deref(),
                e.code_path.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if !p.is_empty() {
                    workspace_by_path.insert(norm_path(p), e.id.clone());
                }
            }
        } else if e.kind == CatalogKind::Component {
            components_by_domain
                .entry(e.domain.to_ascii_lowercase())
                .or_default()
                .push(e.id.clone());
        }
    }

    let restricted_set: HashSet<String> = ctx
        .policy
        .catalog
        .restricted_sensitivities
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    // First build full enriched item list so cross-links resolve cleanly
    let mut all_items: Vec<TreeItemNode> = Vec::with_capacity(catalog_doc.entries.len());
    let mut relations: Vec<TreeRelationEdge> = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();

    for entry in &catalog_doc.entries {
        let mut item = build_tree_item(
            entry,
            &project_meta_by_id,
            &project_meta_by_path,
            &restricted_set,
            &doctor.findings,
        );

        // Code -> Workspace edges
        if entry.kind == CatalogKind::Code {
            let mut ws_set: BTreeSet<String> = BTreeSet::new();
            for p in [
                Some(entry.primary_path.as_str()),
                entry.hot_path.as_deref(),
                entry.warm_path.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(ws_id) = workspace_by_path.get(&norm_path(p)) {
                    ws_set.insert(ws_id.clone());
                }
            }
            for ws_id in ws_set {
                item.linked_workspaces.push(ws_id.clone());
                push_edge(
                    &mut relations,
                    &mut seen_edges,
                    &item.id,
                    &ws_id,
                    "code-to-workspace",
                );
            }
        }

        // Code / Workspace -> Reference Repos edges
        if matches!(entry.kind, CatalogKind::Code | CatalogKind::Workspace) {
            let candidate_paths: Vec<String> = [
                Some(entry.primary_path.as_str()),
                entry.code_path.as_deref(),
                entry.hot_path.as_deref(),
                entry.warm_path.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .map(norm_path)
            .collect();

            let mut linked_repo_ids: BTreeSet<String> = BTreeSet::new();
            for (repo_id, ref_paths) in &repo_ref_links {
                if ref_paths.iter().any(|rp| {
                    candidate_paths
                        .iter()
                        .any(|cp| rp == cp || rp.starts_with(&format!("{}/", cp)))
                }) {
                    linked_repo_ids.insert(repo_id.clone());
                }
            }
            for rid in linked_repo_ids {
                item.linked_repos.push(rid.clone());
                push_edge(&mut relations, &mut seen_edges, &item.id, &rid, "uses-repo");
            }

            // Domain components summary links
            if let Some(comps) = components_by_domain.get(&entry.domain.to_ascii_lowercase()) {
                for cid in comps.iter().take(6) {
                    item.linked_components.push(cid.clone());
                }
            }
        }

        all_items.push(item);
    }

    // Apply optional domain & kind filter
    let domain_filter = opts.domain.as_deref().map(|d| d.to_ascii_lowercase());
    let filtered_items: Vec<TreeItemNode> = all_items
        .into_iter()
        .filter(|it| opts.kind.is_none_or(|k| it.kind == k))
        .filter(|it| {
            domain_filter
                .as_deref()
                .is_none_or(|d| it.domain.eq_ignore_ascii_case(d))
        })
        .collect();

    let kept_ids: HashSet<&str> = filtered_items.iter().map(|i| i.id.as_str()).collect();
    relations.retain(|e| {
        kept_ids.contains(e.source_id.as_str()) || kept_ids.contains(e.target_id.as_str())
    });

    // Group hierarchically: Domain -> Category -> Items
    let mut by_domain: BTreeMap<String, BTreeMap<String, Vec<TreeItemNode>>> = BTreeMap::new();
    for item in filtered_items {
        by_domain
            .entry(item.domain.clone())
            .or_default()
            .entry(item.category.clone())
            .or_default()
            .push(item);
    }

    let mut domains: Vec<TreeDomainNode> = Vec::new();
    let mut filtered_total = 0usize;

    for (domain_name, cat_map) in by_domain {
        let mut categories: Vec<TreeCategoryNode> = Vec::new();
        let mut dom_total = 0usize;
        let mut code_count = 0usize;
        let mut workspace_count = 0usize;
        let mut active_count = 0usize;
        let mut warning_count = 0usize;

        for (cat_name, mut items) in cat_map {
            items.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
            let full_cat_count = items.len();
            for it in &items {
                dom_total += 1;
                if it.kind == CatalogKind::Code {
                    code_count += 1;
                }
                if it.kind == CatalogKind::Workspace {
                    workspace_count += 1;
                }
                if it.status.as_deref() == Some("active") {
                    active_count += 1;
                }
                if it.health != "ok" {
                    warning_count += 1;
                }
            }
            categories.push(TreeCategoryNode {
                name: cat_name,
                total_items: full_cat_count,
                items,
            });
        }

        filtered_total += dom_total;
        domains.push(TreeDomainNode {
            name: domain_name,
            total_items: dom_total,
            code_count,
            workspace_count,
            active_count,
            warning_count,
            categories,
        });
    }

    Ok(TreeSnapshot {
        schema_version: TREE_SCHEMA_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
        generated_at: Utc::now().to_rfc3339(),
        catalog_source,
        warm_root: ctx.warm_root.display().to_string(),
        hot_root: ctx.hot_root.display().to_string(),
        registry_dir: ctx.registry_dir.display().to_string(),
        tiers,
        doctor,
        counts: catalog_doc.counts,
        filtered_total,
        domains,
        relations,
    })
}

fn build_doctor_summary(report: &DoctorReport) -> TreeDoctorSummary {
    let findings: Vec<TreeDoctorFinding> = report
        .findings
        .iter()
        .map(|f| TreeDoctorFinding {
            severity: match f.severity {
                Severity::Error => "error".to_string(),
                Severity::Warn => "warn".to_string(),
            },
            category: f.category.clone(),
            message: f.message.clone(),
        })
        .collect();
    let errors = report.error_count();
    let warnings = report.warn_count();
    TreeDoctorSummary {
        checked_roots: report.checked_roots,
        checked_projects: report.checked_projects,
        errors,
        warnings,
        ok: errors == 0 && warnings == 0,
        findings,
    }
}

fn build_tree_item(
    entry: &CatalogEntry,
    meta_by_id: &HashMap<String, RegistryMeta>,
    meta_by_path: &HashMap<String, RegistryMeta>,
    restricted_set: &HashSet<String>,
    findings: &[TreeDoctorFinding],
) -> TreeItemNode {
    let reg_meta = meta_by_id
        .get(&entry.id)
        .or_else(|| meta_by_path.get(&norm_path(&entry.primary_path)))
        .or_else(|| {
            entry
                .code_path
                .as_deref()
                .and_then(|p| meta_by_path.get(&norm_path(p)))
        });

    let status = reg_meta.map(|m| m.status.clone());
    let tier = reg_meta.map(|m| m.tier.clone());
    let sensitivity = reg_meta.and_then(|m| m.sensitivity.clone());

    let restricted = entry
        .tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("restricted") || restricted_set.contains(&t.to_ascii_lowercase()))
        || restricted_set.contains(&entry.category.to_ascii_lowercase())
        || sensitivity
            .as_deref()
            .is_some_and(|s| restricted_set.contains(&s.to_ascii_lowercase()));

    let mut health = "ok".to_string();
    let mut health_notes = Vec::new();
    let ref_key = format!("{}/{}", entry.domain, entry.name);
    for f in findings {
        let matched = f.message.contains(&ref_key)
            || (!entry.primary_path.is_empty() && f.message.contains(&entry.primary_path));
        if matched {
            if f.severity == "error" {
                health = "error".to_string();
            } else if health != "error" {
                health = "warn".to_string();
            }
            health_notes.push(format!("[{}] {}", f.category, f.message));
        }
    }

    TreeItemNode {
        id: entry.id.clone(),
        kind: entry.kind,
        domain: entry.domain.clone(),
        category: entry.category.clone(),
        name: entry.name.clone(),
        primary_path: entry.primary_path.clone(),
        code_path: entry.code_path.clone(),
        hot_path: entry.hot_path.clone(),
        warm_path: entry.warm_path.clone(),
        is_git: entry.is_git,
        status,
        tier,
        sensitivity,
        restricted,
        summary: entry.summary.clone(),
        tags: entry.tags.clone(),
        linked_workspaces: Vec::new(),
        linked_repos: Vec::new(),
        linked_components: Vec::new(),
        health,
        health_notes,
    }
}

fn load_repo_ref_links(warm_root: &Path) -> Vec<(String, Vec<String>)> {
    let index_path = warm_root.join("repos/INDEX.tsv");
    let Ok(raw) = fs::read_to_string(&index_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 || line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 11 {
            continue;
        }
        let topic = cols[1].trim();
        let name = cols[3].trim();
        let refs_raw = cols[10].trim();
        if refs_raw.is_empty() || refs_raw == "-" {
            continue;
        }
        let refs: Vec<String> = refs_raw
            .split(',')
            .map(|r| norm_path(r.trim()))
            .filter(|r| !r.is_empty())
            .collect();
        if !refs.is_empty() {
            out.push((format!("repo/{}/{}", topic, name), refs));
        }
    }
    out
}

fn push_edge(
    relations: &mut Vec<TreeRelationEdge>,
    seen: &mut HashSet<(String, String, String)>,
    source: &str,
    target: &str,
    relation: &str,
) {
    let key = (source.to_string(), target.to_string(), relation.to_string());
    if seen.insert(key) {
        relations.push(TreeRelationEdge {
            source_id: source.to_string(),
            target_id: target.to_string(),
            relation: relation.to_string(),
        });
    }
}

fn norm_path(p: &str) -> String {
    crate::fs_utils::normalize_path_key(p)
}

fn collect_restricted_roots(ctx: &RuntimeContext) -> Vec<PathBuf> {
    let mut roots = vec![
        ctx.warm_root.join("shared/datasets/restricted"),
        ctx.hot_root.join("shared/datasets/restricted"),
    ];
    for spec in &ctx.policy.catalog.restricted_dataset_dirs {
        roots.push(ctx.resolve_warm_path(&spec.path));
    }
    let restricted_sens: HashSet<String> = ctx
        .policy
        .catalog
        .restricted_sensitivities
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    for sens in &restricted_sens {
        roots.push(ctx.warm_root.join("archive").join(sens));
    }
    for zone in &ctx.policy.catalog.archive_zones {
        let zp = Path::new(&zone.zone);
        let zname = zp
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&zone.zone)
            .to_ascii_lowercase();
        if zone.metadata_only || restricted_sens.contains(&zname) {
            if zp.is_absolute() {
                roots.push(zp.to_path_buf());
            } else {
                roots.push(ctx.warm_root.join("archive").join(&zone.zone));
            }
        }
    }
    roots
}

/// Returns true if `target` is inside any restricted / metadata-only directory.
pub fn is_path_restricted(ctx: &RuntimeContext, target: &Path) -> bool {
    let restricted_roots = collect_restricted_roots(ctx);
    let canon_target = fs::canonicalize(target).ok();
    for rr in restricted_roots {
        if target == rr || target.starts_with(&rr) {
            return true;
        }
        if let Some(ref ct) = canon_target {
            if ct == &rr || ct.starts_with(&rr) {
                return true;
            }
            if let Ok(crr) = fs::canonicalize(&rr) {
                if ct == &crr || ct.starts_with(&crr) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_path_within_allowed_roots(ctx: &RuntimeContext, canonical_target: &Path) -> bool {
    let mut allowed: Vec<PathBuf> = vec![ctx.warm_root.clone(), ctx.hot_root.clone()];
    for cr in &ctx.policy.catalog.code_roots {
        if !cr.trim().is_empty() {
            allowed.push(crate::registry::expand_tilde(cr.trim()));
        }
    }
    for ct in &ctx.policy.catalog.code_trees {
        if !ct.path.trim().is_empty() {
            allowed.push(ctx.resolve_warm_path(&ct.path));
        }
    }
    for root in allowed {
        if canonical_target == root || canonical_target.starts_with(&root) {
            return true;
        }
        if let Ok(cr) = fs::canonicalize(&root) {
            if canonical_target == cr || canonical_target.starts_with(&cr) {
                return true;
            }
        }
    }
    false
}

/// Shallow depth-1 lazy directory listing for on-demand tree expansion (no recursion, no depth cap).
/// Strictly refuses paths outside managed roots and paths inside restricted/metadata-only zones.
pub fn list_dir_lazy(ctx: &RuntimeContext, target: &Path) -> Result<LazyDirListing> {
    if is_path_restricted(ctx, target) {
        anyhow::bail!("restricted_path: directory is metadata-only and cannot be expanded");
    }
    let canonical = fs::canonicalize(target)
        .map_err(|e| anyhow::anyhow!("cannot resolve path {}: {}", target.display(), e))?;
    if !is_path_within_allowed_roots(ctx, &canonical) {
        anyhow::bail!(
            "forbidden_path: {} is outside managed workspace roots",
            target.display()
        );
    }
    if is_path_restricted(ctx, &canonical) {
        anyhow::bail!("restricted_path: directory is metadata-only and cannot be expanded");
    }
    if !canonical.is_dir() {
        anyhow::bail!("not a directory: {}", target.display());
    }

    let mut entries: Vec<LazyChildEntry> = Vec::new();
    let rd = fs::read_dir(&canonical)
        .map_err(|e| anyhow::anyhow!("failed to read {}: {}", canonical.display(), e))?;

    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name == ".git" || name == ".lico" {
            continue;
        }
        let child_path = target.join(&name);
        let Ok(sym_meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let meta = if is_symlink {
            fs::metadata(&child_path).unwrap_or(sym_meta)
        } else {
            sym_meta
        };
        let is_dir = meta.is_dir();
        let restricted = is_path_restricted(ctx, &child_path);
        let (size_bytes, size_human) = if !is_dir && !restricted {
            let sz = meta.len();
            (Some(sz), Some(format_bytes(sz)))
        } else {
            (None, None)
        };

        entries.push(LazyChildEntry {
            name,
            path: child_path.display().to_string(),
            is_dir,
            is_symlink,
            size_bytes,
            size_human,
            restricted,
        });
    }

    // Sort directories first, then case-insensitive name
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    let total = entries.len();
    Ok(LazyDirListing {
        path: target.display().to_string(),
        total,
        entries,
    })
}

pub fn print_tree_snapshot(snap: &TreeSnapshot, json: bool, compact: bool) -> Result<()> {
    use std::io::{self, Write};

    let mut out = io::BufWriter::new(io::stdout().lock());
    let res: io::Result<()> = (|| {
        if json {
            let text = if compact {
                serde_json::to_string(snap).map_err(io::Error::other)?
            } else {
                serde_json::to_string_pretty(snap).map_err(io::Error::other)?
            };
            writeln!(out, "{}", text)?;
            return out.flush();
        }

        writeln!(
            out,
            "=== dcue tree (registry: {}, source={}, total={}) ===",
            snap.registry_dir, snap.catalog_source, snap.filtered_total
        )?;

        for t in &snap.tiers {
            let budget = t
                .budget_pct
                .map(|b| {
                    if t.over_budget {
                        format!(" [OVER > {}%]", b)
                    } else {
                        format!(" [OK <= {}%]", b)
                    }
                })
                .unwrap_or_default();
            if let Some(ref err) = t.error {
                writeln!(out, "  tier {}: ERROR ({})", t.label, err)?;
            } else {
                writeln!(
                    out,
                    "  tier {}: {} / {} ({:.1}%, avail {}){}",
                    t.label, t.used_human, t.total_human, t.used_pct, t.avail_human, budget
                )?;
            }
        }

        writeln!(
            out,
            "  doctor: {} ({} roots, {} projects, {} errors, {} warnings)",
            if snap.doctor.ok { "OK" } else { "ATTENTION" },
            snap.doctor.checked_roots,
            snap.doctor.checked_projects,
            snap.doctor.errors,
            snap.doctor.warnings
        )?;

        if snap.domains.is_empty() {
            writeln!(out, "\n(no matching items)")?;
            return out.flush();
        }

        writeln!(out)?;
        let dom_len = snap.domains.len();
        for (di, dom) in snap.domains.iter().enumerate() {
            let is_last_dom = di + 1 == dom_len;
            let dom_branch = if is_last_dom { "└── " } else { "├── " };
            let dom_prefix = if is_last_dom { "    " } else { "│   " };
            writeln!(
                out,
                "{}{} [total={} code={} work={} active={}]",
                dom_branch,
                dom.name,
                dom.total_items,
                dom.code_count,
                dom.workspace_count,
                dom.active_count
            )?;

            let cat_len = dom.categories.len();
            for (ci, cat) in dom.categories.iter().enumerate() {
                let is_last_cat = ci + 1 == cat_len;
                let cat_branch = if is_last_cat { "└── " } else { "├── " };
                let cat_prefix = if is_last_cat { "    " } else { "│   " };
                writeln!(
                    out,
                    "{}{}{} ({})",
                    dom_prefix, cat_branch, cat.name, cat.total_items
                )?;

                let item_len = cat.items.len();
                for (ii, item) in cat.items.iter().enumerate() {
                    let is_last_item = ii + 1 == item_len && cat.items.len() == cat.total_items;
                    let item_branch = if is_last_item { "└── " } else { "├── " };
                    let mut flags = Vec::new();
                    flags.push(item.kind.as_str().to_string());
                    if item.is_git {
                        flags.push("git".to_string());
                    }
                    if item.hot_path.is_some() {
                        flags.push("hot".to_string());
                    }
                    if item.warm_path.is_some() {
                        flags.push("warm".to_string());
                    }
                    if item.restricted {
                        flags.push("LOCK".to_string());
                    }
                    if !item.linked_repos.is_empty() {
                        flags.push(format!("repos:{}", item.linked_repos.len()));
                    }
                    if item.health != "ok" {
                        flags.push(item.health.to_ascii_uppercase());
                    }
                    writeln!(
                        out,
                        "{}{}{}{} [{}]",
                        dom_prefix,
                        cat_prefix,
                        item_branch,
                        item.name,
                        flags.join("/")
                    )?;
                }
            }
        }
        out.flush()
    })();

    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}
