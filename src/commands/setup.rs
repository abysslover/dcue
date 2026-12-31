use crate::commands::catalog::{
    catalog_json_path, catalog_md_path, run_catalog_build, CatalogBuildOptions,
};
use crate::registry::{
    atomic_write_private, default_lico_catalog_path, default_user_config_path, expand_tilde,
    load_policy, load_user_config, load_user_config_if_present, resolve_default_registry_dir,
    save_policy, save_user_config, RuntimeContext,
};
use crate::schema::PolicyConfig;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// Lico M33-P83 hard byte cap for ~/.config/lico/catalog.json.
pub const LICO_CATALOG_JSON_MAX_BYTES: usize = 8192;

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub config_path: Option<PathBuf>,
    pub registry_dir: Option<PathBuf>,
    pub warm_root: Option<PathBuf>,
    pub hot_root: Option<PathBuf>,
    pub code_roots: Vec<PathBuf>,
    pub attach_lico: bool,
    pub lico_config_path: Option<PathBuf>,
    pub bin_name: String,
    pub skill_name: Option<String>,
    pub force_lico: bool,
    pub skip_catalog_build: bool,
    pub jobs: Option<usize>,
    pub apply: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LicoCatalogAttachment {
    pub search: String,
    pub list: String,
    pub index: String,
    pub json: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub dry_run: bool,
    pub config_path: String,
    pub config_action: String,
    pub registry_dir: String,
    pub policy_path: String,
    pub policy_action: String,
    pub warm_root: String,
    pub hot_root: String,
    pub code_roots: Vec<String>,
    pub catalog_built: bool,
    pub catalog_entries: Option<usize>,
    pub lico_attached: bool,
    pub lico_config_path: Option<String>,
    pub lico_action: String,
    pub lico_payload_bytes: Option<usize>,
}

pub fn run_setup(opts: &SetupOptions) -> Result<SetupReport> {
    let config_path = match &opts.config_path {
        Some(p) => p.clone(),
        None => default_user_config_path()
            .ok_or_else(|| anyhow::anyhow!("cannot determine config path (HOME/XDG_CONFIG_HOME unset)"))?,
    };

    if let Ok(meta) = fs::symlink_metadata(&config_path) {
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to write dcue config through symlink: {}",
                config_path.display()
            );
        }
    }

    let existing_cfg = if opts.config_path.is_some() {
        if config_path.exists() {
            Some(load_user_config(&config_path)?)
        } else {
            None
        }
    } else {
        load_user_config_if_present()?.map(|(_, c)| c)
    };

    let registry_dir = opts
        .registry_dir
        .clone()
        .unwrap_or_else(|| resolve_default_registry_dir(existing_cfg.as_ref()));

    let policy_path = registry_dir.join("policy.toml");
    let existing_policy = if policy_path.exists() {
        Some(load_policy(&policy_path)?)
    } else {
        None
    };

    let warm_root = opts.warm_root.clone().unwrap_or_else(|| {
        if let Some(p) = &existing_policy {
            expand_tilde(&p.roots.warm)
        } else if let Some(w) = existing_cfg.as_ref().and_then(|c| c.warm_root.as_deref()) {
            expand_tilde(w)
        } else {
            registry_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| registry_dir.clone())
        }
    });

    let hot_root = opts.hot_root.clone().unwrap_or_else(|| {
        if let Some(p) = &existing_policy {
            expand_tilde(&p.roots.hot)
        } else if let Some(h) = existing_cfg.as_ref().and_then(|c| c.hot_root.as_deref()) {
            expand_tilde(h)
        } else {
            warm_root.clone()
        }
    });

    let mut policy = existing_policy.clone().unwrap_or_else(|| {
        let mut p = PolicyConfig::default();
        p.roots.registry = registry_dir.display().to_string();
        p.roots.warm = warm_root.display().to_string();
        p.roots.hot = hot_root.display().to_string();
        p
    });

    if opts.warm_root.is_some() {
        policy.roots.warm = warm_root.display().to_string();
    }
    if opts.hot_root.is_some() {
        policy.roots.hot = hot_root.display().to_string();
    }
    if opts.registry_dir.is_some() || existing_policy.is_none() {
        policy.roots.registry = registry_dir.display().to_string();
    }

    let mut policy_changed = existing_policy.is_none()
        || opts.warm_root.is_some()
        || opts.hot_root.is_some()
        || opts.registry_dir.is_some();

    for root in &opts.code_roots {
        let s = root.display().to_string();
        if !policy.catalog.code_roots.iter().any(|r| r == &s) {
            policy.catalog.code_roots.push(s);
            policy_changed = true;
        }
    }

    let mut user_cfg = existing_cfg.unwrap_or_default();
    user_cfg.registry_dir = Some(registry_dir.display().to_string());
    user_cfg.warm_root = Some(warm_root.display().to_string());
    user_cfg.hot_root = Some(hot_root.display().to_string());

    let config_action = if config_path.exists() {
        "update".to_string()
    } else {
        "create".to_string()
    };
    let policy_action = if existing_policy.is_none() {
        "create".to_string()
    } else if policy_changed {
        "update".to_string()
    } else {
        "unchanged".to_string()
    };

    let (lico_target, lico_bytes, lico_action, should_write_lico) = if opts.attach_lico {
        let target = match &opts.lico_config_path {
            Some(p) => p.clone(),
            None => default_lico_catalog_path().ok_or_else(|| {
                anyhow::anyhow!("cannot determine lico catalog.json path (HOME/XDG_CONFIG_HOME unset)")
            })?,
        };
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to write lico catalog config through symlink: {}",
                    target.display()
                );
            }
        }
        let bin = if opts.bin_name.trim().is_empty() {
            "dcue"
        } else {
            opts.bin_name.trim()
        };
        let tmp_ctx = RuntimeContext {
            registry_dir: registry_dir.clone(),
            hot_root: hot_root.clone(),
            warm_root: warm_root.clone(),
            policy: policy.clone(),
            user_cfg: Some(user_cfg.clone()),
            jobs: opts.jobs.unwrap_or(policy.io.default_jobs).max(1),
        };
        // Keep payload ultra-compact so per-session MCP initialize context stays minimal.
        let payload = LicoCatalogAttachment {
            search: format!("{} find <keyword...> [--kind ...] [--json]", bin),
            list: format!("{} catalog list [--kind ...] [--json]", bin),
            index: catalog_md_path(&tmp_ctx).display().to_string(),
            json: catalog_json_path(&tmp_ctx).display().to_string(),
            skill: opts.skill_name.clone().filter(|s| !s.trim().is_empty()),
            note: format!(
                "Use {} find/catalog before find/ls; sensitive entries are metadata-only.",
                bin
            ),
        };
        let mut rendered =
            serde_json::to_string_pretty(&payload).context("failed to serialize lico catalog JSON")?;
        rendered.push('\n');
        if rendered.len() > LICO_CATALOG_JSON_MAX_BYTES {
            bail!(
                "lico catalog.json exceeds {} byte limit ({} bytes)",
                LICO_CATALOG_JSON_MAX_BYTES,
                rendered.len()
            );
        }
        let exists = target.exists();
        if exists && !opts.force_lico {
            (
                Some(target),
                Some(rendered),
                "already_configured (pass --force-lico to overwrite)".to_string(),
                false,
            )
        } else if exists {
            (Some(target), Some(rendered), "overwrite".to_string(), true)
        } else {
            (Some(target), Some(rendered), "create".to_string(), true)
        }
    } else {
        (None, None, "skipped".to_string(), false)
    };

    let mut catalog_built = false;
    let mut catalog_entries = None;
    let mut lico_attached = false;

    if opts.apply {
        fs::create_dir_all(&registry_dir).with_context(|| {
            format!("failed to create registry directory {}", registry_dir.display())
        })?;
        save_user_config(&config_path, &user_cfg)?;
        if policy_changed {
            save_policy(&policy_path, &policy)?;
        }

        if !opts.skip_catalog_build {
            let ctx = RuntimeContext {
                registry_dir: registry_dir.clone(),
                hot_root: hot_root.clone(),
                warm_root: warm_root.clone(),
                policy: policy.clone(),
                user_cfg: Some(user_cfg.clone()),
                jobs: opts.jobs.unwrap_or(policy.io.default_jobs).max(1),
            };
            let cat = run_catalog_build(&ctx, &CatalogBuildOptions { apply: true })?;
            catalog_built = true;
            catalog_entries = Some(cat.catalog.counts.total);
        }

        if should_write_lico {
            if let (Some(target), Some(rendered)) = (&lico_target, &lico_bytes) {
                atomic_write_private(target, rendered.as_bytes())?;
                lico_attached = true;
            }
        }
    }

    Ok(SetupReport {
        dry_run: !opts.apply,
        config_path: config_path.display().to_string(),
        config_action,
        registry_dir: registry_dir.display().to_string(),
        policy_path: policy_path.display().to_string(),
        policy_action,
        warm_root: warm_root.display().to_string(),
        hot_root: hot_root.display().to_string(),
        code_roots: policy.catalog.code_roots,
        catalog_built,
        catalog_entries,
        lico_attached,
        lico_config_path: lico_target.map(|p| p.display().to_string()),
        lico_action,
        lico_payload_bytes: lico_bytes.map(|b| b.len()),
    })
}

pub fn print_setup_report(report: &SetupReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    let mode = if report.dry_run { "DRY-RUN" } else { "APPLIED" };
    println!("=== dcue setup ({}) ===", mode);
    println!("config   : {} ({})", report.config_path, report.config_action);
    println!("registry : {}", report.registry_dir);
    println!("policy   : {} ({})", report.policy_path, report.policy_action);
    println!("warm_root: {}", report.warm_root);
    println!("hot_root : {}", report.hot_root);
    if !report.code_roots.is_empty() {
        println!("code_roots: {}", report.code_roots.join(", "));
    }
    if report.catalog_built {
        println!(
            "catalog  : built ({} entries)",
            report.catalog_entries.unwrap_or(0)
        );
    } else if report.dry_run {
        println!("catalog  : planned (initial catalog build on --apply)");
    } else {
        println!("catalog  : skipped");
    }
    if let Some(lico_path) = &report.lico_config_path {
        println!(
            "lico     : {} ({}, {} bytes)",
            lico_path,
            report.lico_action,
            report.lico_payload_bytes.unwrap_or(0)
        );
    } else {
        println!("lico     : not requested (pass --attach-lico to wire Lico)");
    }
    if report.dry_run {
        println!("(Re-run with --apply to write config, policy, catalog, and Lico attachment.)");
    }
    Ok(())
}
