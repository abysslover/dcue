use crate::schema::{
    ArchiveReceipt, Domain, DomainRegistry, PolicyConfig, ProjectEntry, ProjectManifest,
    Sensitivity, SharedRegistry,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const USER_CONFIG_SCHEMA_VERSION: u32 = 1;

fn default_user_config_version() -> u32 {
    USER_CONFIG_SCHEMA_VERSION
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default = "default_user_config_version")]
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_base: Option<String>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            schema_version: USER_CONFIG_SCHEMA_VERSION,
            registry_dir: None,
            warm_root: None,
            hot_root: None,
            repos_root: None,
            eval_base: None,
        }
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn xdg_config_home() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

pub fn xdg_data_home() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("share"))
}

/// On Linux, resolves the invoking user's real login home directory from `/proc/self/status` and
/// `/etc/passwd` (pure safe Rust, zero subprocesses) so sandboxed sub-homes with an overridden
/// `HOME` can still read the user's `~/.config/dcue/config.toml` when `XDG_CONFIG_HOME` is unset.
#[cfg(target_os = "linux")]
fn login_home_dir() -> Option<PathBuf> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let uid = status.lines().find_map(|line| {
        let rest = line.strip_prefix("Uid:")?;
        rest.split_whitespace().next()?.to_string().into()
    })?;
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 6 && cols[2] == uid && !cols[5].is_empty() {
            return Some(PathBuf::from(cols[5]));
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn login_home_dir() -> Option<PathBuf> {
    None
}

pub fn default_user_config_path() -> Option<PathBuf> {
    if let Some(v) = env::var_os("DCUE_CONFIG")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("DREF_CONFIG").filter(|v| !v.is_empty()))
    {
        return Some(PathBuf::from(v));
    }
    xdg_config_home().map(|dir| dir.join("dcue").join("config.toml"))
}

pub fn default_lico_catalog_path() -> Option<PathBuf> {
    xdg_config_home().map(|dir| dir.join("lico").join("catalog.json"))
}

pub fn load_user_config_if_present() -> Result<Option<(PathBuf, UserConfig)>> {
    if let Some(explicit) = env::var_os("DCUE_CONFIG")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("DREF_CONFIG").filter(|v| !v.is_empty()))
    {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return Ok(Some((p.clone(), load_user_config(&p)?)));
        }
        return Ok(None);
    }

    let explicit_xdg = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty());
    if let Some(cfg_home) = xdg_config_home() {
        for sub in ["dcue", "dref"] {
            let p = cfg_home.join(sub).join("config.toml");
            if p.exists() {
                return Ok(Some((p.clone(), load_user_config(&p)?)));
            }
        }
    }

    // Only check login home & system-wide fallback when XDG_CONFIG_HOME is not explicitly overridden.
    if explicit_xdg.is_none() {
        if let Some(login_home) = login_home_dir() {
            let current_home = env::var_os("HOME").map(PathBuf::from);
            if current_home.as_deref() != Some(login_home.as_path()) {
                for sub in ["dcue", "dref"] {
                    let p = login_home.join(".config").join(sub).join("config.toml");
                    if p.exists() {
                        return Ok(Some((p.clone(), load_user_config(&p)?)));
                    }
                }
            }
        }
        let sys_cfg = Path::new("/etc/dcue/config.toml");
        if sys_cfg.exists() {
            return Ok(Some((sys_cfg.to_path_buf(), load_user_config(sys_cfg)?)));
        }
    }

    Ok(None)
}

pub fn load_user_config(path: &Path) -> Result<UserConfig> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read user config {}", path.display()))?;
    let cfg: UserConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse user config TOML {}", path.display()))?;
    Ok(cfg)
}

pub fn save_user_config(path: &Path, cfg: &UserConfig) -> Result<()> {
    let content = toml::to_string_pretty(cfg).context("failed to serialize user config")?;
    atomic_write_private(path, content.as_bytes())
}

pub fn save_policy(path: &Path, policy: &PolicyConfig) -> Result<()> {
    let content = toml::to_string_pretty(policy).context("failed to serialize policy config")?;
    atomic_write(path, content.as_bytes())
}

pub fn resolve_default_registry_dir(user_cfg: Option<&UserConfig>) -> PathBuf {
    if let Some(v) = env::var_os("DCUE_REGISTRY")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("DREF_REGISTRY").filter(|v| !v.is_empty()))
    {
        return PathBuf::from(v);
    }
    if let Some(dir) = user_cfg.and_then(|c| c.registry_dir.as_deref()) {
        if !dir.trim().is_empty() {
            return expand_tilde(dir.trim());
        }
    }
    if let Some(data_home) = xdg_data_home() {
        return data_home.join("dcue").join("registry");
    }
    PathBuf::from(".dcue").join("registry")
}

#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub registry_dir: PathBuf,
    pub hot_root: PathBuf,
    pub warm_root: PathBuf,
    pub policy: PolicyConfig,
    pub user_cfg: Option<UserConfig>,
    pub jobs: usize,
}

impl RuntimeContext {
    pub fn load(
        registry_override: Option<&Path>,
        hot_override: Option<&Path>,
        warm_override: Option<&Path>,
        jobs_override: Option<usize>,
    ) -> Result<Self> {
        let user_cfg = load_user_config_if_present()?.map(|(_, c)| c);

        let registry_dir = registry_override
            .map(PathBuf::from)
            .unwrap_or_else(|| resolve_default_registry_dir(user_cfg.as_ref()));

        let policy_path = registry_dir.join("policy.toml");
        let has_policy = policy_path.exists();
        let policy = if has_policy {
            load_policy(&policy_path)?
        } else {
            PolicyConfig::default()
        };

        let fallback_root = || {
            registry_dir
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| registry_dir.clone())
        };

        let hot_root = hot_override.map(PathBuf::from).unwrap_or_else(|| {
            if !policy.roots.hot.trim().is_empty() {
                expand_tilde(policy.roots.hot.trim())
            } else if let Some(h) = user_cfg
                .as_ref()
                .and_then(|c| c.hot_root.as_deref())
                .filter(|s| !s.trim().is_empty())
            {
                expand_tilde(h.trim())
            } else {
                fallback_root()
            }
        });

        let warm_root = warm_override.map(PathBuf::from).unwrap_or_else(|| {
            if !policy.roots.warm.trim().is_empty() {
                expand_tilde(policy.roots.warm.trim())
            } else if let Some(w) = user_cfg
                .as_ref()
                .and_then(|c| c.warm_root.as_deref())
                .filter(|s| !s.trim().is_empty())
            {
                expand_tilde(w.trim())
            } else {
                fallback_root()
            }
        });

        let jobs = jobs_override.unwrap_or(policy.io.default_jobs).max(1);

        Ok(Self {
            registry_dir,
            hot_root,
            warm_root,
            policy,
            user_cfg,
            jobs,
        })
    }

    pub fn domains(&self) -> Vec<Domain> {
        let mut out = Vec::new();
        for raw in &self.policy.domains {
            if let Ok(dom) = Domain::parse(raw) {
                if !out.contains(&dom) {
                    out.push(dom);
                }
            }
        }
        if out.is_empty() {
            Domain::default_list()
        } else {
            out
        }
    }

    pub fn is_restricted_sensitivity(&self, sens: Option<&Sensitivity>) -> bool {
        let Some(s) = sens else {
            return false;
        };
        if s.as_str().eq_ignore_ascii_case("restricted") {
            return true;
        }
        self.policy
            .catalog
            .restricted_sensitivities
            .iter()
            .any(|r| r.eq_ignore_ascii_case(s.as_str()))
    }

    pub fn resolve_under(&self, base: &Path, raw: &str) -> PathBuf {
        let expanded = expand_tilde(raw.trim());
        if expanded.is_absolute() {
            expanded
        } else {
            base.join(expanded)
        }
    }

    pub fn resolve_warm_path(&self, raw: &str) -> PathBuf {
        self.resolve_under(&self.warm_root, raw)
    }

    pub fn resolve_hot_path(&self, raw: &str) -> PathBuf {
        self.resolve_under(&self.hot_root, raw)
    }

    pub fn domain_file(&self, domain: &Domain) -> PathBuf {
        self.registry_dir.join(format!("{}.toml", domain.as_str()))
    }

    pub fn shared_file(&self) -> PathBuf {
        self.registry_dir.join("shared.toml")
    }

    pub fn policy_file(&self) -> PathBuf {
        self.registry_dir.join("policy.toml")
    }

    pub fn receipts_dir(&self) -> PathBuf {
        self.registry_dir.join("receipts")
    }

    pub fn project_hot_path(&self, domain: &Domain, project_id: &str) -> PathBuf {
        self.hot_root
            .join("work")
            .join(domain.as_str())
            .join(project_id)
    }

    pub fn project_warm_path(&self, domain: &Domain, project_id: &str) -> PathBuf {
        self.warm_root
            .join("work")
            .join(domain.as_str())
            .join(project_id)
    }
}

pub fn load_policy(path: &Path) -> Result<PolicyConfig> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read policy file {}", path.display()))?;
    let policy: PolicyConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse policy TOML {}", path.display()))?;
    Ok(policy)
}

pub fn load_domain_registry(registry_dir: &Path, domain: &Domain) -> Result<DomainRegistry> {
    let path = registry_dir.join(format!("{}.toml", domain.as_str()));
    if !path.exists() {
        return Ok(DomainRegistry::new(domain.clone()));
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read domain registry {}", path.display()))?;
    let reg: DomainRegistry = toml::from_str(&raw)
        .with_context(|| format!("failed to parse domain registry {}", path.display()))?;
    if &reg.domain != domain {
        bail!(
            "domain mismatch in {}: expected '{}', found '{}'",
            path.display(),
            domain,
            reg.domain
        );
    }
    for proj in &reg.projects {
        if &proj.domain != domain {
            bail!(
                "domain isolation violation in {}: project '{}' has domain '{}'",
                path.display(),
                proj.id,
                proj.domain
            );
        }
    }
    Ok(reg)
}

pub fn save_domain_registry(registry_dir: &Path, reg: &DomainRegistry) -> Result<PathBuf> {
    for proj in &reg.projects {
        if proj.domain != reg.domain {
            bail!(
                "refusing to save domain isolation violation: project '{}' has domain '{}' inside '{}.toml'",
                proj.id,
                proj.domain,
                reg.domain
            );
        }
    }
    let path = registry_dir.join(format!("{}.toml", reg.domain.as_str()));
    let content = toml::to_string_pretty(reg).context("failed to serialize domain registry")?;
    atomic_write(&path, content.as_bytes())?;
    Ok(path)
}

pub fn load_shared_registry(registry_dir: &Path) -> Result<SharedRegistry> {
    let path = registry_dir.join("shared.toml");
    if !path.exists() {
        return Ok(SharedRegistry::default());
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read shared registry {}", path.display()))?;
    let reg: SharedRegistry = toml::from_str(&raw)
        .with_context(|| format!("failed to parse shared registry {}", path.display()))?;
    Ok(reg)
}

pub fn load_manifest(project_dir: &Path) -> Result<ProjectManifest> {
    let path = project_dir.join("manifest.toml");
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read manifest {}", path.display()))?;
    let manifest: ProjectManifest = toml::from_str(&raw)
        .with_context(|| format!("failed to parse manifest {}", path.display()))?;
    Ok(manifest)
}

pub fn save_manifest(project_dir: &Path, manifest: &ProjectManifest) -> Result<PathBuf> {
    let path = project_dir.join("manifest.toml");
    let content = toml::to_string_pretty(manifest).context("failed to serialize manifest")?;
    atomic_write(&path, content.as_bytes())?;
    Ok(path)
}

pub fn upsert_project(reg: &mut DomainRegistry, entry: ProjectEntry) {
    if let Some(existing) = reg.projects.iter_mut().find(|p| p.id == entry.id) {
        *existing = entry;
    } else {
        reg.projects.push(entry);
        reg.projects.sort_by(|a, b| a.id.cmp(&b.id));
    }
}

pub fn find_project<'a>(reg: &'a DomainRegistry, id: &str) -> Option<&'a ProjectEntry> {
    reg.projects.iter().find(|p| p.id == id)
}

pub fn write_receipt(registry_dir: &Path, receipt: &ArchiveReceipt) -> Result<PathBuf> {
    let now = Utc::now();
    let yyyymm = now.format("%Y%m").to_string();
    let dir = registry_dir.join("receipts").join(yyyymm);
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create receipt dir {}", dir.display()))?;

    let filename = format!("{}.json", receipt.receipt_id);
    let path = dir.join(filename);
    if path.exists() {
        bail!(
            "refusing to overwrite immutable receipt {}",
            path.display()
        );
    }
    let json = serde_json::to_string_pretty(receipt).context("failed to serialize receipt JSON")?;
    atomic_write(&path, json.as_bytes())?;
    Ok(path)
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{}.dcue.tmp.{}", file_name, std::process::id()));
    {
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        f.write_all(data)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to atomically rename to {}", path.display()))?;
    Ok(())
}

/// Atomically write a private config/integration file (refuses symlink targets, 0600 on Unix).
pub fn atomic_write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to write private config through symlink: {}",
                path.display()
            );
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{}.dcue.tmp.{}", file_name, std::process::id()));
    {
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)).with_context(
                || format!("failed to chmod 0600 on temp file {}", tmp_path.display()),
            )?;
        }
        f.write_all(data)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to atomically rename to {}", path.display()))?;
    Ok(())
}
