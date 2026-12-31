//! Agentic disk reorganization dispatcher (`dcue-worker`) backed by Lico sessions.
//!
//! Routes reorganization work automatically:
//! - Target `local` -> spawns/focuses `dcue-worker` in the local Lico host.
//! - Target SSH `<host>` with a running remote Lico host -> spawns/resumes `dcue-worker`
//!   directly on that SSH host's Lico daemon (`ssh <host> 'lico session ...'`).
//! - Target SSH `<host>` without a remote Lico host -> spawns/focuses `dcue-worker-<host>`
//!   in the local Lico host with an SSH disk reorganization mission prompt.

use crate::commands::ssh::{
    build_ssh_command, discover_ssh_hosts, probe_local_mounts, probe_ssh_host, run_command_bounded,
    shell_quote, valid_ssh_host, HostProbeState, RawMountInfo, SshHostProbe, REMOTE_PATH_PRELUDE,
};
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// Execution route selected for a `dcue-worker` reorganization session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerRoute {
    /// Local Lico daemon reorganizes the local workstation disks.
    LocalLicoForLocal,
    /// Remote Lico daemon running on `host` reorganizes `host`'s own local disks.
    RemoteLicoOnSsh { host: String },
    /// Local Lico daemon runs an agent that connects to `host` over SSH to reorganize its disks.
    LocalLicoForSsh { host: String },
}

impl WorkerRoute {
    pub fn session_name(&self) -> String {
        match self {
            WorkerRoute::LocalLicoForLocal | WorkerRoute::RemoteLicoOnSsh { .. } => {
                "dcue-worker".to_string()
            }
            WorkerRoute::LocalLicoForSsh { host } => {
                let mut name = format!("dcue-worker-{host}");
                name.truncate(36);
                name
            }
        }
    }

    pub fn label(&self) -> String {
        match self {
            WorkerRoute::LocalLicoForLocal => "local-lico -> local".to_string(),
            WorkerRoute::RemoteLicoOnSsh { host } => format!("remote-lico@{host} -> {host}"),
            WorkerRoute::LocalLicoForSsh { host } => format!("local-lico -> ssh:{host}"),
        }
    }
}

/// Options for starting or inspecting a `dcue-worker` Lico session.
#[derive(Debug, Clone, Default)]
pub struct WorkerStartOptions {
    /// Target host: `None` or `Some("local")` for local workstation, or an SSH host alias.
    pub host: Option<String>,
    /// Optional target root directory to organize (e.g. `/mnt/data` or `$HOME/workspace`).
    pub root: Option<String>,
    /// Explicit Lico provider (`agy`, `claude`, `codex`); auto-detected from Lico accounts if None.
    pub provider: Option<String>,
    /// Force routing through local Lico even if a remote Lico host is running on the SSH target.
    pub via_local: bool,
    /// Preview the route, session name, and mission prompt without creating/sending to a session.
    pub dry_run: bool,
}

/// Status of local Lico discovery and candidate `dcue-worker` session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStatusReport {
    pub target_host: String,
    pub route: WorkerRoute,
    pub session_name: String,
    pub local_lico_bin: Option<String>,
    pub local_lico_running: bool,
    pub remote_lico_running: bool,
    pub existing_session_id: Option<String>,
    pub existing_session_state: Option<String>,
    pub recommended_provider: String,
    pub target_dcue_ready: bool,
    pub mounts: Vec<RawMountInfo>,
}

/// Result returned when starting or previewing a `dcue-worker` session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerDispatchReport {
    pub target_host: String,
    pub route: WorkerRoute,
    pub session_name: String,
    pub provider: String,
    pub dry_run: bool,
    pub dispatched: bool,
    pub reused_existing: bool,
    pub session_id: Option<String>,
    pub message: String,
    pub mission_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicoSessionSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicoAccountSummary {
    pub id: String,
    pub provider: String,
    pub is_default: bool,
    pub ssh_host: Option<String>,
}

/// Pure routing decision matching the user's specification:
/// - `local` -> `LocalLicoForLocal`
/// - SSH `<host>` with running remote Lico (and not `via_local`) -> `RemoteLicoOnSsh`
/// - SSH `<host>` otherwise -> `LocalLicoForSsh`
pub fn resolve_worker_route(
    target_host: Option<&str>,
    remote_lico_running: bool,
    via_local: bool,
) -> WorkerRoute {
    let normalized = target_host
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"));
    match normalized {
        None => WorkerRoute::LocalLicoForLocal,
        Some(host) => {
            if remote_lico_running && !via_local {
                WorkerRoute::RemoteLicoOnSsh {
                    host: host.to_string(),
                }
            } else {
                WorkerRoute::LocalLicoForSsh {
                    host: host.to_string(),
                }
            }
        }
    }
}

/// Finds the local `lico` binary across `PATH`, `$HOME/bin`, `$HOME/.local/bin`, `$HOME/.cargo/bin`,
/// and companion directory next to the current `dcue` executable.
pub fn find_local_lico_bin() -> Option<PathBuf> {
    if let Ok(custom) = env::var("DCUE_LICO_BIN") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let bin_name = if cfg!(windows) { "lico.exe" } else { "lico" };

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join(bin_name);
            if sib.is_file() {
                return Some(sib);
            }
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Some(home) = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        for rel in ["bin", ".local/bin", ".cargo/bin"] {
            let cand = home.join(rel).join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(unix)]
    if let Some(real_home) = crate::commands::ssh::detect_unix_passwd_home() {
        for rel in ["bin", ".local/bin", ".cargo/bin"] {
            let cand = real_home.join(rel).join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn resolve_local_lico_socket() -> Option<String> {
    if let Ok(sock) = env::var("LICO_SOCKET") {
        let trimmed = sock.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed).join("lico").join("host.sock");
            if p.exists() {
                return Some(p.display().to_string());
            }
        }
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn geteuid() -> u32;
        }
        let uid = unsafe { geteuid() };
        let p = PathBuf::from(format!("/run/user/{uid}/lico/host.sock"));
        if p.exists() {
            return Some(p.display().to_string());
        }
    }
    None
}

fn build_local_lico_cmd(bin: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(sock) = resolve_local_lico_socket() {
        cmd.arg("--socket").arg(sock);
    }
    cmd.args(args);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_lico_cli(
    remote_ssh: Option<&str>,
    local_bin: Option<&Path>,
    args: &[&str],
    stdin_payload: Option<&[u8]>,
) -> Result<(bool, String, String)> {
    match remote_ssh {
        Some(host) => {
            let mut cmd = build_ssh_command(host, 4)?;
            let mut joined = String::from(REMOTE_PATH_PRELUDE);
            joined.push_str(" lico");
            for a in args {
                joined.push(' ');
                joined.push_str(&shell_quote(a));
            }
            cmd.arg(joined);
            run_command_bounded(cmd, stdin_payload, Duration::from_secs(12))
        }
        None => {
            let Some(bin) = local_bin else {
                bail!("lico CLI binary not found in PATH or ~/.local/bin or ~/bin");
            };
            let cmd = build_local_lico_cmd(bin, args);
            run_command_bounded(cmd, stdin_payload, Duration::from_secs(10))
        }
    }
}

/// Parses `lico session list` JSON output into structured summaries.
pub fn parse_lico_sessions(raw: &str) -> Vec<LicoSessionSummary> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    val.get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row
                .get("session")
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)?
                .to_string();
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = row
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let cwd = row
                .get("cwd")
                .or_else(|| row.get("folder"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(LicoSessionSummary {
                id,
                name,
                state,
                cwd,
            })
        })
        .collect()
}

/// Parses `lico account list` JSON output into structured account summaries.
pub fn parse_lico_accounts(raw: &str) -> Vec<LicoAccountSummary> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    val.get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row.get("id").and_then(Value::as_str)?.to_string();
            let provider = row.get("provider").and_then(Value::as_str)?.to_string();
            let is_default = row
                .get("default")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ssh_host = row
                .get("ssh_host")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(LicoAccountSummary {
                id,
                provider,
                is_default,
                ssh_host,
            })
        })
        .collect()
}

/// Selects the best provider and optional account ID for creating a `dcue-worker` session.
pub fn pick_lico_provider(
    explicit_provider: Option<&str>,
    accounts: &[LicoAccountSummary],
    ssh_host_for_local_lico: Option<&str>,
) -> (String, Option<String>) {
    if let Some(p) = explicit_provider.map(str::trim).filter(|s| !s.is_empty()) {
        let acct = accounts
            .iter()
            .find(|a| a.provider == p && a.is_default && a.ssh_host.is_none())
            .or_else(|| accounts.iter().find(|a| a.provider == p && a.ssh_host.is_none()))
            .map(|a| a.id.clone());
        return (p.to_string(), acct);
    }

    // If local Lico has an account bound directly to the target SSH host, prefer it.
    if let Some(target) = ssh_host_for_local_lico {
        if let Some(a) = accounts
            .iter()
            .find(|a| a.ssh_host.as_deref() == Some(target))
        {
            return (a.provider.clone(), Some(a.id.clone()));
        }
    }

    // Otherwise prefer the host's default local account (agy -> claude -> codex).
    for pref in ["agy", "claude", "codex"] {
        if let Some(a) = accounts
            .iter()
            .find(|a| a.provider == pref && a.is_default && a.ssh_host.is_none())
        {
            return (a.provider.clone(), Some(a.id.clone()));
        }
    }
    for pref in ["agy", "claude", "codex"] {
        if let Some(a) = accounts
            .iter()
            .find(|a| a.provider == pref && a.ssh_host.is_none())
        {
            return (a.provider.clone(), Some(a.id.clone()));
        }
    }

    ("agy".to_string(), None)
}

/// Builds the structured disk-reorganization mission prompt for `dcue-worker`.
pub fn build_worker_mission_prompt(
    route: &WorkerRoute,
    target_root: Option<&str>,
    mounts: &[RawMountInfo],
    top_dirs: &[String],
    target_dcue_ready: bool,
    doctor_summary: Option<&str>,
) -> String {
    let mut out = String::new();
    let target_desc = match route {
        WorkerRoute::LocalLicoForLocal => "this local workstation (`local`)".to_string(),
        WorkerRoute::RemoteLicoOnSsh { host } => {
            format!("this host (`{host}`, executed locally via remote Lico host)")
        }
        WorkerRoute::LocalLicoForSsh { host } => {
            format!("remote SSH host `{host}` (connect via `ssh {host}`)")
        }
    };

    out.push_str(&format!(
        "You are `dcue-worker`, a dedicated disk and directory organization agent launched by `dcue` for {target_desc}.\n\n"
    ));

    out.push_str("### 1. Current Host State\n");
    if let Some(root) = target_root {
        out.push_str(&format!("- Requested focus root: `{root}`\n"));
    }
    out.push_str(&format!(
        "- Current `dcue` setup: {}\n",
        if target_dcue_ready {
            "initialized (re-refining / reorganizing existing managed workspace)"
        } else {
            "unorganized / first-time workspace (not yet structured for dcue visualization)"
        }
    ));
    if let Some(doc) = doctor_summary {
        out.push_str(&format!("- Doctor summary: {doc}\n"));
    }
    if !mounts.is_empty() {
        out.push_str("- Detected disk mounts:\n");
        for m in mounts.iter().take(10) {
            out.push_str(&format!(
                "  - `{}`: {} used / {} total ({:.1}%, {} free)\n",
                m.mount_point, m.used_human, m.total_human, m.used_pct, m.avail_human
            ));
        }
    }
    if !top_dirs.is_empty() {
        out.push_str("- Sample existing top-level directories:\n");
        for d in top_dirs.iter().take(16) {
            out.push_str(&format!("  - `{d}`\n"));
        }
    }

    out.push_str(
        "\n### 2. Target Canonical `dcue` Directory Layout\n\
         Organize the disk into the clean, self-describing `dcue` layout so `dcue` GUI / `--web` / `dcue find` work automatically:\n\
         - **Warm / primary storage root** (large capacity): `code/`, `shared/registry/` (`policy.toml`, `catalog.json`, `CATALOG.md`), `shared/datasets/`, `shared/models/`, `archive/`, `work/`\n\
         - **Hot / fast NVMe root** (optional, when a faster tier exists): `work/`, `shared/`, `runtime/`, `cache/`, `tmp/`\n\
         - **Domain isolation**: separate domains (default `work`, `personal`, `sandbox`, or user-approved slugs in `policy.toml`) with per-project `manifest.toml`\n\
         - **Registry bootstrap & refresh**: install/verify `dcue`, run `dcue setup --apply` (if uninitialized), register/adopt projects with `dcue init`, then run `dcue catalog build --apply && dcue doctor`\n\n\
         ### 3. Mandatory Dry-Run Plan (.md) & Approval Workflow (Do NOT Skip)\n\
         1. **Phase 1 (Read-Only Inventory & Out-of-Spec Audit)**: Inspect the existing directories, disk usage, git repos, datasets, models, and any out-of-spec / non-conforming directories (`dcue doctor` / `dcue audit`). NEVER read inner file contents of restricted/private/sensitive directories.\n\
         2. **Phase 2 (Dry-Run Reorganization Plan `.md` + User Approval)**: Write a clear, concise **Reorganization Plan Markdown report** (e.g. `reorganize-plan.md` in a scratch/handoff location, zero `U+00B7` middle dots) covering every non-conforming directory, exact `before -> after` target paths, dry-run command previews (`dcue init` / `dcue tier` / `dcue archive` / `dcue gc` without `--apply`), and disk budget impact. Show this `.md` plan to the user and ask for explicit approval via a **Lico Dashboard decision card** (`decision ask`) BEFORE moving, renaming, or deleting any files.\n\
         3. **Phase 3 (Approved Execution)**: ONLY after the user approves the plan, execute the approved moves safely (checksum/rsync verification or atomic same-FS rename), leaving compatibility symlinks where approved.\n\
         4. **Phase 4 (Finalize & Activate `dcue` Visualization)**: Run `dcue setup --apply` (if first-time), `dcue catalog build --apply`, and `dcue doctor` until `0 errors` so the user can click Refresh in `dcue` and immediately see the structured 3-pane project tree and storage map.\n\n\
         Start with Phase 1 + Phase 2 (read-only audit + dry-run `reorganize-plan.md` + approval card) right now.\n",
    );

    out
}

fn find_target_probe(ctx: Option<&RuntimeContext>, host: &str) -> SshHostProbe {
    let discovered = discover_ssh_hosts(ctx);
    let entry = discovered
        .into_iter()
        .find(|e| e.alias == host)
        .unwrap_or_else(|| crate::commands::ssh::SshHostEntry {
            alias: host.to_string(),
            hostname: None,
            user: None,
            port: None,
            source: "explicit".to_string(),
        });
    probe_ssh_host(&entry)
}

/// Inspects how `dcue-worker` would route and whether a worker session is already open.
pub fn inspect_worker_status(
    ctx: Option<&RuntimeContext>,
    host: Option<&str>,
    via_local: bool,
) -> Result<WorkerStatusReport> {
    let target_norm = host
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"));
    if let Some(h) = target_norm {
        if !valid_ssh_host(h) {
            bail!("invalid SSH host alias: `{}`", h);
        }
    }

    let local_lico_bin = find_local_lico_bin();
    let local_lico_running = local_lico_bin
        .as_deref()
        .and_then(|b| run_lico_cli(None, Some(b), &["status"], None).ok())
        .is_some_and(|(ok, _, _)| ok);

    let (remote_lico_running, target_dcue_ready, mounts) = match target_norm {
        Some(h) => {
            let p = find_target_probe(ctx, h);
            (
                p.lico_running,
                p.state == HostProbeState::DcueReady,
                p.mounts,
            )
        }
        None => {
            let ready = ctx.is_some_and(|c| c.registry_dir.join("policy.toml").is_file());
            (false, ready, probe_local_mounts())
        }
    };

    let route = resolve_worker_route(target_norm, remote_lico_running, via_local);
    let session_name = route.session_name();
    let ssh_exec = match &route {
        WorkerRoute::RemoteLicoOnSsh { host } => Some(host.as_str()),
        _ => None,
    };

    let sessions = run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &["session", "list"], None)
        .ok()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| parse_lico_sessions(&out))
        .unwrap_or_default();
    let existing = sessions.into_iter().find(|s| s.name == session_name);

    let accounts = run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &["account", "list"], None)
        .ok()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| parse_lico_accounts(&out))
        .unwrap_or_default();
    let ssh_for_acct = match &route {
        WorkerRoute::LocalLicoForSsh { host } => Some(host.as_str()),
        _ => None,
    };
    let (recommended_provider, _) = pick_lico_provider(None, &accounts, ssh_for_acct);

    Ok(WorkerStatusReport {
        target_host: target_norm.unwrap_or("local").to_string(),
        route,
        session_name,
        local_lico_bin: local_lico_bin.map(|p| p.display().to_string()),
        local_lico_running,
        remote_lico_running,
        existing_session_id: existing.as_ref().map(|s| s.id.clone()),
        existing_session_state: existing.map(|s| s.state),
        recommended_provider,
        target_dcue_ready,
        mounts,
    })
}

/// Launches, resumes, or focuses a `dcue-worker` Lico session (on remote Lico host if available,
/// otherwise on the local Lico host) and delivers the Disk Reorganization Mission Prompt.
pub fn dispatch_dcue_worker(
    ctx: Option<&RuntimeContext>,
    opts: &WorkerStartOptions,
    precomputed_probe: Option<&SshHostProbe>,
) -> Result<WorkerDispatchReport> {
    let target_norm = opts
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"));
    if let Some(h) = target_norm {
        if !valid_ssh_host(h) {
            bail!("invalid SSH host alias: `{}`", h);
        }
    }

    let local_lico_bin = find_local_lico_bin();
    let (remote_lico_running, target_dcue_ready, mounts, top_dirs, doctor_summary, default_cwd) =
        match target_norm {
            Some(h) => {
                let owned_probe;
                let probe = match precomputed_probe {
                    Some(p) if p.alias == h => p,
                    _ => {
                        owned_probe = find_target_probe(ctx, h);
                        &owned_probe
                    }
                };
                let doc = probe.snapshot.as_ref().map(|s| {
                    format!(
                        "{} roots, {} projects, {} errors / {} warnings",
                        s.doctor.checked_roots,
                        s.doctor.checked_projects,
                        s.doctor.errors,
                        s.doctor.warnings
                    )
                });
                (
                    probe.lico_running,
                    probe.state == HostProbeState::DcueReady,
                    probe.mounts.clone(),
                    probe.top_dirs.clone(),
                    doc,
                    probe.remote_home.clone(),
                )
            }
            None => {
                let ready = ctx.is_some_and(|c| c.registry_dir.join("policy.toml").is_file());
                let cwd = ctx
                    .map(|c| c.warm_root.display().to_string())
                    .or_else(|| env::var("HOME").ok())
                    .or_else(|| env::var("USERPROFILE").ok());
                (false, ready, probe_local_mounts(), Vec::new(), None, cwd)
            }
        };

    let route = resolve_worker_route(target_norm, remote_lico_running, opts.via_local);
    let session_name = route.session_name();
    let mission_prompt = build_worker_mission_prompt(
        &route,
        opts.root.as_deref(),
        &mounts,
        &top_dirs,
        target_dcue_ready,
        doctor_summary.as_deref(),
    );

    let ssh_exec = match &route {
        WorkerRoute::RemoteLicoOnSsh { host } => Some(host.as_str()),
        _ => None,
    };
    let accounts = run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &["account", "list"], None)
        .ok()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| parse_lico_accounts(&out))
        .unwrap_or_default();
    let ssh_for_acct = match &route {
        WorkerRoute::LocalLicoForSsh { host } => Some(host.as_str()),
        _ => None,
    };
    let (provider, account_id) =
        pick_lico_provider(opts.provider.as_deref(), &accounts, ssh_for_acct);

    if opts.dry_run {
        return Ok(WorkerDispatchReport {
            target_host: target_norm.unwrap_or("local").to_string(),
            route,
            session_name,
            provider,
            dry_run: true,
            dispatched: false,
            reused_existing: false,
            session_id: None,
            message: "Dry run: no Lico session created.".to_string(),
            mission_prompt,
        });
    }

    // Verify target Lico host is reachable before creating/sending
    let status_res = run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &["status"], None);
    let lico_ok = status_res.as_ref().is_ok_and(|(ok, _, _)| *ok);
    if !lico_ok {
        let hint = match &route {
            WorkerRoute::RemoteLicoOnSsh { host } => format!(
                "Remote Lico host on `{host}` is not responding. Retry with `--via-local` or start `lico` on `{host}`."
            ),
            _ => "Local Lico host is not running (no active host socket). Start `lico` first, then click Organize or re-run `dcue worker start`.".to_string(),
        };
        return Ok(WorkerDispatchReport {
            target_host: target_norm.unwrap_or("local").to_string(),
            route,
            session_name,
            provider,
            dry_run: false,
            dispatched: false,
            reused_existing: false,
            session_id: None,
            message: hint,
            mission_prompt,
        });
    }

    // 1. Reuse existing dcue-worker session if present
    let sessions = run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &["session", "list"], None)
        .ok()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| parse_lico_sessions(&out))
        .unwrap_or_default();

    let (session_id, reused_existing) = if let Some(existing) =
        sessions.into_iter().find(|s| s.name == session_name)
    {
        if existing.state == "disconnected" {
            let _ = run_lico_cli(
                ssh_exec,
                local_lico_bin.as_deref(),
                &["session", "resume", &existing.id],
                None,
            );
        }
        (existing.id, true)
    } else {
        // 2. Create a fresh dcue-worker session in `--mode default` (asks user approval!)
        let cwd_str = opts
            .root
            .clone()
            .or(default_cwd)
            .unwrap_or_else(|| "~".to_string());
        let mut create_args: Vec<String> = vec![
            "session".into(),
            "create".into(),
            "--kind".into(),
            provider.clone(),
            "--mode".into(),
            "default".into(),
            "--cwd".into(),
            cwd_str,
            "--name".into(),
            session_name.clone(),
        ];
        if let Some(ref acct) = account_id {
            create_args.push("--account".into());
            create_args.push(acct.clone());
        }
        let arg_refs: Vec<&str> = create_args.iter().map(String::as_str).collect();
        let (ok, stdout, stderr) =
            run_lico_cli(ssh_exec, local_lico_bin.as_deref(), &arg_refs, None)?;
        if !ok {
            bail!(
                "failed to create `{}` session via Lico ({}): {}",
                session_name,
                route.label(),
                stderr.trim()
            );
        }
        let created: Value = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
        let sid = created
            .get("session")
            .or_else(|| created.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Lico session create returned unexpected payload: {}",
                    stdout.trim()
                )
            })?;
        (sid, false)
    };

    // 3. Focus tab when running on local Lico
    if ssh_exec.is_none() {
        let _ = run_lico_cli(
            None,
            local_lico_bin.as_deref(),
            &["session", "focus", &session_id],
            None,
        );
    }

    // 4. Send the disk reorganization mission prompt via stdin (`-`)
    let (send_ok, _send_out, send_err) = run_lico_cli(
        ssh_exec,
        local_lico_bin.as_deref(),
        &["session", "send", &session_id, "-"],
        Some(mission_prompt.as_bytes()),
    )?;
    if !send_ok {
        bail!(
            "created/focused session `{}` ({}) but sending mission prompt failed: {}",
            session_name,
            session_id,
            send_err.trim()
        );
    }

    let action_word = if reused_existing {
        "Reused & messaged"
    } else {
        "Created & launched"
    };
    let msg = format!(
        "{action_word} `{session_name}` ({session_id}) via {} [provider={provider}]",
        route.label()
    );

    Ok(WorkerDispatchReport {
        target_host: target_norm.unwrap_or("local").to_string(),
        route,
        session_name,
        provider,
        dry_run: false,
        dispatched: true,
        reused_existing,
        session_id: Some(session_id),
        message: msg,
        mission_prompt,
    })
}

pub fn print_worker_status(report: &WorkerStatusReport) {
    println!("=== dcue worker status ({}) ===", report.target_host);
    println!("Route          : {}", report.route.label());
    println!("Session name   : {}", report.session_name);
    println!(
        "Local Lico     : {} ({})",
        if report.local_lico_running {
            "running"
        } else {
            "not running"
        },
        report.local_lico_bin.as_deref().unwrap_or("not found")
    );
    if report.target_host != "local" {
        println!(
            "Remote Lico    : {}",
            if report.remote_lico_running {
                "running (remote execution preferred)"
            } else {
                "not running (local Lico over SSH)"
            }
        );
    }
    println!("Provider       : {}", report.recommended_provider);
    println!(
        "Existing worker: {}",
        match (&report.existing_session_id, &report.existing_session_state) {
            (Some(id), Some(st)) => format!("{id} ({st})"),
            _ => "none (will create on start)".to_string(),
        }
    );
    println!(
        "Target dcue    : {}",
        if report.target_dcue_ready {
            "configured"
        } else {
            "unorganized / first-time"
        }
    );
}

pub fn print_worker_dispatch(report: &WorkerDispatchReport) {
    println!("=== dcue worker start ({}) ===", report.target_host);
    println!("Route      : {}", report.route.label());
    println!("Session    : {}", report.session_name);
    println!("Provider   : {}", report.provider);
    if let Some(ref sid) = report.session_id {
        println!("Session ID : {}", sid);
    }
    println!("Status     : {}", report.message);
    if report.dry_run || !report.dispatched {
        println!("\n--- Mission Prompt Preview ---\n{}", report.mission_prompt);
    }
}
