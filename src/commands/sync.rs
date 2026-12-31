use crate::registry::{
    find_project, load_domain_registry, load_manifest, save_domain_registry, save_manifest,
    upsert_project, RuntimeContext,
};
use crate::schema::{Domain, ProjectEntry, ProjectManifest, Tier};
use anyhow::Result;
use chrono::Utc;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct SyncAction {
    pub domain: Domain,
    pub project_id: String,
    pub action: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub applied: bool,
    pub actions: Vec<SyncAction>,
}

pub fn run_sync(ctx: &RuntimeContext, apply: bool) -> Result<SyncReport> {
    let mut report = SyncReport {
        applied: apply,
        actions: Vec::new(),
    };

    for domain in ctx.domains() {
        let mut reg = load_domain_registry(&ctx.registry_dir, &domain)?;
        let mut reg_dirty = false;
        let mut seen_ids: HashSet<String> = HashSet::new();

        // 1. Scan depth-1 of <hot|warm>/work/<domain>/* for manifests
        let mut discovered: Vec<(String, String, ProjectManifest)> = Vec::new();
        for (tier_label, base) in [
            ("hot", ctx.hot_root.join("work").join(domain.as_str())),
            ("warm", ctx.warm_root.join("work").join(domain.as_str())),
        ] {
            if !base.exists() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&base) else {
                continue;
            };
            for ent in entries.flatten() {
                let path = ent.path();
                if !path.is_dir() {
                    continue;
                }
                let manifest_path = path.join("manifest.toml");
                if manifest_path.exists() {
                    if let Ok(m) = load_manifest(&path) {
                        if m.domain == domain {
                            discovered.push((
                                tier_label.to_string(),
                                path.to_string_lossy().to_string(),
                                m,
                            ));
                        }
                    }
                }
            }
        }

        // Reconcile discovered manifests against central registry
        for (tier_label, dir_str, mut manifest) in discovered {
            seen_ids.insert(manifest.id.clone());
            if tier_label == "hot" && manifest.hot_path.is_none() {
                manifest.hot_path = Some(dir_str.clone());
            } else if tier_label == "warm" && manifest.warm_path.is_none() {
                manifest.warm_path = Some(dir_str.clone());
            }

            if let Some(central) = find_project(&reg, &manifest.id).cloned() {
                let mut merged = central.clone();
                let manifest_newer = manifest.updated_at > central.updated_at;
                let mut central_changed = false;
                let mut manifest_changed = false;

                // Ensure tier path is recorded on both sides
                if tier_label == "hot" && merged.hot_path.as_deref() != Some(&dir_str) {
                    merged.hot_path = Some(dir_str.clone());
                    central_changed = true;
                }
                if tier_label == "warm" && merged.warm_path.as_deref() != Some(&dir_str) {
                    merged.warm_path = Some(dir_str.clone());
                    central_changed = true;
                }
                if merged.hot_path.is_some() && merged.warm_path.is_some() && merged.tier != Tier::Both
                {
                    merged.tier = Tier::Both;
                    central_changed = true;
                }

                let fields_differ = central.status != manifest.status
                    || central.code_repo != manifest.code_repo
                    || central.compat_symlink != manifest.compat_symlink
                    || central.archive_target != manifest.archive_target
                    || central.dataset_refs != manifest.dataset_refs
                    || central.sensitivity != manifest.sensitivity
                    || central.layout != manifest.layout
                    || central.archive_slot != manifest.archive_slot
                    || central.permissions != manifest.permissions
                    || central.permanent_retention != manifest.permanent_retention
                    || central.auto_delete != manifest.auto_delete
                    || central.retention_cap != manifest.retention_cap
                    || central.external_upload != manifest.external_upload
                    || central.notes != manifest.notes;

                if fields_differ {
                    if manifest_newer {
                        merged.status = manifest.status;
                        merged.code_repo = manifest.code_repo.clone();
                        merged.compat_symlink = manifest.compat_symlink.clone();
                        merged.archive_target = manifest.archive_target.clone();
                        merged.dataset_refs = manifest.dataset_refs.clone();
                        merged.sensitivity = manifest.sensitivity.clone();
                        merged.layout = manifest.layout.clone();
                        merged.archive_slot = manifest.archive_slot.clone();
                        merged.permissions = manifest.permissions.clone();
                        merged.permanent_retention = manifest.permanent_retention;
                        merged.auto_delete = manifest.auto_delete;
                        merged.retention_cap = manifest.retention_cap.clone();
                        merged.external_upload = manifest.external_upload;
                        merged.notes = manifest.notes.clone();
                        merged.updated_at = manifest.updated_at.clone();
                        central_changed = true;
                    } else {
                        manifest_changed = true;
                    }
                }

                if central_changed {
                    report.actions.push(SyncAction {
                        domain: domain.clone(),
                        project_id: merged.id.clone(),
                        action: "update_registry".to_string(),
                        detail: format!(
                            "syncing newer folder manifest ({}) -> {}.toml",
                            dir_str, domain
                        ),
                    });
                    if apply {
                        upsert_project(&mut reg, merged.clone());
                        reg_dirty = true;
                    }
                }

                let desired_manifest = ProjectManifest::from(&merged);
                if manifest_changed || desired_manifest != manifest {
                    report.actions.push(SyncAction {
                        domain: domain.clone(),
                        project_id: merged.id.clone(),
                        action: "update_manifest".to_string(),
                        detail: format!("syncing {}.toml -> {}/manifest.toml", domain, dir_str),
                    });
                    if apply {
                        save_manifest(Path::new(&dir_str), &desired_manifest)?;
                    }
                }
            } else {
                // Missing from central registry -> register it
                let mut entry = manifest.to_entry();
                if entry.updated_at.is_empty() {
                    entry.updated_at = Utc::now().to_rfc3339();
                }
                if entry.created_at.is_empty() {
                    entry.created_at = entry.updated_at.clone();
                }
                report.actions.push(SyncAction {
                    domain: domain.clone(),
                    project_id: entry.id.clone(),
                    action: "add_to_registry".to_string(),
                    detail: format!(
                        "adding unmanaged folder manifest ({}) to {}.toml",
                        dir_str, domain
                    ),
                });
                if apply {
                    upsert_project(&mut reg, entry);
                    reg_dirty = true;
                }
            }
        }

        // 2. For registered projects whose folder exists on disk without manifest.toml, create it
        let current_projects: Vec<ProjectEntry> = reg.projects.clone();
        for proj in &current_projects {
            for p_str in [&proj.hot_path, &proj.warm_path].into_iter().flatten() {
                let p = Path::new(p_str);
                if p.exists() && !p.join("manifest.toml").exists() {
                    report.actions.push(SyncAction {
                        domain: domain.clone(),
                        project_id: proj.id.clone(),
                        action: "create_manifest".to_string(),
                        detail: format!(
                            "writing missing {}/manifest.toml from {}.toml",
                            p.display(),
                            domain
                        ),
                    });
                    if apply {
                        let manifest = ProjectManifest::from(proj);
                        save_manifest(p, &manifest)?;
                    }
                }
            }
        }

        if apply && reg_dirty {
            save_domain_registry(&ctx.registry_dir, &reg)?;
        }
    }

    Ok(report)
}

pub fn print_sync_report(report: &SyncReport) {
    let mode = if report.applied { "APPLIED" } else { "DRY-RUN" };
    println!("[{}] dcue sync", mode);
    if report.actions.is_empty() {
        println!("No drift detected between central registry and folder manifests.");
        return;
    }
    for act in &report.actions {
        println!(
            "  [{:<15}] {}/{}: {}",
            act.action, act.domain, act.project_id, act.detail
        );
    }
    if !report.applied {
        println!(
            "{} action(s) planned. Re-run with --apply to execute.",
            report.actions.len()
        );
    }
}
