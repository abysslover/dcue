use crate::fs_utils::{format_bytes, query_disk_usage, DiskUsage};
use crate::registry::{load_domain_registry, load_shared_registry, RuntimeContext};
use crate::schema::{Domain, ProjectStatus};
use anyhow::Result;
use clap::ValueEnum;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StatusTierFilter {
    #[value(name = "hot", alias = "fast")]
    Hot,
    #[value(name = "warm", alias = "data")]
    Warm,
    All,
}

#[derive(Debug, Clone)]
pub struct TierDiskReport {
    pub label: String,
    pub path: String,
    pub usage: Option<DiskUsage>,
    pub budget_pct: Option<u8>,
    pub over_budget_bytes: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DomainSummary {
    pub domain: Domain,
    pub total: usize,
    pub by_status: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
pub struct StatusReport {
    pub tiers: Vec<TierDiskReport>,
    pub domains: Vec<DomainSummary>,
    pub shared_datasets: usize,
    pub shared_assets: usize,
    pub receipts_count: usize,
}

pub fn run_status(ctx: &RuntimeContext, filter: StatusTierFilter) -> Result<StatusReport> {
    let mut tiers = Vec::new();

    if matches!(filter, StatusTierFilter::Hot | StatusTierFilter::All) {
        tiers.push(inspect_tier(
            &format!("hot ({})", ctx.hot_root.display()),
            &ctx.hot_root,
            Some(ctx.policy.budgets.hot_target_pct),
        ));
    }
    if matches!(filter, StatusTierFilter::Warm | StatusTierFilter::All) {
        tiers.push(inspect_tier(
            &format!("warm ({})", ctx.warm_root.display()),
            &ctx.warm_root,
            None,
        ));
    }

    let mut domains = Vec::new();
    for domain in ctx.domains() {
        let reg = load_domain_registry(&ctx.registry_dir, &domain)?;
        let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
        for st in [
            ProjectStatus::Active,
            ProjectStatus::Paused,
            ProjectStatus::Done,
            ProjectStatus::Archived,
        ] {
            by_status.insert(st.as_str().to_string(), 0);
        }
        for proj in &reg.projects {
            *by_status.entry(proj.status.as_str().to_string()).or_insert(0) += 1;
        }
        domains.push(DomainSummary {
            domain,
            total: reg.projects.len(),
            by_status,
        });
    }

    let shared = load_shared_registry(&ctx.registry_dir)?;
    let receipts_count = count_receipts_shallow(&ctx.receipts_dir());

    Ok(StatusReport {
        tiers,
        domains,
        shared_datasets: shared.datasets.len(),
        shared_assets: shared.assets.len(),
        receipts_count,
    })
}

fn inspect_tier(label: &str, path: &Path, budget_pct: Option<u8>) -> TierDiskReport {
    if !path.exists() {
        return TierDiskReport {
            label: label.to_string(),
            path: path.display().to_string(),
            usage: None,
            budget_pct,
            over_budget_bytes: 0,
            error: Some("path does not exist".to_string()),
        };
    }

    match query_disk_usage(path) {
        Ok(u) => {
            let over_budget_bytes = if let Some(target_pct) = budget_pct {
                let target_bytes = (u.total_bytes as f64 * (target_pct as f64 / 100.0)) as u64;
                u.used_bytes.saturating_sub(target_bytes)
            } else {
                0
            };
            TierDiskReport {
                label: label.to_string(),
                path: path.display().to_string(),
                usage: Some(u),
                budget_pct,
                over_budget_bytes,
                error: None,
            }
        }
        Err(e) => TierDiskReport {
            label: label.to_string(),
            path: path.display().to_string(),
            usage: None,
            budget_pct,
            over_budget_bytes: 0,
            error: Some(e.to_string()),
        },
    }
}

fn count_receipts_shallow(receipts_dir: &Path) -> usize {
    if !receipts_dir.exists() {
        return 0;
    }
    let mut count = 0usize;
    if let Ok(months) = fs::read_dir(receipts_dir) {
        for m in months.flatten() {
            let p = m.path();
            if p.is_dir() {
                if let Ok(files) = fs::read_dir(&p) {
                    for f in files.flatten() {
                        if f.path().extension().and_then(|e| e.to_str()) == Some("json") {
                            count += 1;
                        }
                    }
                }
            } else if p.extension().and_then(|e| e.to_str()) == Some("json") {
                count += 1;
            }
        }
    }
    count
}

pub fn print_status_report(ctx: &RuntimeContext, report: &StatusReport) {
    println!("=== dcue status (registry: {}) ===", ctx.registry_dir.display());
    println!();
    println!("Storage Tiers:");
    for t in &report.tiers {
        if let Some(u) = &t.usage {
            let budget_note = match t.budget_pct {
                Some(pct) if u.use_pct <= pct as f64 => format!("OK (<= {}%)", pct),
                Some(pct) => format!(
                    "OVER BUDGET (target <= {}%, reclaim >= {})",
                    pct,
                    format_bytes(t.over_budget_bytes)
                ),
                None => "OK".to_string(),
            };
            println!(
                "  {:<18} mount={} used={}/{} ({:.1}%, avail={}) [{}]",
                t.label,
                u.mount_target,
                format_bytes(u.used_bytes),
                format_bytes(u.total_bytes),
                u.use_pct,
                format_bytes(u.avail_bytes),
                budget_note
            );
        } else {
            println!(
                "  {:<18} path={} [ERROR: {}]",
                t.label,
                t.path,
                t.error.as_deref().unwrap_or("unknown")
            );
        }
    }

    println!();
    println!("Registered Projects:");
    let mut grand_total = 0usize;
    for d in &report.domains {
        grand_total += d.total;
        println!(
            "  {:<10} total={:<3} active={} paused={} done={} archived={}",
            d.domain,
            d.total,
            d.by_status.get("active").copied().unwrap_or(0),
            d.by_status.get("paused").copied().unwrap_or(0),
            d.by_status.get("done").copied().unwrap_or(0),
            d.by_status.get("archived").copied().unwrap_or(0),
        );
    }
    println!(
        "  total={} | shared_datasets={} | shared_assets={} | archive_receipts={}",
        grand_total, report.shared_datasets, report.shared_assets, report.receipts_count
    );
    println!();
    println!(
        "Policy Budgets: hot<={}% | cargo-target={}d/{}G | docker<={}G | scratch_ttl={}d (auto_gc={})",
        ctx.policy.budgets.hot_target_pct,
        ctx.policy.budgets.cargo_target_max_age_days,
        ctx.policy.budgets.cargo_target_max_total_gb,
        ctx.policy.budgets.docker_max_gb,
        ctx.policy.budgets.scratch_ttl_days,
        ctx.policy.budgets.scratch_auto_gc,
    );
}
