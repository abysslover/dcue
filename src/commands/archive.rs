use crate::fs_utils::{format_bytes, hash_directory_streaming, throttled_command};
use crate::registry::{find_project, load_domain_registry, write_receipt, RuntimeContext};
use crate::schema::{parse_project_ref, ArchiveReceipt, Domain, Sensitivity, SCHEMA_VERSION};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::ValueEnum;
use std::path::PathBuf;

const LARGE_ARCHIVE_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ArchiveSlot {
    Deliverables,
    Runs,
    All,
}

impl ArchiveSlot {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArchiveSlot::Deliverables => "deliverables",
            ArchiveSlot::Runs => "runs",
            ArchiveSlot::All => "all",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveOptions {
    pub project_ref: String,
    pub slot: ArchiveSlot,
    pub remote_override: Option<String>,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct ArchivePlan {
    pub applied: bool,
    pub receipt: ArchiveReceipt,
    pub transfer_command_display: String,
    pub verify_command_display: String,
    pub receipt_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveRoute {
    SshRsync,
    Rclone,
}

/// Returns true when `target` is an SSH rsync destination like `host:/abs/path` or `user@host:/abs/path`.
pub fn is_ssh_rsync_spec(target: &str) -> bool {
    let Some((host, rest)) = target.split_once(':') else {
        return false;
    };
    !host.is_empty()
        && !host.contains('/')
        && !host.chars().any(char::is_whitespace)
        && rest.starts_with('/')
}

pub fn classify_remote_route(target: &str) -> ArchiveRoute {
    if is_ssh_rsync_spec(target) {
        ArchiveRoute::SshRsync
    } else {
        ArchiveRoute::Rclone
    }
}

pub fn format_remote_target(
    base: &str,
    domain: &Domain,
    project_id: &str,
    slot: Option<&str>,
) -> String {
    let trimmed = base.trim();
    if trimmed.ends_with(':') {
        match slot {
            Some(s) => format!("{}{}/{}/{}", trimmed, domain.as_str(), project_id, s),
            None => format!("{}{}/{}", trimmed, domain.as_str(), project_id),
        }
    } else {
        let clean = trimmed.trim_end_matches('/');
        match slot {
            Some(s) => format!("{}/{}/{}/{}", clean, domain.as_str(), project_id, s),
            None => format!("{}/{}/{}", clean, domain.as_str(), project_id),
        }
    }
}

pub fn lookup_remote_base<'a>(
    ctx: &'a RuntimeContext,
    domain: &Domain,
    sensitivity: Option<&Sensitivity>,
    high_governance: bool,
) -> Option<&'a str> {
    let remotes = &ctx.policy.remotes;
    let d = domain.as_str();
    let get_non_empty = |key: &str| -> Option<&'a str> {
        remotes
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };

    if high_governance {
        if let Some(sens) = sensitivity {
            if ctx.is_restricted_sensitivity(Some(sens)) {
                if let Some(v) = get_non_empty(&format!("{}_{}", d, sens.as_str())) {
                    return Some(v);
                }
            }
        }
        if let Some(v) = get_non_empty(&format!("{}_restricted", d)) {
            return Some(v);
        }
        for rs in &ctx.policy.catalog.restricted_sensitivities {
            if let Some(v) = get_non_empty(&format!("{}_{}", d, rs.to_ascii_lowercase())) {
                return Some(v);
            }
        }
        if let Some(v) = get_non_empty(&format!("{}_cold", d)) {
            return Some(v);
        }
    }

    if let Some(sens) = sensitivity {
        if let Some(v) = get_non_empty(&format!("{}_{}", d, sens.as_str())) {
            return Some(v);
        }
    }
    if let Some(v) = get_non_empty(&format!("{}_general", d)) {
        return Some(v);
    }
    get_non_empty(d)
}

pub fn select_archive_route(
    ctx: &RuntimeContext,
    domain: &Domain,
    sensitivity: Option<&Sensitivity>,
    slot: ArchiveSlot,
    total_bytes: u64,
    project_id: &str,
    remote_override: Option<&str>,
) -> Result<(ArchiveRoute, String)> {
    if let Some(ov) = remote_override {
        return Ok((classify_remote_route(ov), ov.to_string()));
    }

    let is_restricted = ctx.is_restricted_sensitivity(sensitivity);
    let is_deliverables = matches!(slot, ArchiveSlot::Deliverables | ArchiveSlot::All);
    let is_large = total_bytes >= LARGE_ARCHIVE_THRESHOLD_BYTES;
    let high_governance = is_restricted || is_deliverables || is_large;

    let Some(base) = lookup_remote_base(ctx, domain, sensitivity, high_governance) else {
        bail!(
            "domain '{}' has no configured cold archive target in policy.toml [remotes]; pass --remote <target> if you explicitly intend to archive",
            domain
        );
    };

    let target = format_remote_target(base, domain, project_id, Some(slot.as_str()));
    Ok((classify_remote_route(&target), target))
}

pub fn run_archive(ctx: &RuntimeContext, opts: &ArchiveOptions) -> Result<ArchivePlan> {
    let (domain, project_id) = parse_project_ref(&opts.project_ref)?;
    let reg = load_domain_registry(&ctx.registry_dir, &domain)?;
    let entry = find_project(&reg, &project_id).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "project '{}/{}' is not registered in {}.toml",
            domain,
            project_id,
            domain
        )
    })?;

    // Prefer warm path for archival if present, else hot path
    let project_root = entry
        .warm_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            entry
                .hot_path
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.exists())
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "neither warm_path nor hot_path exists on disk for '{}/{}'",
                domain,
                project_id
            )
        })?;

    let source_path = match opts.slot {
        ArchiveSlot::Deliverables => project_root.join("deliverables"),
        ArchiveSlot::Runs => project_root.join("runs"),
        ArchiveSlot::All => project_root.clone(),
    };
    if !source_path.exists() {
        bail!(
            "archive source path does not exist: {}",
            source_path.display()
        );
    }

    let (files, total_bytes, aggregate_sha256) = hash_directory_streaming(&source_path)?;

    let (route, remote_target) = select_archive_route(
        ctx,
        &domain,
        entry.sensitivity.as_ref(),
        opts.slot,
        total_bytes,
        &project_id,
        opts.remote_override.as_deref(),
    )?;

    let (transfer_method, verification_method, transfer_cmd_str, verify_cmd_str) = match route {
        ArchiveRoute::SshRsync => {
            let bw = format!("--bwlimit={}", ctx.policy.io.rsync_bwlimit_kbps);
            let host = remote_target
                .split_once(':')
                .map(|(h, _)| h)
                .unwrap_or("remote");
            let t = format!(
                "nice -n {} ionice -c {} rsync -aHAX {} {}/ {}/",
                ctx.policy.io.nice,
                ctx.policy.io.ionice_class,
                bw,
                source_path.display(),
                remote_target
            );
            let v = format!(
                "rsync --checksum --dry-run verification against {} ({} file(s))",
                host,
                files.len()
            );
            (
                "ssh_rsync".to_string(),
                "sha256_remote_match".to_string(),
                t,
                v,
            )
        }
        ArchiveRoute::Rclone => {
            let tr = ctx.policy.io.rclone_transfers;
            let ch = ctx.policy.io.rclone_checkers;
            let t = format!(
                "nice -n {} ionice -c {} rclone copy --transfers={} --checkers={} {} {}",
                ctx.policy.io.nice,
                ctx.policy.io.ionice_class,
                tr,
                ch,
                source_path.display(),
                remote_target
            );
            let v = format!(
                "nice -n {} ionice -c {} rclone check --checkers={} {} {}",
                ctx.policy.io.nice,
                ctx.policy.io.ionice_class,
                ch,
                source_path.display(),
                remote_target
            );
            ("rclone".to_string(), "rclone_check".to_string(), t, v)
        }
    };

    let now = Utc::now();
    let receipt_id = format!(
        "{}_{}_{}_{}",
        now.format("%Y%m%dT%H%M%SZ"),
        domain.as_str(),
        project_id,
        opts.slot.as_str()
    );

    let mut receipt = ArchiveReceipt {
        schema_version: SCHEMA_VERSION,
        receipt_id,
        timestamp_utc: now.to_rfc3339(),
        domain,
        project_id: project_id.clone(),
        slot: opts.slot.as_str().to_string(),
        sensitivity: entry.sensitivity,
        source_path: source_path.to_string_lossy().to_string(),
        remote_target: remote_target.clone(),
        transfer_method,
        verification_method,
        verified: false,
        file_count: files.len() as u64,
        total_bytes,
        aggregate_sha256,
        files,
        local_purged: false,
        notes: None,
    };

    let mut receipt_path = None;

    if opts.apply {
        match route {
            ArchiveRoute::SshRsync => {
                let bw = format!("--bwlimit={}", ctx.policy.io.rsync_bwlimit_kbps);
                let src_slash = format!("{}/", source_path.display());
                let dst_slash = format!("{}/", remote_target);
                let out = throttled_command(&ctx.policy.io, "rsync")
                    .args(["-aHAX", &bw, &src_slash, &dst_slash])
                    .output()
                    .context("failed to invoke rsync to remote archive")?;
                if !out.status.success() {
                    bail!(
                        "SSH rsync transfer failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }

                // Independent remote verification via rsync --checksum --dry-run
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
                    .context("failed to verify remote archive")?;
                if !check.status.success() {
                    bail!(
                        "remote archive verification failed: {}",
                        String::from_utf8_lossy(&check.stderr).trim()
                    );
                }
                let diff = String::from_utf8_lossy(&check.stdout);
                let mismatched: Vec<&str> = diff
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.starts_with(".d"))
                    .collect();
                if !mismatched.is_empty() {
                    bail!(
                        "checksum verification found {} mismatched file(s); receipt NOT written",
                        mismatched.len()
                    );
                }
                receipt.verified = true;
            }
            ArchiveRoute::Rclone => {
                let tr = format!("--transfers={}", ctx.policy.io.rclone_transfers);
                let ch = format!("--checkers={}", ctx.policy.io.rclone_checkers);
                let src_str = source_path.to_string_lossy().to_string();
                let out = throttled_command(&ctx.policy.io, "rclone")
                    .args(["copy", &tr, &ch, &src_str, &remote_target])
                    .output()
                    .context("failed to invoke rclone copy")?;
                if !out.status.success() {
                    bail!(
                        "rclone copy failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }

                let check = throttled_command(&ctx.policy.io, "rclone")
                    .args(["check", &ch, &src_str, &remote_target])
                    .output()
                    .context("failed to invoke rclone check")?;
                if !check.status.success() {
                    bail!(
                        "rclone check failed (receipt NOT written): {}",
                        String::from_utf8_lossy(&check.stderr).trim()
                    );
                }
                receipt.verified = true;
            }
        }

        let written = write_receipt(&ctx.registry_dir, &receipt)?;
        receipt_path = Some(written);
    }

    Ok(ArchivePlan {
        applied: opts.apply,
        receipt,
        transfer_command_display: transfer_cmd_str,
        verify_command_display: verify_cmd_str,
        receipt_path,
    })
}

pub fn print_archive_plan(plan: &ArchivePlan) {
    let mode = if plan.applied { "APPLIED" } else { "DRY-RUN" };
    let r = &plan.receipt;
    println!(
        "[{}] dcue archive {}/{} (slot={})",
        mode, r.domain, r.project_id, r.slot
    );
    println!("  source:       {}", r.source_path);
    println!("  remote:       {}", r.remote_target);
    println!(
        "  method:       {} (verify: {})",
        r.transfer_method, r.verification_method
    );
    println!(
        "  payload:      {} file(s), {}",
        r.file_count,
        format_bytes(r.total_bytes)
    );
    println!("  agg_sha256:   {}", r.aggregate_sha256);
    println!("  transfer_cmd: {}", plan.transfer_command_display);
    println!("  verify_cmd:   {}", plan.verify_command_display);
    if let Some(rp) = &plan.receipt_path {
        println!("  receipt:      {} (verified={})", rp.display(), r.verified);
    } else {
        println!(
            "  receipt_id:   {} (would write to receipts/YYYYMM/{}.json after verification)",
            r.receipt_id, r.receipt_id
        );
        println!("Dry-run complete. No transfer or receipt written. Re-run with --apply to execute.");
    }
}
