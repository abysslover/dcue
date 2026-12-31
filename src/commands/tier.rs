use crate::commands::init::ensure_symlink;
use crate::fs_utils::throttled_command;
use crate::registry::{
    find_project, load_domain_registry, save_domain_registry, save_manifest, upsert_project,
    RuntimeContext,
};
use crate::schema::{parse_project_ref, ProjectManifest, Tier};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct TierMoveOptions {
    pub project_ref: String,
    pub target_tier: Tier,
    pub remove_source: bool,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct TierMoveReport {
    pub applied: bool,
    pub source_path: PathBuf,
    pub dest_path: PathBuf,
    pub rsync_command_display: String,
    pub verified: bool,
    pub source_removed: bool,
}

pub fn run_tier_move(ctx: &RuntimeContext, opts: &TierMoveOptions) -> Result<TierMoveReport> {
    if !matches!(opts.target_tier, Tier::Hot | Tier::Warm) {
        bail!("--to must be 'hot' or 'warm'");
    }
    let (domain, project_id) = parse_project_ref(&opts.project_ref)?;
    let mut reg = load_domain_registry(&ctx.registry_dir, &domain)?;
    let mut entry = find_project(&reg, &project_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("project '{}/{}' is not registered in {}.toml", domain, project_id, domain))?;

    let (source_path, dest_path) = match opts.target_tier {
        Tier::Warm => {
            let src = entry
                .hot_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| ctx.project_hot_path(&domain, &project_id));
            let dst = ctx.project_warm_path(&domain, &project_id);
            (src, dst)
        }
        Tier::Hot => {
            let src = entry
                .warm_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| ctx.project_warm_path(&domain, &project_id));
            let dst = ctx.project_hot_path(&domain, &project_id);
            (src, dst)
        }
        _ => unreachable!(),
    };

    if !source_path.exists() {
        bail!("source project directory does not exist: {}", source_path.display());
    }
    if source_path == dest_path {
        bail!("source and destination paths are identical: {}", source_path.display());
    }

    let bwlimit = format!("--bwlimit={}", ctx.policy.io.rsync_bwlimit_kbps);
    let src_slash = format!("{}/", source_path.display());
    let dst_slash = format!("{}/", dest_path.display());
    let rsync_command_display = format!(
        "nice -n {} ionice -c {} rsync -aHAX {} {} {}",
        ctx.policy.io.nice, ctx.policy.io.ionice_class, bwlimit, src_slash, dst_slash
    );

    let mut verified = false;
    let mut source_removed = false;

    if opts.apply {
        fs::create_dir_all(&dest_path)
            .with_context(|| format!("failed to create destination {}", dest_path.display()))?;

        // 1. Throttled rsync transfer
        let transfer = throttled_command(&ctx.policy.io, "rsync")
            .args(["-aHAX", &bwlimit, &src_slash, &dst_slash])
            .output()
            .context("failed to execute rsync")?;
        if !transfer.status.success() {
            bail!(
                "rsync failed: {}",
                String::from_utf8_lossy(&transfer.stderr).trim()
            );
        }

        // 2. Checksum verification pass (dry-run itemize)
        let check = throttled_command(&ctx.policy.io, "rsync")
            .args([
                "-aHAX",
                "--checksum",
                "--dry-run",
                "--itemize-changes",
                &src_slash,
                &dst_slash,
            ])
            .output()
            .context("failed to execute rsync verification")?;
        if !check.status.success() {
            bail!(
                "rsync verification failed: {}",
                String::from_utf8_lossy(&check.stderr).trim()
            );
        }
        let diff = String::from_utf8_lossy(&check.stdout);
        let real_diffs: Vec<&str> = diff
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with(".d"))
            .collect();
        if !real_diffs.is_empty() {
            bail!(
                "rsync checksum verification detected mismatches ({} item(s)); refusing to update pointers or remove source",
                real_diffs.len()
            );
        }
        verified = true;

        // 3. Update entry, manifest, central registry, and .cache symlinks
        match opts.target_tier {
            Tier::Warm => {
                entry.warm_path = Some(dest_path.to_string_lossy().to_string());
                if opts.remove_source {
                    entry.hot_path = None;
                    entry.tier = Tier::Warm;
                } else {
                    entry.tier = Tier::Both;
                }
            }
            Tier::Hot => {
                entry.hot_path = Some(dest_path.to_string_lossy().to_string());
                if opts.remove_source {
                    entry.warm_path = None;
                    entry.tier = Tier::Hot;
                } else {
                    entry.tier = Tier::Both;
                }
            }
            _ => unreachable!(),
        }
        entry.updated_at = Utc::now().to_rfc3339();

        let manifest = ProjectManifest::from(&entry);
        save_manifest(&dest_path, &manifest)?;
        if !opts.remove_source && source_path.exists() {
            save_manifest(&source_path, &manifest)?;
        }

        upsert_project(&mut reg, entry.clone());
        save_domain_registry(&ctx.registry_dir, &reg)?;

        if let Some(repo) = &entry.code_repo {
            let repo_path = Path::new(repo);
            if repo_path.exists() {
                if let Some(hp) = &entry.hot_path {
                    ensure_symlink(&repo_path.join(".cache/data-hot"), Path::new(hp))?;
                }
                if let Some(wp) = &entry.warm_path {
                    ensure_symlink(&repo_path.join(".cache/data-warm"), Path::new(wp))?;
                }
            }
        }

        if opts.remove_source {
            fs::remove_dir_all(&source_path)
                .with_context(|| format!("failed to remove verified source {}", source_path.display()))?;
            source_removed = true;
        }
    }

    Ok(TierMoveReport {
        applied: opts.apply,
        source_path,
        dest_path,
        rsync_command_display,
        verified,
        source_removed,
    })
}

pub fn print_tier_move_report(report: &TierMoveReport) {
    let mode = if report.applied { "APPLIED" } else { "DRY-RUN" };
    println!("[{}] dcue tier move", mode);
    println!("  source:  {}", report.source_path.display());
    println!("  dest:    {}", report.dest_path.display());
    println!("  command: {}", report.rsync_command_display);
    if report.applied {
        println!(
            "  verified: {} | source_removed: {}",
            report.verified, report.source_removed
        );
    } else {
        println!("No files copied or modified. Re-run with --apply to execute.");
    }
}
