use crate::fs_utils::format_bytes;
use crate::registry::{
    atomic_write, expand_tilde, load_domain_registry, load_shared_registry, RuntimeContext,
};
use anyhow::{Context, Result};
use chrono::Utc;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const CATALOG_SCHEMA_VERSION: u32 = 1;
pub const CATALOG_JSON_FILENAME: &str = "catalog.json";
pub const CATALOG_MD_FILENAME: &str = "CATALOG.md";

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum CatalogKind {
    Code,
    Workspace,
    Dataset,
    Model,
    Archive,
    Asset,
    Component,
    Repo,
    Runtime,
    Installer,
}

impl CatalogKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CatalogKind::Code => "code",
            CatalogKind::Workspace => "workspace",
            CatalogKind::Dataset => "dataset",
            CatalogKind::Model => "model",
            CatalogKind::Archive => "archive",
            CatalogKind::Asset => "asset",
            CatalogKind::Component => "component",
            CatalogKind::Repo => "repo",
            CatalogKind::Runtime => "runtime",
            CatalogKind::Installer => "installer",
        }
    }
}

impl fmt::Display for CatalogKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub kind: CatalogKind,
    pub domain: String,
    pub category: String,
    pub name: String,
    pub primary_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_path: Option<String>,
    #[serde(default)]
    pub is_git: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSlotEntry {
    pub root: String,
    pub path: String,
    pub role: String,
    pub purpose: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCounts {
    pub total: usize,
    pub code: usize,
    pub workspace: usize,
    pub dataset: usize,
    pub model: usize,
    pub archive: usize,
    pub asset: usize,
    pub component: usize,
    pub repo: usize,
    pub runtime: usize,
    pub installer: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDocument {
    pub schema_version: u32,
    pub generated_at: String,
    pub warm_root: String,
    pub hot_root: String,
    pub registry_dir: String,
    pub counts: CatalogCounts,
    pub storage_slots: Vec<StorageSlotEntry>,
    pub entries: Vec<CatalogEntry>,
}

#[derive(Debug, Clone)]
pub struct CatalogBuildOptions {
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct CatalogBuildReport {
    pub applied: bool,
    pub json_path: PathBuf,
    pub md_path: PathBuf,
    pub catalog: CatalogDocument,
}

#[derive(Debug, Clone, Default)]
pub struct CatalogFilter {
    pub kind: Option<CatalogKind>,
    pub domain: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct CatalogQueryResult {
    pub loaded_from_cache: bool,
    pub generated_at: String,
    pub total_entries: usize,
    pub matches: Vec<CatalogEntry>,
}

#[derive(Debug, Deserialize)]
struct ComponentsManifestFile {
    #[serde(default)]
    domain: String,
    #[serde(default)]
    components: Vec<ComponentItem>,
}

#[derive(Debug, Deserialize)]
struct ComponentItem {
    id: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    lang: String,
    #[serde(default)]
    version: String,
}

pub fn catalog_json_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(CATALOG_JSON_FILENAME)
}

pub fn catalog_md_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(CATALOG_MD_FILENAME)
}

pub fn run_catalog_build(
    ctx: &RuntimeContext,
    opts: &CatalogBuildOptions,
) -> Result<CatalogBuildReport> {
    let catalog = build_catalog_document(ctx)?;
    let json_path = catalog_json_path(ctx);
    let md_path = catalog_md_path(ctx);

    if opts.apply {
        let json_bytes = serde_json::to_string_pretty(&catalog)
            .context("failed to serialize catalog.json")?;
        atomic_write(&json_path, format!("{}\n", json_bytes).as_bytes())?;

        let md_text = render_catalog_markdown(&catalog);
        atomic_write(&md_path, md_text.as_bytes())?;
    }

    Ok(CatalogBuildReport {
        applied: opts.apply,
        json_path,
        md_path,
        catalog,
    })
}

pub fn load_or_build_catalog(ctx: &RuntimeContext) -> Result<(CatalogDocument, bool)> {
    let json_path = catalog_json_path(ctx);
    if json_path.exists() {
        let raw = fs::read_to_string(&json_path)
            .with_context(|| format!("failed to read {}", json_path.display()))?;
        let doc: CatalogDocument = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", json_path.display()))?;
        return Ok((doc, true));
    }
    let doc = build_catalog_document(ctx)?;
    Ok((doc, false))
}

pub fn run_catalog_list(
    ctx: &RuntimeContext,
    filter: &CatalogFilter,
) -> Result<CatalogQueryResult> {
    let (doc, loaded_from_cache) = load_or_build_catalog(ctx)?;
    let total_entries = doc.entries.len();
    let domain_filter = filter.domain.as_deref().map(|d| d.to_ascii_lowercase());

    let mut matches: Vec<CatalogEntry> = doc
        .entries
        .into_iter()
        .filter(|e| filter.kind.is_none_or(|k| e.kind == k))
        .filter(|e| {
            domain_filter
                .as_deref()
                .is_none_or(|d| e.domain.eq_ignore_ascii_case(d))
        })
        .collect();

    if let Some(limit) = filter.limit {
        matches.truncate(limit);
    }

    Ok(CatalogQueryResult {
        loaded_from_cache,
        generated_at: doc.generated_at,
        total_entries,
        matches,
    })
}

pub fn run_catalog_search(
    ctx: &RuntimeContext,
    query: &str,
    filter: &CatalogFilter,
) -> Result<CatalogQueryResult> {
    let (doc, loaded_from_cache) = load_or_build_catalog(ctx)?;
    let total_entries = doc.entries.len();
    let domain_filter = filter.domain.as_deref().map(|d| d.to_ascii_lowercase());

    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let mut scored: Vec<(u8, CatalogEntry)> = Vec::new();
    for entry in doc.entries {
        if let Some(k) = filter.kind {
            if entry.kind != k {
                continue;
            }
        }
        if let Some(ref d) = domain_filter {
            if !entry.domain.eq_ignore_ascii_case(d) {
                continue;
            }
        }

        if tokens.is_empty() {
            scored.push((0, entry));
            continue;
        }

        if let Some(rank) = score_entry(&entry, &tokens) {
            scored.push((rank, entry));
        }
    }

    scored.sort_by(|(ra, ea), (rb, eb)| {
        ra.cmp(rb)
            .then_with(|| ea.kind.cmp(&eb.kind))
            .then_with(|| ea.id.cmp(&eb.id))
    });

    let mut matches: Vec<CatalogEntry> = scored.into_iter().map(|(_, e)| e).collect();
    if let Some(limit) = filter.limit {
        matches.truncate(limit);
    }

    Ok(CatalogQueryResult {
        loaded_from_cache,
        generated_at: doc.generated_at,
        total_entries,
        matches,
    })
}

fn score_entry(entry: &CatalogEntry, tokens: &[String]) -> Option<u8> {
    let name_lc = entry.name.to_ascii_lowercase();
    let id_lc = entry.id.to_ascii_lowercase();
    let domain_lc = entry.domain.to_ascii_lowercase();
    let cat_lc = entry.category.to_ascii_lowercase();
    let kind_lc = entry.kind.as_str().to_string();
    let primary_lc = entry.primary_path.to_ascii_lowercase();
    let hot_lc = entry
        .hot_path
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let warm_lc = entry
        .warm_path
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let code_lc = entry
        .code_path
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let summary_lc = entry.summary.to_ascii_lowercase();
    let tags_lc = entry.tags.join(" ").to_ascii_lowercase();

    let mut worst_rank: u8 = 0;
    for tok in tokens {
        let rank = if name_lc == *tok || id_lc == *tok {
            0
        } else if name_lc.starts_with(tok) || id_lc.starts_with(tok) {
            1
        } else if name_lc.contains(tok) || id_lc.contains(tok) {
            2
        } else if primary_lc.contains(tok)
            || hot_lc.contains(tok)
            || warm_lc.contains(tok)
            || code_lc.contains(tok)
            || domain_lc.contains(tok)
            || cat_lc.contains(tok)
            || kind_lc.contains(tok)
            || tags_lc.contains(tok)
        {
            3
        } else if summary_lc.contains(tok) {
            4
        } else {
            return None;
        };
        if rank > worst_rank {
            worst_rank = rank;
        }
    }
    Some(worst_rank)
}

pub fn build_catalog_document(ctx: &RuntimeContext) -> Result<CatalogDocument> {
    let mut entries: Vec<CatalogEntry> = Vec::new();
    let mut code_to_work: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();

    // 1. Workspaces from configured domain registries (<domain>.toml)
    for domain in ctx.domains() {
        let reg = load_domain_registry(&ctx.registry_dir, &domain)?;
        for proj in reg.projects {
            if let Some(ref code_repo) = proj.code_repo {
                let norm = normalize_path_str(code_repo);
                code_to_work.insert(norm, (proj.hot_path.clone(), proj.warm_path.clone()));
            }
            let primary = proj
                .hot_path
                .clone()
                .or_else(|| proj.warm_path.clone())
                .unwrap_or_default();
            let mut tags = vec![
                proj.tier.as_str().to_string(),
                proj.status.as_str().to_string(),
            ];
            if let Some(ref sens) = proj.sensitivity {
                tags.push(sens.as_str().to_string());
            }
            entries.push(CatalogEntry {
                id: format!("workspace/{}/{}", domain.as_str(), proj.id),
                kind: CatalogKind::Workspace,
                domain: domain.as_str().to_string(),
                category: proj.tier.as_str().to_string(),
                name: proj.id.clone(),
                primary_path: primary,
                hot_path: proj.hot_path,
                warm_path: proj.warm_path,
                code_path: proj.code_repo,
                is_git: false,
                summary: sanitize_text(proj.notes.as_deref().unwrap_or("")),
                tags,
            });
        }
    }

    // 2. Shared datasets & assets from shared.toml + concrete sub-datasets
    let shared = load_shared_registry(&ctx.registry_dir)?;
    let mut indexed_dataset_paths: HashSet<String> = HashSet::new();
    for ds in shared.datasets {
        if !ds.warm_path.is_empty() {
            indexed_dataset_paths.insert(normalize_path_str(&ds.warm_path));
        }
        let primary = if !ds.warm_path.is_empty() {
            ds.warm_path.clone()
        } else {
            ds.hot_path.clone().unwrap_or_default()
        };
        let mut tags = vec![ds.zone.clone()];
        if let Some(ref card) = ds.card_ref {
            tags.push(format!("card:{}", card));
        }
        let warm_opt = if ds.warm_path.is_empty() {
            None
        } else {
            Some(ds.warm_path)
        };
        entries.push(CatalogEntry {
            id: format!("dataset/{}", ds.id),
            kind: CatalogKind::Dataset,
            domain: "shared".to_string(),
            category: ds.zone,
            name: ds.id,
            primary_path: primary,
            hot_path: ds.hot_path,
            warm_path: warm_opt,
            code_path: None,
            is_git: false,
            summary: sanitize_text(ds.notes.as_deref().unwrap_or("")),
            tags,
        });
    }
    collect_shared_subdatasets(ctx, &indexed_dataset_paths, &mut entries)?;

    for asset in shared.assets {
        let primary = asset
            .hot_path
            .clone()
            .unwrap_or_else(|| asset.warm_path.clone());
        let warm_opt = if asset.warm_path.is_empty() {
            None
        } else {
            Some(asset.warm_path)
        };
        entries.push(CatalogEntry {
            id: format!("asset/{}", asset.id),
            kind: CatalogKind::Asset,
            domain: "shared".to_string(),
            category: asset.kind,
            name: asset.id,
            primary_path: primary,
            hot_path: asset.hot_path,
            warm_path: warm_opt,
            code_path: None,
            is_git: false,
            summary: sanitize_text(asset.notes.as_deref().unwrap_or("")),
            tags: Vec::new(),
        });
    }

    // 3. Code projects (policy.toml [catalog] code_trees + generic <warm>/code + code_roots)
    collect_code_projects(ctx, &code_to_work, &mut entries)?;

    // 4. Local archives (policy.toml [catalog] archive_zones or default domains, metadata-only for restricted)
    collect_archives(ctx, &mut entries)?;

    // 5. Local models (merged Hot+Warm weights, configured model_roots, external slm/image, inhouse)
    collect_models(ctx, &mut entries)?;

    // 6. Reusable 3-split components (policy.toml [catalog] component_roots or default roots)
    collect_components(ctx, &mut entries)?;

    // 7. External reference repositories (<warm>/repos/INDEX.tsv)
    collect_reference_repos(&ctx.warm_root, &mut entries)?;

    // 8. Local runtimes & installers (shallow depth-1)
    collect_runtimes(&ctx.hot_root, &ctx.warm_root, &mut entries)?;
    collect_installers(&ctx.warm_root, &mut entries)?;

    entries.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.id.cmp(&b.id)));

    let counts = compute_counts(&entries);
    let storage_slots = build_storage_slots(ctx);

    Ok(CatalogDocument {
        schema_version: CATALOG_SCHEMA_VERSION,
        generated_at: Utc::now().to_rfc3339(),
        warm_root: ctx.warm_root.display().to_string(),
        hot_root: ctx.hot_root.display().to_string(),
        registry_dir: ctx.registry_dir.display().to_string(),
        counts,
        storage_slots,
        entries,
    })
}

fn collect_code_projects(
    ctx: &RuntimeContext,
    code_to_work: &HashMap<String, (Option<String>, Option<String>)>,
    entries: &mut Vec<CatalogEntry>,
) -> Result<()> {
    let mut seen: HashSet<String> = entries
        .iter()
        .map(|e| normalize_path_str(&e.primary_path))
        .collect();
    let mut configured_tree_dirs: Vec<PathBuf> = Vec::new();

    // 1. Structured domain/category code trees from policy.toml [[catalog.code_trees]]
    for tree in &ctx.policy.catalog.code_trees {
        if tree.path.trim().is_empty() {
            continue;
        }
        let tree_dir = ctx.resolve_warm_path(&tree.path);
        configured_tree_dirs.push(tree_dir.clone());
        if !tree_dir.is_dir() {
            continue;
        }

        if tree.single_entry {
            let norm = normalize_path_str(&tree_dir.display().to_string());
            if seen.insert(norm) {
                let name = tree
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| tree_dir.file_name().and_then(|n| n.to_str()))
                    .unwrap_or("docs");
                push_code_project(
                    &tree.domain,
                    &tree.category,
                    name,
                    &tree_dir,
                    code_to_work,
                    entries,
                );
            }
        } else {
            for child in read_sorted_subdirs(&tree_dir)? {
                let name = match child.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                let norm = normalize_path_str(&child.display().to_string());
                if seen.insert(norm) {
                    push_code_project(
                        &tree.domain,
                        &tree.category,
                        name,
                        &child,
                        code_to_work,
                        entries,
                    );
                }
            }
        }
    }

    // 2. Generic portable projects under <warm_root>/code/<project>
    // Skip directories that are parents of configured `code_trees` (avoids duplicating container roots).
    let generic_code_root = ctx.warm_root.join("code");
    if generic_code_root.is_dir() {
        for child in read_sorted_subdirs(&generic_code_root)? {
            let is_configured_ancestor = configured_tree_dirs
                .iter()
                .any(|td| td == &child || td.starts_with(&child));
            if is_configured_ancestor {
                continue;
            }
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            let norm = normalize_path_str(&child.display().to_string());
            if seen.insert(norm) {
                push_code_project("local", "code", name, &child, code_to_work, entries);
            }
        }
    }

    // 3. User-configured shallow depth-1 code roots from policy.toml [catalog] code_roots.
    for raw_root in &ctx.policy.catalog.code_roots {
        let trimmed = raw_root.trim();
        if trimmed.is_empty() {
            continue;
        }
        let root_path = expand_tilde(trimmed);
        if !root_path.is_dir() {
            continue;
        }
        let category = root_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("projects")
            .to_string();
        for child in read_sorted_subdirs(&root_path)? {
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            let norm = normalize_path_str(&child.display().to_string());
            if seen.insert(norm) {
                push_code_project("local", &category, name, &child, code_to_work, entries);
            }
        }
    }

    Ok(())
}

fn push_code_project(
    domain: &str,
    category: &str,
    name: &str,
    dir: &Path,
    code_to_work: &HashMap<String, (Option<String>, Option<String>)>,
    entries: &mut Vec<CatalogEntry>,
) {
    let path_str = dir.display().to_string();
    let norm = normalize_path_str(&path_str);
    let (hot_path, warm_path) = code_to_work.get(&norm).cloned().unwrap_or((None, None));
    let is_git = dir.join(".git").exists();
    let summary = extract_dir_summary(dir);
    let mut tags = Vec::new();
    if is_git {
        tags.push("git".to_string());
    }
    if hot_path.is_some() {
        tags.push("has-hot-work".to_string());
    }
    if warm_path.is_some() {
        tags.push("has-warm-work".to_string());
    }

    entries.push(CatalogEntry {
        id: format!("code/{}/{}/{}", domain, category, name),
        kind: CatalogKind::Code,
        domain: domain.to_string(),
        category: category.to_string(),
        name: name.to_string(),
        primary_path: path_str.clone(),
        hot_path,
        warm_path,
        code_path: Some(path_str),
        is_git,
        summary,
        tags,
    });
}

fn collect_components(ctx: &RuntimeContext, entries: &mut Vec<CatalogEntry>) -> Result<()> {
    let roots: Vec<(String, PathBuf)> = if !ctx.policy.catalog.component_roots.is_empty() {
        ctx.policy
            .catalog
            .component_roots
            .iter()
            .map(|spec| (spec.domain.clone(), ctx.resolve_warm_path(&spec.path)))
            .collect()
    } else {
        vec![
            ("shared".to_string(), ctx.warm_root.join("shared/components")),
            ("local".to_string(), ctx.warm_root.join("components")),
        ]
    };

    for (default_domain, root) in roots {
        let manifest_path = root.join("COMPONENTS.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let parsed: ComponentsManifestFile = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        let domain = if parsed.domain.is_empty() {
            default_domain
        } else {
            parsed.domain
        };

        entries.push(CatalogEntry {
            id: format!("component-repo/{}", domain),
            kind: CatalogKind::Component,
            domain: domain.clone(),
            category: "monorepo".to_string(),
            name: format!("{}-components", domain),
            primary_path: root.display().to_string(),
            hot_path: None,
            warm_path: None,
            code_path: Some(root.display().to_string()),
            is_git: root.join(".git").exists(),
            summary: format!(
                "3-split component monorepo ({} components registered)",
                parsed.components.len()
            ),
            tags: vec!["components".to_string(), "monorepo".to_string()],
        });

        for comp in parsed.components {
            let comp_path = root.join(&comp.id);
            let name = if comp.name.is_empty() {
                comp.id.clone()
            } else {
                comp.name
            };
            let summary = sanitize_text(&format!(
                "3-split {} component v{}",
                if comp.lang.is_empty() {
                    "polyglot"
                } else {
                    &comp.lang
                },
                if comp.version.is_empty() {
                    "0.0.1"
                } else {
                    &comp.version
                }
            ));
            let mut tags = Vec::new();
            if !comp.lang.is_empty() {
                tags.push(comp.lang);
            }
            entries.push(CatalogEntry {
                id: format!("component/{}/{}", domain, comp.id),
                kind: CatalogKind::Component,
                domain: domain.clone(),
                category: comp.category,
                name,
                primary_path: comp_path.display().to_string(),
                hot_path: None,
                warm_path: None,
                code_path: Some(comp_path.display().to_string()),
                is_git: false,
                summary,
                tags,
            });
        }
    }
    Ok(())
}

fn collect_reference_repos(warm_root: &Path, entries: &mut Vec<CatalogEntry>) -> Result<()> {
    let index_path = warm_root.join("repos/INDEX.tsv");
    if !index_path.is_file() {
        return Ok(());
    }
    let raw = fs::read_to_string(&index_path)
        .with_context(|| format!("failed to read {}", index_path.display()))?;
    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 || line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 10 {
            continue;
        }
        let topic = cols[1].trim();
        let scope = cols[2].trim();
        let name = cols[3].trim();
        let url = cols[4].trim();
        let path = cols[5].trim();
        let status = cols[9].trim();
        let refs = cols.get(10).copied().unwrap_or("").trim();

        let summary = sanitize_text(&if refs.is_empty() {
            format!("{} ({})", url, status)
        } else {
            format!("{} ({}; refs: {})", url, status, refs)
        });

        entries.push(CatalogEntry {
            id: format!("repo/{}/{}", topic, name),
            kind: CatalogKind::Repo,
            domain: if scope.is_empty() {
                "shared".to_string()
            } else {
                scope.to_string()
            },
            category: topic.to_string(),
            name: name.to_string(),
            primary_path: path.to_string(),
            hot_path: None,
            warm_path: Some(path.to_string()),
            code_path: Some(path.to_string()),
            is_git: Path::new(path).join(".git").exists(),
            summary,
            tags: vec![status.to_string(), topic.to_string()],
        });
    }
    Ok(())
}

fn collect_runtimes(
    hot_root: &Path,
    warm_root: &Path,
    entries: &mut Vec<CatalogEntry>,
) -> Result<()> {
    let hot_runtime = hot_root.join("runtime");
    if hot_runtime.is_dir() {
        let comfy = hot_runtime.join("comfy-worker");
        if comfy.is_dir() {
            entries.push(CatalogEntry {
                id: "runtime/comfy-worker".to_string(),
                kind: CatalogKind::Runtime,
                domain: "shared".to_string(),
                category: "comfyui".to_string(),
                name: "comfy-worker".to_string(),
                primary_path: comfy.display().to_string(),
                hot_path: Some(comfy.display().to_string()),
                warm_path: None,
                code_path: None,
                is_git: false,
                summary: "Local NVMe ComfyUI GPU worker runtime and model path config".to_string(),
                tags: vec!["nvme".to_string(), "gpu".to_string()],
            });
        }
        for group in ["mcps", "ue"] {
            let group_dir = hot_runtime.join(group);
            if !group_dir.is_dir() {
                continue;
            }
            for child in read_sorted_subdirs(&group_dir)? {
                let name = match child.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                entries.push(CatalogEntry {
                    id: format!("runtime/{}/{}", group, name),
                    kind: CatalogKind::Runtime,
                    domain: "shared".to_string(),
                    category: group.to_string(),
                    name: name.to_string(),
                    primary_path: child.display().to_string(),
                    hot_path: Some(child.display().to_string()),
                    warm_path: None,
                    code_path: None,
                    is_git: child.join(".git").exists(),
                    summary: format!("Local NVMe {} runtime", group),
                    tags: vec!["nvme".to_string(), group.to_string()],
                });
            }
        }
    }

    let warm_agents = warm_root.join("runtime/agents");
    if warm_agents.is_dir() {
        for child in read_sorted_subdirs(&warm_agents)? {
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            entries.push(CatalogEntry {
                id: format!("runtime/agents/{}", name),
                kind: CatalogKind::Runtime,
                domain: "shared".to_string(),
                category: "agents".to_string(),
                name: format!("agent-runtime-{}", name),
                primary_path: child.display().to_string(),
                hot_path: None,
                warm_path: Some(child.display().to_string()),
                code_path: None,
                is_git: false,
                summary: format!("Persistent {} agent runtime state (chmod 700)", name),
                tags: vec!["agents".to_string(), name.to_string()],
            });
        }
    }

    Ok(())
}

fn collect_installers(warm_root: &Path, entries: &mut Vec<CatalogEntry>) -> Result<()> {
    let installers_dir = warm_root.join("shared/installers");
    if !installers_dir.is_dir() {
        return Ok(());
    }
    for child in read_sorted_subdirs(&installers_dir)? {
        let name = match child.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let summary = extract_dir_summary(&child);
        entries.push(CatalogEntry {
            id: format!("installer/{}", name),
            kind: CatalogKind::Installer,
            domain: "shared".to_string(),
            category: "installers".to_string(),
            name: name.to_string(),
            primary_path: child.display().to_string(),
            hot_path: None,
            warm_path: Some(child.display().to_string()),
            code_path: None,
            is_git: false,
            summary: if summary.is_empty() {
                "Shared offline installer / binary archive".to_string()
            } else {
                summary
            },
            tags: vec!["installer".to_string()],
        });
    }
    Ok(())
}

fn collect_shared_subdatasets(
    ctx: &RuntimeContext,
    already_indexed: &HashSet<String>,
    entries: &mut Vec<CatalogEntry>,
) -> Result<()> {
    // Public and personal sub-datasets (depth 1)
    for (zone, domain) in [("public", "shared"), ("personal", "personal")] {
        let base = ctx.warm_root.join("shared/datasets").join(zone);
        if !base.is_dir() {
            continue;
        }
        for child in read_sorted_subdirs(&base)? {
            let path_str = child.display().to_string();
            if already_indexed.contains(&normalize_path_str(&path_str)) {
                continue;
            }
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            let summary = extract_dir_summary(&child);
            entries.push(CatalogEntry {
                id: format!("dataset/{}/{}", zone, name),
                kind: CatalogKind::Dataset,
                domain: domain.to_string(),
                category: zone.to_string(),
                name: name.to_string(),
                primary_path: path_str.clone(),
                hot_path: None,
                warm_path: Some(path_str),
                code_path: None,
                is_git: false,
                summary: if summary.is_empty() {
                    format!("Shared {} dataset directory", zone)
                } else {
                    summary
                },
                tags: vec![zone.to_string(), "subdataset".to_string()],
            });
        }
    }

    // Configured restricted sub-dataset directories (DIRECTORY NAMES ONLY; never inspect inner files)
    for spec in &ctx.policy.catalog.restricted_dataset_dirs {
        let base = ctx.resolve_warm_path(&spec.path);
        if !base.is_dir() {
            continue;
        }
        for child in read_sorted_subdirs(&base)? {
            let path_str = child.display().to_string();
            if already_indexed.contains(&normalize_path_str(&path_str)) {
                continue;
            }
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            let summary = spec
                .summary
                .clone()
                .unwrap_or_else(|| "Restricted dataset (directory-level index only)".to_string());
            let tags = if spec.tags.is_empty() {
                vec!["restricted".to_string(), "metadata-only".to_string()]
            } else {
                spec.tags.clone()
            };
            entries.push(CatalogEntry {
                id: format!("dataset/{}/{}", spec.category, name),
                kind: CatalogKind::Dataset,
                domain: spec.domain.clone(),
                category: spec.category.clone(),
                name: name.to_string(),
                primary_path: path_str.clone(),
                hot_path: None,
                warm_path: Some(path_str),
                code_path: None,
                is_git: false,
                summary: sanitize_text(&summary),
                tags,
            });
        }
    }

    Ok(())
}

fn collect_archives(ctx: &RuntimeContext, entries: &mut Vec<CatalogEntry>) -> Result<()> {
    let archive_root = ctx.warm_root.join("archive");
    if !archive_root.is_dir() && ctx.policy.catalog.archive_zones.is_empty() {
        return Ok(());
    }

    let restricted_set: HashSet<String> = ctx
        .policy
        .catalog
        .restricted_sensitivities
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    if !ctx.policy.catalog.archive_zones.is_empty() {
        for spec in &ctx.policy.catalog.archive_zones {
            let zone_path = Path::new(&spec.zone);
            let zone_dir = if zone_path.is_absolute() {
                zone_path.to_path_buf()
            } else {
                archive_root.join(&spec.zone)
            };
            if !zone_dir.is_dir() {
                continue;
            }
            let zone_name = zone_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&spec.zone);
            let is_restricted =
                spec.metadata_only || restricted_set.contains(&zone_name.to_ascii_lowercase());

            for child in read_sorted_subdirs(&zone_dir)? {
                let name = match child.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                let path_str = child.display().to_string();
                let (summary, tags) = if is_restricted {
                    // Strictly never read inside restricted archive directories
                    let s = spec.summary.clone().unwrap_or_else(|| {
                        "Restricted archive (directory-level index only)".to_string()
                    });
                    let t = if spec.tags.is_empty() {
                        vec!["restricted".to_string(), zone_name.to_string()]
                    } else {
                        spec.tags.clone()
                    };
                    (sanitize_text(&s), t)
                } else {
                    let s = extract_dir_summary(&child);
                    let summary = if s.is_empty() {
                        format!("Local {} cold archive directory", zone_name)
                    } else {
                        s
                    };
                    let t = if spec.tags.is_empty() {
                        vec![zone_name.to_string(), "archive".to_string()]
                    } else {
                        spec.tags.clone()
                    };
                    (summary, t)
                };

                entries.push(CatalogEntry {
                    id: format!("archive/{}/{}", zone_name, name),
                    kind: CatalogKind::Archive,
                    domain: spec.domain.clone(),
                    category: zone_name.to_string(),
                    name: name.to_string(),
                    primary_path: path_str.clone(),
                    hot_path: None,
                    warm_path: Some(path_str),
                    code_path: None,
                    is_git: false,
                    summary,
                    tags,
                });
            }
        }
        return Ok(());
    }

    // Default portable archive scan: restricted + configured domains (excluding sandbox)
    let mut default_zones: Vec<(String, String, bool)> = vec![(
        "restricted".to_string(),
        "shared".to_string(),
        true,
    )];
    for domain in ctx.domains() {
        if domain.as_str() == "sandbox" {
            continue;
        }
        let d = domain.as_str().to_string();
        let is_res = restricted_set.contains(&d);
        default_zones.push((d.clone(), d, is_res));
    }

    for (zone, domain, is_restricted) in default_zones {
        let zone_dir = archive_root.join(&zone);
        if !zone_dir.is_dir() {
            continue;
        }
        for child in read_sorted_subdirs(&zone_dir)? {
            let name = match child.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            let path_str = child.display().to_string();
            let (summary, tags) = if is_restricted {
                (
                    "Restricted archive (directory-level index only)".to_string(),
                    vec!["restricted".to_string(), "metadata-only".to_string()],
                )
            } else {
                let s = extract_dir_summary(&child);
                let summary = if s.is_empty() {
                    format!("Local {} cold archive directory", zone)
                } else {
                    s
                };
                (summary, vec![zone.clone(), "archive".to_string()])
            };
            entries.push(CatalogEntry {
                id: format!("archive/{}/{}", zone, name),
                kind: CatalogKind::Archive,
                domain: domain.clone(),
                category: zone.clone(),
                name: name.to_string(),
                primary_path: path_str.clone(),
                hot_path: None,
                warm_path: Some(path_str),
                code_path: None,
                is_git: false,
                summary,
                tags,
            });
        }
    }

    Ok(())
}

struct MergedModelInfo {
    category: String,
    name: String,
    domain: String,
    hot_path: Option<String>,
    warm_path: Option<String>,
    size_bytes: u64,
    quant: Option<String>,
    extra_tags: Vec<String>,
}

fn collect_models(ctx: &RuntimeContext, entries: &mut Vec<CatalogEntry>) -> Result<()> {
    let mut merged: BTreeMap<String, MergedModelInfo> = BTreeMap::new();
    let hot_root = &ctx.hot_root;
    let warm_root = &ctx.warm_root;

    let mut custom_group_tiers: HashSet<(String, bool)> = HashSet::new();

    // 0. Configured extra model weight roots from policy.toml [[catalog.model_roots]]
    for spec in &ctx.policy.catalog.model_roots {
        let is_hot = spec.tier.eq_ignore_ascii_case("hot");
        custom_group_tiers.insert((spec.group.to_ascii_lowercase(), is_hot));
        let root = if is_hot {
            ctx.resolve_hot_path(&spec.path)
        } else {
            ctx.resolve_warm_path(&spec.path)
        };
        scan_weight_files(
            &root,
            &spec.group,
            &spec.domain,
            is_hot,
            spec.max_depth.max(1),
            &mut merged,
        );
    }

    // 1. Standard ComfyUI & external image weight roots (skip tier if already covered by model_roots)
    for (group, rel_path) in [
        ("comfyui", "shared/models/external/comfyui"),
        ("image", "shared/models/external/image"),
    ] {
        if !custom_group_tiers.contains(&(group.to_string(), true)) {
            scan_weight_files(
                &hot_root.join(rel_path),
                group,
                "shared",
                true,
                3,
                &mut merged,
            );
        }
        if !custom_group_tiers.contains(&(group.to_string(), false)) {
            scan_weight_files(
                &warm_root.join(rel_path),
                group,
                "shared",
                false,
                3,
                &mut merged,
            );
        }
    }

    // 2. External SLM packages & weight files (<hot|warm>/shared/models/external/slm/{base,embedding,gguf})
    for (root, is_hot) in [
        (hot_root.join("shared/models/external/slm"), true),
        (warm_root.join("shared/models/external/slm"), false),
    ] {
        if !root.is_dir() {
            continue;
        }
        for bucket in ["base", "embedding", "gguf"] {
            let bdir = root.join(bucket);
            if !bdir.is_dir() {
                continue;
            }
            if let Ok(rd) = fs::read_dir(&bdir) {
                for entry in rd.flatten() {
                    let fname = entry.file_name().to_string_lossy().to_string();
                    if fname.starts_with('.') {
                        continue;
                    }
                    let path = entry.path();
                    let Ok(meta) = fs::metadata(&path) else {
                        continue;
                    };
                    if meta.is_dir() || is_model_weight_file(&path) {
                        let key = format!("slm/{}/{}", bucket, fname);
                        let path_str = path.display().to_string();
                        let size = if meta.is_file() { meta.len() } else { 0 };
                        let quant = detect_quant_tag(&fname);
                        let rec = merged.entry(key).or_insert_with(|| MergedModelInfo {
                            category: format!("slm/{}", bucket),
                            name: fname.clone(),
                            domain: "shared".to_string(),
                            hot_path: None,
                            warm_path: None,
                            size_bytes: size,
                            quant,
                            extra_tags: vec!["external".to_string(), "slm".to_string()],
                        });
                        if is_hot {
                            rec.hot_path = Some(path_str);
                        } else {
                            rec.warm_path = Some(path_str);
                        }
                        if size > rec.size_bytes {
                            rec.size_bytes = size;
                        }
                    }
                }
            }
        }
    }

    // 3. In-house trained/fine-tuned model packages (<hot|warm>/shared/models/inhouse/<domain>/<cat>/<model>)
    for (root, is_hot) in [
        (hot_root.join("shared/models/inhouse"), true),
        (warm_root.join("shared/models/inhouse"), false),
    ] {
        if !root.is_dir() {
            continue;
        }
        for ddir in read_sorted_subdirs(&root)? {
            let domain = match ddir.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };
            for cat_dir in read_sorted_subdirs(&ddir)? {
                let cat_name = match cat_dir.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                if let Ok(rd) = fs::read_dir(&cat_dir) {
                    for item in rd.flatten() {
                        let fname = item.file_name().to_string_lossy().to_string();
                        if fname.starts_with('.') {
                            continue;
                        }
                        let path = item.path();
                        let Ok(meta) = fs::metadata(&path) else {
                            continue;
                        };
                        if !meta.is_dir() && !is_model_weight_file(&path) {
                            continue;
                        }
                        let key = format!("inhouse/{}/{}/{}", domain, cat_name, fname);
                        let path_str = path.display().to_string();
                        let size = if meta.is_file() { meta.len() } else { 0 };
                        let quant = detect_quant_tag(&fname);
                        let rec = merged.entry(key).or_insert_with(|| MergedModelInfo {
                            category: format!("inhouse/{}", cat_name),
                            name: fname.clone(),
                            domain: domain.to_string(),
                            hot_path: None,
                            warm_path: None,
                            size_bytes: size,
                            quant,
                            extra_tags: vec!["inhouse".to_string(), "protected".to_string()],
                        });
                        if is_hot {
                            rec.hot_path = Some(path_str);
                        } else {
                            rec.warm_path = Some(path_str);
                        }
                        if size > rec.size_bytes {
                            rec.size_bytes = size;
                        }
                    }
                }
            }
        }
    }

    for (key, m) in merged {
        let primary = m
            .hot_path
            .clone()
            .or_else(|| m.warm_path.clone())
            .unwrap_or_default();
        let tier_label = match (&m.hot_path, &m.warm_path) {
            (Some(_), Some(_)) => "hot+warm",
            (Some(_), None) => "hot-only",
            (None, Some(_)) => "warm-only",
            (None, None) => "unknown",
        };
        let mut parts = vec![tier_label.to_string()];
        if let Some(ref q) = m.quant {
            parts.push(format!("quant={}", q));
        }
        if m.size_bytes > 0 {
            parts.push(format_bytes(m.size_bytes));
        } else {
            parts.push("package-dir".to_string());
        }
        let mut tags = m.extra_tags;
        tags.push(tier_label.to_string());
        if let Some(q) = m.quant {
            tags.push(q);
        }

        entries.push(CatalogEntry {
            id: format!("model/{}", key),
            kind: CatalogKind::Model,
            domain: m.domain,
            category: m.category,
            name: m.name,
            primary_path: primary,
            hot_path: m.hot_path,
            warm_path: m.warm_path,
            code_path: None,
            is_git: false,
            summary: sanitize_text(&parts.join(" / ")),
            tags,
        });
    }

    Ok(())
}

fn scan_weight_files(
    root: &Path,
    group: &str,
    domain: &str,
    is_hot: bool,
    max_depth: usize,
    merged: &mut BTreeMap<String, MergedModelInfo>,
) {
    if !root.is_dir() {
        return;
    }
    for entry in WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0
                || !e
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with('.'))
        })
        .flatten()
    {
        if entry.depth() == 0 || !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_model_weight_file(path) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().to_string();
        let subcat = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .unwrap_or_else(|| group.to_string());
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&rel_str)
            .to_string();
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let quant = detect_quant_tag(&name);
        let key = format!("{}/{}", group, rel_str);
        let path_str = path.display().to_string();

        let rec = merged.entry(key).or_insert_with(|| MergedModelInfo {
            category: format!("{}/{}", group, subcat),
            name,
            domain: domain.to_string(),
            hot_path: None,
            warm_path: None,
            size_bytes: size,
            quant,
            extra_tags: vec!["external".to_string(), group.to_string(), subcat],
        });
        if is_hot {
            rec.hot_path = Some(path_str);
        } else {
            rec.warm_path = Some(path_str);
        }
        if size > rec.size_bytes {
            rec.size_bytes = size;
        }
    }
}

fn is_model_weight_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "safetensors" | "gguf" | "ckpt" | "pt" | "pth" | "onnx" | "sft" | "engine"
    )
}

fn detect_quant_tag(name: &str) -> Option<String> {
    let lc = name.to_ascii_lowercase();
    for (needle, tag) in [
        ("nvfp4", "nvfp4"),
        ("w4a8", "w4a8"),
        ("w6a8", "w6a8"),
        ("int4", "int4"),
        ("int8", "int8"),
        ("fp8", "fp8"),
        ("bf16", "bf16"),
        ("fp16", "fp16"),
        ("fp32", "fp32"),
        ("fitq", "fitq"),
        ("awq", "awq"),
        ("q8_0", "q8_0"),
        ("q6_k", "q6_k"),
        ("q5_k", "q5_k"),
        ("q4_k", "q4_k"),
        (".gguf", "gguf"),
    ] {
        if lc.contains(needle) {
            return Some(tag.to_string());
        }
    }
    None
}

fn read_sorted_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let rd = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?;
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn extract_dir_summary(dir: &Path) -> String {
    for candidate in ["README.md", "CLAUDE.md", "AGENTS.md"] {
        let p = dir.join(candidate);
        if p.is_file() {
            if let Some(line) = read_first_summary_line(&p) {
                return line;
            }
        }
    }
    String::new()
}

fn read_first_summary_line(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 2048];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);

    let mut in_fence = false;
    let mut heading_fallback: Option<String> = None;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("<!--")
            || trimmed.starts_with("---")
            || trimmed.starts_with("===")
            || trimmed.starts_with("![")
            || trimmed.starts_with("[![")
            || trimmed.starts_with('|')
        {
            continue;
        }
        if trimmed.starts_with('#') {
            if heading_fallback.is_none() {
                let clean = sanitize_text(trimmed.trim_start_matches('#').trim());
                if !clean.is_empty() {
                    heading_fallback = Some(clean);
                }
            }
            continue;
        }
        let clean = sanitize_text(trimmed.trim_start_matches('>').trim_start_matches('-').trim());
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    heading_fallback
}

fn sanitize_text(input: &str) -> String {
    let replaced = input
        .replace(['\u{00B7}', '|'], "/")
        .replace(['\r', '\n', '\t'], " ");
    let collapsed: String = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = collapsed.replace("**", "").replace('`', "");
    truncate_chars(&stripped, 120)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{}...", prefix.trim_end())
}

fn normalize_path_str(p: &str) -> String {
    crate::fs_utils::normalize_path_key(p)
}

fn compute_counts(entries: &[CatalogEntry]) -> CatalogCounts {
    let mut c = CatalogCounts {
        total: entries.len(),
        ..CatalogCounts::default()
    };
    for e in entries {
        match e.kind {
            CatalogKind::Code => c.code += 1,
            CatalogKind::Workspace => c.workspace += 1,
            CatalogKind::Dataset => c.dataset += 1,
            CatalogKind::Model => c.model += 1,
            CatalogKind::Archive => c.archive += 1,
            CatalogKind::Asset => c.asset += 1,
            CatalogKind::Component => c.component += 1,
            CatalogKind::Repo => c.repo += 1,
            CatalogKind::Runtime => c.runtime += 1,
            CatalogKind::Installer => c.installer += 1,
        }
    }
    c
}

fn build_storage_slots(ctx: &RuntimeContext) -> Vec<StorageSlotEntry> {
    let w = ctx.warm_root.display().to_string();
    let h = ctx.hot_root.display().to_string();
    let domain_list = ctx
        .domains()
        .iter()
        .map(|d| format!("{}/", d.as_str()))
        .collect::<Vec<_>>()
        .join(", ");

    let mut slots = vec![
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/code", w),
            role: "code".to_string(),
            purpose: "Managed Git code repositories and configured project trees".to_string(),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/work", w),
            role: "work".to_string(),
            purpose: format!("Warm project data workspaces ({})", domain_list),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/shared", w),
            role: "shared".to_string(),
            purpose: "Registry SSOT, datasets (restricted/public/personal), models, envs, components, installers".to_string(),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/repos", w),
            role: "repos".to_string(),
            purpose: "Topic-flat read-only external reference Git repos indexed by INDEX.tsv (dcue repo)".to_string(),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/runtime/agents", w),
            role: "runtime".to_string(),
            purpose: "Persistent agent runtime state (chmod 700)".to_string(),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/archive", w),
            role: "archive".to_string(),
            purpose: "Cold local archives (restricted zones are metadata-only)".to_string(),
        },
        StorageSlotEntry {
            root: w.clone(),
            path: format!("{}/tmp", w),
            role: "tmp".to_string(),
            purpose: "Default persistent agent temp directory".to_string(),
        },
    ];

    if h != w {
        slots.extend([
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/work", h),
                role: "work".to_string(),
                purpose: format!("Hot active project data workspaces ({})", domain_list),
            },
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/shared", h),
                role: "shared".to_string(),
                purpose: "Hot shared models, fast-load envs, active dataset subsets".to_string(),
            },
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/runtime", h),
                role: "runtime".to_string(),
                purpose: "Hot local engines and worker runtimes".to_string(),
            },
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/cache", h),
                role: "cache".to_string(),
                purpose: "Rebuildable caches only".to_string(),
            },
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/tmp", h),
                role: "tmp".to_string(),
                purpose: "Speed-sensitive persistent agent temp directory".to_string(),
            },
            StorageSlotEntry {
                root: h.clone(),
                path: format!("{}/cargo-target", h),
                role: "live-exception".to_string(),
                purpose: format!(
                    "Shared Rust CARGO_TARGET_DIR cache ({} GiB cap, {}d auto-GC)",
                    ctx.policy.budgets.cargo_target_max_total_gb,
                    ctx.policy.budgets.cargo_target_max_age_days
                ),
            },
        ]);
    }

    slots
}

pub fn render_catalog_markdown(doc: &CatalogDocument) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Unified Local Catalog (`{}` and `{}`)\n\n",
        doc.warm_root, doc.hot_root
    ));
    out.push_str(&format!(
        "> **Do NOT run `find {}` or `find {}` to discover projects or assets.**\n",
        doc.warm_root, doc.hot_root
    ));
    out.push_str("> Query this catalog in `<10ms` via:\n");
    out.push_str("> - `dcue find <keyword>` (or `dcue catalog search <keyword> [--kind ...] [--domain ...]`)\n");
    out.push_str("> - `dcue catalog list [--kind code|workspace|dataset|model|archive|asset|component|repo|runtime|installer] [--domain ...]`\n");
    out.push_str("> - `dcue path <domain>/<project_id> [--tier hot|warm] [--slot inputs|runs|deliverables|scratch|cache]`\n");
    out.push_str("> - Refresh after adding projects or assets: `dcue catalog build --apply`\n\n");
    out.push_str(&format!(
        "- Generated: `{}` (schema v{})\n- Totals: **{}** entries (`code: {}`, `workspace: {}`, `dataset: {}`, `model: {}`, `archive: {}`, `asset: {}`, `component: {}`, `repo: {}`, `runtime: {}`, `installer: {}`)\n- Machine-readable JSON: `{}/{}`\n\n",
        doc.generated_at,
        doc.schema_version,
        doc.counts.total,
        doc.counts.code,
        doc.counts.workspace,
        doc.counts.dataset,
        doc.counts.model,
        doc.counts.archive,
        doc.counts.asset,
        doc.counts.component,
        doc.counts.repo,
        doc.counts.runtime,
        doc.counts.installer,
        doc.registry_dir,
        CATALOG_JSON_FILENAME,
    ));

    out.push_str("## 1. Storage Slot Map\n\n");
    out.push_str("| Root | Path | Role | Purpose |\n|---|---|---|---|\n");
    for s in &doc.storage_slots {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | {} |\n",
            s.root, s.path, s.role, s.purpose
        ));
    }
    out.push('\n');

    out.push_str("## 2. Managed Project Data Workspaces (`work/`)\n\n");
    out.push_str("| Domain | ID | Tier | Primary Path | Code Repo | Notes |\n|---|---|---|---|---|---|\n");
    for e in doc.entries.iter().filter(|e| e.kind == CatalogKind::Workspace) {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` | {} | {} |\n",
            e.domain,
            e.name,
            e.category,
            e.primary_path,
            e.code_path
                .as_deref()
                .map(|p| format!("`{}`", p))
                .unwrap_or_else(|| "-".to_string()),
            e.summary
        ));
    }
    out.push('\n');

    out.push_str("## 3. Shared Datasets, Assets & Installers (`shared/`)\n\n");
    out.push_str("| Kind | Category | ID | Hot Path | Warm Path | Notes |\n|---|---|---|---|---|---|\n");
    for e in doc.entries.iter().filter(|e| {
        matches!(
            e.kind,
            CatalogKind::Dataset | CatalogKind::Asset | CatalogKind::Installer
        )
    }) {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | {} | {} | {} |\n",
            e.kind,
            e.category,
            e.name,
            e.hot_path
                .as_deref()
                .map(|p| format!("`{}`", p))
                .unwrap_or_else(|| "-".to_string()),
            e.warm_path
                .as_deref()
                .map(|p| format!("`{}`", p))
                .unwrap_or_else(|| "-".to_string()),
            e.summary
        ));
    }
    out.push('\n');

    out.push_str("## 4. Local Archives (`archive/`)\n\n");
    out.push_str("| Zone | Domain | Archive | Path | Notes |\n|---|---|---|---|---|\n");
    for e in doc.entries.iter().filter(|e| e.kind == CatalogKind::Archive) {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` | {} |\n",
            e.category, e.domain, e.name, e.primary_path, e.summary
        ));
    }
    out.push('\n');

    out.push_str("## 5. Local Model Weights & Packages (`shared/models/`)\n\n");
    out.push_str("| Category | Model | Tier / Quant / Size | Hot Path | Warm Path |\n|---|---|---|---|---|\n");
    for e in doc.entries.iter().filter(|e| e.kind == CatalogKind::Model) {
        out.push_str(&format!(
            "| `{}` | `{}` | {} | {} | {} |\n",
            e.category,
            e.name,
            e.summary,
            e.hot_path
                .as_deref()
                .map(|p| format!("`{}`", p))
                .unwrap_or_else(|| "-".to_string()),
            e.warm_path
                .as_deref()
                .map(|p| format!("`{}`", p))
                .unwrap_or_else(|| "-".to_string()),
        ));
    }
    out.push('\n');

    out.push_str("## 6. Reusable Components (`components/`) & Local Runtimes (`runtime/`)\n\n");
    out.push_str("| Kind | Domain | Category | Name | Path | Summary |\n|---|---|---|---|---|---|\n");
    for e in doc
        .entries
        .iter()
        .filter(|e| matches!(e.kind, CatalogKind::Component | CatalogKind::Runtime))
    {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` | `{}` | {} |\n",
            e.kind, e.domain, e.category, e.name, e.primary_path, e.summary
        ));
    }
    out.push('\n');

    out.push_str("## 7. Code Projects\n\n");
    let code_domains: BTreeSet<&str> = doc
        .entries
        .iter()
        .filter(|e| e.kind == CatalogKind::Code)
        .map(|e| e.domain.as_str())
        .collect();
    for dom in code_domains {
        out.push_str(&format!("### Domain: `{}`\n\n", dom));
        out.push_str("| Category | Project | Path | Linked Work Data | Summary |\n|---|---|---|---|---|\n");
        for e in doc
            .entries
            .iter()
            .filter(|e| e.kind == CatalogKind::Code && e.domain == dom)
        {
            let linked = format_linked_work(e);
            out.push_str(&format!(
                "| `{}` | `{}` | `{}` | {} | {} |\n",
                e.category, e.name, e.primary_path, linked, e.summary
            ));
        }
        out.push('\n');
    }

    out.push_str("## 8. External Reference Repositories (`repos/`)\n\n");
    out.push_str("| Topic | Scope | Name | Path | Details |\n|---|---|---|---|---|\n");
    for e in doc.entries.iter().filter(|e| e.kind == CatalogKind::Repo) {
        out.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` | {} |\n",
            e.category, e.domain, e.name, e.primary_path, e.summary
        ));
    }

    out
}

fn format_linked_work(e: &CatalogEntry) -> String {
    match (&e.hot_path, &e.warm_path) {
        (Some(h), Some(w)) => format!("`{}` / `{}`", h, w),
        (Some(h), None) => format!("`{}`", h),
        (None, Some(w)) => format!("`{}`", w),
        (None, None) => "-".to_string(),
    }
}

pub fn print_catalog_build_report(report: &CatalogBuildReport, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report.catalog)?);
        return Ok(());
    }
    let c = &report.catalog.counts;
    println!(
        "=== dcue catalog build ({}) ===",
        if report.applied { "APPLIED" } else { "DRY-RUN" }
    );
    println!(
        "Indexed {} entries: code={} workspace={} dataset={} model={} archive={} asset={} component={} repo={} runtime={} installer={}",
        c.total,
        c.code,
        c.workspace,
        c.dataset,
        c.model,
        c.archive,
        c.asset,
        c.component,
        c.repo,
        c.runtime,
        c.installer
    );
    if report.applied {
        println!("Wrote JSON: {}", report.json_path.display());
        println!("Wrote Markdown: {}", report.md_path.display());
    } else {
        println!(
            "Dry-run only. Re-run with `--apply` to write {} and {}",
            report.json_path.display(),
            report.md_path.display()
        );
    }
    Ok(())
}

pub fn print_catalog_query_result(
    res: &CatalogQueryResult,
    json_output: bool,
    query: Option<&str>,
) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(&res.matches)?);
        return Ok(());
    }

    if res.matches.is_empty() {
        if let Some(q) = query {
            println!(
                "No catalog matches for '{}' (searched {} entries; refresh with `dcue catalog build --apply`)",
                q, res.total_entries
            );
        } else {
            println!("No catalog entries matched the filter.");
        }
        return Ok(());
    }

    let source = if res.loaded_from_cache {
        "catalog.json"
    } else {
        "live-scan (run `dcue catalog build --apply` to persist)"
    };
    if let Some(q) = query {
        println!(
            "=== dcue catalog search '{}' ({} match(es) / {} total, source={}) ===",
            q,
            res.matches.len(),
            res.total_entries,
            source
        );
    } else {
        println!(
            "=== dcue catalog list ({} shown / {} total, source={}) ===",
            res.matches.len(),
            res.total_entries,
            source
        );
    }
    println!("KIND\tDOMAIN\tCATEGORY\tNAME\tPATH\tSUMMARY");
    for e in &res.matches {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            e.kind, e.domain, e.category, e.name, e.primary_path, e.summary
        );
    }
    Ok(())
}
