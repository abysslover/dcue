use crate::fs_utils::{is_safe_strict_child, throttled_command};
use crate::registry::{expand_tilde, RuntimeContext};
use crate::schema::IoPolicy;
use anyhow::{bail, Context, Result};
use chrono::Local;
use clap::ValueEnum;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write;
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
use std::str::FromStr;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

pub const INDEX_HEADER_V2: [&str; 11] = [
    "key", "topic", "scope", "name", "url", "path", "head", "added", "depth", "status", "refs",
];

pub const STANDARD_TOPICS: [&str; 8] = [
    "llm-slm",
    "3d-avatar",
    "video-comfyui",
    "game-engine",
    "blender",
    "vision-cv",
    "audio-lipsync",
    "tools",
];

const IGNORE_LINE: &str = "/src/third_party/";
const IGNORE_COMMENT: &str =
    "# External reference repos are symlinked from the central repos root (dcue repo). Do not commit contents.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RepoLayout {
    /// <repos_root>/<topic>/<owner>__<repo>
    #[value(name = "topic-flat")]
    TopicFlat,
    /// <repos_root>/<scope>/<topic>/<owner>__<repo>
    #[value(name = "domain-topic")]
    DomainTopic,
    /// <repos_root>/<scope>/<owner>__<repo> + <repos_root>/by-topic/<topic>/<owner>__<repo> symlink
    #[value(name = "domain-by-topic")]
    DomainByTopic,
}

impl RepoLayout {
    pub fn from_env_or_default() -> Self {
        match std::env::var("REPO_LINK_LAYOUT").ok().as_deref() {
            Some("domain-topic") => Self::DomainTopic,
            Some("domain-by-topic") => Self::DomainByTopic,
            _ => Self::TopicFlat,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TopicFlat => "topic-flat",
            Self::DomainTopic => "domain-topic",
            Self::DomainByTopic => "domain-by-topic",
        }
    }

    pub fn repo_path(
        &self,
        repos_root: &Path,
        topic: &str,
        scope: &RepoScope,
        name: &str,
    ) -> PathBuf {
        match self {
            Self::TopicFlat => repos_root.join(topic).join(name),
            Self::DomainTopic => repos_root.join(scope.dir_name()).join(topic).join(name),
            Self::DomainByTopic => repos_root.join(scope.dir_name()).join(name),
        }
    }

    pub fn by_topic_link_path(&self, repos_root: &Path, topic: &str, name: &str) -> Option<PathBuf> {
        match self {
            Self::DomainByTopic => Some(repos_root.join("by-topic").join(topic).join(name)),
            _ => None,
        }
    }
}

/// Validated lowercase scope slug for centralized external repositories (e.g. `work`, `personal`, `shared`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepoScope(String);

impl RepoScope {
    pub fn parse(raw: &str) -> Result<Self> {
        let slug = raw.trim().to_ascii_lowercase();
        if slug.is_empty() || slug.len() > 64 {
            bail!(
                "invalid repo scope '{}': length must be 1..=64 characters",
                raw
            );
        }
        if slug == "." || slug == ".." || slug.contains('/') || slug.contains('\\') {
            bail!(
                "invalid repo scope '{}': contains illegal path characters",
                raw
            );
        }
        if !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            bail!(
                "invalid repo scope '{}': only lowercase ASCII letters, digits, '-', and '_' are allowed",
                raw
            );
        }
        Ok(Self(slug))
    }

    pub fn shared() -> Self {
        Self("shared".to_string())
    }

    pub fn personal() -> Self {
        Self("personal".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn dir_name(&self) -> &str {
        &self.0
    }

    pub fn parse_flexible(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_else(|_| Self::shared())
    }

    pub fn infer_from_path(path: &Path, known_scopes: &[String]) -> Option<Self> {
        for comp in path.components() {
            let s = comp.as_os_str().to_string_lossy().to_ascii_lowercase();
            if known_scopes.iter().any(|k| k.eq_ignore_ascii_case(&s)) {
                return Self::parse(&s).ok();
            }
            if matches!(s.as_str(), "personal" | "shared" | "work") {
                return Self::parse(&s).ok();
            }
        }
        None
    }
}

impl fmt::Display for RepoScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RepoScope {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        RepoScope::parse(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RepoStatus {
    Adopted,
    #[value(name = "cherry-pick")]
    CherryPick,
    Study,
    Skip,
}

impl RepoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Adopted => "adopted",
            Self::CherryPick => "cherry-pick",
            Self::Study => "study",
            Self::Skip => "skip",
        }
    }

    pub fn parse_flexible(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cherry-pick" | "cherry_pick" => Self::CherryPick,
            "study" => Self::Study,
            "skip" => Self::Skip,
            _ => Self::Adopted,
        }
    }
}

impl fmt::Display for RepoStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneDepth {
    Shallow,
    Full,
    Unknown,
}

impl CloneDepth {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Shallow => "shallow",
            Self::Full => "full",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse_flexible(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shallow" => Self::Shallow,
            "full" => Self::Full,
            _ => Self::Unknown,
        }
    }

    pub fn detect(repo_dir: &Path) -> Self {
        if !repo_dir.join(".git").exists() {
            Self::Unknown
        } else if repo_dir.join(".git").join("shallow").is_file() {
            Self::Shallow
        } else {
            Self::Full
        }
    }
}

impl fmt::Display for CloneDepth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EvalAgent {
    Agy,
    Claude,
    Codex,
}

impl EvalAgent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RepoConfig {
    pub repos_root: PathBuf,
    pub eval_base: PathBuf,
    pub layout: RepoLayout,
    pub io: IoPolicy,
    /// Project parent directories to inspect for `<proj>/src/third_party` symlinks.
    pub project_parent_roots: Vec<PathBuf>,
    /// Direct symlink hub directories (or recursive test roots) to scan for live symlinks.
    pub link_scan_roots: Vec<PathBuf>,
    /// Known domain/scope slugs for path-based scope inference.
    pub known_scopes: Vec<String>,
}

impl RepoConfig {
    pub fn from_runtime(
        ctx: &RuntimeContext,
        repos_root_override: Option<&Path>,
        eval_base_override: Option<&Path>,
        layout_override: Option<RepoLayout>,
    ) -> Self {
        let repos_root = repos_root_override
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("DCUE_REPOS_ROOT")
                    .filter(|v| !v.is_empty())
                    .or_else(|| std::env::var_os("REPO_LINK_ROOT").filter(|v| !v.is_empty()))
                    .map(PathBuf::from)
            })
            .or_else(|| {
                ctx.user_cfg
                    .as_ref()
                    .and_then(|c| c.repos_root.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .map(expand_tilde)
            })
            .unwrap_or_else(|| ctx.warm_root.join("repos"));

        let eval_base = eval_base_override
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("DCUE_EVAL_BASE")
                    .filter(|v| !v.is_empty())
                    .or_else(|| std::env::var_os("REPO_EVAL_BASE").filter(|v| !v.is_empty()))
                    .map(PathBuf::from)
            })
            .or_else(|| {
                ctx.user_cfg
                    .as_ref()
                    .and_then(|c| c.eval_base.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .map(expand_tilde)
            })
            .unwrap_or_else(|| ctx.warm_root.join("tmp"));

        let layout = layout_override.unwrap_or_else(RepoLayout::from_env_or_default);

        let mut project_parent_roots = Vec::new();
        for tree in &ctx.policy.catalog.code_trees {
            if !tree.single_entry && !tree.path.trim().is_empty() {
                project_parent_roots.push(ctx.resolve_warm_path(&tree.path));
            }
        }
        for root in &ctx.policy.catalog.code_roots {
            if !root.trim().is_empty() {
                project_parent_roots.push(expand_tilde(root));
            }
        }
        let generic_code = ctx.warm_root.join("code");
        if generic_code.is_dir() && !project_parent_roots.contains(&generic_code) {
            project_parent_roots.push(generic_code);
        }

        let link_scan_roots = ctx
            .policy
            .catalog
            .repo_link_scan_roots
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| ctx.resolve_warm_path(s))
            .collect();

        let mut known_scopes: Vec<String> = ctx
            .domains()
            .into_iter()
            .map(|d| d.as_str().to_string())
            .collect();
        if !known_scopes.iter().any(|s| s == "shared") {
            known_scopes.push("shared".to_string());
        }

        Self {
            repos_root,
            eval_base,
            layout,
            io: ctx.policy.io.clone(),
            project_parent_roots,
            link_scan_roots,
            known_scopes,
        }
    }

    pub fn index_path(&self) -> PathBuf {
        self.repos_root.join("INDEX.tsv")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
    pub key: String,
    pub topic: String,
    pub scope: RepoScope,
    pub name: String,
    pub url: String,
    pub path: PathBuf,
    pub head: String,
    pub added: String,
    pub depth: CloneDepth,
    pub status: RepoStatus,
    pub refs: BTreeSet<String>,
}

impl IndexRow {
    pub fn to_tsv_line(&self) -> String {
        let refs_joined = self
            .refs
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(";");
        [
            self.key.as_str(),
            self.topic.as_str(),
            self.scope.as_str(),
            self.name.as_str(),
            self.url.as_str(),
            &self.path.to_string_lossy(),
            self.head.as_str(),
            self.added.as_str(),
            self.depth.as_str(),
            self.status.as_str(),
            refs_joined.as_str(),
        ]
        .join("\t")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedRepoUrl {
    pub key: String,
    pub name: String,
    pub default_link_name: String,
}

/// Normalizes git URLs (https, ssh, git@, huggingface spaces, file://) into canonical
/// `key`, `<owner>__<repo>` directory name, and default symlink basename.
pub fn normalize_repo_url(url: &str) -> Result<NormalizedRepoUrl> {
    let mut u = url.trim().to_string();
    if u.is_empty() {
        bail!("repository URL cannot be empty");
    }

    // Handle file:// or local absolute path (primarily for offline/local mirrors & tests)
    if let Some(rest) = u.strip_prefix("file://") {
        let trimmed = rest.trim_end_matches('/').trim_end_matches(".git");
        let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            bail!("invalid file:// repository URL '{}'", url);
        }
        let repo = segs[segs.len() - 1];
        let owner = if segs.len() >= 2 {
            segs[segs.len() - 2]
        } else {
            "local"
        };
        let key = format!("local/{}/{}", owner, repo);
        return Ok(NormalizedRepoUrl {
            key,
            name: format!("{}__{}", owner, repo),
            default_link_name: repo.to_string(),
        });
    }

    // Handle git@host:owner/repo(.git)
    if let Some(rest) = u.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            u = format!("{}/{}", host, path);
        }
    }

    // Strip scheme like https://, ssh://, git+https://
    if let Some(idx) = u.find("://") {
        let scheme = &u[..idx];
        if !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            u = u[idx + 3..].to_string();
        }
    }

    // Strip user@ prefix before first '/'
    if let Some(slash) = u.find('/') {
        let authority = &u[..slash];
        if let Some(at) = authority.rfind('@') {
            u = format!("{}{}", &authority[at + 1..], &u[slash..]);
        }
    }

    while u.ends_with('/') {
        u.pop();
    }
    if let Some(stripped) = u.strip_suffix(".git") {
        u = stripped.to_string();
    }

    let (host, rest) = u
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("cannot parse host/path from repository URL '{}'", url))?;
    let host_lower = host.to_ascii_lowercase();
    let rest_trimmed = rest.trim_matches('/');
    if rest_trimmed.is_empty() {
        bail!("missing owner/repo path in URL '{}'", url);
    }

    let key = format!("{}/{}", host_lower, rest_trimmed);
    let effective_rest = if host_lower == "huggingface.co" {
        rest_trimmed
            .strip_prefix("spaces/")
            .or_else(|| rest_trimmed.strip_prefix("datasets/"))
            .or_else(|| rest_trimmed.strip_prefix("models/"))
            .unwrap_or(rest_trimmed)
    } else {
        rest_trimmed
    };

    let name = effective_rest.replace('/', "__");
    let default_link_name = effective_rest
        .rsplit('/')
        .next()
        .unwrap_or(&name)
        .to_string();

    Ok(NormalizedRepoUrl {
        key,
        name,
        default_link_name,
    })
}

pub fn is_valid_topic_slug(topic: &str) -> bool {
    !topic.is_empty()
        && topic != "."
        && topic != ".."
        && topic
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !topic.starts_with('-')
        && !topic.ends_with('-')
}

pub fn is_standard_topic(topic: &str) -> bool {
    STANDARD_TOPICS.contains(&topic)
}

/// Maps known repo names (and fallback keywords) into the canonical topic vocabulary.
pub fn infer_default_topic(repo_name: &str) -> &'static str {
    let lower = repo_name.to_ascii_lowercase();
    if lower.contains("llama.cpp") || lower.contains("basalt") || lower.contains("hdlab-lightning")
    {
        "llm-slm"
    } else if lower.contains("blender") {
        "blender"
    } else if lower.contains("fyrox") || lower.contains("bevy") {
        "game-engine"
    } else if lower.contains("artcraft")
        || lower.contains("filmcraft")
        || lower.contains("comfyui")
        || lower.contains("motionbricks")
    {
        "video-comfyui"
    } else if lower.contains("lipsync") || lower.contains("tts") || lower.contains("audio") {
        "audio-lipsync"
    } else if lower.contains("humanoit")
        || lower.contains("openpersongs")
        || lower.contains("mesh-2-hair")
        || lower.contains("portrait-acting-studio")
        || lower.contains("synth-6k")
        || lower.contains("mapsynth")
        || lower.contains("sculta")
        || lower.contains("avatar")
        || lower.contains("face3d")
    {
        "3d-avatar"
    } else if lower.contains("vision") || lower.contains("ocular") || lower.contains("seg") {
        "vision-cv"
    } else {
        "tools"
    }
}

pub fn read_index(index_path: &Path) -> Result<Vec<IndexRow>> {
    if !index_path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(index_path)
        .with_context(|| format!("failed to read {}", index_path.display()))?;
    let mut lines = content.lines().filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Ok(Vec::new());
    };
    let headers: Vec<&str> = header_line.split('\t').collect();
    let is_legacy_7 = headers.len() == 7 && headers.get(1) == Some(&"category");

    let mut rows = Vec::new();
    for (idx, line) in lines.enumerate() {
        let cols: Vec<&str> = line.split('\t').collect();
        if is_legacy_7 {
            if cols.len() < 7 {
                bail!(
                    "malformed legacy 7-col INDEX.tsv row {} in {}",
                    idx + 2,
                    index_path.display()
                );
            }
            let path = PathBuf::from(cols[4]);
            let name = cols[2].to_string();
            let scope = RepoScope::parse_flexible(cols[1]);
            let topic = infer_default_topic(&name).to_string();
            let depth = CloneDepth::detect(&path);
            rows.push(IndexRow {
                key: cols[0].to_string(),
                topic,
                scope,
                name,
                url: cols[3].to_string(),
                path,
                head: cols[5].to_string(),
                added: cols[6].to_string(),
                depth,
                status: RepoStatus::Adopted,
                refs: BTreeSet::new(),
            });
        } else {
            if cols.len() < 10 {
                bail!(
                    "malformed 11-col INDEX.tsv row {} in {} (found {} cols)",
                    idx + 2,
                    index_path.display(),
                    cols.len()
                );
            }
            let refs_raw = cols.get(10).copied().unwrap_or("");
            let refs: BTreeSet<String> = refs_raw
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            rows.push(IndexRow {
                key: cols[0].to_string(),
                topic: cols[1].to_string(),
                scope: RepoScope::parse_flexible(cols[2]),
                name: cols[3].to_string(),
                url: cols[4].to_string(),
                path: PathBuf::from(cols[5]),
                head: cols[6].to_string(),
                added: cols[7].to_string(),
                depth: CloneDepth::parse_flexible(cols[8]),
                status: RepoStatus::parse_flexible(cols[9]),
                refs,
            });
        }
    }
    Ok(rows)
}

pub fn write_index(index_path: &Path, rows: &[IndexRow]) -> Result<()> {
    if let Some(parent) = index_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut sorted = rows.to_vec();
    sorted.sort_by(|a, b| {
        a.topic
            .cmp(&b.topic)
            .then_with(|| a.scope.cmp(&b.scope))
            .then_with(|| a.name.cmp(&b.name))
    });

    let tmp = index_path.with_extension("tsv.tmp");
    {
        let mut f = fs::File::create(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        writeln!(f, "{}", INDEX_HEADER_V2.join("\t"))?;
        for r in &sorted {
            writeln!(f, "{}", r.to_tsv_line())?;
        }
        f.sync_all()?;
    }
    fs::rename(&tmp, index_path).with_context(|| {
        format!(
            "failed to atomically replace {} with {}",
            index_path.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

fn run_git(io: &IoPolicy, cwd: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = throttled_command(io, "git");
    cmd.env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .with_context(|| format!("failed to invoke git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "git {:?} failed (exit {:?}): {}{}",
            args,
            out.status.code(),
            stderr.trim(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn find_row_index(rows: &[IndexRow], query: &str) -> Result<usize> {
    let q = query.trim();
    if let Some(i) = rows.iter().position(|r| r.key == q || r.name == q) {
        return Ok(i);
    }
    let q_lower = q.to_ascii_lowercase();
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.key.to_ascii_lowercase().contains(&q_lower)
                || r.name.to_ascii_lowercase().contains(&q_lower)
        })
        .map(|(i, _)| i)
        .collect();
    match matches.len() {
        0 => bail!("repository '{}' not found in INDEX.tsv", query),
        1 => Ok(matches[0]),
        _ => {
            let names: Vec<&str> = matches.iter().map(|&i| rows[i].name.as_str()).collect();
            bail!(
                "ambiguous repository selector '{}' matched multiple entries: {}",
                query,
                names.join(", ")
            )
        }
    }
}

/// Discovers live symlinks pointing into `repos_root` without deep filesystem walks.
pub fn discover_live_symlinks(cfg: &RepoConfig) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
    let mut map: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut candidate_dirs: Vec<PathBuf> = Vec::new();

    for parent in &cfg.project_parent_roots {
        collect_child_src_third_party(parent, &mut candidate_dirs);
    }
    for dir in candidate_dirs {
        collect_third_party_symlinks_under(&dir, 2, &cfg.repos_root, &mut map);
    }

    for root in &cfg.link_scan_roots {
        let depth = if cfg.project_parent_roots.is_empty() { 4 } else { 2 };
        collect_third_party_symlinks_under(root, depth, &cfg.repos_root, &mut map);
    }

    map
}

fn collect_child_src_third_party(parent: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let tp = entry.path().join("src").join("third_party");
            if tp.is_dir() {
                out.push(tp);
            }
        }
    }
}

fn collect_third_party_symlinks_under(
    dir: &Path,
    max_depth: usize,
    repos_root: &Path,
    out: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>,
) {
    if !dir.is_dir() {
        return;
    }
    let repos_canon = repos_root
        .canonicalize()
        .unwrap_or_else(|_| repos_root.to_path_buf());

    // Inspect direct entries of `dir` using d_type (zero stat on non-symlinks).
    // Only descend into a literal `codes` subdirectory (or test project subdirs when max_depth > 2).
    if max_depth <= 2 {
        scan_symlinks_in_single_dir(dir, repos_root, &repos_canon, out);
        let codes_dir = dir.join("codes");
        if fs::symlink_metadata(&codes_dir)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
        {
            scan_symlinks_in_single_dir(&codes_dir, repos_root, &repos_canon, out);
        }
        return;
    }

    // Bounded test-root traversal (never used on real /data workstation roots)
    for entry in WalkDir::new(dir)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "build"
                    | "dist"
                    | "runs"
                    | "datasets"
                    | "models"
                    | "cache"
                    | "scratch"
                    | "logs"
                    | "archive"
                    | "outputs"
                    | "raw"
                    | "Processed"
                    | "Raw"
                    | "__pycache__"
            )
        })
        .flatten()
    {
        if entry.file_type().is_symlink() {
            record_matching_symlink(entry.path(), repos_root, &repos_canon, out);
        }
    }
}

fn scan_symlinks_in_single_dir(
    dir: &Path,
    repos_root: &Path,
    repos_canon: &Path,
    out: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
            record_matching_symlink(&entry.path(), repos_root, repos_canon, out);
        }
    }
}

fn record_matching_symlink(
    link_path: &Path,
    repos_root: &Path,
    repos_canon: &Path,
    out: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>,
) {
    let Ok(target) = fs::read_link(link_path) else {
        return;
    };
    let resolved_target = if target.is_absolute() {
        target
    } else {
        link_path
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .join(target)
    };
    if resolved_target.starts_with(repos_root) || resolved_target.starts_with(repos_canon) {
        out.entry(resolved_target)
            .or_default()
            .insert(link_path.to_path_buf());
    }
}

fn live_refs_for_row(
    row: &IndexRow,
    discovered: &BTreeMap<PathBuf, BTreeSet<PathBuf>>,
) -> BTreeSet<PathBuf> {
    let mut live = BTreeSet::new();
    let row_canon = row.path.canonicalize().ok();

    // Check recorded refs that still exist as symlinks pointing to row.path
    for r in &row.refs {
        let p = PathBuf::from(r);
        if let Ok(target) = fs::read_link(&p) {
            let matches = target == row.path
                || (row_canon.is_some() && target.canonicalize().ok() == row_canon);
            if matches {
                live.insert(p);
            }
        }
    }

    // Merge live discovered symlinks
    if let Some(links) = discovered.get(&row.path) {
        live.extend(links.iter().cloned());
    }
    if let Some(ref canon) = row_canon {
        if let Some(links) = discovered.get(canon) {
            live.extend(links.iter().cloned());
        }
    }
    live
}

fn ensure_gitignore_entry(project_dir: &Path) -> Result<bool> {
    let gi = project_dir.join(".gitignore");
    let existing = if gi.exists() {
        fs::read_to_string(&gi).with_context(|| format!("failed to read {}", gi.display()))?
    } else {
        String::new()
    };
    if existing.lines().any(|l| l.trim() == IGNORE_LINE) {
        return Ok(false);
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(IGNORE_COMMENT);
    out.push('\n');
    out.push_str(IGNORE_LINE);
    out.push('\n');
    fs::write(&gi, out).with_context(|| format!("failed to update {}", gi.display()))?;
    Ok(true)
}

fn create_or_replace_symlink(target: &Path, link: &Path) -> Result<()> {
    let parent = link
        .parent()
        .ok_or_else(|| anyhow::anyhow!("symlink path {} has no parent", link.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    if let Ok(meta) = fs::symlink_metadata(link) {
        if !meta.file_type().is_symlink() {
            bail!(
                "refuse: {} exists and is not a symlink",
                link.display()
            );
        }
    }
    // Atomic POSIX symlink replacement via temp symlink + rename (zero broken-window race)
    let file_name = link
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid symlink filename {}", link.display()))?;
    let tmp_link = parent.join(format!(".{}.dcue-tmp.{}", file_name, std::process::id()));
    if fs::symlink_metadata(&tmp_link).is_ok() {
        let _ = fs::remove_file(&tmp_link);
    }
    create_path_symlink(target, &tmp_link).with_context(|| {
        format!(
            "failed to create temp symlink {} -> {}",
            tmp_link.display(),
            target.display()
        )
    })?;
    if let Err(e) = fs::rename(&tmp_link, link) {
        let _ = fs::remove_file(&tmp_link);
        return Err(e).with_context(|| {
            format!(
                "failed to atomically replace symlink {} -> {}",
                link.display(),
                target.display()
            )
        });
    }
    Ok(())
}

// ---------- Subcommand 1: eval ----------

#[derive(Debug, Clone)]
pub struct RepoEvalOptions {
    pub url: String,
    pub agent: EvalAgent,
    pub rev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RepoEvalReport {
    pub url: String,
    pub key: String,
    pub name: String,
    pub eval_path: PathBuf,
    pub head: String,
    pub reused: bool,
}

pub fn run_repo_eval(cfg: &RepoConfig, opts: &RepoEvalOptions) -> Result<RepoEvalReport> {
    let norm = normalize_repo_url(&opts.url)?;
    let eval_dir = cfg
        .eval_base
        .join(opts.agent.as_str())
        .join("repo-eval")
        .join(&norm.name);

    let reused = if eval_dir.join(".git").exists() {
        true
    } else {
        if let Some(parent) = eval_dir.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let target_str = eval_dir.to_string_lossy().to_string();
        run_git(
            &cfg.io,
            None,
            &["clone", "--depth", "1", "--quiet", &opts.url, &target_str],
        )?;
        false
    };

    if let Some(ref rev) = opts.rev {
        if run_git(&cfg.io, Some(&eval_dir), &["checkout", "--quiet", rev]).is_err() {
            run_git(
                &cfg.io,
                Some(&eval_dir),
                &["fetch", "--depth", "1", "origin", rev],
            )?;
            run_git(
                &cfg.io,
                Some(&eval_dir),
                &["checkout", "--quiet", "FETCH_HEAD"],
            )?;
        }
    }

    let head = run_git(&cfg.io, Some(&eval_dir), &["rev-parse", "--short", "HEAD"])?;
    Ok(RepoEvalReport {
        url: opts.url.clone(),
        key: norm.key,
        name: norm.name,
        eval_path: eval_dir,
        head,
        reused,
    })
}

pub fn print_repo_eval_report(r: &RepoEvalReport) {
    let action = if r.reused { "reused eval" } else { "cloned eval" };
    println!("{} {} @ {} (shallow, not indexed)", action, r.eval_path.display(), r.head);
    println!("  key: {}", r.key);
    println!("  next: inspect, then either promote via `dcue repo add <topic> {}` or delete on Skip", r.url);
}

// ---------- Subcommand 2: add ----------

#[derive(Debug, Clone)]
pub struct RepoAddOptions {
    pub topic_or_cat: String,
    pub url: String,
    pub scope: Option<RepoScope>,
    pub project: Option<PathBuf>,
    pub link_dir: Option<PathBuf>,
    pub alias_name: Option<String>,
    pub rev: Option<String>,
    pub full: bool,
    pub status: RepoStatus,
}

#[derive(Debug, Clone)]
pub struct RepoAddReport {
    pub row: IndexRow,
    pub reused: bool,
    pub promoted_from: Option<PathBuf>,
    pub link_created: Option<PathBuf>,
    pub warnings: Vec<String>,
}

fn find_existing_eval_clone(eval_base: &Path, repo_name: &str) -> Option<PathBuf> {
    for agent in ["agy", "claude", "codex"] {
        let candidate = eval_base.join(agent).join("repo-eval").join(repo_name);
        if candidate.join(".git").exists() {
            return Some(candidate);
        }
    }
    None
}

pub fn run_repo_add(cfg: &RepoConfig, opts: &RepoAddOptions) -> Result<RepoAddReport> {
    if opts.project.is_some() && opts.link_dir.is_some() {
        bail!("--project and --link-dir are mutually exclusive");
    }

    let norm = normalize_repo_url(&opts.url)?;
    let mut warnings = Vec::new();

    // Validate topic slug
    let raw_topic = opts.topic_or_cat.as_str();
    if !is_valid_topic_slug(raw_topic) {
        bail!(
            "invalid topic '{}': must be lowercase kebab-case (standard: {})",
            raw_topic,
            STANDARD_TOPICS.join(", ")
        );
    }
    if !is_standard_topic(raw_topic) {
        warnings.push(format!(
            "non-standard topic '{}' (standard vocabulary: {})",
            raw_topic,
            STANDARD_TOPICS.join(", ")
        ));
    }
    let topic = raw_topic.to_string();

    let scope = opts
        .scope
        .clone()
        .or_else(|| {
            opts.project
                .as_deref()
                .and_then(|p| RepoScope::infer_from_path(p, &cfg.known_scopes))
        })
        .or_else(|| {
            opts.link_dir
                .as_deref()
                .and_then(|p| RepoScope::infer_from_path(p, &cfg.known_scopes))
        })
        .unwrap_or_else(RepoScope::personal);

    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;

    let mut promoted_from = None;
    let existing_idx = rows.iter().position(|r| r.key == norm.key && r.path.is_dir());

    let (mut row, reused) = if let Some(idx) = existing_idx {
        (rows.remove(idx), true)
    } else {
        let dest = cfg.layout.repo_path(&cfg.repos_root, &topic, &scope, &norm.name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        if !dest.is_dir() {
            if !opts.full {
                if let Some(eval_src) = find_existing_eval_clone(&cfg.eval_base, &norm.name) {
                    if fs::rename(&eval_src, &dest).is_ok() {
                        promoted_from = Some(eval_src);
                    }
                }
            }
            if !dest.is_dir() {
                let dest_str = dest.to_string_lossy().to_string();
                if opts.full {
                    run_git(&cfg.io, None, &["clone", "--quiet", &opts.url, &dest_str])?;
                } else {
                    run_git(
                        &cfg.io,
                        None,
                        &["clone", "--depth", "1", "--quiet", &opts.url, &dest_str],
                    )?;
                }
            }
        }

        if let Some(ref rev) = opts.rev {
            if run_git(&cfg.io, Some(&dest), &["checkout", "--quiet", rev]).is_err() {
                let fetch_args = if opts.full {
                    vec!["fetch", "origin", rev.as_str()]
                } else {
                    vec!["fetch", "--depth", "1", "origin", rev.as_str()]
                };
                run_git(&cfg.io, Some(&dest), &fetch_args)?;
                run_git(&cfg.io, Some(&dest), &["checkout", "--quiet", "FETCH_HEAD"])?;
            }
        }

        if let Some(by_topic_link) = cfg
            .layout
            .by_topic_link_path(&cfg.repos_root, &topic, &norm.name)
        {
            create_or_replace_symlink(&dest, &by_topic_link)?;
        }

        let head = run_git(&cfg.io, Some(&dest), &["rev-parse", "--short", "HEAD"])?;
        let depth = CloneDepth::detect(&dest);
        let added = Local::now().format("%Y-%m-%d").to_string();

        // Drop any stale row for the same key whose dir no longer existed
        rows.retain(|r| r.key != norm.key);

        (
            IndexRow {
                key: norm.key.clone(),
                topic,
                scope,
                name: norm.name.clone(),
                url: opts.url.clone(),
                path: dest,
                head,
                added,
                depth,
                status: opts.status,
                refs: BTreeSet::new(),
            },
            false,
        )
    };

    let link_basename = opts
        .alias_name
        .as_deref()
        .unwrap_or(&norm.default_link_name);

    let mut link_created = None;
    if let Some(ref project_dir) = opts.project {
        let link = project_dir
            .join("src")
            .join("third_party")
            .join(link_basename);
        create_or_replace_symlink(&row.path, &link)?;
        ensure_gitignore_entry(project_dir)?;
        row.refs.insert(link.to_string_lossy().to_string());
        link_created = Some(link);
    } else if let Some(ref link_dir) = opts.link_dir {
        let link = link_dir.join(link_basename);
        create_or_replace_symlink(&row.path, &link)?;
        row.refs.insert(link.to_string_lossy().to_string());
        link_created = Some(link);
    }

    rows.push(row.clone());
    write_index(&index_path, &rows)?;

    Ok(RepoAddReport {
        row,
        reused,
        promoted_from,
        link_created,
        warnings,
    })
}

pub fn print_repo_add_report(r: &RepoAddReport) {
    for w in &r.warnings {
        eprintln!("warning: {}", w);
    }
    if r.reused {
        println!(
            "reuse {} (topic={}, scope={}, depth={}, status={})",
            r.row.path.display(),
            r.row.topic,
            r.row.scope,
            r.row.depth,
            r.row.status
        );
    } else if let Some(ref src) = r.promoted_from {
        println!(
            "promoted {} -> {} @ {} (depth={})",
            src.display(),
            r.row.path.display(),
            r.row.head,
            r.row.depth
        );
    } else {
        println!(
            "cloned {} @ {} (topic={}, scope={}, depth={})",
            r.row.path.display(),
            r.row.head,
            r.row.topic,
            r.row.scope,
            r.row.depth
        );
    }
    if let Some(ref link) = r.link_created {
        println!("link {} -> {}", link.display(), r.row.path.display());
    }
}

// ---------- Subcommands 3 & 4: list & find ----------

#[derive(Debug, Clone, Default)]
pub struct RepoListFilter {
    pub topic: Option<String>,
    pub scope: Option<RepoScope>,
    pub status: Option<RepoStatus>,
}

pub fn run_repo_list(cfg: &RepoConfig, filter: &RepoListFilter) -> Result<Vec<IndexRow>> {
    let rows = read_index(&cfg.index_path())?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            filter
                .topic
                .as_deref()
                .map(|t| r.topic == t)
                .unwrap_or(true)
                && filter.scope.as_ref().map(|s| &r.scope == s).unwrap_or(true)
                && filter.status.map(|s| r.status == s).unwrap_or(true)
        })
        .collect())
}

pub fn run_repo_find(cfg: &RepoConfig, query: &str) -> Result<Vec<IndexRow>> {
    let q = query.to_ascii_lowercase();
    let rows = read_index(&cfg.index_path())?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            r.key.to_ascii_lowercase().contains(&q)
                || r.topic.to_ascii_lowercase().contains(&q)
                || r.scope.as_str().contains(&q)
                || r.name.to_ascii_lowercase().contains(&q)
                || r.status.as_str().contains(&q)
                || r.refs.iter().any(|p| p.to_ascii_lowercase().contains(&q))
        })
        .collect())
}

pub fn print_repo_rows(rows: &[IndexRow]) {
    println!("{}", INDEX_HEADER_V2.join("\t"));
    for r in rows {
        println!("{}", r.to_tsv_line());
    }
}

// ---------- Subcommand 5: unlink ----------

#[derive(Debug, Clone)]
pub struct RepoUnlinkReport {
    pub key: String,
    pub name: String,
    pub unlinked_path: PathBuf,
    pub removed_from_fs: bool,
    pub remaining_refs: usize,
}

pub fn run_repo_unlink(
    cfg: &RepoConfig,
    target: &str,
    link_path: &Path,
) -> Result<RepoUnlinkReport> {
    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;
    let idx = find_row_index(&rows, target)?;
    let row = &mut rows[idx];

    let mut removed_from_fs = false;
    if let Ok(meta) = fs::symlink_metadata(link_path) {
        if !meta.file_type().is_symlink() {
            bail!(
                "refuse: {} exists and is not a symlink",
                link_path.display()
            );
        }
        let link_target = fs::read_link(link_path)?;
        let matches = link_target == row.path
            || (row.path.exists()
                && link_target.canonicalize().ok() == row.path.canonicalize().ok());
        if !matches {
            bail!(
                "refuse: symlink {} points to {}, not {}",
                link_path.display(),
                link_target.display(),
                row.path.display()
            );
        }
        fs::remove_file(link_path)
            .with_context(|| format!("failed to remove symlink {}", link_path.display()))?;
        removed_from_fs = true;
    }

    let link_str = link_path.to_string_lossy().to_string();
    row.refs.remove(&link_str);

    // Also prune any dead symlinks recorded on this row
    row.refs.retain(|r| fs::symlink_metadata(r).is_ok());

    let report = RepoUnlinkReport {
        key: row.key.clone(),
        name: row.name.clone(),
        unlinked_path: link_path.to_path_buf(),
        removed_from_fs,
        remaining_refs: row.refs.len(),
    };

    write_index(&index_path, &rows)?;
    Ok(report)
}

pub fn print_repo_unlink_report(r: &RepoUnlinkReport) {
    println!(
        "unlinked {} from {} (fs_removed={}, remaining_refs={})",
        r.unlinked_path.display(),
        r.name,
        r.removed_from_fs,
        r.remaining_refs
    );
    if r.remaining_refs == 0 {
        println!(
            "note: {} now has 0 refs; remove with `dcue repo remove {} --apply`",
            r.name, r.name
        );
    }
}

// ---------- Subcommand 6: remove ----------

#[derive(Debug, Clone)]
pub struct RepoRemoveOptions {
    pub target: String,
    pub force: bool,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct RepoRemoveReport {
    pub key: String,
    pub name: String,
    pub path: PathBuf,
    pub live_refs: Vec<PathBuf>,
    pub applied: bool,
}

pub fn run_repo_remove(cfg: &RepoConfig, opts: &RepoRemoveOptions) -> Result<RepoRemoveReport> {
    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;
    let idx = find_row_index(&rows, &opts.target)?;
    let discovered = discover_live_symlinks(cfg);
    let live_refs: Vec<PathBuf> = live_refs_for_row(&rows[idx], &discovered)
        .into_iter()
        .collect();

    if !live_refs.is_empty() && !opts.force {
        let list: Vec<String> = live_refs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        bail!(
            "refuse to remove '{}': {} active symlink(s) still reference it: {} (unlink first or pass --force)",
            rows[idx].name,
            live_refs.len(),
            list.join(", ")
        );
    }

    let row = rows[idx].clone();
    if opts.apply {
        if opts.force {
            for link in &live_refs {
                if fs::symlink_metadata(link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    fs::remove_file(link).with_context(|| {
                        format!("failed to unlink {} during forced remove", link.display())
                    })?;
                }
            }
        }
        if row.path.exists() {
            if !is_safe_strict_child(&row.path, &cfg.repos_root) {
                bail!(
                    "safety refuse: {} is not a strict descendant of {}",
                    row.path.display(),
                    cfg.repos_root.display()
                );
            }
            remove_dir_throttled(&cfg.io, &row.path)?;
        }
        // Clean up any by-topic symlink if present
        let by_topic = cfg
            .repos_root
            .join("by-topic")
            .join(&row.topic)
            .join(&row.name);
        if fs::symlink_metadata(&by_topic)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(&by_topic);
        }

        rows.remove(idx);
        write_index(&index_path, &rows)?;
    }

    Ok(RepoRemoveReport {
        key: row.key,
        name: row.name,
        path: row.path,
        live_refs,
        applied: opts.apply,
    })
}

pub fn print_repo_remove_report(r: &RepoRemoveReport) {
    let prefix = if r.applied { "[APPLIED]" } else { "[DRY-RUN]" };
    println!(
        "{} remove {} ({}) — live_refs={}",
        prefix,
        r.name,
        r.path.display(),
        r.live_refs.len()
    );
    for l in &r.live_refs {
        println!("  unlink: {}", l.display());
    }
    if !r.applied {
        println!("Run with `--apply` to execute removal.");
    }
}

fn remove_dir_throttled(io: &IoPolicy, dir: &Path) -> Result<()> {
    let status = throttled_command(io, "rm")
        .args(["-rf", "--"])
        .arg(dir)
        .status()
        .with_context(|| format!("failed to invoke rm -rf {}", dir.display()))?;
    if !status.success() {
        bail!("rm -rf {} failed with {:?}", dir.display(), status.code());
    }
    Ok(())
}

// ---------- Subcommand 7: prune ----------

#[derive(Debug, Clone)]
pub struct RepoPruneOptions {
    pub eval_max_age_hours: u64,
    pub apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneCategory {
    ZeroRefIndexed,
    SkipStatusIndexed,
    UnindexedOrphanDir,
    StaleEvalClone,
}

impl fmt::Display for PruneCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroRefIndexed => f.write_str("refs=0"),
            Self::SkipStatusIndexed => f.write_str("status=skip"),
            Self::UnindexedOrphanDir => f.write_str("unindexed-orphan"),
            Self::StaleEvalClone => f.write_str("stale-eval"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PruneCandidate {
    pub category: PruneCategory,
    pub path: PathBuf,
    pub key: Option<String>,
    pub blocked_by_refs: Vec<PathBuf>,
    pub removed: bool,
}

#[derive(Debug, Clone)]
pub struct RepoPruneReport {
    pub candidates: Vec<PruneCandidate>,
    pub applied: bool,
}

/// Finds git repository directories under `repos_root` (up to depth 3, skipping `.git` and `by-topic`).
fn discover_repo_dirs_on_disk(repos_root: &Path) -> Vec<PathBuf> {
    if !repos_root.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut it = WalkDir::new(repos_root)
        .min_depth(2)
        .max_depth(3)
        .follow_links(false)
        .into_iter();
    while let Some(Ok(entry)) = it.next() {
        if !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name == "by-topic" || name == ".git" || name.starts_with('.') {
            it.skip_current_dir();
            continue;
        }
        if entry.path().join(".git").exists() {
            found.push(entry.into_path());
            it.skip_current_dir();
        }
    }
    found.sort();
    found
}

pub fn run_repo_prune(cfg: &RepoConfig, opts: &RepoPruneOptions) -> Result<RepoPruneReport> {
    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;
    let discovered = discover_live_symlinks(cfg);
    let mut candidates = Vec::new();
    let mut keys_to_remove: BTreeSet<String> = BTreeSet::new();

    // 1 & 2: Indexed rows with status=skip or refs=0
    for row in &rows {
        let live_refs: Vec<PathBuf> = live_refs_for_row(row, &discovered).into_iter().collect();
        if row.status == RepoStatus::Skip {
            let mut removed = false;
            if opts.apply && live_refs.is_empty() {
                if row.path.exists() && is_safe_strict_child(&row.path, &cfg.repos_root) {
                    remove_dir_throttled(&cfg.io, &row.path)?;
                }
                keys_to_remove.insert(row.key.clone());
                removed = true;
            }
            candidates.push(PruneCandidate {
                category: PruneCategory::SkipStatusIndexed,
                path: row.path.clone(),
                key: Some(row.key.clone()),
                blocked_by_refs: live_refs,
                removed,
            });
        } else if live_refs.is_empty() {
            let mut removed = false;
            if opts.apply {
                if row.path.exists() && is_safe_strict_child(&row.path, &cfg.repos_root) {
                    remove_dir_throttled(&cfg.io, &row.path)?;
                }
                keys_to_remove.insert(row.key.clone());
                removed = true;
            }
            candidates.push(PruneCandidate {
                category: PruneCategory::ZeroRefIndexed,
                path: row.path.clone(),
                key: Some(row.key.clone()),
                blocked_by_refs: Vec::new(),
                removed,
            });
        }
    }

    // 3: Unindexed git dirs on disk under repos_root
    let indexed_paths: BTreeSet<PathBuf> = rows
        .iter()
        .map(|r| r.path.canonicalize().unwrap_or_else(|_| r.path.clone()))
        .collect();
    for dir in discover_repo_dirs_on_disk(&cfg.repos_root) {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if !indexed_paths.contains(&canon) {
            let live_refs: Vec<PathBuf> = discovered
                .get(&dir)
                .into_iter()
                .chain(discovered.get(&canon))
                .flatten()
                .cloned()
                .collect();
            let mut removed = false;
            if opts.apply && live_refs.is_empty() && is_safe_strict_child(&dir, &cfg.repos_root) {
                remove_dir_throttled(&cfg.io, &dir)?;
                removed = true;
            }
            candidates.push(PruneCandidate {
                category: PruneCategory::UnindexedOrphanDir,
                path: dir,
                key: None,
                blocked_by_refs: live_refs,
                removed,
            });
        }
    }

    // 4: Stale eval clones under <eval_base>/*/repo-eval/* older than eval_max_age_hours
    let now = SystemTime::now();
    let max_age = Duration::from_secs(opts.eval_max_age_hours.saturating_mul(3600));
    if cfg.eval_base.is_dir() {
        if let Ok(agents) = fs::read_dir(&cfg.eval_base) {
            for agent_entry in agents.flatten() {
                let eval_root = agent_entry.path().join("repo-eval");
                if !eval_root.is_dir() {
                    continue;
                }
                if let Ok(clones) = fs::read_dir(&eval_root) {
                    for clone_entry in clones.flatten() {
                        let p = clone_entry.path();
                        let Ok(meta) = fs::metadata(&p) else {
                            continue;
                        };
                        let Ok(mtime) = meta.modified() else {
                            continue;
                        };
                        let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
                        if age >= max_age {
                            let mut removed = false;
                            if opts.apply && is_safe_strict_child(&p, &eval_root) {
                                remove_dir_throttled(&cfg.io, &p)?;
                                removed = true;
                            }
                            candidates.push(PruneCandidate {
                                category: PruneCategory::StaleEvalClone,
                                path: p,
                                key: None,
                                blocked_by_refs: Vec::new(),
                                removed,
                            });
                        }
                    }
                }
            }
        }
    }

    if opts.apply && !keys_to_remove.is_empty() {
        rows.retain(|r| !keys_to_remove.contains(&r.key));
        write_index(&index_path, &rows)?;
    }

    Ok(RepoPruneReport {
        candidates,
        applied: opts.apply,
    })
}

pub fn print_repo_prune_report(r: &RepoPruneReport) {
    let prefix = if r.applied { "[APPLIED]" } else { "[DRY-RUN]" };
    println!(
        "{} repo prune: {} candidate(s)",
        prefix,
        r.candidates.len()
    );
    for c in &r.candidates {
        let status = if !c.blocked_by_refs.is_empty() {
            format!("BLOCKED ({} active refs)", c.blocked_by_refs.len())
        } else if c.removed {
            "REMOVED".to_string()
        } else {
            "ELIGIBLE".to_string()
        };
        println!("  [{}] {} — {}", c.category, c.path.display(), status);
    }
    if !r.applied && !r.candidates.is_empty() {
        println!("Run with `--apply` to delete eligible items.");
    }
}

// ---------- Subcommand 8: shallowize ----------

#[derive(Debug, Clone)]
pub struct RepoShallowizeOptions {
    pub target: Option<String>,
    pub all: bool,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct ShallowizeEntry {
    pub name: String,
    pub path: PathBuf,
    pub head_before: String,
    pub head_after: Option<String>,
    pub already_shallow: bool,
    pub applied: bool,
}

#[derive(Debug, Clone)]
pub struct RepoShallowizeReport {
    pub entries: Vec<ShallowizeEntry>,
    pub applied: bool,
}

pub fn run_repo_shallowize(
    cfg: &RepoConfig,
    opts: &RepoShallowizeOptions,
) -> Result<RepoShallowizeReport> {
    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;
    let target_indices: Vec<usize> = if opts.all {
        (0..rows.len()).collect()
    } else if let Some(ref t) = opts.target {
        vec![find_row_index(&rows, t)?]
    } else {
        bail!("specify either <key|name> or --all");
    };

    let mut entries = Vec::new();
    let mut index_changed = false;

    for idx in target_indices {
        let row = &mut rows[idx];
        if !row.path.join(".git").exists() {
            bail!(
                "repository {} at {} has no .git directory",
                row.name,
                row.path.display()
            );
        }

        let head_before = run_git(&cfg.io, Some(&row.path), &["rev-parse", "HEAD"])?;
        if CloneDepth::detect(&row.path) == CloneDepth::Shallow {
            if row.depth != CloneDepth::Shallow {
                row.depth = CloneDepth::Shallow;
                index_changed = true;
            }
            entries.push(ShallowizeEntry {
                name: row.name.clone(),
                path: row.path.clone(),
                head_before,
                head_after: None,
                already_shallow: true,
                applied: false,
            });
            continue;
        }

        // Refuse if working tree has local modifications
        let porcelain = run_git(&cfg.io, Some(&row.path), &["status", "--porcelain"])?;
        if !porcelain.is_empty() {
            bail!(
                "refuse to shallowize '{}': working tree is dirty at {}",
                row.name,
                row.path.display()
            );
        }

        if !opts.apply {
            entries.push(ShallowizeEntry {
                name: row.name.clone(),
                path: row.path.clone(),
                head_before,
                head_after: None,
                already_shallow: false,
                applied: false,
            });
            continue;
        }

        let tree_before = run_git(&cfg.io, Some(&row.path), &["rev-parse", "HEAD^{tree}"])?;
        let origin_url = run_git(&cfg.io, Some(&row.path), &["remote", "get-url", "origin"])
            .unwrap_or_else(|_| row.url.clone());
        let branch_opt =
            run_git(&cfg.io, Some(&row.path), &["symbolic-ref", "--short", "HEAD"]).ok();

        let parent = row
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("repo path {} has no parent", row.path.display()))?;
        let staging = parent.join(format!(".{}.shallowize.tmp", row.name));
        let backup = parent.join(format!(".{}.shallowize.bak", row.name));
        if staging.exists() {
            remove_dir_throttled(&cfg.io, &staging)?;
        }
        if backup.exists() {
            remove_dir_throttled(&cfg.io, &backup)?;
        }

        let staging_res: Result<String> = (|| {
            let staging_str = staging.to_string_lossy().to_string();
            run_git(&cfg.io, None, &["init", "--quiet", &staging_str])?;
            run_git(
                &cfg.io,
                Some(&staging),
                &["remote", "add", "origin", &origin_url],
            )?;
            let local_url = format!("file://{}", row.path.display());
            run_git(
                &cfg.io,
                Some(&staging),
                &["fetch", "--no-tags", "--depth", "1", &local_url, "HEAD"],
            )?;
            if let Some(ref br) = branch_opt {
                run_git(
                    &cfg.io,
                    Some(&staging),
                    &["checkout", "--quiet", "-b", br, "FETCH_HEAD"],
                )?;
            } else {
                run_git(
                    &cfg.io,
                    Some(&staging),
                    &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
                )?;
            }

            if CloneDepth::detect(&staging) != CloneDepth::Shallow {
                bail!("staging clone at {} is not shallow", staging.display());
            }
            let head_after = run_git(&cfg.io, Some(&staging), &["rev-parse", "HEAD"])?;
            let tree_after = run_git(&cfg.io, Some(&staging), &["rev-parse", "HEAD^{tree}"])?;
            let status_after = run_git(&cfg.io, Some(&staging), &["status", "--porcelain"])?;
            if head_after != head_before {
                bail!(
                    "HEAD mismatch after shallowize: before={} after={}",
                    head_before,
                    head_after
                );
            }
            if tree_after != tree_before {
                bail!(
                    "tree mismatch after shallowize: before={} after={}",
                    tree_before,
                    tree_after
                );
            }
            if !status_after.is_empty() {
                bail!("unexpected dirty working tree after shallowize");
            }
            Ok(head_after)
        })();

        let head_after = match staging_res {
            Ok(h) => h,
            Err(e) => {
                let _ = remove_dir_throttled(&cfg.io, &staging);
                return Err(e);
            }
        };

        // Atomic swap on same filesystem
        fs::rename(&row.path, &backup).with_context(|| {
            format!(
                "failed to move {} to backup {}",
                row.path.display(),
                backup.display()
            )
        })?;
        if let Err(e) = fs::rename(&staging, &row.path) {
            let _ = fs::rename(&backup, &row.path);
            let _ = remove_dir_throttled(&cfg.io, &staging);
            return Err(e).with_context(|| {
                format!(
                    "failed to swap {} into {}",
                    staging.display(),
                    row.path.display()
                )
            });
        }
        remove_dir_throttled(&cfg.io, &backup)?;

        row.depth = CloneDepth::Shallow;
        index_changed = true;
        entries.push(ShallowizeEntry {
            name: row.name.clone(),
            path: row.path.clone(),
            head_before,
            head_after: Some(head_after),
            already_shallow: false,
            applied: true,
        });
    }

    if opts.apply && index_changed {
        write_index(&index_path, &rows)?;
    }

    Ok(RepoShallowizeReport {
        entries,
        applied: opts.apply,
    })
}

pub fn print_repo_shallowize_report(r: &RepoShallowizeReport) {
    let prefix = if r.applied { "[APPLIED]" } else { "[DRY-RUN]" };
    println!("{} repo shallowize: {} repo(s)", prefix, r.entries.len());
    for e in &r.entries {
        if e.already_shallow {
            println!("  [SKIP] {} already shallow ({})", e.name, &e.head_before[..8.min(e.head_before.len())]);
        } else if e.applied {
            println!(
                "  [OK] {} shallowized (HEAD verified == {})",
                e.name,
                e.head_after.as_deref().unwrap_or("")
            );
        } else {
            println!(
                "  [PLAN] {} ({}) FULL -> shallow @ {}",
                e.name,
                e.path.display(),
                e.head_before
            );
        }
    }
    if !r.applied && r.entries.iter().any(|e| !e.already_shallow) {
        println!("Run with `--apply` to convert FULL clones to depth-1.");
    }
}

// ---------- Subcommand 9: migrate-topics ----------

#[derive(Debug, Clone)]
pub struct RepoMigrateOptions {
    pub layout: RepoLayout,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct MigrateMove {
    pub name: String,
    pub topic: String,
    pub scope: RepoScope,
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub by_topic_link: Option<PathBuf>,
    pub rewritten_symlinks: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RepoMigrateReport {
    pub layout: RepoLayout,
    pub moves: Vec<MigrateMove>,
    pub applied: bool,
}

pub fn run_repo_migrate_topics(
    cfg: &RepoConfig,
    opts: &RepoMigrateOptions,
) -> Result<RepoMigrateReport> {
    let index_path = cfg.index_path();
    let mut rows = read_index(&index_path)?;
    let discovered = discover_live_symlinks(cfg);
    let mut moves = Vec::new();

    for row in &mut rows {
        let old_path = row.path.clone();
        let new_path = opts
            .layout
            .repo_path(&cfg.repos_root, &row.topic, &row.scope, &row.name);
        let by_topic_link =
            opts.layout
                .by_topic_link_path(&cfg.repos_root, &row.topic, &row.name);
        let live_links: Vec<PathBuf> = live_refs_for_row(row, &discovered).into_iter().collect();

        if opts.apply {
            if old_path != new_path && old_path.exists() {
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("failed to create {}", parent.display()))?;
                }
                if new_path.exists() {
                    bail!(
                        "migration collision: target {} already exists",
                        new_path.display()
                    );
                }
                fs::rename(&old_path, &new_path).with_context(|| {
                    format!(
                        "failed to move {} -> {}",
                        old_path.display(),
                        new_path.display()
                    )
                })?;
            }
            for link in &live_links {
                create_or_replace_symlink(&new_path, link)?;
                if !link.exists() || fs::read_link(link).ok().as_deref() != Some(new_path.as_path())
                {
                    bail!(
                        "symlink verification failed after migration: {} does not resolve to {}",
                        link.display(),
                        new_path.display()
                    );
                }
            }
            if let Some(ref bt) = by_topic_link {
                create_or_replace_symlink(&new_path, bt)?;
                if !bt.exists() {
                    bail!("by-topic symlink verification failed: {}", bt.display());
                }
            }
            row.path = new_path.clone();
            row.depth = CloneDepth::detect(&row.path);
            row.refs = live_links
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
        }

        moves.push(MigrateMove {
            name: row.name.clone(),
            topic: row.topic.clone(),
            scope: row.scope.clone(),
            old_path,
            new_path,
            by_topic_link,
            rewritten_symlinks: live_links,
        });
    }

    if opts.apply {
        write_index(&index_path, &rows)?;
    }

    Ok(RepoMigrateReport {
        layout: opts.layout,
        moves,
        applied: opts.apply,
    })
}

pub fn print_repo_migrate_report(r: &RepoMigrateReport) {
    let prefix = if r.applied { "[APPLIED]" } else { "[DRY-RUN]" };
    println!(
        "{} repo migrate-topics (layout={}): {} repo(s)",
        prefix,
        r.layout.as_str(),
        r.moves.len()
    );
    for m in &r.moves {
        println!(
            "  {} [topic={}, scope={}]: {} -> {} (symlinks={})",
            m.name,
            m.topic,
            m.scope,
            m.old_path.display(),
            m.new_path.display(),
            m.rewritten_symlinks.len()
        );
        if let Some(ref bt) = m.by_topic_link {
            println!("    by-topic symlink: {}", bt.display());
        }
    }
    if !r.applied {
        println!("Run with `--apply` to execute migration and upgrade INDEX.tsv.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_repo_urls() {
        let a = normalize_repo_url("https://github.com/ggml-org/llama.cpp.git/").unwrap();
        assert_eq!(a.key, "github.com/ggml-org/llama.cpp");
        assert_eq!(a.name, "ggml-org__llama.cpp");
        assert_eq!(a.default_link_name, "llama.cpp");

        let b = normalize_repo_url("git@github.com:RobLe3/cc-blender-skill.git").unwrap();
        assert_eq!(b.key, "github.com/RobLe3/cc-blender-skill");
        assert_eq!(b.name, "RobLe3__cc-blender-skill");
        assert_eq!(b.default_link_name, "cc-blender-skill");

        let c = normalize_repo_url(
            "https://huggingface.co/spaces/rafaelcaricio/portrait-acting-studio",
        )
        .unwrap();
        assert_eq!(
            c.key,
            "huggingface.co/spaces/rafaelcaricio/portrait-acting-studio"
        );
        assert_eq!(c.name, "rafaelcaricio__portrait-acting-studio");
        assert_eq!(c.default_link_name, "portrait-acting-studio");
    }

    #[test]
    fn test_topic_validation_and_inference() {
        assert!(is_valid_topic_slug("llm-slm"));
        assert!(is_valid_topic_slug("3d-avatar"));
        assert!(is_standard_topic("blender"));
        assert!(!is_standard_topic("custom-topic"));
        assert!(is_valid_topic_slug("custom-topic"));
        assert!(!is_valid_topic_slug("../escape"));
        assert!(!is_valid_topic_slug("UpperCase"));

        assert_eq!(infer_default_topic("ggml-org__llama.cpp"), "llm-slm");
        assert_eq!(infer_default_topic("storytold__artcraft"), "video-comfyui");
        assert_eq!(infer_default_topic("FyroxEngine__Fyrox"), "game-engine");
        assert_eq!(infer_default_topic("ahujasid__mcp-for-blender"), "blender");
        assert_eq!(infer_default_topic("azakhary__humanoit"), "3d-avatar");
        assert_eq!(infer_default_topic("wrong-nebula__sculta"), "3d-avatar");
        assert_eq!(
            infer_default_topic("yedp123__ComfyUI-Yedp-Face3D"),
            "video-comfyui"
        );
        assert_eq!(
            infer_default_topic("callabledev__callable-lipsync"),
            "audio-lipsync"
        );
    }

    #[test]
    fn test_layout_paths() {
        let root = Path::new("/srv/repos");
        let work = RepoScope::parse("work").unwrap();
        assert_eq!(
            RepoLayout::TopicFlat.repo_path(root, "llm-slm", &work, "ggml-org__llama.cpp"),
            PathBuf::from("/srv/repos/llm-slm/ggml-org__llama.cpp")
        );
        assert_eq!(
            RepoLayout::DomainTopic.repo_path(root, "llm-slm", &work, "ggml-org__llama.cpp"),
            PathBuf::from("/srv/repos/work/llm-slm/ggml-org__llama.cpp")
        );
        assert_eq!(
            RepoLayout::DomainByTopic.repo_path(root, "llm-slm", &work, "ggml-org__llama.cpp"),
            PathBuf::from("/srv/repos/work/ggml-org__llama.cpp")
        );
        assert_eq!(
            RepoLayout::DomainByTopic.by_topic_link_path(root, "llm-slm", "ggml-org__llama.cpp"),
            Some(PathBuf::from("/srv/repos/by-topic/llm-slm/ggml-org__llama.cpp"))
        );
    }
}
