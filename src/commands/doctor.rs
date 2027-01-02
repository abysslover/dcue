use crate::registry::{
    load_domain_registry, load_manifest, load_policy, load_shared_registry, RuntimeContext,
};
use crate::schema::{ProjectEntry, STANDARD_SLOTS};
use anyhow::Result;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warn,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub severity: Severity,
    pub category: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct DoctorReport {
    pub findings: Vec<Finding>,
    pub checked_projects: usize,
    pub checked_roots: usize,
}

impl DoctorReport {
    pub fn error_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count()
    }

    pub fn warn_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Warn)
            .count()
    }

    fn push(&mut self, severity: Severity, category: &str, message: String) {
        self.findings.push(Finding {
            severity,
            category: category.to_string(),
            message,
        });
    }
}

pub fn run_doctor(ctx: &RuntimeContext) -> Result<DoctorReport> {
    let mut report = DoctorReport::default();
    let domains = ctx.domains();

    // 1. Check managed roots derived from configured domains and archive zones
    let mut expected_roots: Vec<PathBuf> = Vec::new();
    for domain in &domains {
        expected_roots.push(ctx.hot_root.join("work").join(domain.as_str()));
    }
    expected_roots.extend([
        ctx.hot_root.join("shared/datasets/restricted"),
        ctx.hot_root.join("shared/datasets/public"),
        ctx.hot_root.join("shared/datasets/personal"),
        ctx.hot_root.join("shared/models"),
        ctx.hot_root.join("shared/envs"),
        ctx.hot_root.join("cache/huggingface"),
        ctx.hot_root.join("cache/uv"),
    ]);
    for domain in &domains {
        expected_roots.push(ctx.warm_root.join("work").join(domain.as_str()));
    }
    expected_roots.extend([
        ctx.warm_root.join("shared/datasets/restricted"),
        ctx.warm_root.join("shared/datasets/public"),
        ctx.warm_root.join("shared/datasets/personal"),
        ctx.warm_root.join("shared/models"),
        ctx.warm_root.join("shared/envs"),
    ]);

    if !ctx.policy.catalog.archive_zones.is_empty() {
        for zone in &ctx.policy.catalog.archive_zones {
            let p = Path::new(&zone.zone);
            if p.is_absolute() {
                expected_roots.push(p.to_path_buf());
            } else {
                expected_roots.push(ctx.warm_root.join("archive").join(&zone.zone));
            }
        }
    } else {
        for domain in &domains {
            if domain.as_str() != "sandbox" {
                expected_roots.push(ctx.warm_root.join("archive").join(domain.as_str()));
            }
        }
    }

    for root in &expected_roots {
        check_managed_root(&mut report, root);
    }

    for (primary, legacy) in [
        (
            ctx.hot_root.join("cargo-target"),
            ctx.hot_root.join("cache/cargo-target"),
        ),
        (
            ctx.hot_root.join("docker_data"),
            ctx.hot_root.join("cache/docker"),
        ),
    ] {
        if fs::symlink_metadata(&primary).is_ok() {
            check_managed_root(&mut report, &primary);
        } else {
            check_managed_root(&mut report, &legacy);
        }
    }

    // 1b. Check hot-resident uv_env symlinks and Warm backups in <warm_root>/shared/envs
    check_uv_env_symlinks(&mut report, ctx);

    // 2. Check registry files parse cleanly
    let policy_path = ctx.policy_file();
    if !policy_path.exists() {
        report.push(
            Severity::Error,
            "registry",
            format!("missing policy.toml at {}", policy_path.display()),
        );
    } else if let Err(e) = load_policy(&policy_path) {
        report.push(
            Severity::Error,
            "registry",
            format!("invalid policy.toml: {}", e),
        );
    }

    let shared_path = ctx.shared_file();
    if !shared_path.exists() {
        report.push(
            Severity::Warn,
            "registry",
            format!("missing shared.toml at {}", shared_path.display()),
        );
    } else if let Err(e) = load_shared_registry(&ctx.registry_dir) {
        report.push(
            Severity::Error,
            "registry",
            format!("invalid shared.toml: {}", e),
        );
    }

    // 3. Check each domain registry vs folder manifests and symlinks
    for domain in &domains {
        let dom_file = ctx.domain_file(domain);
        if !dom_file.exists() {
            report.push(
                Severity::Warn,
                "registry",
                format!("missing domain registry {}", dom_file.display()),
            );
            continue;
        }
        let reg = match load_domain_registry(&ctx.registry_dir, domain) {
            Ok(r) => r,
            Err(e) => {
                report.push(
                    Severity::Error,
                    "registry",
                    format!("invalid {}.toml: {}", domain, e),
                );
                continue;
            }
        };

        let mut registered_ids: HashSet<String> = HashSet::new();
        for proj in &reg.projects {
            report.checked_projects += 1;
            if !registered_ids.insert(proj.id.clone()) {
                report.push(
                    Severity::Error,
                    "registry",
                    format!(
                        "duplicate project id '{}/{}' in {}.toml",
                        domain, proj.id, domain
                    ),
                );
            }

            if let Some(hp) = &proj.hot_path {
                check_project_folder(&mut report, proj, Path::new(hp), "hot");
            }
            if let Some(wp) = &proj.warm_path {
                check_project_folder(&mut report, proj, Path::new(wp), "warm");
            }
            if let Some(repo) = &proj.code_repo {
                check_code_symlinks(&mut report, proj, Path::new(repo));
            }
            if let Some(compat) = &proj.compat_symlink {
                check_compat_symlink(&mut report, proj, Path::new(compat));
            }
        }

        // 4. Scan shallow depth-1 work/<domain>/* for unregistered folders
        for (tier_label, base) in [
            ("hot", ctx.hot_root.join("work").join(domain.as_str())),
            ("warm", ctx.warm_root.join("work").join(domain.as_str())),
        ] {
            if let Ok(entries) = fs::read_dir(&base) {
                for ent in entries.flatten() {
                    let path = ent.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let name = ent.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') {
                        continue;
                    }
                    if !registered_ids.contains(&name) {
                        report.push(
                            Severity::Warn,
                            "drift",
                            format!(
                                "unregistered {} project directory {} (not in {}.toml; run `dcue sync`)",
                                tier_label,
                                path.display(),
                                domain
                            ),
                        );
                    }
                }
            }
        }
    }

    // Check third_party hygiene when third_party.json registry has been initialized
    if crate::commands::third_party::third_party_json_path(ctx).exists() {
        if let Ok(tp_findings) = crate::commands::third_party::collect_third_party_doctor_findings(ctx)
        {
            report.findings.extend(tp_findings);
        }
    }

    Ok(report)
}

fn check_managed_root(report: &mut DoctorReport, root: &Path) {
    report.checked_roots += 1;
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if !root.exists() || !root.is_dir() {
                let target = fs::read_link(root)
                    .map(|t| t.display().to_string())
                    .unwrap_or_else(|_| "<unreadable>".to_string());
                report.push(
                    Severity::Error,
                    "managed_root",
                    format!(
                        "broken managed root symlink: {} -> {}",
                        root.display(),
                        target
                    ),
                );
            }
        }
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            report.push(
                Severity::Error,
                "managed_root",
                format!("managed root is not a directory: {}", root.display()),
            );
        }
        Err(_) => {
            report.push(
                Severity::Warn,
                "managed_root",
                format!("missing managed root directory: {}", root.display()),
            );
        }
    }
}

fn check_project_folder(
    report: &mut DoctorReport,
    proj: &ProjectEntry,
    dir: &Path,
    tier_label: &str,
) {
    if !dir.exists() {
        report.push(
            Severity::Error,
            "missing_dir",
            format!(
                "registered {} path missing for '{}/{}': {}",
                tier_label,
                proj.domain,
                proj.id,
                dir.display()
            ),
        );
        return;
    }

    if let Some(archive_slot) = &proj.archive_slot {
        let slot_dir = dir.join(archive_slot);
        if !slot_dir.exists() {
            report.push(
                Severity::Warn,
                "missing_slot",
                format!(
                    "missing archive_slot '{}' for '{}/{}' at {}",
                    archive_slot,
                    proj.domain,
                    proj.id,
                    slot_dir.display()
                ),
            );
        }
    } else if proj.layout.as_deref() != Some("legacy") {
        for slot in STANDARD_SLOTS {
            let slot_dir = dir.join(slot);
            if !slot_dir.exists() {
                report.push(
                    Severity::Warn,
                    "missing_slot",
                    format!(
                        "missing slot '{}' for '{}/{}' at {}",
                        slot,
                        proj.domain,
                        proj.id,
                        slot_dir.display()
                    ),
                );
            }
        }
    }

    let manifest_path = dir.join("manifest.toml");
    if !manifest_path.exists() {
        report.push(
            Severity::Error,
            "manifest",
            format!(
                "missing manifest.toml for '{}/{}' at {} (run `dcue sync --apply`)",
                proj.domain,
                proj.id,
                manifest_path.display()
            ),
        );
        return;
    }

    match load_manifest(dir) {
        Ok(m) => {
            if m.id != proj.id || m.domain != proj.domain {
                report.push(
                    Severity::Error,
                    "manifest_drift",
                    format!(
                        "identity mismatch at {}: manifest has {}/{}, registry has {}/{}",
                        manifest_path.display(),
                        m.domain,
                        m.id,
                        proj.domain,
                        proj.id
                    ),
                );
            }
            if m.status != proj.status {
                report.push(
                    Severity::Warn,
                    "manifest_drift",
                    format!(
                        "status drift for '{}/{}' at {}: manifest={}, registry={} (run `dcue sync`)",
                        proj.domain,
                        proj.id,
                        manifest_path.display(),
                        m.status,
                        proj.status
                    ),
                );
            }
            if m.code_repo != proj.code_repo {
                report.push(
                    Severity::Warn,
                    "manifest_drift",
                    format!(
                        "code_repo drift for '{}/{}' at {}: manifest={:?}, registry={:?}",
                        proj.domain,
                        proj.id,
                        manifest_path.display(),
                        m.code_repo,
                        proj.code_repo
                    ),
                );
            }
            if m.archive_target != proj.archive_target {
                report.push(
                    Severity::Warn,
                    "manifest_drift",
                    format!(
                        "archive_target drift for '{}/{}' at {}: manifest={:?}, registry={:?}",
                        proj.domain,
                        proj.id,
                        manifest_path.display(),
                        m.archive_target,
                        proj.archive_target
                    ),
                );
            }
        }
        Err(e) => {
            report.push(
                Severity::Error,
                "manifest",
                format!("corrupt manifest at {}: {}", manifest_path.display(), e),
            );
        }
    }
}

fn check_code_symlinks(report: &mut DoctorReport, proj: &ProjectEntry, repo: &Path) {
    if !repo.exists() {
        report.push(
            Severity::Warn,
            "code_repo",
            format!(
                "code_repo does not exist for '{}/{}': {}",
                proj.domain,
                proj.id,
                repo.display()
            ),
        );
        return;
    }

    let checks: [(&str, Option<&String>); 2] = [
        ("data-hot", proj.hot_path.as_ref()),
        ("data-warm", proj.warm_path.as_ref()),
    ];

    for (link_name, expected_target) in checks {
        let link_path = repo.join(".cache").join(link_name);
        match fs::symlink_metadata(&link_path) {
            Ok(meta) => {
                if !meta.file_type().is_symlink() {
                    report.push(
                        Severity::Error,
                        "symlink",
                        format!("{} is not a symlink", link_path.display()),
                    );
                    continue;
                }
                match fs::read_link(&link_path) {
                    Ok(target) => {
                        if !link_path.exists() {
                            report.push(
                                Severity::Error,
                                "symlink",
                                format!(
                                    "broken symlink {} -> {} (for '{}/{}')",
                                    link_path.display(),
                                    target.display(),
                                    proj.domain,
                                    proj.id
                                ),
                            );
                        } else if let Some(exp) = expected_target {
                            let exp_path = PathBuf::from(exp);
                            let target_canon = target.canonicalize().unwrap_or(target.clone());
                            let exp_canon = exp_path.canonicalize().unwrap_or(exp_path);
                            if target_canon != exp_canon {
                                report.push(
                                    Severity::Warn,
                                    "symlink",
                                    format!(
                                        "symlink {} points to {}, expected {}",
                                        link_path.display(),
                                        target.display(),
                                        exp
                                    ),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        report.push(
                            Severity::Error,
                            "symlink",
                            format!("failed to read symlink {}: {}", link_path.display(), e),
                        );
                    }
                }
            }
            Err(_) => {
                if expected_target.is_some() {
                    report.push(
                        Severity::Warn,
                        "symlink",
                        format!(
                            "missing hidden pointer {} for '{}/{}'",
                            link_path.display(),
                            proj.domain,
                            proj.id
                        ),
                    );
                }
            }
        }
    }
}

fn check_uv_env_symlinks(report: &mut DoctorReport, ctx: &RuntimeContext) {
    let uv_env_dir = ctx.warm_root.join("uv_env");
    if !uv_env_dir.is_dir() {
        return;
    }

    let hot_envs_root = ctx.hot_root.join("shared/envs");
    let hot_envs_canon = hot_envs_root
        .canonicalize()
        .unwrap_or_else(|_| hot_envs_root.clone());
    let warm_envs_root = ctx.warm_root.join("shared/envs");

    let Ok(entries) = fs::read_dir(&uv_env_dir) else {
        return;
    };
    for ent in entries.flatten() {
        let link_path = ent.path();
        let Ok(meta) = fs::symlink_metadata(&link_path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        match fs::read_link(&link_path) {
            Ok(target) => {
                if !link_path.exists() {
                    report.push(
                        Severity::Error,
                        "env_symlink",
                        format!(
                            "broken uv_env symlink {} -> {}",
                            link_path.display(),
                            target.display()
                        ),
                    );
                    continue;
                }
                let target_canon = link_path
                    .canonicalize()
                    .unwrap_or_else(|_| target.clone());
                if target_canon.starts_with(&hot_envs_canon) || target.starts_with(&hot_envs_root) {
                    let warm_backup = warm_envs_root.join(&name);
                    if !warm_backup.exists() {
                        report.push(
                            Severity::Warn,
                            "env_backup",
                            format!(
                                "hot-resident env '{}' ({} -> {}) is missing warm backup at {}",
                                name,
                                link_path.display(),
                                target.display(),
                                warm_backup.display()
                            ),
                        );
                    }
                }
            }
            Err(e) => {
                report.push(
                    Severity::Error,
                    "env_symlink",
                    format!(
                        "failed to read uv_env symlink {}: {}",
                        link_path.display(),
                        e
                    ),
                );
            }
        }
    }
}

fn check_compat_symlink(report: &mut DoctorReport, proj: &ProjectEntry, compat: &Path) {
    let expected = proj
        .hot_path
        .as_deref()
        .or(proj.warm_path.as_deref())
        .map(PathBuf::from);
    match fs::symlink_metadata(compat) {
        Ok(meta) => {
            if !meta.file_type().is_symlink() {
                if let Some(exp) = &expected {
                    let c_canon = compat.canonicalize().unwrap_or_else(|_| compat.to_path_buf());
                    let e_canon = exp.canonicalize().unwrap_or_else(|_| exp.clone());
                    if c_canon == e_canon {
                        return;
                    }
                }
                report.push(
                    Severity::Error,
                    "compat_symlink",
                    format!(
                        "recorded compat_symlink for '{}/{}' is not a symlink: {}",
                        proj.domain,
                        proj.id,
                        compat.display()
                    ),
                );
                return;
            }
            match fs::read_link(compat) {
                Ok(target) => {
                    if !compat.exists() {
                        report.push(
                            Severity::Error,
                            "compat_symlink",
                            format!(
                                "broken compat_symlink for '{}/{}': {} -> {}",
                                proj.domain,
                                proj.id,
                                compat.display(),
                                target.display()
                            ),
                        );
                    } else if let Some(exp) = expected {
                        let t_canon = compat.canonicalize().unwrap_or(target.clone());
                        let e_canon = exp.canonicalize().unwrap_or(exp.clone());
                        if t_canon != e_canon {
                            report.push(
                                Severity::Warn,
                                "compat_symlink",
                                format!(
                                    "compat_symlink {} points to {}, expected {}",
                                    compat.display(),
                                    target.display(),
                                    exp.display()
                                ),
                            );
                        }
                    }
                }
                Err(e) => {
                    report.push(
                        Severity::Error,
                        "compat_symlink",
                        format!(
                            "failed to read compat_symlink {}: {}",
                            compat.display(),
                            e
                        ),
                    );
                }
            }
        }
        Err(_) => {
            report.push(
                Severity::Warn,
                "compat_symlink",
                format!(
                    "missing recorded compat_symlink for '{}/{}': {}",
                    proj.domain,
                    proj.id,
                    compat.display()
                ),
            );
        }
    }
}

pub fn print_doctor_report(ctx: &RuntimeContext, report: &DoctorReport) {
    println!("=== dcue doctor (registry: {}) ===", ctx.registry_dir.display());
    println!(
        "Checked {} managed roots and {} registered projects.",
        report.checked_roots, report.checked_projects
    );
    if report.findings.is_empty() {
        println!("OK: zero issues found.");
        return;
    }
    for f in &report.findings {
        let sev = match f.severity {
            Severity::Error => "ERROR",
            Severity::Warn => "WARN ",
        };
        println!("  [{}] ({}) {}", sev, f.category, f.message);
    }
    println!(
        "Summary: {} error(s), {} warning(s).",
        report.error_count(),
        report.warn_count()
    );
}
