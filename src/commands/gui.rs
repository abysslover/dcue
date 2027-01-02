use crate::commands::catalog::{CatalogCounts, CatalogKind};
use crate::commands::ssh::{
    discover_ssh_hosts, probe_local_mounts, sort_probes, HostProbeState, RawMountInfo,
    SshHostEntry, SshHostProbe, SshPool,
};
use crate::commands::tree::{
    list_dir_lazy, run_tree, run_tree_cached_only, LazyChildEntry, TreeDoctorSummary, TreeItemNode,
    TreeOptions, TreeSnapshot,
};
use crate::commands::worker::{dispatch_dcue_worker, WorkerStartOptions};
use crate::registry::RuntimeContext;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(unix)]
extern "C" {
    fn setsid() -> i32;
}

/// Checks if a graphical X11 display is available for the native desktop window.
#[cfg(unix)]
pub fn has_gui_display() -> bool {
    if env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if env::var_os("SSH_CONNECTION").is_some() || env::var_os("SSH_TTY").is_some() {
        return false;
    }
    if let Ok(out) = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    if matches!(k, "DISPLAY" | "XAUTHORITY") && !v.is_empty() {
                        env::set_var(k, v);
                    }
                }
            }
        }
    }
    env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

#[cfg(windows)]
pub fn has_gui_display() -> bool {
    true
}

/// Active display monitor geometry in virtual desktop coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
}

impl MonitorRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && px < self.x.saturating_add(self.w)
            && py >= self.y
            && py < self.y.saturating_add(self.h)
    }

    pub fn area(&self) -> i64 {
        (self.w.max(0) as i64) * (self.h.max(0) as i64)
    }

    pub fn dist2_to(&self, px: i32, py: i32) -> i64 {
        let clamped_x = px.clamp(self.x, self.x.saturating_add(self.w.saturating_sub(1)));
        let clamped_y = py.clamp(self.y, self.y.saturating_add(self.h.saturating_sub(1)));
        let dx = (px as i64) - (clamped_x as i64);
        let dy = (py as i64) - (clamped_y as i64);
        dx * dx + dy * dy
    }
}

/// Parse `"<x>,<y>"` caller window center coordinates (e.g. from `DCUE_CALLER_XY`).
pub fn parse_caller_xy(raw: &str) -> Option<(i32, i32)> {
    let (xs, ys) = raw.trim().split_once(',')?;
    let x = xs.trim().parse::<i32>().ok()?;
    let y = ys.trim().parse::<i32>().ok()?;
    Some((x, y))
}

/// Read `DCUE_CALLER_XY="<x>,<y>"` from the environment if set and valid.
pub fn caller_xy_from_env() -> Option<(i32, i32)> {
    env::var("DCUE_CALLER_XY")
        .ok()
        .and_then(|s| parse_caller_xy(&s))
}

/// Choose which monitor `dcue` should open maximized on:
/// - 0 monitors -> `None` (caller falls back to screen dimensions).
/// - 1 monitor  -> that single monitor.
/// - 2+ monitors -> a monitor other than the one containing `caller_xy` so launching `dcue`
///   from a caller window (such as Lico) opens on the opposite monitor. Among remaining
///   monitors, prefers the primary monitor, then largest area, then earliest index.
pub fn select_target_monitor(
    monitors: &[MonitorRect],
    caller_xy: Option<(i32, i32)>,
) -> Option<MonitorRect> {
    if monitors.is_empty() {
        return None;
    }
    if monitors.len() == 1 {
        return Some(monitors[0]);
    }
    let caller_idx = match caller_xy {
        Some((cx, cy)) => monitors
            .iter()
            .position(|m| m.contains(cx, cy))
            .unwrap_or_else(|| {
                monitors
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, m)| m.dist2_to(cx, cy))
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            }),
        None => monitors.iter().position(|m| m.primary).unwrap_or(0),
    };
    monitors
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != caller_idx)
        .max_by(|(ia, a), (ib, b)| {
            a.primary
                .cmp(&b.primary)
                .then_with(|| a.area().cmp(&b.area()))
                .then_with(|| ib.cmp(ia))
        })
        .map(|(_, m)| *m)
}

pub fn compute_initial_window_size(screen_w: i32, screen_h: i32) -> (i32, i32) {
    let sw = if screen_w > 0 { screen_w } else { 1920 };
    let sh = if screen_h > 0 { screen_h } else { 1080 };
    let w = sw.saturating_sub(64).clamp(760, 1760);
    let h = sh.saturating_sub(88).clamp(480, 1020);
    (w, h)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingGuiInstance {
    pub pid: u32,
    pub win: u64,
}

pub fn sanitize_display_tag(display: &str) -> String {
    let trimmed = display.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    // Normalize `:0.0` -> `:0` so both share one lock per X11 display
    let normalized = trimmed.strip_suffix(".0").unwrap_or(trimmed);
    let mut out = String::with_capacity(normalized.len() + 1);
    for ch in normalized.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_');
    if out.is_empty() {
        "default".to_string()
    } else {
        format!("d{out}")
    }
}

pub fn parse_lock_metadata(text: &str) -> ExistingGuiInstance {
    let mut pid = 0u32;
    let mut win = 0u64;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("pid=") {
            if let Ok(parsed) = v.trim().parse::<u32>() {
                pid = parsed;
            }
        } else if let Some(v) = line.strip_prefix("win=") {
            if let Ok(parsed) = v.trim().parse::<u64>() {
                win = parsed;
            }
        }
    }
    ExistingGuiInstance { pid, win }
}

#[cfg(unix)]
pub use x11::{
    focus_existing_gui_if_running, gui_lock_path, probe_existing_gui_at, GuiInstanceLock,
    GuiLockAcquire,
};

#[cfg(windows)]
pub use win32::focus_existing_gui_if_running;

#[cfg(not(any(unix, windows)))]
pub fn focus_existing_gui_if_running() -> Option<ExistingGuiInstance> {
    None
}

/// Spawns the current executable detached in foreground-GUI child mode (`--gui-fg`),
/// returning the terminal immediately without blocking.
pub fn spawn_detached_gui(passthrough_args: &[String]) -> Result<Child> {
    let exe = env::current_exe()?;
    let mut cmd = Command::new(exe);
    for arg in passthrough_args {
        if arg != "--fg" && arg != "--foreground" && arg != "--gui-fg" {
            cmd.arg(arg);
        }
    }
    cmd.arg("--gui-fg")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            let _ = setsid();
            Ok(())
        });
    }

    #[cfg(windows)]
    {
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        const DETACHED_FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;
        cmd.creation_flags(DETACHED_FLAGS);
    }

    Ok(cmd.spawn()?)
}

/// Flattened visible row in the lazy-loading project tree.
#[derive(Debug, Clone)]
pub enum FlatRow {
    Domain {
        name: String,
        shown: usize,
        warnings: usize,
        expanded: bool,
    },
    Category {
        domain: String,
        category: String,
        shown: usize,
        expanded: bool,
    },
    Item {
        item_id: String,
        depth: usize,
        expanded: bool,
        can_expand: bool,
    },
    FsEntry {
        entry: LazyChildEntry,
        depth: usize,
        expanded: bool,
    },
    FsMessage {
        text: String,
        depth: usize,
    },
}

#[derive(Debug, Clone)]
pub enum Selection {
    None,
    Item(String),
    Fs(LazyChildEntry),
}

pub enum SshScanEvent {
    Discovered(Vec<SshHostEntry>),
    Probed(Box<SshHostProbe>),
    Done { manual: bool },
}

/// Pure-Rust state machine for the lazy-loading 3-pane tree GUI (shared & unit-testable headless).
pub struct GuiState {
    pub ctx: RuntimeContext,
    pub local_snap: TreeSnapshot,
    pub snap: TreeSnapshot,
    pub active_host: String,
    pub ssh_entries: Vec<SshHostEntry>,
    pub ssh_probes: HashMap<String, SshHostProbe>,
    pub ssh_pool: Arc<SshPool>,
    pub ssh_scanning: bool,
    ssh_scan_rx: Option<mpsc::Receiver<SshScanEvent>>,
    pub local_loading: bool,
    local_load_rx: Option<mpsc::Receiver<std::result::Result<TreeSnapshot, String>>>,
    pub local_mounts: Vec<RawMountInfo>,
    pub item_by_id: HashMap<String, TreeItemNode>,
    pub kind_filter: Option<CatalogKind>,
    pub domain_filter: Option<String>,
    pub search_query: String,
    pub search_focused: bool,
    pub expanded_domains: HashSet<String>,
    pub expanded_cats: HashSet<String>,
    pub expanded_paths: HashSet<String>,
    pub lazy_cache: HashMap<String, std::result::Result<Vec<LazyChildEntry>, String>>,
    pub rows: Vec<FlatRow>,
    pub selected_row: usize,
    pub selection: Selection,
    pub scroll_row: usize,
    pub status_toast: Option<String>,
    pub theme: ui::ThemePalette,
}

fn placeholder_remote_snapshot(probe: &SshHostProbe, fallback_ver: &str) -> TreeSnapshot {
    TreeSnapshot {
        schema_version: 1,
        version: probe
            .dcue_version
            .clone()
            .unwrap_or_else(|| fallback_ver.to_string()),
        generated_at: probe.checked_at.clone().unwrap_or_default(),
        catalog_source: probe.state.as_str().to_string(),
        warm_root: String::new(),
        hot_root: String::new(),
        registry_dir: format!("ssh:{} ({})", probe.alias, probe.state.as_str()),
        tiers: Vec::new(),
        doctor: TreeDoctorSummary {
            ok: false,
            errors: usize::from(probe.error.is_some()),
            warnings: usize::from(probe.state == HostProbeState::Unorganized),
            checked_roots: 0,
            checked_projects: 0,
            findings: Vec::new(),
        },
        counts: CatalogCounts::default(),
        filtered_total: 0,
        domains: Vec::new(),
        relations: Vec::new(),
    }
}

impl GuiState {
    pub fn new(ctx: RuntimeContext) -> Result<Self> {
        let snap = run_tree(&ctx, &TreeOptions::default())?;
        let ssh_entries = discover_ssh_hosts(Some(&ctx));
        let mut ssh_probes = HashMap::new();
        for e in &ssh_entries {
            ssh_probes.insert(e.alias.clone(), SshHostProbe::unprobed(e));
        }
        let local_mounts = if snap.tiers.is_empty() {
            probe_local_mounts()
        } else {
            Vec::new()
        };
        let mut st = Self {
            ctx,
            local_snap: snap.clone(),
            snap,
            active_host: "local".to_string(),
            ssh_entries,
            ssh_probes,
            ssh_pool: Arc::new(SshPool::new()),
            ssh_scanning: false,
            ssh_scan_rx: None,
            local_loading: false,
            local_load_rx: None,
            local_mounts,
            item_by_id: HashMap::new(),
            kind_filter: None,
            domain_filter: None,
            search_query: String::new(),
            search_focused: false,
            // Start with all top-level domains collapsed for a clean overview
            expanded_domains: HashSet::new(),
            expanded_cats: HashSet::new(),
            expanded_paths: HashSet::new(),
            lazy_cache: HashMap::new(),
            rows: Vec::new(),
            selected_row: 0,
            selection: Selection::None,
            scroll_row: 0,
            status_toast: None,
            theme: ui::ThemePalette::dark(),
        };
        st.index_snapshot();
        st.rebuild_rows();
        Ok(st)
    }

    /// Lightweight constructor for immediate first-frame paint (`--embed`).
    /// Reads cached `catalog.json` only and skips `run_doctor`, `run_status` (`df`),
    /// cold catalog builds, `probe_local_mounts`, and SSH host discovery on the UI thread.
    pub fn new_fast(ctx: RuntimeContext) -> Result<Self> {
        let snap = run_tree_cached_only(&ctx)?;
        let loading_toast = if snap.catalog_source == "loading" {
            Some("Loading workspace status...".to_string())
        } else {
            None
        };
        let mut st = Self {
            ctx,
            local_snap: snap.clone(),
            snap,
            active_host: "local".to_string(),
            ssh_entries: Vec::new(),
            ssh_probes: HashMap::new(),
            ssh_pool: Arc::new(SshPool::new()),
            ssh_scanning: false,
            ssh_scan_rx: None,
            local_loading: false,
            local_load_rx: None,
            local_mounts: Vec::new(),
            item_by_id: HashMap::new(),
            kind_filter: None,
            domain_filter: None,
            search_query: String::new(),
            search_focused: false,
            expanded_domains: HashSet::new(),
            expanded_cats: HashSet::new(),
            expanded_paths: HashSet::new(),
            lazy_cache: HashMap::new(),
            rows: Vec::new(),
            selected_row: 0,
            selection: Selection::None,
            scroll_row: 0,
            status_toast: loading_toast,
            theme: ui::ThemePalette::dark(),
        };
        st.index_snapshot();
        st.rebuild_rows();
        Ok(st)
    }

    pub fn background_loading(&self) -> bool {
        self.ssh_scanning || self.local_loading
    }

    /// Loads the full local `TreeSnapshot` (`status` + `doctor` + cold `catalog.json` build)
    /// on a background thread so Frame 1 never blocks on disk I/O or subprocesses.
    pub fn start_local_load_async(&mut self) {
        if self.local_loading {
            return;
        }
        let ctx = self.ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.local_load_rx = Some(rx);
        self.local_loading = true;
        let _ = thread::Builder::new()
            .name("dcue-local-load".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let res = run_tree(&ctx, &TreeOptions::default()).map_err(|e| e.to_string());
                let _ = tx.send(res);
            });
    }

    /// Polls the background local snapshot load without blocking; returns `true` if UI changed.
    pub fn poll_local_load(&mut self) -> bool {
        let Some(ref rx) = self.local_load_rx else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(fresh)) => {
                self.local_loading = false;
                self.local_load_rx = None;
                self.local_snap = fresh.clone();
                if self.local_snap.tiers.is_empty() && self.local_mounts.is_empty() {
                    self.local_mounts = probe_local_mounts();
                }
                if self.active_host == "local" {
                    self.snap = fresh;
                    self.index_snapshot();
                    self.rebuild_rows();
                }
                if self.status_toast.as_deref() == Some("Loading workspace status...") {
                    self.status_toast = None;
                }
                true
            }
            Ok(Err(e)) => {
                self.local_loading = false;
                self.local_load_rx = None;
                self.status_toast = Some(format!("Load error: {}", e));
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.local_loading = false;
                self.local_load_rx = None;
                false
            }
        }
    }

    fn index_snapshot(&mut self) {
        self.item_by_id.clear();
        for d in &self.snap.domains {
            for c in &d.categories {
                for it in &c.items {
                    self.item_by_id.insert(it.id.clone(), it.clone());
                }
            }
        }
    }

    pub fn active_ssh_probe(&self) -> Option<&SshHostProbe> {
        if self.active_host == "local" {
            None
        } else {
            self.ssh_probes.get(&self.active_host)
        }
    }

    /// Returns only reachable SSH hosts (hiding unreachable/timed-out/unprobed hosts),
    /// ordered by active sessions -> dcue_ready -> unorganized -> latency -> alias.
    pub fn reachable_ssh_probes(&self) -> Vec<SshHostProbe> {
        let mut out: Vec<SshHostProbe> = self
            .ssh_probes
            .values()
            .filter(|p| p.is_reachable())
            .cloned()
            .collect();
        sort_probes(&mut out);
        out
    }

    /// Starts a non-blocking 2-stage Direct -> ProxyJump SSH scan in a background thread
    /// using the shared persistent `SshPool`.
    pub fn start_ssh_scan_async(&mut self, manual: bool) {
        if self.ssh_scanning {
            return;
        }
        if env::var_os("DCUE_SKIP_AUTO_SSH_PROBE").is_some() && !manual {
            return;
        }
        if manual {
            self.ssh_entries = discover_ssh_hosts(Some(&self.ctx));
        }
        let need_bg_discover = !manual && self.ssh_entries.is_empty();
        if self.ssh_entries.is_empty() && manual {
            self.status_toast = Some("No SSH hosts found in ~/.ssh/config".to_string());
            return;
        }
        let entries = self.ssh_entries.clone();
        let bg_ctx = need_bg_discover.then(|| self.ctx.clone());
        let pool = Arc::clone(&self.ssh_pool);
        let (tx, rx) = mpsc::channel::<SshScanEvent>();
        self.ssh_scan_rx = Some(rx);
        self.ssh_scanning = true;
        if manual {
            self.status_toast = Some(format!(
                "Scanning {} SSH host(s) (direct -> ProxyJump)...",
                entries.len()
            ));
        }
        let _ = thread::Builder::new()
            .name("dcue-ssh-scan".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let target_entries = if need_bg_discover {
                    let discovered = discover_ssh_hosts(bg_ctx.as_ref());
                    if !discovered.is_empty() {
                        let _ = tx.send(SshScanEvent::Discovered(discovered.clone()));
                    }
                    discovered
                } else {
                    entries
                };
                if !target_entries.is_empty() {
                    pool.probe_hosts_staged(&target_entries, |probe| {
                        let _ = tx.send(SshScanEvent::Probed(Box::new(probe.clone())));
                    });
                }
                let _ = tx.send(SshScanEvent::Done { manual });
            });
    }

    /// Polls background SSH probe results without blocking; returns `true` if UI should redraw.
    pub fn poll_ssh_scan(&mut self) -> bool {
        let mut changed = false;
        let mut done_manual: Option<bool> = None;

        let mut events = Vec::new();
        if let Some(ref rx) = self.ssh_scan_rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                SshScanEvent::Discovered(entries) => {
                    for e in &entries {
                        self.ssh_probes
                            .entry(e.alias.clone())
                            .or_insert_with(|| SshHostProbe::unprobed(e));
                    }
                    self.ssh_entries = entries;
                }
                SshScanEvent::Probed(probe) => {
                    let probe = *probe;
                    let reachable = probe.is_reachable();
                    let alias = probe.alias.clone();
                    self.ssh_probes.insert(alias.clone(), probe.clone());
                    if self.active_host == alias {
                        self.snap = probe.snapshot.clone().unwrap_or_else(|| {
                            placeholder_remote_snapshot(&probe, &self.local_snap.version)
                        });
                        self.index_snapshot();
                        self.rebuild_rows();
                        changed = true;
                    } else if reachable {
                        changed = true;
                    }
                }
                SshScanEvent::Done { manual } => {
                    done_manual = Some(manual);
                    changed = true;
                }
            }
        }

        if let Some(manual) = done_manual {
            self.ssh_scanning = false;
            self.ssh_scan_rx = None;
            if manual {
                let reachable = self.reachable_ssh_probes();
                let ready = reachable
                    .iter()
                    .filter(|p| p.state == HostProbeState::DcueReady)
                    .count();
                let unorg = reachable.len().saturating_sub(ready);
                self.status_toast = Some(format!(
                    "SSH scan done: {} reachable ({} dcue-ready, {} unorganized)",
                    reachable.len(),
                    ready,
                    unorg
                ));
            }
        }

        changed
    }

    fn entry_for_alias(&self, alias: &str) -> SshHostEntry {
        self.ssh_entries
            .iter()
            .find(|e| e.alias == alias)
            .cloned()
            .unwrap_or_else(|| SshHostEntry::simple(alias, "explicit"))
    }

    pub fn select_host(&mut self, alias: &str) {
        self.active_host = alias.to_string();
        self.selection = Selection::None;
        self.kind_filter = None;
        self.domain_filter = None;
        self.expanded_domains.clear();
        self.expanded_cats.clear();
        self.expanded_paths.clear();
        self.lazy_cache.clear();
        self.scroll_row = 0;
        self.selected_row = 0;

        if alias == "local" {
            self.snap = self.local_snap.clone();
            self.index_snapshot();
            self.rebuild_rows();
            self.status_toast = Some("Switched to local workspace".to_string());
            return;
        }

        let needs_probe = self
            .ssh_probes
            .get(alias)
            .is_none_or(|p| p.state == HostProbeState::Unprobed);
        if needs_probe {
            let entry = self.entry_for_alias(alias);
            let probed = self.ssh_pool.probe_host(&entry);
            self.ssh_probes.insert(alias.to_string(), probed);
        }

        if let Some(probe) = self.ssh_probes.get(alias).cloned() {
            if let Some(remote_snap) = probe.snapshot.clone() {
                self.snap = remote_snap;
                self.status_toast = Some(format!(
                    "Loaded remote dcue tree from ssh:{} ({} items)",
                    alias, self.snap.counts.total
                ));
            } else {
                self.snap = placeholder_remote_snapshot(&probe, &self.local_snap.version);
                self.status_toast = Some(format!(
                    "ssh:{} is {} (click Reorganize to launch dcue-worker)",
                    alias,
                    probe.state.as_str()
                ));
            }
        }
        self.index_snapshot();
        self.rebuild_rows();
    }

    pub fn scan_ssh(&mut self) {
        self.start_ssh_scan_async(true);
    }

    pub fn reorganize_active_host(&mut self) {
        let host_opt = if self.active_host == "local" {
            None
        } else {
            Some(self.active_host.clone())
        };
        let cached_probe = host_opt
            .as_deref()
            .and_then(|h| self.ssh_probes.get(h).cloned());
        match dispatch_dcue_worker(
            Some(&self.ctx),
            &WorkerStartOptions {
                host: host_opt,
                root: None,
                provider: None,
                via_local: false,
                dry_run: false,
            },
            cached_probe.as_ref(),
        ) {
            Ok(report) => {
                self.status_toast = Some(report.message);
            }
            Err(e) => {
                self.status_toast = Some(format!("Reorganize error: {}", e));
            }
        }
    }

    pub fn refresh(&mut self) {
        if self.active_host != "local" {
            let host = self.active_host.clone();
            let entry = self.entry_for_alias(&host);
            let probed = self.ssh_pool.probe_host(&entry);
            self.ssh_probes.insert(host.clone(), probed.clone());
            self.snap = probed
                .snapshot
                .clone()
                .unwrap_or_else(|| placeholder_remote_snapshot(&probed, &self.local_snap.version));
            self.lazy_cache.clear();
            self.index_snapshot();
            self.rebuild_rows();
            self.status_toast = Some(format!("Refreshed ssh:{} ({})", host, probed.state.as_str()));
            return;
        }
        match run_tree(
            &self.ctx,
            &TreeOptions {
                refresh: true,
                ..TreeOptions::default()
            },
        ) {
            Ok(fresh) => {
                self.local_snap = fresh.clone();
                self.snap = fresh;
                self.lazy_cache.clear();
                self.index_snapshot();
                self.rebuild_rows();
                self.status_toast = Some("Refreshed live catalog".to_string());
            }
            Err(e) => {
                self.status_toast = Some(format!("Refresh error: {}", e));
            }
        }
    }

    fn matches(&self, it: &TreeItemNode) -> bool {
        if let Some(k) = self.kind_filter {
            if it.kind != k {
                return false;
            }
        }
        if let Some(ref df) = self.domain_filter {
            if !it.domain.eq_ignore_ascii_case(df) {
                return false;
            }
        }
        let q = self.search_query.trim();
        if !q.is_empty() {
            let hay = format!(
                "{} {} {} {} {} {} {} {}",
                it.name,
                it.id,
                it.domain,
                it.category,
                it.kind.as_str(),
                it.primary_path,
                it.summary,
                it.tags.join(" ")
            )
            .to_ascii_lowercase();
            for tok in q.to_ascii_lowercase().split_whitespace() {
                if !hay.contains(tok) {
                    return false;
                }
            }
        }
        true
    }

    pub fn rebuild_rows(&mut self) {
        self.rows.clear();
        let searching = !self.search_query.trim().is_empty();

        for dom in &self.snap.domains {
            let mut dom_cats: Vec<(&str, Vec<&TreeItemNode>)> = Vec::new();
            let mut dom_shown = 0usize;
            for cat in &dom.categories {
                let matched: Vec<&TreeItemNode> =
                    cat.items.iter().filter(|it| self.matches(it)).collect();
                if matched.is_empty() {
                    continue;
                }
                dom_shown += matched.len();
                dom_cats.push((cat.name.as_str(), matched));
            }
            if dom_cats.is_empty() {
                continue;
            }

            let dom_open = searching || self.expanded_domains.contains(&dom.name);
            self.rows.push(FlatRow::Domain {
                name: dom.name.clone(),
                shown: dom_shown,
                warnings: dom.warning_count,
                expanded: dom_open,
            });

            if !dom_open {
                continue;
            }

            for (cat_name, items) in dom_cats {
                let cat_key = format!("{}/{}", dom.name, cat_name);
                let cat_open = searching || self.expanded_cats.contains(&cat_key);
                self.rows.push(FlatRow::Category {
                    domain: dom.name.clone(),
                    category: cat_name.to_string(),
                    shown: items.len(),
                    expanded: cat_open,
                });

                if !cat_open {
                    continue;
                }

                for it in items {
                    let can_expand = !it.restricted && !it.primary_path.is_empty();
                    let is_open = can_expand && self.expanded_paths.contains(&it.primary_path);
                    self.rows.push(FlatRow::Item {
                        item_id: it.id.clone(),
                        depth: 2,
                        expanded: is_open,
                        can_expand,
                    });
                    if is_open {
                        let path = it.primary_path.clone();
                        push_lazy_rows_into(
                            &mut self.rows,
                            &self.expanded_paths,
                            &self.lazy_cache,
                            &path,
                            3,
                        );
                    }
                }
            }
        }

        if self.rows.is_empty() {
            self.selected_row = 0;
            self.scroll_row = 0;
        } else if self.selected_row >= self.rows.len() {
            self.selected_row = self.rows.len() - 1;
        }
    }

    pub fn toggle_lazy_dir(&mut self, dir_path: &str) {
        if self.expanded_paths.contains(dir_path) {
            self.expanded_paths.remove(dir_path);
        } else {
            if !self.lazy_cache.contains_key(dir_path) {
                let res = if self.active_host != "local" {
                    let entry = self.entry_for_alias(&self.active_host);
                    self.ssh_pool
                        .list_remote_dir_lazy(&entry, &self.snap, dir_path)
                        .map_err(|e| e.to_string())
                } else {
                    list_dir_lazy(&self.ctx, Path::new(dir_path))
                        .map(|l| l.entries)
                        .map_err(|e| e.to_string())
                };
                self.lazy_cache.insert(dir_path.to_string(), res);
            }
            self.expanded_paths.insert(dir_path.to_string());
        }
        self.rebuild_rows();
    }

    pub fn activate_row(&mut self, idx: usize, toggle_if_item: bool) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.selected_row = idx;
        match row {
            FlatRow::Domain { name, .. } => {
                if !self.expanded_domains.remove(&name) {
                    self.expanded_domains.insert(name);
                }
                self.rebuild_rows();
            }
            FlatRow::Category {
                domain, category, ..
            } => {
                let key = format!("{}/{}", domain, category);
                if !self.expanded_cats.remove(&key) {
                    self.expanded_cats.insert(key);
                }
                self.rebuild_rows();
            }
            FlatRow::Item {
                item_id,
                can_expand,
                ..
            } => {
                self.selection = Selection::Item(item_id.clone());
                if toggle_if_item && can_expand {
                    if let Some(it) = self.item_by_id.get(&item_id) {
                        let p = it.primary_path.clone();
                        self.toggle_lazy_dir(&p);
                    }
                }
            }
            FlatRow::FsEntry { entry, .. } => {
                let is_dir = entry.is_dir && !entry.restricted;
                let p = entry.path.clone();
                self.selection = Selection::Fs(entry);
                if toggle_if_item && is_dir {
                    self.toggle_lazy_dir(&p);
                }
            }
            FlatRow::FsMessage { .. } => {}
        }
    }

    pub fn select_row_only(&mut self, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.selected_row = idx;
        match row {
            FlatRow::Item { item_id, .. } => {
                self.selection = Selection::Item(item_id);
            }
            FlatRow::FsEntry { entry, .. } => {
                self.selection = Selection::Fs(entry);
            }
            _ => {}
        }
    }

    pub fn collapse_current(&mut self) {
        let Some(row) = self.rows.get(self.selected_row).cloned() else {
            return;
        };
        match row {
            FlatRow::Domain { name, expanded, .. } if expanded => {
                self.expanded_domains.remove(&name);
                self.rebuild_rows();
            }
            FlatRow::Category {
                domain,
                category,
                expanded,
                ..
            } if expanded => {
                self.expanded_cats.remove(&format!("{}/{}", domain, category));
                self.rebuild_rows();
            }
            FlatRow::Item {
                item_id, expanded, ..
            } if expanded => {
                if let Some(it) = self.item_by_id.get(&item_id) {
                    self.expanded_paths.remove(&it.primary_path);
                    self.rebuild_rows();
                }
            }
            FlatRow::FsEntry {
                entry, expanded, ..
            } if expanded => {
                self.expanded_paths.remove(&entry.path);
                self.rebuild_rows();
            }
            _ => {}
        }
    }

    pub fn selected_path(&self) -> Option<String> {
        match &self.selection {
            Selection::Item(id) => self.item_by_id.get(id).map(|i| i.primary_path.clone()),
            Selection::Fs(e) => Some(e.path.clone()),
            Selection::None => None,
        }
    }
}

fn push_lazy_rows_into(
    rows: &mut Vec<FlatRow>,
    expanded_paths: &HashSet<String>,
    lazy_cache: &HashMap<String, std::result::Result<Vec<LazyChildEntry>, String>>,
    dir_path: &str,
    depth: usize,
) {
    match lazy_cache.get(dir_path) {
        Some(Ok(entries)) => {
            if entries.is_empty() {
                rows.push(FlatRow::FsMessage {
                    text: "(empty)".to_string(),
                    depth,
                });
            } else {
                for ent in entries {
                    let is_open =
                        ent.is_dir && !ent.restricted && expanded_paths.contains(&ent.path);
                    let next_path = ent.path.clone();
                    rows.push(FlatRow::FsEntry {
                        entry: ent.clone(),
                        depth,
                        expanded: is_open,
                    });
                    if is_open {
                        push_lazy_rows_into(rows, expanded_paths, lazy_cache, &next_path, depth + 1);
                    }
                }
            }
        }
        Some(Err(msg)) => {
            rows.push(FlatRow::FsMessage {
                text: msg.clone(),
                depth,
            });
        }
        None => {}
    }
}

#[cfg(unix)]
fn copy_to_clipboard(text: &str) -> bool {
    for (bin, args) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
        ("xsel", &["--clipboard", "--input"][..]),
    ] {
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn copy_to_clipboard(text: &str) -> bool {
    win32::copy_clipboard_win32(text)
}

#[cfg(not(any(unix, windows)))]
fn copy_to_clipboard(_text: &str) -> bool {
    false
}

/// Launches the native desktop GUI (blocking in the calling process).
#[cfg(unix)]
pub fn run_native_gui(ctx: RuntimeContext) -> Result<()> {
    x11::run_native_x11_gui(ctx)
}

#[cfg(windows)]
pub fn run_native_gui(ctx: RuntimeContext) -> Result<()> {
    win32::run_native_win_gui(ctx)
}

#[cfg(not(any(unix, windows)))]
pub fn run_native_gui(_ctx: RuntimeContext) -> Result<()> {
    anyhow::bail!("native GUI window is currently implemented for X11/Unix and Windows; use `dcue tree` or `dcue --web`")
}

#[path = "gui_ui.rs"]
pub mod ui;

#[path = "gui_embed.rs"]
pub mod embed;

pub use embed::{run_embed_gui, EmbedOptions};
pub use ui::ThemePalette;

#[cfg(windows)]
#[path = "gui_win.rs"]
mod win32;

#[cfg(unix)]
mod x11 {
    use super::ui::{self, GuiKey, HitBox, COL_BG, COL_BORDER};
    use super::*;
    use anyhow::bail;
    use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    const RTLD_LAZY: c_int = 1;
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;
    const LOCK_UN: c_int = 8;
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;

    const KEY_PRESS: c_int = 2;
    const BUTTON_PRESS: c_int = 4;
    const EXPOSE: c_int = 12;
    const CONFIGURE_NOTIFY: c_int = 22;
    const CLIENT_MESSAGE: c_int = 33;

    const KEY_PRESS_MASK: c_long = 1 << 0;
    const BUTTON_PRESS_MASK: c_long = 1 << 2;
    const EXPOSURE_MASK: c_long = 1 << 15;
    const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;
    const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
    const SUBSTRUCTURE_REDIRECT_MASK: c_long = 1 << 20;

    const XA_ATOM: Atom = 4;
    const XA_CARDINAL: Atom = 6;
    const XA_STRING: Atom = 31;
    const XA_WM_NORMAL_HINTS: Atom = 40;
    const XA_WM_SIZE_HINTS: Atom = 41;
    const NET_WM_STATE_ADD: c_long = 1;
    const US_POSITION: c_long = 1 << 0;
    const P_POSITION: c_long = 1 << 2;
    const P_SIZE: c_long = 1 << 3;
    const P_MIN_SIZE: c_long = 1 << 4;

    const XK_BACKSPACE: c_ulong = 0xff08;
    const XK_RETURN: c_ulong = 0xff0d;
    const XK_ESCAPE: c_ulong = 0xff1b;
    const XK_LEFT: c_ulong = 0xff51;
    const XK_UP: c_ulong = 0xff52;
    const XK_RIGHT: c_ulong = 0xff53;
    const XK_DOWN: c_ulong = 0xff54;
    const XK_PAGE_UP: c_ulong = 0xff55;
    const XK_PAGE_DOWN: c_ulong = 0xff56;
    const XK_KP_ENTER: c_ulong = 0xff8d;

    type Display = c_void;
    type Window = c_ulong;
    type Drawable = c_ulong;
    type Pixmap = c_ulong;
    type GC = *mut c_void;
    type Atom = c_ulong;
    type Font = c_ulong;
    type KeySym = c_ulong;
    type Visual = c_void;
    type CairoSurface = c_void;
    type CairoCtx = c_void;
    type PangoLayout = c_void;
    type PangoFontDesc = c_void;

    const PANGO_SCALE: c_int = 1024;
    const PANGO_ELLIPSIZE_END: c_int = 3;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn flock(fd: c_int, operation: c_int) -> c_int;
        fn geteuid() -> c_uint;
        fn signal(signum: c_int, handler: usize) -> usize;
    }

    static GUI_STOP_SIGNALED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_gui_stop_signal(_sig: c_int) {
        GUI_STOP_SIGNALED.store(true, Ordering::Relaxed);
    }

    struct SignalStopGuard {
        prev_term: usize,
        prev_int: usize,
    }

    impl SignalStopGuard {
        fn install() -> Self {
            GUI_STOP_SIGNALED.store(false, Ordering::Relaxed);
            let handler = handle_gui_stop_signal as *const () as usize;
            let prev_term = unsafe { signal(SIGTERM, handler) };
            let prev_int = unsafe { signal(SIGINT, handler) };
            Self {
                prev_term,
                prev_int,
            }
        }
    }

    impl Drop for SignalStopGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = signal(SIGTERM, self.prev_term);
                let _ = signal(SIGINT, self.prev_int);
            }
        }
    }

    pub enum GuiLockAcquire {
        Acquired(GuiInstanceLock),
        AlreadyRunning(ExistingGuiInstance),
    }

    pub struct GuiInstanceLock {
        file: File,
    }

    impl GuiInstanceLock {
        pub fn try_acquire() -> std::result::Result<GuiLockAcquire, String> {
            Self::try_acquire_at(&gui_lock_path())
        }

        pub fn try_acquire_at(path: &Path) -> std::result::Result<GuiLockAcquire, String> {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(path)
                .map_err(|e| format!("failed to open GUI lock {}: {e}", path.display()))?;

            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                let mut guard = Self { file };
                guard.write_metadata(std::process::id(), 0);
                return Ok(GuiLockAcquire::Acquired(guard));
            }

            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                let existing = read_lock_metadata_with_retry(&mut file);
                return Ok(GuiLockAcquire::AlreadyRunning(existing));
            }
            Err(format!("flock failed on {}: {err}", path.display()))
        }

        pub fn record_window(&mut self, win: u64) {
            self.write_metadata(std::process::id(), win);
        }

        fn write_metadata(&mut self, pid: u32, win: u64) {
            let _ = self.file.set_len(0);
            let _ = self.file.seek(SeekFrom::Start(0));
            let _ = write!(self.file, "pid={pid}\nwin={win}\n");
            let _ = self.file.flush();
        }
    }

    impl Drop for GuiInstanceLock {
        fn drop(&mut self) {
            let _ = self.file.set_len(0);
            let _ = self.file.flush();
            unsafe {
                let _ = flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }

    pub fn gui_lock_path() -> PathBuf {
        if let Ok(custom) = env::var("DCUE_GUI_LOCK_PATH") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        let base_dir = env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(env::temp_dir);
        let display = env::var("DISPLAY").unwrap_or_default();
        let tag = sanitize_display_tag(&display);
        let uid = unsafe { geteuid() };
        base_dir.join(format!("dcue-gui-{uid}-{tag}.lock"))
    }

    fn read_lock_metadata_with_retry(file: &mut File) -> ExistingGuiInstance {
        let mut latest = ExistingGuiInstance { pid: 0, win: 0 };
        for attempt in 0..5 {
            let mut buf = String::new();
            let _ = file.seek(SeekFrom::Start(0));
            if file.read_to_string(&mut buf).is_ok() {
                latest = parse_lock_metadata(&buf);
                if latest.win != 0 {
                    break;
                }
            }
            if attempt < 4 {
                thread::sleep(Duration::from_millis(20));
            }
        }
        latest
    }

    pub fn probe_existing_gui_at(path: &Path) -> Option<ExistingGuiInstance> {
        let mut file = OpenOptions::new().read(true).write(true).open(path).ok()?;
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            unsafe {
                let _ = flock(file.as_raw_fd(), LOCK_UN);
            }
            return None;
        }
        if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
            return Some(read_lock_metadata_with_retry(&mut file));
        }
        None
    }

    pub fn focus_existing_gui_if_running() -> Option<ExistingGuiInstance> {
        let existing = probe_existing_gui_at(&gui_lock_path())?;
        if existing.win != 0 {
            focus_x11_window(existing.win as Window);
        }
        Some(existing)
    }

    #[repr(C)]
    struct XrrMonitorInfo {
        name: Atom,
        primary: c_int,
        automatic: c_int,
        noutput: c_int,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        mwidth: c_int,
        mheight: c_int,
        outputs: *mut c_ulong,
    }

    type FnXrrGetMonitors =
        unsafe extern "C" fn(*mut Display, Window, c_int, *mut c_int) -> *mut XrrMonitorInfo;
    type FnXrrFreeMonitors = unsafe extern "C" fn(*mut XrrMonitorInfo);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XKeyEvent {
        r#type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        window: Window,
        root: Window,
        subwindow: Window,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        keycode: c_uint,
        same_screen: c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XButtonEvent {
        r#type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        window: Window,
        root: Window,
        subwindow: Window,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        button: c_uint,
        same_screen: c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XConfigureEvent {
        r#type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        event: Window,
        window: Window,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        border_width: c_int,
        above: Window,
        override_redirect: c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageEvent {
        r#type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        window: Window,
        message_type: Atom,
        format: c_int,
        data: [c_long; 5],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union XEvent {
        r#type: c_int,
        xkey: XKeyEvent,
        xbutton: XButtonEvent,
        xconfigure: XConfigureEvent,
        xclient: XClientMessageEvent,
        pad: [c_long; 24],
    }

    type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut Display;
    type FnXCloseDisplay = unsafe extern "C" fn(*mut Display) -> c_int;
    type FnXDefaultScreen = unsafe extern "C" fn(*mut Display) -> c_int;
    type FnXRootWindow = unsafe extern "C" fn(*mut Display, c_int) -> Window;
    type FnXDefaultDepth = unsafe extern "C" fn(*mut Display, c_int) -> c_int;
    type FnXDefaultVisual = unsafe extern "C" fn(*mut Display, c_int) -> *mut Visual;
    type FnXDisplayWidth = unsafe extern "C" fn(*mut Display, c_int) -> c_int;
    type FnXDisplayHeight = unsafe extern "C" fn(*mut Display, c_int) -> c_int;
    type FnXCreateSimpleWindow = unsafe extern "C" fn(
        *mut Display,
        Window,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_uint,
        c_ulong,
        c_ulong,
    ) -> Window;
    type FnXDestroyWindow = unsafe extern "C" fn(*mut Display, Window) -> c_int;
    type FnXStoreName = unsafe extern "C" fn(*mut Display, Window, *const c_char) -> c_int;
    type FnXSelectInput = unsafe extern "C" fn(*mut Display, Window, c_long) -> c_int;
    type FnXMapWindow = unsafe extern "C" fn(*mut Display, Window) -> c_int;
    type FnXMapRaised = unsafe extern "C" fn(*mut Display, Window) -> c_int;
    type FnXMoveWindow = unsafe extern "C" fn(*mut Display, Window, c_int, c_int) -> c_int;
    type FnXQueryPointer = unsafe extern "C" fn(
        *mut Display,
        Window,
        *mut Window,
        *mut Window,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
    ) -> c_int;
    type FnXSendEvent =
        unsafe extern "C" fn(*mut Display, Window, c_int, c_long, *mut XEvent) -> c_int;
    type FnXSync = unsafe extern "C" fn(*mut Display, c_int) -> c_int;
    type FnXErrorHandler = unsafe extern "C" fn(*mut Display, *mut c_void) -> c_int;
    type FnXSetErrorHandler = unsafe extern "C" fn(Option<FnXErrorHandler>) -> Option<FnXErrorHandler>;
    type FnXChangeProperty = unsafe extern "C" fn(
        *mut Display,
        Window,
        Atom,
        Atom,
        c_int,
        c_int,
        *const u8,
        c_int,
    ) -> c_int;
    type FnXFlush = unsafe extern "C" fn(*mut Display) -> c_int;
    type FnXPending = unsafe extern "C" fn(*mut Display) -> c_int;
    type FnXNextEvent = unsafe extern "C" fn(*mut Display, *mut XEvent) -> c_int;
    type FnXInternAtom = unsafe extern "C" fn(*mut Display, *const c_char, c_int) -> Atom;
    type FnXSetWMProtocols = unsafe extern "C" fn(*mut Display, Window, *mut Atom, c_int) -> c_int;
    type FnXCreateGC = unsafe extern "C" fn(*mut Display, Drawable, c_ulong, *mut c_void) -> GC;
    type FnXFreeGC = unsafe extern "C" fn(*mut Display, GC) -> c_int;
    type FnXCreatePixmap =
        unsafe extern "C" fn(*mut Display, Drawable, c_uint, c_uint, c_uint) -> Pixmap;
    type FnXFreePixmap = unsafe extern "C" fn(*mut Display, Pixmap) -> c_int;
    type FnXCopyArea = unsafe extern "C" fn(
        *mut Display,
        Drawable,
        Drawable,
        GC,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_int,
        c_int,
    ) -> c_int;
    type FnXSetForeground = unsafe extern "C" fn(*mut Display, GC, c_ulong) -> c_int;
    type FnXFillRectangle =
        unsafe extern "C" fn(*mut Display, Drawable, GC, c_int, c_int, c_uint, c_uint) -> c_int;
    type FnXDrawRectangle =
        unsafe extern "C" fn(*mut Display, Drawable, GC, c_int, c_int, c_uint, c_uint) -> c_int;
    type FnXDrawLine =
        unsafe extern "C" fn(*mut Display, Drawable, GC, c_int, c_int, c_int, c_int) -> c_int;
    type FnXDrawString = unsafe extern "C" fn(
        *mut Display,
        Drawable,
        GC,
        c_int,
        c_int,
        *const c_char,
        c_int,
    ) -> c_int;
    type FnXLoadFont = unsafe extern "C" fn(*mut Display, *const c_char) -> Font;
    type FnXUnloadFont = unsafe extern "C" fn(*mut Display, Font) -> c_int;
    type FnXSetFont = unsafe extern "C" fn(*mut Display, GC, Font) -> c_int;
    type FnXLookupKeysym = unsafe extern "C" fn(*mut XKeyEvent, c_int) -> KeySym;

    // Optional Pango + Cairo dynamic FFI for crisp anti-aliased UTF-8 / Korean / CJK rendering
    type FnCairoXlibSurfaceCreate = unsafe extern "C" fn(
        *mut Display,
        Drawable,
        *mut Visual,
        c_int,
        c_int,
    ) -> *mut CairoSurface;
    type FnCairoSurfaceDestroy = unsafe extern "C" fn(*mut CairoSurface);
    type FnCairoSurfaceFlush = unsafe extern "C" fn(*mut CairoSurface);
    type FnCairoCreate = unsafe extern "C" fn(*mut CairoSurface) -> *mut CairoCtx;
    type FnCairoDestroy = unsafe extern "C" fn(*mut CairoCtx);
    type FnCairoSetSourceRgb = unsafe extern "C" fn(*mut CairoCtx, f64, f64, f64);
    type FnCairoSetLineWidth = unsafe extern "C" fn(*mut CairoCtx, f64);
    type FnCairoRectangle = unsafe extern "C" fn(*mut CairoCtx, f64, f64, f64, f64);
    type FnCairoFill = unsafe extern "C" fn(*mut CairoCtx);
    type FnCairoStroke = unsafe extern "C" fn(*mut CairoCtx);
    type FnCairoMoveTo = unsafe extern "C" fn(*mut CairoCtx, f64, f64);
    type FnCairoLineTo = unsafe extern "C" fn(*mut CairoCtx, f64, f64);
    type FnCairoSave = unsafe extern "C" fn(*mut CairoCtx);
    type FnCairoRestore = unsafe extern "C" fn(*mut CairoCtx);
    type FnCairoClip = unsafe extern "C" fn(*mut CairoCtx);
    type FnPangoCairoCreateLayout = unsafe extern "C" fn(*mut CairoCtx) -> *mut PangoLayout;
    type FnPangoCairoShowLayout = unsafe extern "C" fn(*mut CairoCtx, *mut PangoLayout);
    type FnPangoFontDescFromString = unsafe extern "C" fn(*const c_char) -> *mut PangoFontDesc;
    type FnPangoFontDescFree = unsafe extern "C" fn(*mut PangoFontDesc);
    type FnPangoLayoutSetFontDesc =
        unsafe extern "C" fn(*mut PangoLayout, *const PangoFontDesc);
    type FnPangoLayoutSetText =
        unsafe extern "C" fn(*mut PangoLayout, *const c_char, c_int);
    type FnPangoLayoutSetWidth = unsafe extern "C" fn(*mut PangoLayout, c_int);
    type FnPangoLayoutSetEllipsize = unsafe extern "C" fn(*mut PangoLayout, c_int);
    type FnGObjectUnref = unsafe extern "C" fn(*mut c_void);

    struct PangoCairoLib {
        cairo_h: *mut c_void,
        pango_h: *mut c_void,
        pangocairo_h: *mut c_void,
        gobject_h: *mut c_void,
        xlib_surface_create: FnCairoXlibSurfaceCreate,
        surface_destroy: FnCairoSurfaceDestroy,
        surface_flush: FnCairoSurfaceFlush,
        create: FnCairoCreate,
        destroy: FnCairoDestroy,
        set_source_rgb: FnCairoSetSourceRgb,
        set_line_width: FnCairoSetLineWidth,
        rectangle: FnCairoRectangle,
        fill: FnCairoFill,
        stroke: FnCairoStroke,
        move_to: FnCairoMoveTo,
        line_to: FnCairoLineTo,
        save: FnCairoSave,
        restore: FnCairoRestore,
        clip: FnCairoClip,
        create_layout: FnPangoCairoCreateLayout,
        show_layout: FnPangoCairoShowLayout,
        font_desc_from_string: FnPangoFontDescFromString,
        font_desc_free: FnPangoFontDescFree,
        layout_set_font_desc: FnPangoLayoutSetFontDesc,
        layout_set_text: FnPangoLayoutSetText,
        layout_set_width: FnPangoLayoutSetWidth,
        layout_set_ellipsize: FnPangoLayoutSetEllipsize,
        g_object_unref: FnGObjectUnref,
    }

    impl Drop for PangoCairoLib {
        fn drop(&mut self) {
            unsafe {
                if !self.pangocairo_h.is_null() {
                    let _ = dlclose(self.pangocairo_h);
                }
                if !self.pango_h.is_null() {
                    let _ = dlclose(self.pango_h);
                }
                if !self.cairo_h.is_null() {
                    let _ = dlclose(self.cairo_h);
                }
                if !self.gobject_h.is_null() {
                    let _ = dlclose(self.gobject_h);
                }
            }
        }
    }

    impl PangoCairoLib {
        fn open() -> Option<Self> {
            unsafe {
                let cairo_h = dlopen(c"libcairo.so.2".as_ptr(), RTLD_LAZY);
                let pango_h = dlopen(c"libpango-1.0.so.0".as_ptr(), RTLD_LAZY);
                let pangocairo_h = dlopen(c"libpangocairo-1.0.so.0".as_ptr(), RTLD_LAZY);
                let gobject_h = dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY);
                if cairo_h.is_null()
                    || pango_h.is_null()
                    || pangocairo_h.is_null()
                    || gobject_h.is_null()
                {
                    if !pangocairo_h.is_null() {
                        let _ = dlclose(pangocairo_h);
                    }
                    if !pango_h.is_null() {
                        let _ = dlclose(pango_h);
                    }
                    if !cairo_h.is_null() {
                        let _ = dlclose(cairo_h);
                    }
                    if !gobject_h.is_null() {
                        let _ = dlclose(gobject_h);
                    }
                    return None;
                }
                Some(Self {
                    cairo_h,
                    pango_h,
                    pangocairo_h,
                    gobject_h,
                    xlib_surface_create: sym(cairo_h, b"cairo_xlib_surface_create\0")?,
                    surface_destroy: sym(cairo_h, b"cairo_surface_destroy\0")?,
                    surface_flush: sym(cairo_h, b"cairo_surface_flush\0")?,
                    create: sym(cairo_h, b"cairo_create\0")?,
                    destroy: sym(cairo_h, b"cairo_destroy\0")?,
                    set_source_rgb: sym(cairo_h, b"cairo_set_source_rgb\0")?,
                    set_line_width: sym(cairo_h, b"cairo_set_line_width\0")?,
                    rectangle: sym(cairo_h, b"cairo_rectangle\0")?,
                    fill: sym(cairo_h, b"cairo_fill\0")?,
                    stroke: sym(cairo_h, b"cairo_stroke\0")?,
                    move_to: sym(cairo_h, b"cairo_move_to\0")?,
                    line_to: sym(cairo_h, b"cairo_line_to\0")?,
                    save: sym(cairo_h, b"cairo_save\0")?,
                    restore: sym(cairo_h, b"cairo_restore\0")?,
                    clip: sym(cairo_h, b"cairo_clip\0")?,
                    create_layout: sym(pangocairo_h, b"pango_cairo_create_layout\0")?,
                    show_layout: sym(pangocairo_h, b"pango_cairo_show_layout\0")?,
                    font_desc_from_string: sym(pango_h, b"pango_font_description_from_string\0")?,
                    font_desc_free: sym(pango_h, b"pango_font_description_free\0")?,
                    layout_set_font_desc: sym(
                        pango_h,
                        b"pango_layout_set_font_description\0",
                    )?,
                    layout_set_text: sym(pango_h, b"pango_layout_set_text\0")?,
                    layout_set_width: sym(pango_h, b"pango_layout_set_width\0")?,
                    layout_set_ellipsize: sym(pango_h, b"pango_layout_set_ellipsize\0")?,
                    g_object_unref: sym(gobject_h, b"g_object_unref\0")?,
                })
            }
        }
    }

    struct CairoTarget<'a> {
        pc: &'a PangoCairoLib,
        surface: *mut CairoSurface,
        cr: *mut CairoCtx,
        font_reg: *mut PangoFontDesc,
        font_bold: *mut PangoFontDesc,
    }

    impl<'a> CairoTarget<'a> {
        unsafe fn new(
            pc: &'a PangoCairoLib,
            dpy: *mut Display,
            drawable: Drawable,
            visual: *mut Visual,
            width: i32,
            height: i32,
        ) -> Option<Self> {
            let surface = (pc.xlib_surface_create)(dpy, drawable, visual, width, height);
            if surface.is_null() {
                return None;
            }
            let cr = (pc.create)(surface);
            if cr.is_null() {
                (pc.surface_destroy)(surface);
                return None;
            }
            let font_reg = (pc.font_desc_from_string)(c"Monospace 9.5".as_ptr());
            let font_bold = (pc.font_desc_from_string)(c"Monospace Bold 9.5".as_ptr());
            Some(Self {
                pc,
                surface,
                cr,
                font_reg,
                font_bold,
            })
        }

        fn flush(&self) {
            unsafe {
                (self.pc.surface_flush)(self.surface);
            }
        }
    }

    impl<'a> Drop for CairoTarget<'a> {
        fn drop(&mut self) {
            unsafe {
                if !self.font_reg.is_null() {
                    (self.pc.font_desc_free)(self.font_reg);
                }
                if !self.font_bold.is_null() {
                    (self.pc.font_desc_free)(self.font_bold);
                }
                if !self.cr.is_null() {
                    (self.pc.destroy)(self.cr);
                }
                if !self.surface.is_null() {
                    (self.pc.surface_destroy)(self.surface);
                }
            }
        }
    }

    struct X11Lib {
        handle: *mut c_void,
        xrandr_handle: *mut c_void,
        xrr_get_monitors: Option<FnXrrGetMonitors>,
        xrr_free_monitors: Option<FnXrrFreeMonitors>,
        open_display: FnXOpenDisplay,
        close_display: FnXCloseDisplay,
        default_screen: FnXDefaultScreen,
        root_window: FnXRootWindow,
        default_depth: FnXDefaultDepth,
        default_visual: FnXDefaultVisual,
        display_width: Option<FnXDisplayWidth>,
        display_height: Option<FnXDisplayHeight>,
        create_simple_window: FnXCreateSimpleWindow,
        destroy_window: FnXDestroyWindow,
        store_name: FnXStoreName,
        select_input: FnXSelectInput,
        map_window: FnXMapWindow,
        map_raised: Option<FnXMapRaised>,
        move_window: Option<FnXMoveWindow>,
        query_pointer: Option<FnXQueryPointer>,
        send_event: Option<FnXSendEvent>,
        sync: Option<FnXSync>,
        set_error_handler: Option<FnXSetErrorHandler>,
        change_property: Option<FnXChangeProperty>,
        flush: FnXFlush,
        pending: FnXPending,
        next_event: FnXNextEvent,
        intern_atom: FnXInternAtom,
        set_wm_protocols: FnXSetWMProtocols,
        create_gc: FnXCreateGC,
        free_gc: FnXFreeGC,
        create_pixmap: FnXCreatePixmap,
        free_pixmap: FnXFreePixmap,
        copy_area: FnXCopyArea,
        set_foreground: FnXSetForeground,
        fill_rectangle: FnXFillRectangle,
        draw_rectangle: FnXDrawRectangle,
        draw_line: FnXDrawLine,
        draw_string: FnXDrawString,
        load_font: FnXLoadFont,
        unload_font: FnXUnloadFont,
        set_font: FnXSetFont,
        lookup_keysym: FnXLookupKeysym,
    }

    impl Drop for X11Lib {
        fn drop(&mut self) {
            if !self.xrandr_handle.is_null() {
                unsafe {
                    let _ = dlclose(self.xrandr_handle);
                }
            }
            if !self.handle.is_null() {
                unsafe {
                    let _ = dlclose(self.handle);
                }
            }
        }
    }

    unsafe fn sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Option<T> {
        let p = dlsym(handle, name.as_ptr() as *const c_char);
        if p.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy(&p))
        }
    }

    impl X11Lib {
        fn open() -> Option<Self> {
            let mut handle = ptr::null_mut();
            for lib in [b"libX11.so.6\0".as_slice(), b"libX11.so\0".as_slice()] {
                handle = unsafe { dlopen(lib.as_ptr() as *const c_char, RTLD_LAZY) };
                if !handle.is_null() {
                    break;
                }
            }
            if handle.is_null() {
                return None;
            }
            let mut xrandr_handle = ptr::null_mut();
            for lib in [b"libXrandr.so.2\0".as_slice(), b"libXrandr.so\0".as_slice()] {
                xrandr_handle = unsafe { dlopen(lib.as_ptr() as *const c_char, RTLD_LAZY) };
                if !xrandr_handle.is_null() {
                    break;
                }
            }
            let (xrr_get_monitors, xrr_free_monitors) = if !xrandr_handle.is_null() {
                unsafe {
                    (
                        sym(xrandr_handle, b"XRRGetMonitors\0"),
                        sym(xrandr_handle, b"XRRFreeMonitors\0"),
                    )
                }
            } else {
                (None, None)
            };
            unsafe {
                Some(Self {
                    handle,
                    xrandr_handle,
                    xrr_get_monitors,
                    xrr_free_monitors,
                    open_display: sym(handle, b"XOpenDisplay\0")?,
                    close_display: sym(handle, b"XCloseDisplay\0")?,
                    default_screen: sym(handle, b"XDefaultScreen\0")?,
                    root_window: sym(handle, b"XRootWindow\0")?,
                    default_depth: sym(handle, b"XDefaultDepth\0")?,
                    default_visual: sym(handle, b"XDefaultVisual\0")?,
                    display_width: sym(handle, b"XDisplayWidth\0"),
                    display_height: sym(handle, b"XDisplayHeight\0"),
                    create_simple_window: sym(handle, b"XCreateSimpleWindow\0")?,
                    destroy_window: sym(handle, b"XDestroyWindow\0")?,
                    store_name: sym(handle, b"XStoreName\0")?,
                    select_input: sym(handle, b"XSelectInput\0")?,
                    map_window: sym(handle, b"XMapWindow\0")?,
                    map_raised: sym(handle, b"XMapRaised\0"),
                    move_window: sym(handle, b"XMoveWindow\0"),
                    query_pointer: sym(handle, b"XQueryPointer\0"),
                    send_event: sym(handle, b"XSendEvent\0"),
                    sync: sym(handle, b"XSync\0"),
                    set_error_handler: sym(handle, b"XSetErrorHandler\0"),
                    change_property: sym(handle, b"XChangeProperty\0"),
                    flush: sym(handle, b"XFlush\0")?,
                    pending: sym(handle, b"XPending\0")?,
                    next_event: sym(handle, b"XNextEvent\0")?,
                    intern_atom: sym(handle, b"XInternAtom\0")?,
                    set_wm_protocols: sym(handle, b"XSetWMProtocols\0")?,
                    create_gc: sym(handle, b"XCreateGC\0")?,
                    free_gc: sym(handle, b"XFreeGC\0")?,
                    create_pixmap: sym(handle, b"XCreatePixmap\0")?,
                    free_pixmap: sym(handle, b"XFreePixmap\0")?,
                    copy_area: sym(handle, b"XCopyArea\0")?,
                    set_foreground: sym(handle, b"XSetForeground\0")?,
                    fill_rectangle: sym(handle, b"XFillRectangle\0")?,
                    draw_rectangle: sym(handle, b"XDrawRectangle\0")?,
                    draw_line: sym(handle, b"XDrawLine\0")?,
                    draw_string: sym(handle, b"XDrawString\0")?,
                    load_font: sym(handle, b"XLoadFont\0")?,
                    unload_font: sym(handle, b"XUnloadFont\0")?,
                    set_font: sym(handle, b"XSetFont\0")?,
                    lookup_keysym: sym(handle, b"XLookupKeysym\0")?,
                })
            }
        }
    }

    fn query_xrandr_monitors(x11: &X11Lib, dpy: *mut Display, root: Window) -> Vec<MonitorRect> {
        let mut out = Vec::new();
        let (Some(get_mons), Some(free_mons)) = (x11.xrr_get_monitors, x11.xrr_free_monitors)
        else {
            return out;
        };
        unsafe {
            let mut count: c_int = 0;
            let ptr = get_mons(dpy, root, 1, &mut count);
            if !ptr.is_null() && count > 0 {
                let slice = std::slice::from_raw_parts(ptr, count as usize);
                for m in slice {
                    if m.width > 0 && m.height > 0 {
                        out.push(MonitorRect {
                            x: m.x,
                            y: m.y,
                            w: m.width,
                            h: m.height,
                            primary: m.primary != 0,
                        });
                    }
                }
                free_mons(ptr);
            }
        }
        out
    }

    unsafe extern "C" fn ignore_x11_error(_dpy: *mut Display, _ev: *mut c_void) -> c_int {
        0
    }

    fn focus_x11_window(win: Window) {
        if win == 0 || !has_gui_display() {
            return;
        }
        let Some(x11) = X11Lib::open() else {
            return;
        };
        let dpy = unsafe { (x11.open_display)(ptr::null()) };
        if dpy.is_null() {
            return;
        }
        unsafe {
            let prev_handler = x11
                .set_error_handler
                .map(|set_err| set_err(Some(ignore_x11_error)));
            let screen = (x11.default_screen)(dpy);
            let root = (x11.root_window)(dpy, screen);
            if let Some(map_raised) = x11.map_raised {
                let _ = map_raised(dpy, win);
            } else {
                let _ = (x11.map_window)(dpy, win);
            }
            if let Some(send_event) = x11.send_event {
                let net_active = (x11.intern_atom)(dpy, c"_NET_ACTIVE_WINDOW".as_ptr(), 0);
                if net_active != 0 {
                    let mut ev = XEvent { pad: [0; 24] };
                    ev.xclient = XClientMessageEvent {
                        r#type: CLIENT_MESSAGE,
                        serial: 0,
                        send_event: 1,
                        display: dpy,
                        window: win,
                        message_type: net_active,
                        format: 32,
                        data: [2, 0, 0, 0, 0],
                    };
                    let _ = send_event(
                        dpy,
                        root,
                        0,
                        SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                        &mut ev,
                    );
                }
            }
            if let Some(sync) = x11.sync {
                let _ = sync(dpy, 0);
            } else {
                let _ = (x11.flush)(dpy);
            }
            if let (Some(set_err), Some(prev)) = (x11.set_error_handler, prev_handler) {
                let _ = set_err(prev);
            }
            let _ = (x11.close_display)(dpy);
        }
    }

    struct X11Surface<'a> {
        x11: &'a X11Lib,
        dpy: *mut Display,
        buf: Drawable,
        gc: GC,
        font_reg: Font,
        font_bold: Font,
        char_w: i32,
        cairo: Option<&'a CairoTarget<'a>>,
    }

    fn rgb_f64(rgb: u32) -> (f64, f64, f64) {
        (
            ((rgb >> 16) & 0xff) as f64 / 255.0,
            ((rgb >> 8) & 0xff) as f64 / 255.0,
            (rgb & 0xff) as f64 / 255.0,
        )
    }

    impl<'a> ui::DrawSurface for X11Surface<'a> {
        fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
            if w <= 0 || h <= 0 {
                return;
            }
            if let Some(ct) = self.cairo {
                let (r, g, b) = rgb_f64(rgb);
                unsafe {
                    (ct.pc.set_source_rgb)(ct.cr, r, g, b);
                    (ct.pc.rectangle)(ct.cr, x as f64, y as f64, w as f64, h as f64);
                    (ct.pc.fill)(ct.cr);
                }
                return;
            }
            unsafe {
                (self.x11.set_foreground)(self.dpy, self.gc, rgb as c_ulong);
                (self.x11.fill_rectangle)(
                    self.dpy,
                    self.buf,
                    self.gc,
                    x,
                    y,
                    w as c_uint,
                    h as c_uint,
                );
            }
        }

        fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
            if w <= 1 || h <= 1 {
                return;
            }
            if let Some(ct) = self.cairo {
                let (r, g, b) = rgb_f64(rgb);
                unsafe {
                    (ct.pc.set_source_rgb)(ct.cr, r, g, b);
                    (ct.pc.set_line_width)(ct.cr, 1.0);
                    (ct.pc.rectangle)(
                        ct.cr,
                        x as f64 + 0.5,
                        y as f64 + 0.5,
                        (w - 1) as f64,
                        (h - 1) as f64,
                    );
                    (ct.pc.stroke)(ct.cr);
                }
                return;
            }
            unsafe {
                (self.x11.set_foreground)(self.dpy, self.gc, rgb as c_ulong);
                (self.x11.draw_rectangle)(
                    self.dpy,
                    self.buf,
                    self.gc,
                    x,
                    y,
                    (w - 1) as c_uint,
                    (h - 1) as c_uint,
                );
            }
        }

        fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
            if let Some(ct) = self.cairo {
                let (r, g, b) = rgb_f64(rgb);
                unsafe {
                    (ct.pc.set_source_rgb)(ct.cr, r, g, b);
                    (ct.pc.set_line_width)(ct.cr, 1.2);
                    (ct.pc.move_to)(ct.cr, x1 as f64 + 0.5, y1 as f64 + 0.5);
                    (ct.pc.line_to)(ct.cr, x2 as f64 + 0.5, y2 as f64 + 0.5);
                    (ct.pc.stroke)(ct.cr);
                }
                return;
            }
            unsafe {
                (self.x11.set_foreground)(self.dpy, self.gc, rgb as c_ulong);
                (self.x11.draw_line)(self.dpy, self.buf, self.gc, x1, y1, x2, y2);
            }
        }

        fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
            if max_px <= 0 || s.is_empty() {
                return;
            }
            if let Some(ct) = self.cairo {
                let clean: String = s
                    .chars()
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .collect();
                let (r, g, b) = rgb_f64(rgb);
                unsafe {
                    let layout = (ct.pc.create_layout)(ct.cr);
                    if !layout.is_null() {
                        let fd = if bold && !ct.font_bold.is_null() {
                            ct.font_bold
                        } else {
                            ct.font_reg
                        };
                        if !fd.is_null() {
                            (ct.pc.layout_set_font_desc)(layout, fd);
                        }
                        (ct.pc.layout_set_width)(layout, max_px.saturating_mul(PANGO_SCALE));
                        (ct.pc.layout_set_ellipsize)(layout, PANGO_ELLIPSIZE_END);
                        (ct.pc.layout_set_text)(
                            layout,
                            clean.as_ptr() as *const c_char,
                            clean.len() as c_int,
                        );
                        (ct.pc.save)(ct.cr);
                        (ct.pc.rectangle)(
                            ct.cr,
                            x as f64,
                            (y - 14) as f64,
                            max_px as f64,
                            20.0,
                        );
                        (ct.pc.clip)(ct.cr);
                        (ct.pc.set_source_rgb)(ct.cr, r, g, b);
                        (ct.pc.move_to)(ct.cr, x as f64, (y - 13) as f64);
                        (ct.pc.show_layout)(ct.cr, layout);
                        (ct.pc.restore)(ct.cr);
                        (ct.pc.g_object_unref)(layout);
                        return;
                    }
                }
            }
            // Fallback: ASCII-only X11 core font when Pango/Cairo are unavailable
            let max_chars = (max_px / self.char_w.max(1)).max(1) as usize;
            let ascii: String = s
                .chars()
                .map(|c| {
                    if c.is_ascii() && !c.is_ascii_control() {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            let clipped = if ascii.len() > max_chars {
                if max_chars > 3 {
                    format!("{}...", &ascii[..max_chars - 3])
                } else {
                    ascii[..max_chars].to_string()
                }
            } else {
                ascii
            };
            unsafe {
                let font = if bold && self.font_bold != 0 {
                    self.font_bold
                } else {
                    self.font_reg
                };
                if font != 0 {
                    (self.x11.set_font)(self.dpy, self.gc, font);
                }
                (self.x11.set_foreground)(self.dpy, self.gc, rgb as c_ulong);
                (self.x11.draw_string)(
                    self.dpy,
                    self.buf,
                    self.gc,
                    x,
                    y,
                    clipped.as_ptr() as *const c_char,
                    clipped.len() as c_int,
                );
            }
        }

        fn char_w(&self) -> i32 {
            self.char_w
        }
    }

    fn load_font(x11: &X11Lib, dpy: *mut Display, candidates: &[&str]) -> Font {
        for name in candidates {
            if let Ok(c) = CString::new(*name) {
                let fid = unsafe { (x11.load_font)(dpy, c.as_ptr()) };
                if fid != 0 {
                    return fid;
                }
            }
        }
        0
    }

    pub fn run_native_x11_gui(ctx: RuntimeContext) -> Result<()> {
        if !has_gui_display() {
            bail!("no X11 DISPLAY available");
        }

        let mut instance_lock = match GuiInstanceLock::try_acquire() {
            Ok(GuiLockAcquire::Acquired(lock)) => Some(lock),
            Ok(GuiLockAcquire::AlreadyRunning(existing)) => {
                if existing.win != 0 {
                    focus_x11_window(existing.win as Window);
                }
                eprintln!(
                    "dcue: native X11 GUI already running (pid {}); focused existing window.",
                    existing.pid
                );
                return Ok(());
            }
            Err(_) => None,
        };

        let _sig_guard = SignalStopGuard::install();

        let x11 = X11Lib::open().ok_or_else(|| anyhow::anyhow!("failed to load libX11.so.6"))?;
        let dpy = unsafe { (x11.open_display)(ptr::null()) };
        if dpy.is_null() {
            bail!("XOpenDisplay failed");
        }

        let mut st = GuiState::new(ctx)?;
        st.start_ssh_scan_async(false);

        let screen = unsafe { (x11.default_screen)(dpy) };
        let root = unsafe { (x11.root_window)(dpy, screen) };
        let depth = unsafe { (x11.default_depth)(dpy, screen) };
        let visual = unsafe { (x11.default_visual)(dpy, screen) };
        let pango_cairo = PangoCairoLib::open();

        let screen_w = x11
            .display_width
            .map(|f| unsafe { f(dpy, screen) })
            .unwrap_or(1920);
        let screen_h = x11
            .display_height
            .map(|f| unsafe { f(dpy, screen) })
            .unwrap_or(1080);

        let monitors = query_xrandr_monitors(&x11, dpy, root);
        let caller_xy = caller_xy_from_env().or_else(|| {
            let query_ptr = x11.query_pointer?;
            let mut root_ret: Window = 0;
            let mut child_ret: Window = 0;
            let mut root_x: c_int = 0;
            let mut root_y: c_int = 0;
            let mut win_x: c_int = 0;
            let mut win_y: c_int = 0;
            let mut mask: c_uint = 0;
            let ok = unsafe {
                query_ptr(
                    dpy,
                    root,
                    &mut root_ret,
                    &mut child_ret,
                    &mut root_x,
                    &mut root_y,
                    &mut win_x,
                    &mut win_y,
                    &mut mask,
                )
            };
            if ok != 0 {
                Some((root_x, root_y))
            } else {
                None
            }
        });
        let target_mon = select_target_monitor(&monitors, caller_xy);
        let (win_x, win_y, mut width, mut height) = match target_mon {
            Some(mon) => {
                let (w, h) = compute_initial_window_size(mon.w, mon.h);
                let x = mon.x.saturating_add(((mon.w - w) / 2).max(0));
                let y = mon.y.saturating_add(((mon.h - h) / 2).max(0));
                (x, y, w, h)
            }
            None => {
                let (w, h) = compute_initial_window_size(screen_w, screen_h);
                (80, 60, w, h)
            }
        };

        let win = unsafe {
            (x11.create_simple_window)(
                dpy,
                root,
                win_x,
                win_y,
                width as c_uint,
                height as c_uint,
                0,
                COL_BORDER as c_ulong,
                COL_BG as c_ulong,
            )
        };
        if let Some(ref mut lock) = instance_lock {
            lock.record_window(win as u64);
        }

        let title_c = CString::new("dcue - Project Tree & Storage Map")?;
        let mut net_wm_state: Atom = 0;
        let mut max_horz: Atom = 0;
        let mut max_vert: Atom = 0;
        unsafe {
            (x11.store_name)(dpy, win, title_c.as_ptr());
            if let Some(change_prop) = x11.change_property {
                let prop_mode_replace: c_int = 0;
                let net_wm_name = (x11.intern_atom)(dpy, c"_NET_WM_NAME".as_ptr(), 0);
                let utf8_string = (x11.intern_atom)(dpy, c"UTF8_STRING".as_ptr(), 0);
                let title_bytes = b"dcue - Project Tree & Storage Map";
                if net_wm_name != 0 && utf8_string != 0 {
                    change_prop(
                        dpy,
                        win,
                        net_wm_name,
                        utf8_string,
                        8,
                        prop_mode_replace,
                        title_bytes.as_ptr(),
                        title_bytes.len() as c_int,
                    );
                }
                let wm_class = (x11.intern_atom)(dpy, c"WM_CLASS".as_ptr(), 0);
                let class_bytes = b"dcue\0dcue\0";
                if wm_class != 0 {
                    change_prop(
                        dpy,
                        win,
                        wm_class,
                        XA_STRING,
                        8,
                        prop_mode_replace,
                        class_bytes.as_ptr(),
                        class_bytes.len() as c_int,
                    );
                }
                let net_wm_pid = (x11.intern_atom)(dpy, c"_NET_WM_PID".as_ptr(), 0);
                if net_wm_pid != 0 {
                    let pid_val: [c_ulong; 1] = [std::process::id() as c_ulong];
                    change_prop(
                        dpy,
                        win,
                        net_wm_pid,
                        XA_CARDINAL,
                        32,
                        prop_mode_replace,
                        pid_val.as_ptr() as *const u8,
                        1,
                    );
                }
                // ICCCM WM_NORMAL_HINTS: pin target monitor position + min size so EWMH WMs
                // maximize on the opposite monitor when 2+ monitors are attached.
                let mut size_hints: [c_long; 18] = [0; 18];
                let pos_flags = if monitors.len() >= 2 {
                    US_POSITION | P_POSITION | P_SIZE | P_MIN_SIZE
                } else {
                    P_POSITION | P_SIZE | P_MIN_SIZE
                };
                size_hints[0] = pos_flags;
                size_hints[1] = win_x as c_long;
                size_hints[2] = win_y as c_long;
                size_hints[3] = width as c_long;
                size_hints[4] = height as c_long;
                size_hints[5] = 640;
                size_hints[6] = 420;
                change_prop(
                    dpy,
                    win,
                    XA_WM_NORMAL_HINTS,
                    XA_WM_SIZE_HINTS,
                    32,
                    prop_mode_replace,
                    size_hints.as_ptr() as *const u8,
                    18,
                );
                // Request maximized initial window state before mapping (EWMH)
                net_wm_state = (x11.intern_atom)(dpy, c"_NET_WM_STATE".as_ptr(), 0);
                max_horz = (x11.intern_atom)(dpy, c"_NET_WM_STATE_MAXIMIZED_HORZ".as_ptr(), 0);
                max_vert = (x11.intern_atom)(dpy, c"_NET_WM_STATE_MAXIMIZED_VERT".as_ptr(), 0);
                if net_wm_state != 0 && max_horz != 0 && max_vert != 0 {
                    let states: [Atom; 2] = [max_horz, max_vert];
                    change_prop(
                        dpy,
                        win,
                        net_wm_state,
                        XA_ATOM,
                        32,
                        prop_mode_replace,
                        states.as_ptr() as *const u8,
                        2,
                    );
                }
            }
            (x11.select_input)(
                dpy,
                win,
                KEY_PRESS_MASK | BUTTON_PRESS_MASK | EXPOSURE_MASK | STRUCTURE_NOTIFY_MASK,
            );
        }

        let mut wm_delete = unsafe { (x11.intern_atom)(dpy, c"WM_DELETE_WINDOW".as_ptr(), 0) };
        unsafe {
            (x11.set_wm_protocols)(dpy, win, &mut wm_delete, 1);
            if monitors.len() >= 2 {
                if let Some(move_win) = x11.move_window {
                    let _ = move_win(dpy, win, win_x, win_y);
                }
            }
            (x11.map_window)(dpy, win);
            // Send EWMH _NET_WM_STATE ClientMessage for WMs that ignore pre-map property alone
            if let Some(send_event) = x11.send_event {
                if net_wm_state != 0 && max_horz != 0 && max_vert != 0 {
                    let mut ev = XEvent { pad: [0; 24] };
                    ev.xclient = XClientMessageEvent {
                        r#type: CLIENT_MESSAGE,
                        serial: 0,
                        send_event: 1,
                        display: dpy,
                        window: win,
                        message_type: net_wm_state,
                        format: 32,
                        data: [
                            NET_WM_STATE_ADD,
                            max_horz as c_long,
                            max_vert as c_long,
                            1,
                            0,
                        ],
                    };
                    let _ = send_event(
                        dpy,
                        root,
                        0,
                        SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                        &mut ev,
                    );
                }
            }
            (x11.flush)(dpy);
        }

        let gc = unsafe { (x11.create_gc)(dpy, win, 0, ptr::null_mut()) };
        let font_reg = load_font(
            &x11,
            dpy,
            &[
                "-misc-fixed-medium-r-normal--14-*-*-*-*-*-iso8859-1",
                "9x15",
                "8x13",
                "fixed",
            ],
        );
        let font_bold = load_font(
            &x11,
            dpy,
            &[
                "-misc-fixed-bold-r-normal--14-*-*-*-*-*-iso8859-1",
                "9x15bold",
                "fixed",
            ],
        );

        let mut backbuf = unsafe {
            (x11.create_pixmap)(dpy, win, width as c_uint, height as c_uint, depth as c_uint)
        };
        let mut cairo_target = pango_cairo
            .as_ref()
            .and_then(|pc| unsafe { CairoTarget::new(pc, dpy, backbuf, visual, width, height) });
        let mut hits: Vec<HitBox> = Vec::new();
        let mut dirty = true;
        let mut running = !GUI_STOP_SIGNALED.load(Ordering::Relaxed);

        while running && !GUI_STOP_SIGNALED.load(Ordering::Relaxed) {
            while unsafe { (x11.pending)(dpy) } > 0 {
                let mut ev = XEvent { pad: [0; 24] };
                unsafe {
                    (x11.next_event)(dpy, &mut ev);
                }
                let ev_type = unsafe { ev.r#type };
                match ev_type {
                    EXPOSE => {
                        dirty = true;
                    }
                    CONFIGURE_NOTIFY => {
                        let cfg = unsafe { ev.xconfigure };
                        let nw = cfg.width.max(640);
                        let nh = cfg.height.max(420);
                        if nw != width || nh != height {
                            width = nw;
                            height = nh;
                            // Drop Cairo surface before freeing the underlying X11 Pixmap
                            drop(cairo_target.take());
                            unsafe {
                                (x11.free_pixmap)(dpy, backbuf);
                                backbuf = (x11.create_pixmap)(
                                    dpy,
                                    win,
                                    width as c_uint,
                                    height as c_uint,
                                    depth as c_uint,
                                );
                            }
                            cairo_target = pango_cairo.as_ref().and_then(|pc| unsafe {
                                CairoTarget::new(pc, dpy, backbuf, visual, width, height)
                            });
                            dirty = true;
                        }
                    }
                    CLIENT_MESSAGE => {
                        let cm = unsafe { ev.xclient };
                        if cm.data[0] as Atom == wm_delete {
                            running = false;
                        }
                    }
                    BUTTON_PRESS => {
                        let btn = unsafe { ev.xbutton };
                        if btn.button == 4 {
                            st.scroll_row = st.scroll_row.saturating_sub(3);
                            dirty = true;
                        } else if btn.button == 5 {
                            if st.scroll_row + 3 < st.rows.len() {
                                st.scroll_row += 3;
                            }
                            dirty = true;
                        } else if btn.button == 1 {
                            st.search_focused = false;
                            let mut action = None;
                            for h in hits.iter().rev() {
                                if h.contains(btn.x, btn.y) {
                                    action = Some(h.action.clone());
                                    break;
                                }
                            }
                            if let Some(act) = action {
                                ui::apply_hit_action(&mut st, act);
                                dirty = true;
                            }
                        }
                    }
                    KEY_PRESS => {
                        let mut kev = unsafe { ev.xkey };
                        let ks = unsafe { (x11.lookup_keysym)(&mut kev, 0) };
                        let gkey = match ks {
                            XK_ESCAPE => Some(GuiKey::Escape),
                            XK_RETURN | XK_KP_ENTER => Some(GuiKey::Return),
                            XK_BACKSPACE => Some(GuiKey::Backspace),
                            XK_LEFT => Some(GuiKey::Left),
                            XK_UP => Some(GuiKey::Up),
                            XK_RIGHT => Some(GuiKey::Right),
                            XK_DOWN => Some(GuiKey::Down),
                            XK_PAGE_UP => Some(GuiKey::PageUp),
                            XK_PAGE_DOWN => Some(GuiKey::PageDown),
                            0x20..=0x7e => Some(GuiKey::Char((ks as u8) as char)),
                            _ => None,
                        };
                        if let Some(k) = gkey {
                            let (quit, redraw) = ui::apply_key(&mut st, k, height);
                            if quit {
                                running = false;
                            }
                            if redraw {
                                dirty = true;
                            }
                        }
                    }
                    _ => {}
                }
            }

            if st.poll_ssh_scan() {
                dirty = true;
            }

            if dirty {
                let mut surf = X11Surface {
                    x11: &x11,
                    dpy,
                    buf: backbuf,
                    gc,
                    font_reg,
                    font_bold,
                    char_w: 8,
                    cairo: cairo_target.as_ref(),
                };
                let mut canvas = ui::Canvas::new(&mut surf);
                ui::render_frame(&mut canvas, &st, width, height);
                if let Some(ref ct) = cairo_target {
                    ct.flush();
                }
                hits = canvas.hits;
                unsafe {
                    (x11.copy_area)(
                        dpy,
                        backbuf,
                        win,
                        gc,
                        0,
                        0,
                        width as c_uint,
                        height as c_uint,
                        0,
                        0,
                    );
                    (x11.flush)(dpy);
                }
                dirty = false;
            } else {
                thread::sleep(Duration::from_millis(16));
            }
        }

        drop(cairo_target);
        unsafe {
            (x11.free_pixmap)(dpy, backbuf);
            if font_reg != 0 {
                (x11.unload_font)(dpy, font_reg);
            }
            if font_bold != 0 {
                (x11.unload_font)(dpy, font_bold);
            }
            (x11.free_gc)(dpy, gc);
            (x11.destroy_window)(dpy, win);
            (x11.close_display)(dpy);
        }

        Ok(())
    }
}
