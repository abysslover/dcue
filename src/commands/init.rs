use crate::commands::archive::{format_remote_target, lookup_remote_base};
use crate::registry::{
    find_project, load_domain_registry, save_domain_registry, save_manifest, upsert_project,
    RuntimeContext,
};
use crate::schema::{
    validate_project_id, Domain, ProjectEntry, ProjectManifest, ProjectStatus, Sensitivity, Tier,
    STANDARD_SLOTS,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
fn create_path_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_path_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub domain: Domain,
    pub project_id: String,
    pub code_repo: Option<PathBuf>,
    pub tier: Tier,
    pub sensitivity: Option<Sensitivity>,
    pub archive_target: Option<String>,
    pub notes: Option<String>,
    pub adopt: Option<PathBuf>,
    pub compat_symlink: bool,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct InitReport {
    pub applied: bool,
    pub entry: ProjectEntry,
    pub adopt_move: Option<(PathBuf, PathBuf)>,
    pub dirs_to_create: Vec<PathBuf>,
    pub manifests_to_write: Vec<PathBuf>,
    pub symlinks_to_create: Vec<(PathBuf, PathBuf)>,
    pub registry_file: PathBuf,
}

pub fn default_archive_target(
    ctx: &RuntimeContext,
    domain: &Domain,
    sensitivity: Option<&Sensitivity>,
    project_id: &str,
) -> Option<String> {
    let high_governance = ctx.is_restricted_sensitivity(sensitivity);
    let base = lookup_remote_base(ctx, domain, sensitivity, high_governance)?;
    Some(format_remote_target(base, domain, project_id, None))
}

fn default_sensitivity_for_domain(domain: &Domain) -> Sensitivity {
    let label = match domain.as_str() {
        "personal" => "personal",
        "sandbox" => "sandbox",
        _ => "general",
    };
    Sensitivity::parse(label).expect("built-in sensitivity slug is valid")
}

pub fn run_init(ctx: &RuntimeContext, opts: &InitOptions) -> Result<InitReport> {
    validate_project_id(&opts.project_id)?;

    if matches!(opts.tier, Tier::Cold) {
        bail!("cannot initialize a project directly in 'cold' tier; choose hot, warm, or both");
    }
    if opts.compat_symlink && opts.adopt.is_none() {
        bail!("--compat-symlink requires --adopt <existing_path>");
    }

    let mut adopt_move: Option<(PathBuf, PathBuf)> = None;
    let mut compat_link_recorded: Option<String> = None;
    let mut symlinks_to_create: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut dirs_to_create: Vec<PathBuf> = Vec::new();
    let mut manifests_to_write: Vec<PathBuf> = Vec::new();

    let (hot_path, warm_path, create_slots_roots) = if let Some(adopt_src) = &opts.adopt {
        if matches!(opts.tier, Tier::Both) {
            bail!("--adopt requires a single tier (--tier hot or --tier warm)");
        }
        if !adopt_src.exists() {
            bail!("--adopt path does not exist: {}", adopt_src.display());
        }
        if !adopt_src.is_dir() {
            bail!("--adopt path is not a directory: {}", adopt_src.display());
        }
        let src_canon = adopt_src
            .canonicalize()
            .unwrap_or_else(|_| adopt_src.clone());

        let canonical_target = match opts.tier {
            Tier::Hot => ctx.project_hot_path(&opts.domain, &opts.project_id),
            Tier::Warm => ctx.project_warm_path(&opts.domain, &opts.project_id),
            _ => unreachable!(),
        };

        let final_root = if opts.compat_symlink && src_canon != canonical_target {
            if canonical_target.exists() {
                bail!(
                    "refusing to relocate --adopt source {} onto already-existing target {}",
                    src_canon.display(),
                    canonical_target.display()
                );
            }
            adopt_move = Some((src_canon.clone(), canonical_target.clone()));
            compat_link_recorded = Some(src_canon.to_string_lossy().to_string());
            symlinks_to_create.push((src_canon.clone(), canonical_target.clone()));
            canonical_target
        } else {
            if opts.compat_symlink {
                compat_link_recorded = Some(src_canon.to_string_lossy().to_string());
            }
            src_canon
        };

        let (hp, wp) = match opts.tier {
            Tier::Hot => (Some(final_root.clone()), None),
            Tier::Warm => (None, Some(final_root.clone())),
            _ => unreachable!(),
        };
        let slot_roots = if adopt_move.is_some() {
            vec![final_root]
        } else {
            Vec::new()
        };
        (hp, wp, slot_roots)
    } else {
        let want_hot = matches!(opts.tier, Tier::Hot | Tier::Both);
        let want_warm = matches!(opts.tier, Tier::Warm | Tier::Both);

        let hp = if want_hot {
            Some(ctx.project_hot_path(&opts.domain, &opts.project_id))
        } else {
            None
        };
        let wp = if want_warm {
            Some(ctx.project_warm_path(&opts.domain, &opts.project_id))
        } else {
            None
        };
        let slot_roots = [hp.as_ref(), wp.as_ref()]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        (hp, wp, slot_roots)
    };

    let code_repo_str = match &opts.code_repo {
        Some(p) => {
            if p.exists() {
                Some(
                    p.canonicalize()
                        .unwrap_or_else(|_| p.clone())
                        .to_string_lossy()
                        .to_string(),
                )
            } else {
                Some(p.to_string_lossy().to_string())
            }
        }
        None => None,
    };

    let mut reg = load_domain_registry(&ctx.registry_dir, &opts.domain)?;
    let now = Utc::now().to_rfc3339();
    let existing = find_project(&reg, &opts.project_id).cloned();

    let created_at = existing
        .as_ref()
        .map(|e| e.created_at.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| now.clone());

    let sensitivity = opts
        .sensitivity
        .clone()
        .or_else(|| Some(default_sensitivity_for_domain(&opts.domain)));

    let archive_target = opts
        .archive_target
        .clone()
        .or_else(|| existing.as_ref().and_then(|e| e.archive_target.clone()))
        .or_else(|| {
            default_archive_target(ctx, &opts.domain, sensitivity.as_ref(), &opts.project_id)
        });

    let entry = ProjectEntry {
        id: opts.project_id.clone(),
        domain: opts.domain.clone(),
        status: existing
            .as_ref()
            .map(|e| e.status)
            .unwrap_or(ProjectStatus::Active),
        tier: opts.tier,
        hot_path: hot_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| existing.as_ref().and_then(|e| e.hot_path.clone())),
        warm_path: warm_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| existing.as_ref().and_then(|e| e.warm_path.clone())),
        code_repo: code_repo_str.or_else(|| existing.as_ref().and_then(|e| e.code_repo.clone())),
        compat_symlink: compat_link_recorded
            .or_else(|| existing.as_ref().and_then(|e| e.compat_symlink.clone())),
        dataset_refs: existing
            .as_ref()
            .map(|e| e.dataset_refs.clone())
            .unwrap_or_default(),
        archive_target,
        sensitivity,
        layout: existing.as_ref().and_then(|e| e.layout.clone()),
        archive_slot: existing.as_ref().and_then(|e| e.archive_slot.clone()),
        permissions: existing.as_ref().and_then(|e| e.permissions.clone()),
        permanent_retention: existing.as_ref().and_then(|e| e.permanent_retention),
        auto_delete: existing.as_ref().and_then(|e| e.auto_delete),
        retention_cap: existing.as_ref().and_then(|e| e.retention_cap.clone()),
        external_upload: existing.as_ref().and_then(|e| e.external_upload),
        created_at,
        updated_at: now,
        notes: opts
            .notes
            .clone()
            .or_else(|| existing.as_ref().and_then(|e| e.notes.clone())),
    };

    for root in &create_slots_roots {
        if !root.exists() && adopt_move.is_none() {
            dirs_to_create.push(root.clone());
        }
        for slot in STANDARD_SLOTS {
            let slot_dir = root.join(slot);
            if !slot_dir.exists() {
                dirs_to_create.push(slot_dir);
            }
        }
    }
    for root in [hot_path.as_ref(), warm_path.as_ref()].into_iter().flatten() {
        manifests_to_write.push(root.join("manifest.toml"));
    }

    if let Some(repo) = &opts.code_repo {
        let cache_dir = repo.join(".cache");
        if let Some(hp) = &hot_path {
            symlinks_to_create.push((cache_dir.join("data-hot"), hp.clone()));
        }
        if let Some(wp) = &warm_path {
            symlinks_to_create.push((cache_dir.join("data-warm"), wp.clone()));
        }
    }

    let registry_file = ctx.domain_file(&opts.domain);

    if opts.apply {
        if let Some((src, dst)) = &adopt_move {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create adopt destination parent {}",
                        parent.display()
                    )
                })?;
            }
            fs::rename(src, dst).with_context(|| {
                format!(
                    "failed to relocate adopted directory {} -> {} (must be on same filesystem)",
                    src.display(),
                    dst.display()
                )
            })?;
        }

        for dir in &dirs_to_create {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
        }
        let manifest = ProjectManifest::from(&entry);
        for root in [hot_path.as_ref(), warm_path.as_ref()].into_iter().flatten() {
            save_manifest(root, &manifest)?;
        }
        upsert_project(&mut reg, entry.clone());
        save_domain_registry(&ctx.registry_dir, &reg)?;

        for (link_path, target) in &symlinks_to_create {
            ensure_symlink(link_path, target)?;
        }
    }

    Ok(InitReport {
        applied: opts.apply,
        entry,
        adopt_move,
        dirs_to_create,
        manifests_to_write,
        symlinks_to_create,
        registry_file,
    })
}

pub fn ensure_symlink(link_path: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create symlink parent {}", parent.display()))?;
    }
    if link_path.symlink_metadata().is_ok() {
        if link_path.is_symlink() {
            fs::remove_file(link_path)
                .with_context(|| format!("failed to replace symlink {}", link_path.display()))?;
        } else {
            bail!(
                "refusing to overwrite non-symlink path {}",
                link_path.display()
            );
        }
    }
    create_path_symlink(target, link_path).with_context(|| {
        format!(
            "failed to create symlink {} -> {}",
            link_path.display(),
            target.display()
        )
    })?;
    Ok(())
}

pub fn print_init_report(report: &InitReport) {
    let mode = if report.applied { "APPLIED" } else { "DRY-RUN" };
    println!(
        "[{}] dcue init {}/{} (tier={})",
        mode, report.entry.domain, report.entry.id, report.entry.tier
    );
    if let Some((src, dst)) = &report.adopt_move {
        println!("  mv       {} -> {}", src.display(), dst.display());
    }
    for d in &report.dirs_to_create {
        println!("  mkdir -p {}", d.display());
    }
    for m in &report.manifests_to_write {
        println!("  write    {}", m.display());
    }
    println!("  register {}", report.registry_file.display());
    for (link, target) in &report.symlinks_to_create {
        println!("  symlink  {} -> {}", link.display(), target.display());
    }
    if !report.applied {
        println!("No changes made. Re-run with --apply to execute.");
    }
}
