//! Agentless SSH host discovery (`~/.ssh/config` + `Include` + `policy.toml [remotes]`)
//! and bounded non-interactive probing for remote `dcue` topology and `lico` host availability.

use crate::commands::tree::{LazyChildEntry, TreeSnapshot};
use crate::fs_utils::format_bytes;
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_SSH_CONFIG_BYTES: usize = 256 * 1024;
const MAX_SSH_HOSTS: usize = 128;
const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_INCLUDE_FILES: usize = 32;
const DEFAULT_SSH_CONNECT_TIMEOUT_SECS: u64 = 3;
const DEFAULT_SSH_PROBE_TIMEOUT_SECS: u64 = 8;

const SKIP_GIT_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "bitbucket.org",
    "codeberg.org",
    "sr.ht",
    "ssh.github.com",
];

pub const REMOTE_PATH_PRELUDE: &str =
    "export PATH=\"$HOME/.local/bin:$HOME/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH\"; \
     if [ -z \"${LICO_SOCKET:-}\" ] && [ -z \"${XDG_RUNTIME_DIR:-}\" ] && [ -S \"/run/user/$(id -u)/lico/host.sock\" ]; then \
       export XDG_RUNTIME_DIR=\"/run/user/$(id -u)\"; \
     fi;";

/// Concrete SSH host entry discovered from `~/.ssh/config` (and `Include` files) or `policy.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHostEntry {
    pub alias: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub source: String,
}

/// Raw mount point summary returned when probing a host (especially useful before `dcue` setup).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawMountInfo {
    pub mount_point: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub avail_bytes: u64,
    pub used_pct: f64,
    pub total_human: String,
    pub used_human: String,
    pub avail_human: String,
}

/// Probe lifecycle state for an SSH host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostProbeState {
    Unprobed,
    DcueReady,
    Unorganized,
    Unreachable,
}

impl HostProbeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HostProbeState::Unprobed => "unprobed",
            HostProbeState::DcueReady => "dcue_ready",
            HostProbeState::Unorganized => "unorganized",
            HostProbeState::Unreachable => "unreachable",
        }
    }
}

/// Complete probe snapshot for a remote SSH host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshHostProbe {
    pub alias: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub state: HostProbeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dcue_version: Option<String>,
    pub lico_installed: bool,
    pub lico_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_home: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<RawMountInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_dirs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<TreeSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
}

impl SshHostProbe {
    pub fn unprobed(entry: &SshHostEntry) -> Self {
        Self {
            alias: entry.alias.clone(),
            hostname: entry.hostname.clone(),
            user: entry.user.clone(),
            port: entry.port,
            state: HostProbeState::Unprobed,
            dcue_version: None,
            lico_installed: false,
            lico_running: false,
            remote_home: None,
            mounts: Vec::new(),
            top_dirs: Vec::new(),
            snapshot: None,
            error: None,
            checked_at: None,
        }
    }
}

/// Validates a concrete SSH host alias: `1..=128` ASCII characters, starting with `[A-Za-z0-9]`
/// and continuing with `[A-Za-z0-9._-]`. Blocks option injection (`-`), wildcards, and control chars.
pub fn valid_ssh_host(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

fn is_skip_git_host(alias: &str, hostname: Option<&str>) -> bool {
    let a = alias.to_ascii_lowercase();
    if SKIP_GIT_HOSTS.iter().any(|&h| a == h) {
        return true;
    }
    if let Some(hn) = hostname {
        let h = hn.to_ascii_lowercase();
        if SKIP_GIT_HOSTS.iter().any(|&g| h == g) {
            return true;
        }
    }
    false
}

/// POSIX single-quote escaping for safe remote shell arguments.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Resolves the active user's `~/.ssh/config` path (honoring `DCUE_SSH_CONFIG` override).
pub fn resolve_ssh_config_path() -> Option<PathBuf> {
    if let Ok(custom) = env::var("DCUE_SSH_CONFIG") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let candidate = home.join(".ssh").join("config");
    if candidate.is_file() {
        return Some(candidate);
    }
    // When running inside a sandboxed/isolated sub-home (e.g. Lico account home), fall back
    // to the real user home via `/etc/passwd` or USERPROFILE if present.
    #[cfg(unix)]
    if let Some(real_home) = detect_unix_passwd_home() {
        let real_cfg = real_home.join(".ssh").join("config");
        if real_cfg.is_file() {
            return Some(real_cfg);
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn detect_unix_passwd_home() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let my_uid = fs::metadata("/proc/self").ok().map(|m| m.uid());
    let env_user = env::var("USER").or_else(|_| env::var("LOGNAME")).ok();
    let raw = fs::read_to_string("/etc/passwd").ok()?;
    for line in raw.lines() {
        let mut cols = line.split(':');
        let name = cols.next()?;
        let _pw = cols.next()?;
        let uid_str = cols.next()?;
        let _gid = cols.next()?;
        let _gecos = cols.next()?;
        let dir = cols.next()?;
        let uid_match = my_uid.is_some_and(|u| uid_str.parse::<u32>().ok() == Some(u));
        let user_match = env_user.as_deref().is_some_and(|u| name == u);
        if (uid_match || user_match) && !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    None
}

/// Parses an OpenSSH config document into concrete host entries (skipping wildcards and git forges).
pub fn parse_ssh_config(content: &str) -> Vec<SshHostEntry> {
    let mut hosts: Vec<SshHostEntry> = Vec::new();
    let mut current_indices: Vec<usize> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key_raw) = parts.next() else {
            continue;
        };
        // Support both `Key Value` and `Key=Value`
        let (key, first_val): (String, Option<&str>) = match key_raw.split_once('=') {
            Some((k, v)) if !v.is_empty() => (k.to_ascii_lowercase(), Some(v)),
            _ => (key_raw.to_ascii_lowercase(), None),
        };
        let mut values: Vec<&str> = Vec::new();
        if let Some(v) = first_val {
            values.push(v);
        }
        values.extend(parts);

        match key.as_str() {
            "host" => {
                current_indices.clear();
                for pat in values {
                    if pat.contains('*')
                        || pat.contains('?')
                        || pat.starts_with('!')
                        || !valid_ssh_host(pat)
                    {
                        continue;
                    }
                    if hosts.len() >= MAX_SSH_HOSTS {
                        break;
                    }
                    if seen.insert(pat.to_string()) {
                        let idx = hosts.len();
                        hosts.push(SshHostEntry {
                            alias: pat.to_string(),
                            hostname: None,
                            user: None,
                            port: None,
                            source: "ssh_config".to_string(),
                        });
                        current_indices.push(idx);
                    } else if let Some(idx) = hosts.iter().position(|h| h.alias == pat) {
                        current_indices.push(idx);
                    }
                }
            }
            "match" => {
                current_indices.clear();
            }
            "hostname" => {
                if let Some(val) = values.first() {
                    for &idx in &current_indices {
                        if hosts[idx].hostname.is_none() {
                            hosts[idx].hostname = Some((*val).to_string());
                        }
                    }
                }
            }
            "user" => {
                if let Some(val) = values.first() {
                    for &idx in &current_indices {
                        if hosts[idx].user.is_none() {
                            hosts[idx].user = Some((*val).to_string());
                        }
                    }
                }
            }
            "port" => {
                if let Some(port) = values.first().and_then(|v| v.parse::<u16>().ok()) {
                    for &idx in &current_indices {
                        if hosts[idx].port.is_none() {
                            hosts[idx].port = Some(port);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    hosts.retain(|h| !is_skip_git_host(&h.alias, h.hostname.as_deref()));
    hosts
}

fn read_ssh_config_with_includes(
    path: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    acc: &mut String,
) {
    if depth > MAX_INCLUDE_DEPTH || visited.len() >= MAX_INCLUDE_FILES {
        return;
    }
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical.clone()) {
        return;
    }
    let Ok(meta) = fs::metadata(&canonical) else {
        return;
    };
    if meta.len() as usize > MAX_SSH_CONFIG_BYTES {
        return;
    }
    let Ok(raw) = fs::read_to_string(&canonical) else {
        return;
    };
    let base_dir = canonical.parent().unwrap_or_else(|| Path::new("."));
    for line in raw.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        let mut parts = trimmed.split_whitespace();
        if parts
            .next()
            .is_some_and(|k| k.eq_ignore_ascii_case("include"))
        {
            for pattern in parts {
                let inc_path = if Path::new(pattern).is_absolute() {
                    PathBuf::from(pattern)
                } else {
                    base_dir.join(pattern)
                };
                if inc_path.is_file() {
                    read_ssh_config_with_includes(&inc_path, depth + 1, visited, acc);
                } else if let Some(parent) = inc_path.parent() {
                    if let Some(fname) = inc_path.file_name().and_then(|n| n.to_str()) {
                        if fname.contains('*') && parent.is_dir() {
                            if let Ok(rd) = fs::read_dir(parent) {
                                let mut files: Vec<PathBuf> = rd
                                    .flatten()
                                    .map(|e| e.path())
                                    .filter(|p| p.is_file())
                                    .collect();
                                files.sort();
                                for f in files {
                                    read_ssh_config_with_includes(&f, depth + 1, visited, acc);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    acc.push_str(&raw);
    acc.push('\n');
}

/// Discovers SSH hosts from `~/.ssh/config` (+ `Include`) and any SSH aliases referenced in
/// `policy.toml [remotes]` (e.g. `host:/path`).
pub fn discover_ssh_hosts(ctx: Option<&RuntimeContext>) -> Vec<SshHostEntry> {
    let mut hosts: Vec<SshHostEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(cfg_path) = resolve_ssh_config_path() {
        let mut visited = HashSet::new();
        let mut combined = String::new();
        read_ssh_config_with_includes(&cfg_path, 0, &mut visited, &mut combined);
        for h in parse_ssh_config(&combined) {
            if seen.insert(h.alias.clone()) {
                hosts.push(h);
            }
        }
    }

    if let Some(ctx) = ctx {
        for target in ctx.policy.remotes.values() {
            if let Some((host_part, _path)) = target.split_once(':') {
                let alias = host_part
                    .rsplit_once('@')
                    .map(|(_, h)| h)
                    .unwrap_or(host_part)
                    .trim();
                if valid_ssh_host(alias)
                    && !is_skip_git_host(alias, None)
                    && seen.insert(alias.to_string())
                    && hosts.len() < MAX_SSH_HOSTS
                {
                    hosts.push(SshHostEntry {
                        alias: alias.to_string(),
                        hostname: None,
                        user: host_part
                            .split_once('@')
                            .map(|(u, _)| u.trim().to_string())
                            .filter(|u| !u.is_empty()),
                        port: None,
                        source: "policy_remotes".to_string(),
                    });
                }
            }
        }
    }

    hosts
}

/// Builds a bounded non-interactive `ssh` command (`BatchMode=yes`, `ControlMaster=no`).
pub fn build_ssh_command(host: &str, connect_timeout_secs: u64) -> Result<Command> {
    if !valid_ssh_host(host) {
        bail!("invalid SSH host alias: `{}`", host);
    }
    let mut cmd = Command::new("ssh");
    if let Some(cfg_path) = resolve_ssh_config_path() {
        cmd.arg("-F").arg(cfg_path);
    }
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        &format!("ConnectTimeout={}", connect_timeout_secs),
        "--",
        host,
    ]);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// Runs a `Command` with optional stdin payload and a hard wall-clock timeout.
pub fn run_command_bounded(
    mut cmd: Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
) -> Result<(bool, String, String)> {
    cmd.stdin(if stdin_payload.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(bytes) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(bytes);
        }
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(r) = stdout_pipe {
            let _ = r.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(r) = stderr_pipe {
            let _ = r.take(256 * 1024).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break Some(st),
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    match status {
        Some(st) => Ok((st.success(), stdout, stderr)),
        None => bail!("command timed out after {}s", timeout.as_secs()),
    }
}

/// Parses POSIX `df -B1 -P` output into deduplicated real filesystem mount entries.
pub fn parse_df_mounts(raw: &str) -> Vec<RawMountInfo> {
    let mut by_mount: BTreeMap<String, RawMountInfo> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Filesystem") {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 6 {
            continue;
        }
        let fs_name = cols[0];
        if fs_name.starts_with("tmpfs")
            || fs_name.starts_with("devtmpfs")
            || fs_name == "udev"
            || fs_name.starts_with("overlay")
            || fs_name.starts_with("efivarfs")
            || fs_name.starts_with("squashfs")
        {
            continue;
        }
        let mount_point = cols[5..].join(" ");
        if mount_point.starts_with("/snap/")
            || mount_point.starts_with("/boot")
            || mount_point.starts_with("/run")
            || mount_point.starts_with("/sys")
            || mount_point.starts_with("/proc")
            || mount_point.starts_with("/dev")
        {
            continue;
        }
        let Ok(total) = cols[1].parse::<u64>() else {
            continue;
        };
        let Ok(used) = cols[2].parse::<u64>() else {
            continue;
        };
        let Ok(avail) = cols[3].parse::<u64>() else {
            continue;
        };
        if total < 100 * 1024 * 1024 {
            continue;
        }
        let used_pct = if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        by_mount.entry(mount_point.clone()).or_insert(RawMountInfo {
            mount_point,
            total_bytes: total,
            used_bytes: used,
            avail_bytes: avail,
            used_pct,
            total_human: format_bytes(total),
            used_human: format_bytes(used),
            avail_human: format_bytes(avail),
        });
    }
    by_mount.into_values().collect()
}

/// Probes local real filesystems (used for first-time / unorganized workspaces).
pub fn probe_local_mounts() -> Vec<RawMountInfo> {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("df");
        cmd.args(["-B1", "-P"]);
        if let Ok((true, out, _)) = run_command_bounded(cmd, None, Duration::from_secs(3)) {
            return parse_df_mounts(&out);
        }
        Vec::new()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// Parses the structured single-round-trip remote SSH probe output.
pub fn parse_probe_output(entry: &SshHostEntry, raw: &str) -> SshHostProbe {
    let mut probe = SshHostProbe::unprobed(entry);
    probe.checked_at = Some(Utc::now().to_rfc3339());

    let mut section = "";
    let mut df_buf = String::new();
    let mut tree_json = String::new();

    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("HOME=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                probe.remote_home = Some(trimmed.to_string());
            }
            continue;
        }
        if let Some(v) = line.strip_prefix("DCUE_VER=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                probe.dcue_version = Some(trimmed.to_string());
            }
            continue;
        }
        if let Some(v) = line.strip_prefix("LICO_INST=") {
            probe.lico_installed = v.trim() == "1";
            continue;
        }
        if let Some(v) = line.strip_prefix("LICO_RUN=") {
            probe.lico_running = v.trim() == "1";
            continue;
        }
        match line.trim() {
            "DF_BEGIN" => {
                section = "df";
                continue;
            }
            "DF_END" => {
                section = "";
                continue;
            }
            "DIRS_BEGIN" => {
                section = "dirs";
                continue;
            }
            "DIRS_END" => {
                section = "";
                continue;
            }
            "TREE_BEGIN" => {
                section = "tree";
                continue;
            }
            "TREE_END" => {
                section = "";
                continue;
            }
            _ => {}
        }
        match section {
            "df" => {
                df_buf.push_str(line);
                df_buf.push('\n');
            }
            "dirs" => {
                let d = line.trim();
                if !d.is_empty() && probe.top_dirs.len() < 40 {
                    probe.top_dirs.push(d.to_string());
                }
            }
            "tree" => {
                tree_json.push_str(line);
                tree_json.push('\n');
            }
            _ => {}
        }
    }

    probe.mounts = parse_df_mounts(&df_buf);

    let trimmed_tree = tree_json.trim();
    if !trimmed_tree.is_empty() {
        if let Ok(snap) = serde_json::from_str::<TreeSnapshot>(trimmed_tree) {
            let configured =
                snap.counts.total > 0 || snap.doctor.checked_roots > 0 || snap.doctor.checked_projects > 0;
            probe.snapshot = Some(snap);
            probe.state = if configured {
                HostProbeState::DcueReady
            } else {
                HostProbeState::Unorganized
            };
            return probe;
        }
    }

    probe.state = HostProbeState::Unorganized;
    probe
}

/// Probes a single SSH host for `dcue` topology, `lico` host status, and raw disk mounts.
pub fn probe_ssh_host(entry: &SshHostEntry) -> SshHostProbe {
    let script = format!(
        "{REMOTE_PATH_PRELUDE} \
         printf 'HOME=%s\\n' \"$HOME\"; \
         if command -v dcue >/dev/null 2>&1; then \
           printf 'DCUE_VER=%s\\n' \"$(dcue --version 2>/dev/null | head -n 1)\"; \
         fi; \
         if command -v lico >/dev/null 2>&1; then \
           printf 'LICO_INST=1\\n'; \
           if lico status >/dev/null 2>&1; then printf 'LICO_RUN=1\\n'; else printf 'LICO_RUN=0\\n'; fi; \
         else \
           printf 'LICO_INST=0\\nLICO_RUN=0\\n'; \
         fi; \
         printf 'DF_BEGIN\\n'; df -B1 -P 2>/dev/null || true; printf 'DF_END\\n'; \
         printf 'DIRS_BEGIN\\n'; \
         ls -1d \"$HOME\"/* 2>/dev/null | head -n 20 || true; \
         df -P 2>/dev/null | awk 'NR>1 {{print $6}}' | while IFS= read -r mp; do \
           case \"$mp\" in /|/boot*|/proc*|/sys*|/dev*|/run*|/snap*) continue ;; esac; \
           ls -1d \"$mp\"/* 2>/dev/null | head -n 10 || true; \
         done | head -n 20; \
         printf 'DIRS_END\\n'; \
         if command -v dcue >/dev/null 2>&1; then \
           printf 'TREE_BEGIN\\n'; \
           dcue tree --json --compact 2>/dev/null || true; \
           printf '\\nTREE_END\\n'; \
         fi"
    );

    let mut probe = SshHostProbe::unprobed(entry);
    probe.checked_at = Some(Utc::now().to_rfc3339());

    let mut cmd = match build_ssh_command(&entry.alias, DEFAULT_SSH_CONNECT_TIMEOUT_SECS) {
        Ok(c) => c,
        Err(e) => {
            probe.state = HostProbeState::Unreachable;
            probe.error = Some(e.to_string());
            return probe;
        }
    };
    cmd.arg(script);

    match run_command_bounded(cmd, None, Duration::from_secs(DEFAULT_SSH_PROBE_TIMEOUT_SECS)) {
        Ok((true, stdout, _)) => parse_probe_output(entry, &stdout),
        Ok((false, stdout, stderr)) => {
            if stdout.contains("HOME=") {
                parse_probe_output(entry, &stdout)
            } else {
                probe.state = HostProbeState::Unreachable;
                let msg = stderr.trim();
                probe.error = Some(if msg.is_empty() {
                    "SSH probe failed".to_string()
                } else {
                    msg.lines().next().unwrap_or(msg).to_string()
                });
                probe
            }
        }
        Err(e) => {
            probe.state = HostProbeState::Unreachable;
            probe.error = Some(e.to_string());
            probe
        }
    }
}

/// Probes multiple SSH hosts in bounded parallel batches (at most `max_jobs` threads at once).
pub fn probe_ssh_hosts_parallel(entries: &[SshHostEntry], max_jobs: usize) -> Vec<SshHostProbe> {
    let jobs = max_jobs.clamp(1, 6);
    let mut results: Vec<SshHostProbe> = Vec::with_capacity(entries.len());
    for chunk in entries.chunks(jobs) {
        let mut handles = Vec::with_capacity(chunk.len());
        for entry in chunk {
            let owned = entry.clone();
            handles.push(thread::spawn(move || probe_ssh_host(&owned)));
        }
        for h in handles {
            if let Ok(p) = h.join() {
                results.push(p);
            }
        }
    }
    results
}

/// Lists 1 level of directory children on a remote SSH host while strictly respecting
/// the remote snapshot's `restricted` metadata-only guard and allowed roots.
pub fn list_remote_dir_lazy(
    host: &str,
    remote_snap: &TreeSnapshot,
    dir_path: &str,
) -> Result<Vec<LazyChildEntry>> {
    if !valid_ssh_host(host) {
        bail!("invalid SSH host alias: `{}`", host);
    }
    let clean = dir_path.trim().trim_end_matches('/');
    if clean.is_empty() || !clean.starts_with('/') {
        bail!("remote path must be an absolute path");
    }

    // Enforce restricted metadata-only protection before touching SSH
    let mut allowed = false;
    for dom in &remote_snap.domains {
        for cat in &dom.categories {
            for item in &cat.items {
                for base in [&item.code_path, &item.hot_path, &item.warm_path]
                    .into_iter()
                    .flatten()
                {
                    let b = base.trim_end_matches('/');
                    if clean == b || clean.starts_with(&format!("{b}/")) {
                        if item.restricted {
                            bail!("restricted path cannot be expanded (metadata-only protection)");
                        }
                        allowed = true;
                    }
                }
            }
        }
    }
    for tier in &remote_snap.tiers {
        let b = tier.path.trim_end_matches('/');
        if !b.is_empty() && (clean == b || clean.starts_with(&format!("{b}/"))) {
            allowed = true;
        }
    }
    if !allowed {
        bail!("remote path `{}` is outside managed dcue roots", clean);
    }

    let quoted = shell_quote(clean);
    let script = format!(
        "if [ ! -d {q} ]; then exit 2; fi; \
         for p in {q}/*; do \
           [ -e \"$p\" ] || continue; \
           n=\"$(basename \"$p\")\"; \
           if [ -d \"$p\" ]; then printf 'D\\t0\\t%s\\t%s\\n' \"$n\" \"$p\"; \
           else sz=\"$(stat -c %s \"$p\" 2>/dev/null || wc -c < \"$p\" 2>/dev/null || echo 0)\"; \
           printf 'F\\t%s\\t%s\\t%s\\n' \"$sz\" \"$n\" \"$p\"; fi; \
         done | head -n 160",
        q = quoted
    );

    let mut cmd = build_ssh_command(host, DEFAULT_SSH_CONNECT_TIMEOUT_SECS)?;
    cmd.arg(script);
    let (ok, stdout, stderr) = run_command_bounded(cmd, None, Duration::from_secs(6))?;
    if !ok {
        bail!("remote directory listing failed: {}", stderr.trim());
    }

    let mut entries = Vec::new();
    for line in stdout.lines() {
        let mut cols = line.splitn(4, '\t');
        let Some(kind) = cols.next() else { continue };
        let Some(sz_str) = cols.next() else { continue };
        let Some(name) = cols.next() else { continue };
        let Some(path) = cols.next() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let is_dir = kind == "D";
        let size_bytes = if is_dir {
            None
        } else {
            sz_str.trim().parse::<u64>().ok()
        };
        entries.push(LazyChildEntry {
            name: name.to_string(),
            path: path.to_string(),
            is_dir,
            is_symlink: false,
            size_bytes,
            size_human: size_bytes.map(format_bytes),
            restricted: false,
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

/// Prints a concise CLI table for `dcue ssh list`.
pub fn print_ssh_hosts(entries: &[SshHostEntry], probes: Option<&[SshHostProbe]>) {
    if entries.is_empty() {
        println!("No SSH hosts discovered in ~/.ssh/config or policy.toml [remotes].");
        return;
    }
    if let Some(probes) = probes {
        println!("HOST\tSTATE\tDCUE\tLICO_HOST\tMOUNTS\tINFO");
        for p in probes {
            let dcue_s = p.dcue_version.as_deref().unwrap_or("-");
            let lico_s = if p.lico_running {
                "running"
            } else if p.lico_installed {
                "installed"
            } else {
                "-"
            };
            let info = if let Some(ref snap) = p.snapshot {
                format!(
                    "{} items / {} projects / doctor={}",
                    snap.counts.total,
                    snap.doctor.checked_projects,
                    if snap.doctor.ok { "OK" } else { "WARN" }
                )
            } else if let Some(ref err) = p.error {
                err.clone()
            } else {
                format!("unorganized ({} mount(s))", p.mounts.len())
            };
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                p.alias,
                p.state.as_str(),
                dcue_s,
                lico_s,
                p.mounts.len(),
                info
            );
        }
    } else {
        println!("HOST\tHOSTNAME\tUSER\tPORT\tSOURCE");
        for e in entries {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                e.alias,
                e.hostname.as_deref().unwrap_or("-"),
                e.user.as_deref().unwrap_or("-"),
                e.port.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string()),
                e.source
            );
        }
    }
}

/// Prints a concise human-readable report for `dcue ssh inspect <host>`.
pub fn print_ssh_probe(probe: &SshHostProbe) {
    println!("=== dcue ssh inspect: {} ===", probe.alias);
    println!("State      : {}", probe.state.as_str());
    println!(
        "dcue       : {}",
        probe.dcue_version.as_deref().unwrap_or("not installed")
    );
    println!(
        "Lico host  : {}",
        if probe.lico_running {
            "running (remote dcue-worker supported)"
        } else if probe.lico_installed {
            "installed (not running; will use local Lico)"
        } else {
            "not installed (will use local Lico over SSH)"
        }
    );
    if let Some(ref home) = probe.remote_home {
        println!("Remote home: {}", home);
    }
    if let Some(ref err) = probe.error {
        println!("Error      : {}", err);
    }
    if let Some(ref snap) = probe.snapshot {
        println!(
            "Catalog    : {} items across {} domain(s), doctor={}",
            snap.counts.total,
            snap.domains.len(),
            if snap.doctor.ok { "OK" } else { "ISSUES" }
        );
        for t in &snap.tiers {
            println!(
                "  [{}] {}  {} / {} ({:.1}%)",
                t.id, t.path, t.used_human, t.total_human, t.used_pct
            );
        }
    } else if !probe.mounts.is_empty() {
        println!("Detected mounts (unorganized):");
        for m in &probe.mounts {
            println!(
                "  {}  {} / {} ({:.1}%, avail {})",
                m.mount_point, m.used_human, m.total_human, m.used_pct, m.avail_human
            );
        }
        println!(
            "Tip: run `dcue worker start --host {}` to launch a dcue-worker Lico session.",
            probe.alias
        );
    }
}
