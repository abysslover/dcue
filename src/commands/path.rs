use crate::registry::{find_project, load_domain_registry, RuntimeContext};
use crate::schema::{parse_project_ref, Slot, Tier};
use anyhow::{bail, Result};
use std::path::PathBuf;

pub fn resolve_project_path(
    ctx: &RuntimeContext,
    project_ref: &str,
    tier: Option<Tier>,
    slot: Option<Slot>,
) -> Result<PathBuf> {
    let (domain, project_id) = parse_project_ref(project_ref)?;
    let reg = load_domain_registry(&ctx.registry_dir, &domain)?;
    let entry = find_project(&reg, &project_id);

    let base = match tier {
        Some(Tier::Hot) => {
            if let Some(p) = entry.and_then(|e| e.hot_path.as_deref()) {
                PathBuf::from(p)
            } else {
                let candidate = ctx.project_hot_path(&domain, &project_id);
                if entry.is_some() || candidate.exists() {
                    candidate
                } else {
                    bail!(
                        "project '{}/{}' is not registered and hot path {} does not exist (run `dcue init {} {} --tier hot --apply`)",
                        domain,
                        project_id,
                        candidate.display(),
                        domain,
                        project_id
                    );
                }
            }
        }
        Some(Tier::Warm) => {
            if let Some(p) = entry.and_then(|e| e.warm_path.as_deref()) {
                PathBuf::from(p)
            } else {
                let candidate = ctx.project_warm_path(&domain, &project_id);
                if entry.is_some() || candidate.exists() {
                    candidate
                } else {
                    bail!(
                        "project '{}/{}' is not registered and warm path {} does not exist (run `dcue init {} {} --tier warm --apply`)",
                        domain,
                        project_id,
                        candidate.display(),
                        domain,
                        project_id
                    );
                }
            }
        }
        Some(Tier::Both) | Some(Tier::Cold) => {
            bail!("--tier for `dcue path` must be 'hot' or 'warm'");
        }
        None => {
            if let Some(e) = entry {
                if let Some(hp) = &e.hot_path {
                    PathBuf::from(hp)
                } else if let Some(wp) = &e.warm_path {
                    PathBuf::from(wp)
                } else {
                    bail!(
                        "project '{}/{}' has neither hot_path nor warm_path configured (tier={})",
                        domain,
                        project_id,
                        e.tier
                    );
                }
            } else {
                let hot_cand = ctx.project_hot_path(&domain, &project_id);
                let warm_cand = ctx.project_warm_path(&domain, &project_id);
                if hot_cand.exists() {
                    hot_cand
                } else if warm_cand.exists() {
                    warm_cand
                } else {
                    bail!(
                        "project '{}/{}' is not registered in {}.toml (run `dcue init {} {} --apply`)",
                        domain,
                        project_id,
                        domain,
                        domain,
                        project_id
                    );
                }
            }
        }
    };

    let full = match slot {
        Some(s) => base.join(s.as_str()),
        None => base,
    };

    // Return canonical path if it exists on disk, else clean joined path
    Ok(full.canonicalize().unwrap_or(full))
}
