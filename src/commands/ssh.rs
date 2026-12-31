//! Agentless SSH host discovery (`~/.ssh/config` + `Include` + active SSH sessions + SSH-backed
//! `policy.toml [remotes]`), `ProxyJump`-aware 2-stage parallel probing, and a cross-platform
//! persistent SSH session pool (modeled after `ncue`).

use crate::commands::tree::{LazyChildEntry, TreeSnapshot};
use crate::fs_utils::format_bytes;
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_SSH_CONFIG_BYTES: usize = 256 * 1024;
const MAX_SSH_HOSTS: usize = 128;
const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_INCLUDE_FILES: usize = 32;

const DIRECT_CONNECT_TIMEOUT_SECS: u64 = 2;
const JUMP_CONNECT_TIMEOUT_SECS: u64 = 4;
const DIRECT_PROBE_TIMEOUT_SECS: u64 = 6;
const JUMP_PROBE_TIMEOUT_SECS: u64 = 9;
const REMOTE_LS_TIMEOUT_SECS: u64 = 5;

const MAX_POOLED_SSH_SESSIONS: usize = 8;
const SSH_SESSION_IDLE_TTL: Duration = Duration::from_secs(90);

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

/// Persistent POSIX `sh` session loop executed over a single long-lived SSH connection.
/// Protocol:
/// - stdin:  `PROBE\n` | `LS <octal_escaped_path>\n` | `Q\n`
/// - stdout: structured payload terminated by `END_CMD\n`
const REMOTE_POOL_LOOP_SCRIPT: &str = r#"sh -c '
export LC_ALL=C
export PATH="$HOME/.local/bin:$HOME/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH"
if [ -z "${LICO_SOCKET:-}" ] && [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -S "/run/user/$(id -u)/lico/host.sock" ]; then
  export XDG_RUNTIME_DIR="/run/user/$(id -u)"
fi
# DCUE_SSH_POOL_LOOP
while IFS=" " read -r CMD ARG; do
  [ "$CMD" = "Q" ] && break
  [ -z "$CMD" ] && continue
  if [ "$CMD" = "PROBE" ]; then
    printf "HOME=%s\n" "$HOME"
    if command -v dcue >/dev/null 2>&1; then
      printf "DCUE_VER=%s\n" "$(dcue --version 2>/dev/null | head -n 1)"
    fi
    if command -v lico >/dev/null 2>&1; then
      printf "LICO_INST=1\n"
      if lico status >/dev/null 2>&1; then printf "LICO_RUN=1\n"; else printf "LICO_RUN=0\n"; fi
    else
      printf "LICO_INST=0\nLICO_RUN=0\n"
    fi
    printf "DF_BEGIN\n"
    df -k -P 2>/dev/null || true
    printf "DF_END\n"
    printf "DIRS_BEGIN\n"
    ls -1d "$HOME"/* 2>/dev/null | head -n 20 || true
    df -P 2>/dev/null | awk '\''NR>1 {print $6}'\'' | while IFS= read -r mp; do
      case "$mp" in /|/boot*|/proc*|/sys*|/dev*|/run*|/snap*|/System*|/private*) continue ;; esac
      ls -1d "$mp"/* 2>/dev/null | head -n 10 || true
    done | head -n 20
    printf "DIRS_END\n"
    if command -v dcue >/dev/null 2>&1; then
      printf "TREE_BEGIN\n"
      dcue tree --json --compact 2>/dev/null || true
      printf "\nTREE_END\n"
    fi
    printf "END_CMD\n"
  elif [ "$CMD" = "LS" ]; then
    printf "LS_BEGIN\n"
    case "$ARG" in
      ""|*[!0-7\\]*) printf "LS_ERR\tinvalid path encoding\n" ;;
      *)
        DIR=$(printf "%b" "$ARG")
        if [ -d "$DIR" ]; then
          for p in "$DIR"/*; do
            [ -e "$p" ] || continue
            n=$(basename "$p")
            if [ -d "$p" ]; then
              printf "D\t0\t%s\t%s\n" "$n" "$p"
            else
              sz=$(stat -c %s "$p" 2>/dev/null || stat -f %z "$p" 2>/dev/null || echo 0)
              printf "F\t%s\t%s\t%s\n" "$sz" "$n" "$p"
            fi
          done | head -n 160
        else
          printf "LS_ERR\tdirectory not found\n"
        fi
        ;;
    esac
    printf "LS_END\n"
    printf "END_CMD\n"
  fi
done
'"#;

/// Concrete SSH host entry discovered from `~/.ssh/config` (and `Include` files),
/// active SSH client processes, or SSH-backed `policy.toml [remotes]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHostEntry {
    pub alias: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_command: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub forward_x11: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub active_sessions: u32,
    pub source: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl SshHostEntry {
    pub fn simple(alias: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            hostname: None,
            user: None,
            port: None,
            proxy_jump: None,
            proxy_command: None,
            forward_x11: false,
            active_sessions: 0,
            source: source.into(),
        }
    }

    pub fn uses_proxy(&self) -> bool {
        self.proxy_jump.is_some() || self.proxy_command.is_some()
    }
}

/// Active client `ssh` process parsed from `/proc` (modeled after `ncue`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActiveSshSession {
    pub host: String,
    pub user: Option<String>,
    pub jump_host: Option<String>,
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

    pub fn is_reachable(self) -> bool {
        matches!(self, HostProbeState::DcueReady | HostProbeState::Unorganized)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub active_sessions: u32,
    pub state: HostProbeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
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
            proxy_jump: entry.proxy_jump.clone(),
            active_sessions: entry.active_sessions,
            state: HostProbeState::Unprobed,
            latency_ms: None,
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

    pub fn is_reachable(&self) -> bool {
        self.state.is_reachable()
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

/// Validates an SSH `ProxyJump` hop token (`host`, `user@host`, `host:port`, `user@host:port`).
fn valid_ssh_jump_hop(s: &str) -> bool {
    if s.is_empty() || s.len() > 128 || s.starts_with('-') {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b':'))
}

/// Validates an SSH `ProxyJump` chain (`bastion` or `hop1,hop2`).
pub fn valid_ssh_jump(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.starts_with('-') && s.split(',').all(valid_ssh_jump_hop)
}

fn valid_ssh_user(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_skip_host(alias: &str, hostname: Option<&str>) -> bool {
    let a = alias.to_ascii_lowercase();
    if a == "localhost"
        || a == "127.0.0.1"
        || a == "::1"
        || SKIP_GIT_HOSTS.iter().any(|&h| a == h)
    {
        return true;
    }
    if let Some(hn) = hostname {
        let h = hn.to_ascii_lowercase();
        if h == "localhost"
            || h == "127.0.0.1"
            || h == "::1"
            || SKIP_GIT_HOSTS.iter().any(|&g| h == g)
        {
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

/// Encodes arbitrary UTF-8 path bytes into POSIX `printf "%b"` octal escapes (`\0NNN`)
/// so remote `LS` paths never contain spaces, quotes, `%`, or shell metacharacters.
pub fn encode_posix_octal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 5);
    for b in s.as_bytes() {
        out.push_str(&format!("\\0{:03o}", b));
    }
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
    // to the real user home via `/etc/passwd` UID match.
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

/// Parses an OpenSSH config document into concrete, deduplicated host entries:
/// - Skips wildcards (`*`, `?`, `!`), `localhost`/`127.0.0.1`, and git forges.
/// - Captures `HostName`, `User`, `Port`, `ProxyJump`, `ProxyCommand`, and `ForwardX11`.
/// - Deduplicates multi-alias blocks (`Host a b`) and `-x11` / identical endpoint duplicates,
///   keeping the cleanest non-X11 primary alias per `(hostname, user, port, proxy_jump)`.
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
                        hosts.push(SshHostEntry::simple(pat, "ssh_config"));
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
            "proxyjump" => {
                if let Some(val) = values.first() {
                    for &idx in &current_indices {
                        if val.eq_ignore_ascii_case("none") {
                            hosts[idx].proxy_jump = None;
                        } else if hosts[idx].proxy_jump.is_none() && valid_ssh_jump(val) {
                            hosts[idx].proxy_jump = Some((*val).to_string());
                        }
                    }
                }
            }
            "proxycommand" => {
                let joined = values.join(" ");
                if !joined.is_empty() && !joined.eq_ignore_ascii_case("none") {
                    for &idx in &current_indices {
                        if hosts[idx].proxy_command.is_none() {
                            hosts[idx].proxy_command = Some(joined.clone());
                        }
                    }
                }
            }
            "forwardx11" => {
                if let Some(val) = values.first() {
                    let yes = val.eq_ignore_ascii_case("yes") || val.eq_ignore_ascii_case("true");
                    for &idx in &current_indices {
                        if yes {
                            hosts[idx].forward_x11 = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    hosts.retain(|h| !is_skip_host(&h.alias, h.hostname.as_deref()));
    deduplicate_ssh_entries(hosts)
}

/// Deduplicates SSH aliases that resolve to the exact same canonical endpoint
/// `(hostname, user, port, proxy_jump, proxy_command)`, preferring non-X11 primary aliases
/// and shorter canonical names (e.g. keeps `ahn-elim` over `ahn-elim-x11`, keeps the first
/// alias in `Host box box_alt`).
pub fn deduplicate_ssh_entries(entries: Vec<SshHostEntry>) -> Vec<SshHostEntry> {
    let mut out: Vec<SshHostEntry> = Vec::with_capacity(entries.len());
    let mut key_to_idx: HashMap<(String, String, u16, String, String), usize> = HashMap::new();

    for entry in entries {
        let Some(ref hn) = entry.hostname else {
            out.push(entry);
            continue;
        };
        let key = (
            hn.to_ascii_lowercase(),
            entry.user.as_deref().unwrap_or("").to_ascii_lowercase(),
            entry.port.unwrap_or(22),
            entry
                .proxy_jump
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase(),
            entry
                .proxy_command
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase(),
        );
        if let Some(&existing_idx) = key_to_idx.get(&key) {
            let existing = &out[existing_idx];
            // Replace only if existing is an X11 variant and the new one is a clean primary alias
            let existing_is_x11 =
                existing.forward_x11 || existing.alias.to_ascii_lowercase().ends_with("-x11");
            let new_is_x11 =
                entry.forward_x11 || entry.alias.to_ascii_lowercase().ends_with("-x11");
            if existing_is_x11 && !new_is_x11 {
                out[existing_idx] = entry;
            }
        } else {
            key_to_idx.insert(key, out.len());
            out.push(entry);
        }
    }
    out
}

fn strip_user_port(token: &str) -> &str {
    let no_user = token.rsplit('@').next().unwrap_or(token);
    no_user.split(':').next().unwrap_or(no_user)
}

fn hop_matches_config(a: &str, b: &str, configs: &[SshHostEntry]) -> bool {
    let ca = strip_user_port(a.trim());
    let cb = strip_user_port(b.trim());
    if ca.eq_ignore_ascii_case(cb) {
        return true;
    }
    configs.iter().any(|c| {
        let Some(ref hn) = c.hostname else {
            return false;
        };
        (c.alias.eq_ignore_ascii_case(ca) && hn.eq_ignore_ascii_case(cb))
            || (c.alias.eq_ignore_ascii_case(cb) && hn.eq_ignore_ascii_case(ca))
    })
}

fn jump_matches(a: Option<&str>, b: Option<&str>, configs: &[SshHostEntry]) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            if x.eq_ignore_ascii_case(y) {
                return true;
            }
            let mut ix = x.split(',');
            let mut iy = y.split(',');
            loop {
                match (ix.next(), iy.next()) {
                    (None, None) => return true,
                    (Some(hx), Some(hy)) => {
                        if !hop_matches_config(hx, hy, configs) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
        }
        _ => false,
    }
}

fn parse_ssh_option(opt: &str) -> Option<(&str, &str)> {
    let s = opt.trim();
    if let Some((k, v)) = s.split_once('=') {
        Some((k.trim(), v.trim().trim_matches('"').trim_matches('\'')))
    } else {
        let mut it = s.split_whitespace();
        let k = it.next()?;
        let v = it.next()?;
        Some((k, v.trim_matches('"').trim_matches('\'')))
    }
}

/// Extracts destination host, optional user, and optional `-J`/`ProxyJump` from an `ssh` client argv.
pub fn extract_ssh_session(argv: &[String]) -> Option<ActiveSshSession> {
    let bin = argv.first()?;
    let exe = bin.rsplit(['/', '\\']).next().unwrap_or(bin);
    if !exe.eq_ignore_ascii_case("ssh") && !exe.eq_ignore_ascii_case("ssh.exe") {
        return None;
    }
    if argv.iter().any(|a| {
        a.contains("DCUE_SSH_POOL_LOOP")
            || a.contains("git-upload-pack")
            || a.contains("git-receive-pack")
    }) {
        return None;
    }

    const VAL_FLAGS: &[&str] = &[
        "-B", "-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m", "-O", "-o",
        "-P", "-p", "-Q", "-R", "-S", "-W", "-w",
    ];

    let mut i = 1;
    let mut target: Option<String> = None;
    let mut jump_host: Option<String> = None;
    let mut user_flag: Option<String> = None;

    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            if let Some(next) = argv.get(i + 1) {
                target = Some(next.clone());
            }
            break;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            if arg == "-J" {
                if let Some(val) = argv.get(i + 1) {
                    if val.eq_ignore_ascii_case("none") {
                        jump_host = None;
                    } else if valid_ssh_jump(val) {
                        jump_host = Some(val.clone());
                    }
                }
                i += 2;
                continue;
            }
            if let Some(val) = arg.strip_prefix("-J") {
                if val.eq_ignore_ascii_case("none") {
                    jump_host = None;
                } else if valid_ssh_jump(val) {
                    jump_host = Some(val.to_string());
                }
                i += 1;
                continue;
            }
            if arg == "-l" {
                if let Some(val) = argv.get(i + 1) {
                    if valid_ssh_user(val) {
                        user_flag = Some(val.clone());
                    }
                }
                i += 2;
                continue;
            }
            if let Some(val) = arg.strip_prefix("-l") {
                if valid_ssh_user(val) {
                    user_flag = Some(val.to_string());
                }
                i += 1;
                continue;
            }
            if arg == "-o" || arg.starts_with("-o") {
                let opt_val = if arg == "-o" {
                    let v = argv.get(i + 1).map(String::as_str);
                    i += 2;
                    v
                } else {
                    let v = Some(&arg[2..]);
                    i += 1;
                    v
                };
                if let Some(opt_str) = opt_val {
                    if let Some((k, v)) = parse_ssh_option(opt_str) {
                        if k.eq_ignore_ascii_case("proxyjump") {
                            if v.eq_ignore_ascii_case("none") {
                                jump_host = None;
                            } else if valid_ssh_jump(v) {
                                jump_host = Some(v.to_string());
                            }
                        } else if k.eq_ignore_ascii_case("user") && valid_ssh_user(v) {
                            user_flag = Some(v.to_string());
                        }
                    }
                }
                continue;
            }
            if VAL_FLAGS.contains(&arg.as_str()) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        target = Some(arg.clone());
        break;
    }

    let raw = target?;
    let cleaned = raw
        .strip_prefix("ssh://")
        .unwrap_or(&raw)
        .split('/')
        .next()
        .unwrap_or(&raw);
    let (target_user, host_part) = match cleaned.rsplit_once('@') {
        Some((u, h)) => (
            if valid_ssh_user(u) {
                Some(u.to_string())
            } else {
                None
            },
            h,
        ),
        None => (None, cleaned),
    };
    let host = host_part.split(':').next().unwrap_or(host_part);
    if !valid_ssh_host(host) || is_skip_host(host, None) {
        None
    } else {
        Some(ActiveSshSession {
            host: host.to_string(),
            user: target_user.or(user_flag),
            jump_host,
        })
    }
}

/// Matches a running SSH session against configured `~/.ssh/config` host blocks so `ssh -J jump ip`
/// resolves to the existing alias instead of spawning a broken direct-IP probe.
pub fn resolve_active_session_alias(
    session: &ActiveSshSession,
    configs: &[SshHostEntry],
) -> Option<String> {
    if let Some(cfg) = configs.iter().find(|c| {
        c.alias == session.host
            && (session.jump_host.is_none()
                || jump_matches(session.jump_host.as_deref(), c.proxy_jump.as_deref(), configs))
    }) {
        return Some(cfg.alias.clone());
    }
    let mut fallback: Option<&SshHostEntry> = None;
    for cfg in configs {
        let Some(ref hn) = cfg.hostname else {
            continue;
        };
        if !hn.eq_ignore_ascii_case(&session.host) {
            continue;
        }
        if !jump_matches(session.jump_host.as_deref(), cfg.proxy_jump.as_deref(), configs) {
            continue;
        }
        if let Some(ref su) = session.user {
            if cfg.user.as_deref() == Some(su.as_str()) {
                return Some(cfg.alias.clone());
            }
        }
        if fallback.is_none() {
            fallback = Some(cfg);
        }
    }
    fallback.map(|c| c.alias.clone())
}

#[cfg(unix)]
fn scan_active_ssh_sessions() -> HashMap<ActiveSshSession, u32> {
    let mut counts: HashMap<ActiveSshSession, u32> = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return counts;
    };
    let my_pid = std::process::id();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        if pid == my_pid {
            continue;
        }
        let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        if comm.trim() != "ssh" {
            continue;
        }
        let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let argv: Vec<String> = bytes
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        if let Some(sess) = extract_ssh_session(&argv) {
            *counts.entry(sess).or_insert(0) += 1;
        }
    }
    counts
}

#[cfg(not(unix))]
fn scan_active_ssh_sessions() -> HashMap<ActiveSshSession, u32> {
    HashMap::new()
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

/// Discovers deduplicated SSH hosts from `~/.ssh/config` (+ `Include`), merges active `ssh`
/// session counts (including `-J` jump chains), and includes only genuine SSH-backed
/// `policy.toml [remotes]` (`ssh://...` or `user@host:/path`, ignoring non-SSH rclone remotes
/// like `gdrive:` or `sharepoint:`).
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

    // Merge active SSH client sessions (prioritizing hosts the user is already connected to)
    for (sess, count) in scan_active_ssh_sessions() {
        if let Some(matched) = resolve_active_session_alias(&sess, &hosts) {
            if let Some(slot) = hosts.iter_mut().find(|h| h.alias == matched) {
                slot.active_sessions = slot.active_sessions.saturating_add(count);
            }
        } else if hosts.len() < MAX_SSH_HOSTS && seen.insert(sess.host.clone()) {
            hosts.push(SshHostEntry {
                alias: sess.host,
                hostname: None,
                user: sess.user,
                port: None,
                proxy_jump: sess.jump_host,
                proxy_command: None,
                forward_x11: false,
                active_sessions: count,
                source: "active".to_string(),
            });
        }
    }

    // Only accept policy.toml [remotes] entries that explicitly denote SSH (`ssh://` or `user@host:/...`)
    // so non-SSH cloud/rclone remotes (e.g. `gdrive:/...`) never cause bogus SSH timeouts.
    if let Some(ctx) = ctx {
        for target in ctx.policy.remotes.values() {
            let trimmed = target.trim();
            let (is_explicit_ssh, host_spec) = if let Some(rest) = trimmed.strip_prefix("ssh://") {
                (true, rest.split('/').next().unwrap_or(""))
            } else if let Some((left, _path)) = trimmed.split_once(':') {
                (left.contains('@'), left)
            } else {
                (false, "")
            };
            if !is_explicit_ssh {
                continue;
            }
            let (user, host_part) = match host_spec.rsplit_once('@') {
                Some((u, h)) => (
                    Some(u.trim().to_string()).filter(|s| valid_ssh_user(s)),
                    h.trim(),
                ),
                None => (None, host_spec.trim()),
            };
            let alias = host_part.split(':').next().unwrap_or(host_part);
            if valid_ssh_host(alias)
                && !is_skip_host(alias, None)
                && seen.insert(alias.to_string())
                && hosts.len() < MAX_SSH_HOSTS
            {
                hosts.push(SshHostEntry {
                    alias: alias.to_string(),
                    hostname: None,
                    user,
                    port: None,
                    proxy_jump: None,
                    proxy_command: None,
                    forward_x11: false,
                    active_sessions: 0,
                    source: "policy_remotes".to_string(),
                });
            }
        }
    }

    // Sort active sessions first, then direct hosts before ProxyJump hosts, preserving order
    hosts.sort_by(|a, b| {
        b.active_sessions
            .cmp(&a.active_sessions)
            .then_with(|| a.uses_proxy().cmp(&b.uses_proxy()))
    });
    hosts
}

/// Builds a non-interactive `ssh` command that respects user ControlMaster sockets
/// and uses bounded connection / keepalive timeouts (modeled after `ncue`).
pub fn build_ssh_command(host: &str, connect_timeout_secs: u64) -> Result<Command> {
    build_ssh_command_for_entry(&SshHostEntry::simple(host, "explicit"), connect_timeout_secs)
}

pub fn build_ssh_command_for_entry(
    entry: &SshHostEntry,
    connect_timeout_secs: u64,
) -> Result<Command> {
    if !valid_ssh_host(&entry.alias) {
        bail!("invalid SSH host alias: `{}`", entry.alias);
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
        &format!("ConnectTimeout={}", connect_timeout_secs),
        "-o",
        "ConnectionAttempts=1",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "Compression=yes",
        "-o",
        "LogLevel=ERROR",
    ]);
    // For active/ad-hoc hosts not defined in ssh_config, pass explicit -J / -l when present
    if entry.source == "active" || entry.source == "explicit" {
        if let Some(ref jump) = entry.proxy_jump {
            if valid_ssh_jump(jump) {
                cmd.arg("-J").arg(jump);
            }
        }
        if let Some(ref user) = entry.user {
            if valid_ssh_user(user) {
                cmd.arg("-l").arg(user);
            }
        }
    }
    cmd.arg("--").arg(&entry.alias);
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
                thread::sleep(Duration::from_millis(20));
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

/// Long-lived pooled SSH connection executing `REMOTE_POOL_LOOP_SCRIPT`.
struct PersistentSshSession {
    child: Child,
    stdin: ChildStdin,
    stdout_rx: Receiver<Option<String>>,
    stderr_last: Arc<Mutex<String>>,
    last_used: Instant,
}

impl PersistentSshSession {
    fn spawn(entry: &SshHostEntry) -> Result<Self, String> {
        let connect_timeout = if entry.uses_proxy() {
            JUMP_CONNECT_TIMEOUT_SECS
        } else {
            DIRECT_CONNECT_TIMEOUT_SECS
        };
        let mut cmd = build_ssh_command_for_entry(entry, connect_timeout)
            .map_err(|e| e.to_string())?;
        cmd.arg(REMOTE_POOL_LOOP_SCRIPT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open ssh stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to open ssh stdout".to_string())?;
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel::<Option<String>>();
        let _ = thread::Builder::new()
            .name("dcue-ssh-out".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(None);
                            break;
                        }
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                            if tx.send(Some(trimmed)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(None);
                            break;
                        }
                    }
                }
            });

        let stderr_last = Arc::new(Mutex::new(String::new()));
        let err_slot = Arc::clone(&stderr_last);
        if let Some(err_pipe) = stderr {
            let _ = thread::Builder::new()
                .name("dcue-ssh-err".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let mut buf = Vec::new();
                    let _ = err_pipe.take(64 * 1024).read_to_end(&mut buf);
                    let txt = String::from_utf8_lossy(&buf).trim().to_string();
                    if !txt.is_empty() {
                        if let Ok(mut g) = err_slot.lock() {
                            *g = txt.lines().next().unwrap_or(&txt).chars().take(180).collect();
                        }
                    }
                });
        }

        Ok(Self {
            child,
            stdin,
            stdout_rx: rx,
            stderr_last,
            last_used: Instant::now(),
        })
    }

    fn send_command(&mut self, line: &str, timeout: Duration) -> Result<String, String> {
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("ssh write failed: {e}"))?;

        let deadline = Instant::now() + timeout;
        let mut out = String::with_capacity(4096);
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(format!("SSH timed out after {}s", timeout.as_secs()));
            };
            match self.stdout_rx.recv_timeout(rem) {
                Ok(Some(l)) => {
                    if l == "END_CMD" {
                        self.last_used = Instant::now();
                        return Ok(out);
                    }
                    out.push_str(&l);
                    out.push('\n');
                }
                Ok(None) => {
                    let _ = self.child.try_wait();
                    thread::sleep(Duration::from_millis(15));
                    let err = self
                        .stderr_last
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    return Err(if err.is_empty() {
                        "SSH session closed".to_string()
                    } else {
                        err
                    });
                }
                Err(_) => {
                    return Err(format!("SSH timed out after {}s", timeout.as_secs()));
                }
            }
        }
    }

    fn close(mut self) {
        let _ = self.stdin.write_all(b"Q\n");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Thread-safe cross-platform SSH session pool (up to 8 live sessions, 90s idle TTL).
/// Eliminates repeated TCP/KEX handshakes on host clicks, refreshes, and remote lazy `ls`.
pub struct SshPool {
    sessions: Mutex<HashMap<String, PersistentSshSession>>,
}

impl Default for SshPool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SshPool {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sessions.lock() {
            for (_, sess) in guard.drain() {
                sess.close();
            }
        }
    }
}

impl SshPool {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn evict_stale(map: &mut HashMap<String, PersistentSshSession>) {
        let now = Instant::now();
        let expired: Vec<String> = map
            .iter()
            .filter(|(_, s)| now.duration_since(s.last_used) > SSH_SESSION_IDLE_TTL)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            if let Some(sess) = map.remove(&k) {
                sess.close();
            }
        }
    }

    fn take(&self, alias: &str) -> Option<PersistentSshSession> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict_stale(&mut guard);
        guard.remove(alias)
    }

    fn put(&self, alias: String, sess: PersistentSshSession) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict_stale(&mut guard);
        if !guard.contains_key(&alias) && guard.len() >= MAX_POOLED_SSH_SESSIONS {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(evicted) = guard.remove(&oldest) {
                    evicted.close();
                }
            }
        }
        if let Some(old) = guard.insert(alias, sess) {
            old.close();
        }
    }

    fn exec_pooled(
        &self,
        entry: &SshHostEntry,
        cmd_line: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        if let Some(mut sess) = self.take(&entry.alias) {
            match sess.send_command(cmd_line, timeout) {
                Ok(out) => {
                    self.put(entry.alias.clone(), sess);
                    return Ok(out);
                }
                Err(_) => {
                    sess.close();
                }
            }
        }
        let mut fresh = PersistentSshSession::spawn(entry)?;
        match fresh.send_command(cmd_line, timeout) {
            Ok(out) => {
                self.put(entry.alias.clone(), fresh);
                Ok(out)
            }
            Err(e) => {
                fresh.close();
                Err(e)
            }
        }
    }

    /// Probes a single SSH host through the persistent pool.
    pub fn probe_host(&self, entry: &SshHostEntry) -> SshHostProbe {
        let started = Instant::now();
        let timeout = Duration::from_secs(if entry.uses_proxy() {
            JUMP_PROBE_TIMEOUT_SECS
        } else {
            DIRECT_PROBE_TIMEOUT_SECS
        });

        match self.exec_pooled(entry, "PROBE\n", timeout) {
            Ok(stdout) => {
                let mut probe = parse_probe_output(entry, &stdout);
                probe.latency_ms = Some(started.elapsed().as_millis() as u64);
                probe
            }
            Err(err) => {
                let mut probe = SshHostProbe::unprobed(entry);
                probe.checked_at = Some(Utc::now().to_rfc3339());
                probe.latency_ms = Some(started.elapsed().as_millis() as u64);
                probe.state = HostProbeState::Unreachable;
                probe.error = Some(err);
                probe
            }
        }
    }

    /// 2-stage `ProxyJump`-aware parallel probe:
    /// 1. Probes all direct hosts in parallel (`ConnectTimeout=2s`), invoking `on_probe` as each finishes.
    /// 2. For `ProxyJump` hosts, skips immediately (`0ms`) if any jump hop failed Stage 1; otherwise
    ///    probes reachable-bastion jump hosts in parallel (`ConnectTimeout=4s`).
    pub fn probe_hosts_staged<F>(&self, entries: &[SshHostEntry], on_probe: F) -> Vec<SshHostProbe>
    where
        F: Fn(&SshHostProbe) + Send + Sync,
    {
        if entries.is_empty() {
            return Vec::new();
        }
        let mut direct: Vec<SshHostEntry> = Vec::new();
        let mut jumped: Vec<SshHostEntry> = Vec::new();
        for e in entries {
            if e.proxy_jump.is_some() {
                jumped.push(e.clone());
            } else {
                direct.push(e.clone());
            }
        }

        let results: Mutex<Vec<SshHostProbe>> = Mutex::new(Vec::with_capacity(entries.len()));
        let direct_states: Mutex<HashMap<String, bool>> = Mutex::new(HashMap::new());

        // Stage 1: direct hosts in parallel (up to 6 concurrent workers)
        if !direct.is_empty() {
            let workers = direct.len().min(6);
            let mut buckets: Vec<Vec<SshHostEntry>> = vec![Vec::new(); workers];
            for (i, e) in direct.into_iter().enumerate() {
                buckets[i % workers].push(e);
            }
            thread::scope(|s| {
                for bucket in buckets {
                    let pool = self;
                    let res = &results;
                    let states = &direct_states;
                    let cb = &on_probe;
                    s.spawn(move || {
                        for entry in bucket {
                            let probe = pool.probe_host(&entry);
                            let ok = probe.is_reachable();
                            if let Ok(mut g) = states.lock() {
                                g.insert(entry.alias.to_ascii_lowercase(), ok);
                                if let Some(ref hn) = entry.hostname {
                                    g.insert(hn.to_ascii_lowercase(), ok);
                                }
                            }
                            cb(&probe);
                            if let Ok(mut g) = res.lock() {
                                g.push(probe);
                            }
                        }
                    });
                }
            });
        }

        // Stage 2: ProxyJump hosts (skip immediately when jump host was unreachable in Stage 1)
        if !jumped.is_empty() {
            let known_states = direct_states
                .into_inner()
                .unwrap_or_else(|e| e.into_inner());
            let mut runnable: Vec<SshHostEntry> = Vec::new();
            for entry in jumped {
                if let Some(dead_hop) = find_dead_jump_hop(&entry, &known_states) {
                    let mut skipped = SshHostProbe::unprobed(&entry);
                    skipped.checked_at = Some(Utc::now().to_rfc3339());
                    skipped.latency_ms = Some(0);
                    skipped.state = HostProbeState::Unreachable;
                    skipped.error = Some(format!("jump host `{}` unreachable", dead_hop));
                    on_probe(&skipped);
                    if let Ok(mut g) = results.lock() {
                        g.push(skipped);
                    }
                } else {
                    runnable.push(entry);
                }
            }

            if !runnable.is_empty() {
                let workers = runnable.len().min(4);
                let mut buckets: Vec<Vec<SshHostEntry>> = vec![Vec::new(); workers];
                for (i, e) in runnable.into_iter().enumerate() {
                    buckets[i % workers].push(e);
                }
                thread::scope(|s| {
                    for bucket in buckets {
                        let pool = self;
                        let res = &results;
                        let cb = &on_probe;
                        s.spawn(move || {
                            for entry in bucket {
                                let probe = pool.probe_host(&entry);
                                cb(&probe);
                                if let Ok(mut g) = res.lock() {
                                    g.push(probe);
                                }
                            }
                        });
                    }
                });
            }
        }

        let mut out = results.into_inner().unwrap_or_else(|e| e.into_inner());
        sort_probes(&mut out);
        out
    }

    /// Lists 1 level of directory children on a remote SSH host via the persistent SSH pool
    /// while strictly enforcing `restricted` metadata-only protection and allowed roots.
    pub fn list_remote_dir_lazy(
        &self,
        entry: &SshHostEntry,
        remote_snap: &TreeSnapshot,
        dir_path: &str,
    ) -> Result<Vec<LazyChildEntry>> {
        let clean = validate_remote_dir_access(&entry.alias, remote_snap, dir_path)?;
        let encoded = encode_posix_octal(clean);
        let cmd = format!("LS {encoded}\n");
        let stdout = self
            .exec_pooled(entry, &cmd, Duration::from_secs(REMOTE_LS_TIMEOUT_SECS))
            .map_err(|e| anyhow::anyhow!("remote directory listing failed: {}", e))?;
        parse_remote_ls_output(&stdout)
    }
}

/// Returns the first jump hop name that is known to be unreachable from Stage 1, if any.
pub fn find_dead_jump_hop(
    entry: &SshHostEntry,
    direct_reachable: &HashMap<String, bool>,
) -> Option<String> {
    let jump = entry.proxy_jump.as_deref()?;
    for hop in jump.split(',') {
        let h = strip_user_port(hop.trim()).to_ascii_lowercase();
        if direct_reachable.get(&h) == Some(&false) {
            return Some(hop.trim().to_string());
        }
    }
    None
}

/// Sorts probed SSH hosts: active sessions first -> `dcue_ready` -> `unorganized` -> `unreachable` -> latency -> alias.
pub fn sort_probes(probes: &mut [SshHostProbe]) {
    fn rank(st: HostProbeState) -> u8 {
        match st {
            HostProbeState::DcueReady => 0,
            HostProbeState::Unorganized => 1,
            HostProbeState::Unprobed => 2,
            HostProbeState::Unreachable => 3,
        }
    }
    probes.sort_by(|a, b| {
        b.active_sessions
            .cmp(&a.active_sessions)
            .then_with(|| rank(a.state).cmp(&rank(b.state)))
            .then_with(|| {
                a.latency_ms
                    .unwrap_or(u64::MAX)
                    .cmp(&b.latency_ms.unwrap_or(u64::MAX))
            })
            .then_with(|| a.alias.cmp(&b.alias))
    });
}

/// Parses POSIX `df -k -P` (Linux + macOS) or `df -B1 -P` output into deduplicated real mounts.
pub fn parse_df_mounts(raw: &str) -> Vec<RawMountInfo> {
    let mut by_mount: BTreeMap<String, RawMountInfo> = BTreeMap::new();
    let mut block_bytes: u64 = 1;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Filesystem") {
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("1024-blocks") || lower.contains("1k-blocks") {
                block_bytes = 1024;
            } else if lower.contains("512-blocks") {
                block_bytes = 512;
            } else {
                block_bytes = 1;
            }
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
            || fs_name == "devfs"
            || fs_name.starts_with("map ")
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
            || mount_point.starts_with("/System/Volumes/")
        {
            continue;
        }
        let Ok(total_raw) = cols[1].parse::<u64>() else {
            continue;
        };
        let Ok(used_raw) = cols[2].parse::<u64>() else {
            continue;
        };
        let Ok(avail_raw) = cols[3].parse::<u64>() else {
            continue;
        };
        let total = total_raw.saturating_mul(block_bytes);
        let used = used_raw.saturating_mul(block_bytes);
        let avail = avail_raw.saturating_mul(block_bytes);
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
        cmd.args(["-k", "-P"]);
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
            let configured = snap.counts.total > 0
                || snap.doctor.checked_roots > 0
                || snap.doctor.checked_projects > 0;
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

/// Convenience one-shot probe for CLI (`dcue ssh inspect <host>`).
pub fn probe_ssh_host(entry: &SshHostEntry) -> SshHostProbe {
    let pool = SshPool::new();
    pool.probe_host(entry)
}

/// Convenience staged parallel probe for CLI (`dcue ssh list`).
pub fn probe_ssh_hosts_parallel(entries: &[SshHostEntry], _max_jobs: usize) -> Vec<SshHostProbe> {
    let pool = SshPool::new();
    pool.probe_hosts_staged(entries, |_| {})
}

fn validate_remote_dir_access<'a>(
    host: &str,
    remote_snap: &TreeSnapshot,
    dir_path: &'a str,
) -> Result<&'a str> {
    if !valid_ssh_host(host) {
        bail!("invalid SSH host alias: `{}`", host);
    }
    let clean = dir_path.trim().trim_end_matches('/');
    if clean.is_empty() || !clean.starts_with('/') {
        bail!("remote path must be an absolute path");
    }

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
    Ok(clean)
}

fn parse_remote_ls_output(stdout: &str) -> Result<Vec<LazyChildEntry>> {
    let mut in_section = false;
    let mut entries = Vec::new();
    for line in stdout.lines() {
        match line.trim() {
            "LS_BEGIN" => {
                in_section = true;
                continue;
            }
            "LS_END" => {
                break;
            }
            _ => {}
        }
        if !in_section {
            continue;
        }
        if let Some(err) = line.strip_prefix("LS_ERR\t") {
            bail!("remote directory error: {}", err.trim());
        }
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

/// One-shot remote lazy directory listing (prefer `SshPool::list_remote_dir_lazy` in GUI/Web).
pub fn list_remote_dir_lazy(
    host: &str,
    remote_snap: &TreeSnapshot,
    dir_path: &str,
) -> Result<Vec<LazyChildEntry>> {
    let pool = SshPool::new();
    pool.list_remote_dir_lazy(&SshHostEntry::simple(host, "explicit"), remote_snap, dir_path)
}

/// Prints a concise CLI table for `dcue ssh list`.
pub fn print_ssh_hosts(entries: &[SshHostEntry], probes: Option<&[SshHostProbe]>, show_all: bool) {
    if let Some(probes) = probes {
        let visible: Vec<&SshHostProbe> = probes
            .iter()
            .filter(|p| show_all || p.is_reachable())
            .collect();
        let hidden = probes.len().saturating_sub(visible.len());
        if visible.is_empty() {
            println!(
                "No reachable SSH hosts found ({} unreachable hidden; pass --all to view).",
                hidden
            );
            return;
        }
        println!("HOST\tSTATE\tLATENCY\tJUMP\tDCUE\tLICO_HOST\tINFO");
        for p in &visible {
            let lat_s = p
                .latency_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".to_string());
            let jump_s = p.proxy_jump.as_deref().unwrap_or("-");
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
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                p.alias,
                p.state.as_str(),
                lat_s,
                jump_s,
                dcue_s,
                lico_s,
                info
            );
        }
        if !show_all && hidden > 0 {
            println!(
                "({} unreachable host(s) hidden; pass --all to inspect)",
                hidden
            );
        }
    } else {
        if entries.is_empty() {
            println!("No SSH hosts discovered in ~/.ssh/config.");
            return;
        }
        println!("HOST\tHOSTNAME\tUSER\tPORT\tPROXY_JUMP\tSOURCE");
        for e in entries {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                e.alias,
                e.hostname.as_deref().unwrap_or("-"),
                e.user.as_deref().unwrap_or("-"),
                e.port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                e.proxy_jump.as_deref().unwrap_or("-"),
                e.source
            );
        }
    }
}

/// Prints a concise human-readable report for `dcue ssh inspect <host>`.
pub fn print_ssh_probe(probe: &SshHostProbe) {
    println!("=== dcue ssh inspect: {} ===", probe.alias);
    println!("State      : {}", probe.state.as_str());
    if let Some(ms) = probe.latency_ms {
        println!("Latency    : {}ms", ms);
    }
    if let Some(ref jump) = probe.proxy_jump {
        println!("ProxyJump  : {}", jump);
    }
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
    }
}
