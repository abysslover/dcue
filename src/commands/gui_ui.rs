//! Platform-agnostic native GUI theme, hit-testing, key navigation, and 3-pane renderer
//! shared identically by Linux X11 (`mod x11`), Windows Win32 (`mod win32`), and
//! headless Lico Embedded Tab Protocol v1 (`mod embed`).

use super::*;

// Default dark theme constants kept for X11/Win32 window-class background initialization.
pub(super) const COL_BG: u32 = 0x0c1118;
#[cfg(unix)]
pub(super) const COL_BORDER: u32 = 0x263244;

/// Theme color palette supporting both Dark and Light modes plus optional Lico host color hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg: u32,
    pub panel: u32,
    pub panel2: u32,
    pub sel: u32,
    pub border: u32,
    pub ink: u32,
    pub muted: u32,
    pub accent: u32,
    pub ok: u32,
    pub warn: u32,
    pub err: u32,
    pub hot: u32,
    pub warm: u32,
    pub lock: u32,
    pub repo: u32,
    pub comp: u32,
    pub is_light: bool,
}

impl Default for ThemePalette {
    fn default() -> Self {
        Self::dark()
    }
}

fn blend_rgb(a: u32, b: u32, num: u32, den: u32) -> u32 {
    let d = den.max(1);
    let n = num.min(d);
    let inv = d - n;
    let ar = (a >> 16) & 0xff;
    let ag = (a >> 8) & 0xff;
    let ab = a & 0xff;
    let br = (b >> 16) & 0xff;
    let bg = (b >> 8) & 0xff;
    let bb = b & 0xff;
    let r = (ar * inv + br * n) / d;
    let g = (ag * inv + bg * n) / d;
    let bl = (ab * inv + bb * n) / d;
    (r << 16) | (g << 8) | bl
}

impl ThemePalette {
    pub const fn dark() -> Self {
        Self {
            bg: 0x0c1118,
            panel: 0x131a23,
            panel2: 0x19222f,
            sel: 0x1f334d,
            border: 0x263244,
            ink: 0xe6edf5,
            muted: 0x8c9db4,
            accent: 0x58a6ff,
            ok: 0x3fb950,
            warn: 0xe3b341,
            err: 0xf85149,
            hot: 0xff9f43,
            warm: 0x54a0ff,
            lock: 0xd28eff,
            repo: 0xa371f7,
            comp: 0x2dd4bf,
            is_light: false,
        }
    }

    pub const fn light() -> Self {
        Self {
            bg: 0xf6f8fa,
            panel: 0xffffff,
            panel2: 0xeef2f6,
            sel: 0xdbeafe,
            border: 0xd0d7de,
            ink: 0x1f2328,
            muted: 0x57606a,
            accent: 0x0969da,
            ok: 0x1a7f37,
            warn: 0x9a6700,
            err: 0xcf222e,
            hot: 0xbc4c00,
            warm: 0x0969da,
            lock: 0x8250df,
            repo: 0x8250df,
            comp: 0x0e7490,
            is_light: true,
        }
    }

    /// Builds a palette from `"dark"` or `"light"` mode and optional `0xFFRRGGBB` host hints.
    pub fn from_mode_and_hints(
        mode: &str,
        bg: Option<u32>,
        fg: Option<u32>,
        accent: Option<u32>,
    ) -> Self {
        let mut p = if mode.trim().eq_ignore_ascii_case("light") {
            Self::light()
        } else {
            Self::dark()
        };
        if let Some(raw_accent) = accent {
            p.accent = raw_accent & 0x00ff_ffff;
        }
        if let Some(raw_fg) = fg {
            p.ink = raw_fg & 0x00ff_ffff;
        }
        if let Some(raw_bg) = bg {
            let b = raw_bg & 0x00ff_ffff;
            p.bg = b;
            if p.is_light {
                p.panel = blend_rgb(b, 0xffffff, 60, 100);
                p.panel2 = blend_rgb(b, p.ink, 5, 100);
                p.border = blend_rgb(b, p.ink, 16, 100);
                p.sel = blend_rgb(b, p.accent, 16, 100);
            } else {
                p.panel = blend_rgb(b, p.ink, 4, 100);
                p.panel2 = blend_rgb(b, p.ink, 8, 100);
                p.border = blend_rgb(b, p.ink, 16, 100);
                p.sel = blend_rgb(b, p.accent, 22, 100);
            }
        }
        if bg.is_some() || fg.is_some() {
            p.muted = blend_rgb(p.ink, p.bg, 42, 100);
        }
        p
    }

    pub const fn kind_color(&self, k: CatalogKind) -> u32 {
        if self.is_light {
            match k {
                CatalogKind::Code => 0x0969da,
                CatalogKind::Workspace => 0xbc4c00,
                CatalogKind::Dataset => 0x1a7f37,
                CatalogKind::Model => 0xbf3989,
                CatalogKind::Archive => 0x57606a,
                CatalogKind::Asset => 0x9a6700,
                CatalogKind::Component => 0x0e7490,
                CatalogKind::Repo => 0x8250df,
                CatalogKind::Runtime => 0x0550ae,
                CatalogKind::Installer => 0x953800,
            }
        } else {
            match k {
                CatalogKind::Code => 0x58a6ff,
                CatalogKind::Workspace => 0xff9f43,
                CatalogKind::Dataset => 0x3fb950,
                CatalogKind::Model => 0xf778ba,
                CatalogKind::Archive => 0x8b949e,
                CatalogKind::Asset => 0xe3b341,
                CatalogKind::Component => 0x2dd4bf,
                CatalogKind::Repo => 0xa371f7,
                CatalogKind::Runtime => 0x79c0ff,
                CatalogKind::Installer => 0xffa657,
            }
        }
    }
}

#[derive(Clone)]
pub(super) enum HitAction {
    Overview,
    Refresh,
    Reorganize,
    ScanSsh,
    SelectHost(String),
    SearchBox,
    KindFilter(Option<CatalogKind>),
    DomainFilter(Option<String>),
    TreeRow { idx: usize, toggle: bool },
    JumpItem(String),
    CopyPath(String),
}

pub(super) struct HitBox {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) w: i32,
    pub(super) h: i32,
    pub(super) action: HitAction,
}

impl HitBox {
    pub(super) fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

pub(super) enum GuiKey {
    Escape,
    Return,
    Backspace,
    Tab,
    Left,
    Up,
    Right,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Char(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UiEffect {
    None,
    Copy(String),
}

pub(super) fn apply_hit_action(st: &mut GuiState, act: HitAction) {
    let _ = apply_hit_action_ex(st, act, true);
}

pub(super) fn apply_hit_action_ex(
    st: &mut GuiState,
    act: HitAction,
    use_local_clipboard: bool,
) -> UiEffect {
    match act {
        HitAction::Overview => {
            st.selection = Selection::None;
            UiEffect::None
        }
        HitAction::Refresh => {
            st.refresh();
            UiEffect::None
        }
        HitAction::Reorganize => {
            st.reorganize_active_host();
            UiEffect::None
        }
        HitAction::ScanSsh => {
            st.scan_ssh();
            UiEffect::None
        }
        HitAction::SelectHost(alias) => {
            st.select_host(&alias);
            UiEffect::None
        }
        HitAction::SearchBox => {
            st.search_focused = true;
            UiEffect::None
        }
        HitAction::KindFilter(k) => {
            st.kind_filter = k;
            st.scroll_row = 0;
            st.rebuild_rows();
            UiEffect::None
        }
        HitAction::DomainFilter(d) => {
            st.domain_filter = d;
            st.scroll_row = 0;
            st.rebuild_rows();
            UiEffect::None
        }
        HitAction::TreeRow { idx, toggle } => {
            st.activate_row(idx, toggle);
            UiEffect::None
        }
        HitAction::JumpItem(id) => {
            st.selection = Selection::Item(id);
            UiEffect::None
        }
        HitAction::CopyPath(p) => {
            if !use_local_clipboard || copy_to_clipboard(&p) {
                st.status_toast = Some(format!("Copied: {}", p));
            } else {
                st.status_toast = Some(format!("Path: {}", p));
            }
            UiEffect::Copy(p)
        }
    }
}

/// Applies a keyboard event identically across X11 and Win32.
/// Returns `(should_quit, dirty)`.
pub(super) fn apply_key(st: &mut GuiState, key: GuiKey, viewport_h: i32) -> (bool, bool) {
    let (quit, dirty, _) = apply_key_ex(st, key, viewport_h, true);
    (quit, dirty)
}

/// Applies a keyboard event and also reports any host-forwarded UI effect (e.g. clipboard copy).
/// Returns `(should_quit, dirty, effect)`.
pub(super) fn apply_key_ex(
    st: &mut GuiState,
    key: GuiKey,
    viewport_h: i32,
    use_local_clipboard: bool,
) -> (bool, bool, UiEffect) {
    if st.search_focused {
        match key {
            GuiKey::Escape => {
                st.search_focused = false;
                st.search_query.clear();
                st.rebuild_rows();
                return (false, true, UiEffect::None);
            }
            GuiKey::Return | GuiKey::Tab => {
                st.search_focused = false;
                return (false, true, UiEffect::None);
            }
            GuiKey::Backspace => {
                st.search_query.pop();
                st.scroll_row = 0;
                st.rebuild_rows();
                return (false, true, UiEffect::None);
            }
            GuiKey::Char(ch) if !ch.is_control() => {
                st.search_query.push(ch);
                st.scroll_row = 0;
                st.rebuild_rows();
                return (false, true, UiEffect::None);
            }
            _ => return (false, false, UiEffect::None),
        }
    }
    match key {
        GuiKey::Escape | GuiKey::Char('q') => (true, false, UiEffect::None),
        GuiKey::Char('/') | GuiKey::Tab => {
            st.search_focused = true;
            (false, true, UiEffect::None)
        }
        GuiKey::Char('r') => {
            st.refresh();
            (false, true, UiEffect::None)
        }
        GuiKey::Char('o') => {
            st.reorganize_active_host();
            (false, true, UiEffect::None)
        }
        GuiKey::Char('c') => {
            if let Some(p) = st.selected_path() {
                if !use_local_clipboard || copy_to_clipboard(&p) {
                    st.status_toast = Some(format!("Copied: {}", p));
                } else {
                    st.status_toast = Some(format!("Path: {}", p));
                }
                (false, true, UiEffect::Copy(p))
            } else {
                (false, false, UiEffect::None)
            }
        }
        GuiKey::Up if st.selected_row > 0 => {
            st.selected_row -= 1;
            if st.selected_row < st.scroll_row {
                st.scroll_row = st.selected_row;
            }
            st.select_row_only(st.selected_row);
            (false, true, UiEffect::None)
        }
        GuiKey::Down if st.selected_row + 1 < st.rows.len() => {
            st.selected_row += 1;
            let max_vis = ((viewport_h - 164) / 22).max(1) as usize;
            if st.selected_row >= st.scroll_row + max_vis {
                st.scroll_row = st.selected_row + 1 - max_vis;
            }
            st.select_row_only(st.selected_row);
            (false, true, UiEffect::None)
        }
        GuiKey::PageUp => {
            st.selected_row = st.selected_row.saturating_sub(15);
            st.scroll_row = st.scroll_row.saturating_sub(15);
            st.select_row_only(st.selected_row);
            (false, true, UiEffect::None)
        }
        GuiKey::PageDown if !st.rows.is_empty() => {
            st.selected_row = (st.selected_row + 15).min(st.rows.len() - 1);
            let max_vis = ((viewport_h - 164) / 22).max(1) as usize;
            if st.selected_row >= st.scroll_row + max_vis {
                st.scroll_row = st.selected_row + 1 - max_vis;
            }
            st.select_row_only(st.selected_row);
            (false, true, UiEffect::None)
        }
        GuiKey::Home if !st.rows.is_empty() => {
            st.selected_row = 0;
            st.scroll_row = 0;
            st.select_row_only(0);
            (false, true, UiEffect::None)
        }
        GuiKey::End if !st.rows.is_empty() => {
            st.selected_row = st.rows.len() - 1;
            let max_vis = ((viewport_h - 164) / 22).max(1) as usize;
            st.scroll_row = st.rows.len().saturating_sub(max_vis);
            st.select_row_only(st.selected_row);
            (false, true, UiEffect::None)
        }
        GuiKey::Return | GuiKey::Right => {
            st.activate_row(st.selected_row, true);
            (false, true, UiEffect::None)
        }
        GuiKey::Left => {
            st.collapse_current();
            (false, true, UiEffect::None)
        }
        _ => (false, false, UiEffect::None),
    }
}

pub(super) trait DrawSurface {
    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32);
    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32);
    fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32);
    fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32);
    fn char_w(&self) -> i32;
}

pub(super) struct Canvas<'a, S: DrawSurface> {
    surf: &'a mut S,
    pub(super) hits: Vec<HitBox>,
    theme: ThemePalette,
}

impl<'a, S: DrawSurface> Canvas<'a, S> {
    pub(super) fn new(surf: &'a mut S) -> Self {
        Self {
            surf,
            hits: Vec::new(),
            theme: ThemePalette::dark(),
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        self.surf.fill_rect(x, y, w, h, rgb);
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        self.surf.stroke_rect(x, y, w, h, rgb);
    }

    fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
        self.surf.line(x1, y1, x2, y2, rgb);
    }

    fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
        self.surf.text(x, y, s, rgb, bold, max_px);
    }

    fn hit(&mut self, x: i32, y: i32, w: i32, h: i32, action: HitAction) {
        self.hits.push(HitBox { x, y, w, h, action });
    }

    fn char_w(&self) -> i32 {
        self.surf.char_w()
    }

    fn chip(
        &mut self,
        x: i32,
        y: i32,
        label: &str,
        active: bool,
        accent: u32,
        action: HitAction,
    ) -> i32 {
        let th = self.theme;
        let w = (label.len() as i32 * self.surf.char_w()) + 16;
        let h = 22;
        let bg = if active { th.sel } else { th.panel2 };
        let border = if active { accent } else { th.border };
        let fg = if active { th.ink } else { th.muted };
        self.fill_rect(x, y, w, h, bg);
        self.stroke_rect(x, y, w, h, border);
        self.text(x + 8, y + 15, label, fg, active, w - 10);
        self.hit(x, y, w, h, action);
        w
    }
}

pub(super) fn render_frame<S: DrawSurface>(
    c: &mut Canvas<'_, S>,
    st: &GuiState,
    width: i32,
    height: i32,
) {
    let th = st.theme;
    c.theme = th;
    c.hits.clear();
    c.fill_rect(0, 0, width, height, th.bg);

    // === 1. Top Header Bar ===
    let header_h = 140;
    c.fill_rect(0, 0, width, header_h, th.panel);
    c.line(0, header_h - 1, width, header_h - 1, th.border);

    // Row 1 (y = 8): Brand & primary controls
    c.fill_rect(12, 8, 22, 22, th.accent);
    c.text(19, 23, "d", th.bg, true, 16);
    let title = format!(
        "dcue v{}  |  [{}] {}",
        st.snap.version, st.active_host, st.snap.registry_dir
    );
    c.text(42, 23, &title, th.ink, true, (width - 510).max(140));

    // Doctor badge + Reorganize + Overview + Refresh
    let doc_lbl = if st.snap.doctor.ok {
        format!("doctor: OK ({})", st.snap.doctor.checked_projects)
    } else {
        format!(
            "doctor: {}E/{}W",
            st.snap.doctor.errors, st.snap.doctor.warnings
        )
    };
    let doc_col = if st.snap.doctor.errors > 0 {
        th.err
    } else if st.snap.doctor.warnings > 0 {
        th.warn
    } else {
        th.ok
    };
    let right_x = (width - 460).max(260);
    let rw = c.chip(
        right_x,
        8,
        "Reorganize",
        true,
        th.warn,
        HitAction::Reorganize,
    );
    let dw = c.chip(
        right_x + rw + 6,
        8,
        &doc_lbl,
        false,
        doc_col,
        HitAction::Overview,
    );
    let ov_w = c.chip(
        right_x + rw + dw + 12,
        8,
        "Overview",
        matches!(st.selection, Selection::None),
        th.accent,
        HitAction::Overview,
    );
    c.chip(
        right_x + rw + dw + ov_w + 18,
        8,
        "Refresh",
        false,
        th.accent,
        HitAction::Refresh,
    );

    // Row 2 (y = 36): Host switcher strip (local + discovered SSH hosts + Scan SSH)
    let mut hx = 12;
    hx += c.chip(
        hx,
        36,
        "local",
        st.active_host == "local",
        th.ok,
        HitAction::SelectHost("local".to_string()),
    ) + 5;
    let scan_lbl = if st.ssh_scanning {
        "Scanning..."
    } else {
        "Scan SSH"
    };
    let scan_w = (scan_lbl.len() as i32 * c.char_w()) + 16;
    let scan_x = (width - scan_w - 12).max(200);
    let reachable_hosts = st.reachable_ssh_probes();
    let mut rendered_hosts = 0usize;
    for probe in &reachable_hosts {
        let (accent, suffix) = match (probe.state, probe.lico_running) {
            (HostProbeState::DcueReady, true) => (th.ok, "[L]"),
            (HostProbeState::DcueReady, false) => (th.ok, ""),
            (HostProbeState::Unorganized, true) => (th.warn, "[L]"),
            (HostProbeState::Unorganized, false) => (th.warn, "*"),
            _ => (th.muted, ""),
        };
        let lbl = if suffix.is_empty() {
            probe.alias.clone()
        } else {
            format!("{} {}", probe.alias, suffix)
        };
        let est_w = (lbl.len() as i32 * c.char_w()) + 20;
        if hx + est_w > scan_x - 42 {
            break;
        }
        hx += c.chip(
            hx,
            36,
            &lbl,
            st.active_host == probe.alias,
            accent,
            HitAction::SelectHost(probe.alias.clone()),
        ) + 5;
        rendered_hosts += 1;
    }
    let hidden_hosts = reachable_hosts.len().saturating_sub(rendered_hosts);
    if hidden_hosts > 0 && hx + 36 <= scan_x {
        c.text(hx + 2, 51, &format!("+{hidden_hosts}"), th.muted, false, 36);
    }
    c.chip(
        scan_x.max(hx + 4),
        36,
        scan_lbl,
        st.ssh_scanning,
        th.accent,
        HitAction::ScanSsh,
    );

    // Row 3 (y = 66..96): Storage Tier Bars row
    let tier_n = st.snap.tiers.len().max(1) as i32;
    let tier_w = ((width - 24 - (tier_n - 1) * 10) / tier_n).max(200);
    for (i, t) in st.snap.tiers.iter().enumerate() {
        let tx = 12 + (i as i32) * (tier_w + 10);
        let ty = 66;
        c.fill_rect(tx, ty, tier_w, 30, th.panel2);
        c.stroke_rect(tx, ty, tier_w, 30, th.border);
        let hdr = if let Some(ref err) = t.error {
            format!("{}: ERR {}", t.label, err)
        } else {
            format!(
                "{}  {} / {} ({:.1}% / avail {})",
                t.label, t.used_human, t.total_human, t.used_pct, t.avail_human
            )
        };
        c.text(tx + 8, ty + 14, &hdr, th.muted, false, tier_w - 16);
        let bar_x = tx + 8;
        let bar_y = ty + 19;
        let bar_w = (tier_w - 16).max(20);
        c.fill_rect(bar_x, bar_y, bar_w, 6, th.bg);
        let pct = t.used_pct.clamp(0.0, 100.0);
        let fill_w = ((bar_w as f64) * pct / 100.0).round() as i32;
        let fill_col = if t.over_budget {
            th.err
        } else if t.id == "hot" {
            th.hot
        } else {
            th.warm
        };
        c.fill_rect(bar_x, bar_y, fill_w, 6, fill_col);
        if let Some(b) = t.budget_pct {
            let bx = bar_x + ((bar_w as f64) * (b as f64) / 100.0).round() as i32;
            c.line(bx, bar_y - 2, bx, bar_y + 8, th.ink);
        }
    }

    // Row 4 (y = 104..130): Search box + Kind filter chips row
    let search_w = 220;
    c.fill_rect(12, 104, search_w, 24, th.bg);
    c.stroke_rect(
        12,
        104,
        search_w,
        24,
        if st.search_focused {
            th.accent
        } else {
            th.border
        },
    );
    let search_txt = if st.search_query.is_empty() {
        if st.search_focused {
            "type to filter..."
        } else {
            "/ Search tree..."
        }
    } else {
        st.search_query.as_str()
    };
    c.text(
        18,
        120,
        search_txt,
        if st.search_query.is_empty() {
            th.muted
        } else {
            th.ink
        },
        false,
        search_w - 12,
    );
    c.hit(12, 104, search_w, 24, HitAction::SearchBox);

    let mut cx = 12 + search_w + 8;
    let all_lbl = format!("all({})", st.snap.counts.total);
    cx += c.chip(
        cx,
        105,
        &all_lbl,
        st.kind_filter.is_none(),
        th.accent,
        HitAction::KindFilter(None),
    ) + 4;
    let kind_pairs = [
        (CatalogKind::Code, "code", st.snap.counts.code),
        (CatalogKind::Workspace, "work", st.snap.counts.workspace),
        (CatalogKind::Dataset, "data", st.snap.counts.dataset),
        (CatalogKind::Model, "model", st.snap.counts.model),
        (CatalogKind::Archive, "arch", st.snap.counts.archive),
        (CatalogKind::Component, "comp", st.snap.counts.component),
        (CatalogKind::Repo, "repo", st.snap.counts.repo),
        (CatalogKind::Runtime, "run", st.snap.counts.runtime),
    ];
    for (k, short, count) in kind_pairs {
        let lbl = format!("{}({})", short, count);
        if cx + (lbl.len() as i32 * c.char_w() + 18) > width - 8 {
            break;
        }
        cx += c.chip(
            cx,
            105,
            &lbl,
            st.kind_filter == Some(k),
            th.kind_color(k),
            HitAction::KindFilter(Some(k)),
        ) + 4;
    }

    // === 2. Split Workspace (Left: Lazy Project Tree | Right: Inspector + Topology) ===
    let body_y = header_h;
    let footer_h = 24;
    let body_h = (height - body_y - footer_h).max(100);
    let left_w = ((width as f64) * 0.40).round() as i32;
    let left_w = left_w.clamp(300, (width - 320).max(300));
    let right_x0 = left_w;
    let right_w = width - right_x0;

    // Left pane background & subheader
    c.fill_rect(0, body_y, left_w, body_h, th.panel);
    c.line(left_w - 1, body_y, left_w - 1, body_y + body_h, th.border);
    c.fill_rect(0, body_y, left_w - 1, 24, th.panel2);
    c.line(0, body_y + 23, left_w - 1, body_y + 23, th.border);
    let tree_hdr = format!(
        "PROJECT TREE (lazy)  rows={}{}",
        st.rows.len(),
        st.domain_filter
            .as_deref()
            .map(|d| format!("  domain={}", d))
            .unwrap_or_default()
    );
    c.text(10, body_y + 16, &tree_hdr, th.muted, true, left_w - 20);

    let row_h = 22;
    let list_y = body_y + 26;
    let max_vis = ((body_h - 28) / row_h).max(1) as usize;
    let start = st.scroll_row.min(st.rows.len());
    let end = (start + max_vis).min(st.rows.len());

    for (offset, idx) in (start..end).enumerate() {
        let ry = list_y + (offset as i32) * row_h;
        let is_sel = idx == st.selected_row;
        if is_sel {
            c.fill_rect(4, ry, left_w - 9, row_h - 1, th.sel);
            c.stroke_rect(4, ry, left_w - 9, row_h - 1, th.accent);
        }

        match &st.rows[idx] {
            FlatRow::Domain {
                name,
                shown,
                warnings,
                expanded,
            } => {
                if !is_sel {
                    c.fill_rect(4, ry, left_w - 9, row_h - 2, th.panel2);
                }
                let marker = if *expanded { "v" } else { ">" };
                let warn_str = if *warnings > 0 {
                    format!(" [!{}]", warnings)
                } else {
                    String::new()
                };
                let txt = format!("{} {} ({}){}", marker, name, shown, warn_str);
                c.text(10, ry + 15, &txt, th.ink, true, left_w - 20);
                c.hit(
                    4,
                    ry,
                    left_w - 9,
                    row_h,
                    HitAction::TreeRow { idx, toggle: true },
                );
            }
            FlatRow::Category {
                category,
                shown,
                expanded,
                ..
            } => {
                let marker = if *expanded { "v" } else { ">" };
                let txt = format!("{} {} ({})", marker, category, shown);
                c.text(22, ry + 15, &txt, th.muted, true, left_w - 30);
                c.hit(
                    4,
                    ry,
                    left_w - 9,
                    row_h,
                    HitAction::TreeRow { idx, toggle: true },
                );
            }
            FlatRow::Item {
                item_id,
                depth,
                expanded,
                can_expand,
            } => {
                if let Some(it) = st.item_by_id.get(item_id) {
                    let indent = 12 + (*depth as i32) * 14;
                    let chevron = if *can_expand {
                        if *expanded {
                            "v"
                        } else {
                            ">"
                        }
                    } else {
                        " "
                    };
                    c.text(indent, ry + 15, chevron, th.muted, false, 14);
                    c.fill_rect(indent + 14, ry + 7, 7, 7, th.kind_color(it.kind));
                    let mut badges = Vec::new();
                    if it.is_git {
                        badges.push("git");
                    }
                    if it.hot_path.is_some() {
                        badges.push("H");
                    }
                    if it.warm_path.is_some() {
                        badges.push("W");
                    }
                    if it.restricted {
                        badges.push("LOCK");
                    }
                    let badge_str = if badges.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", badges.join("/"))
                    };
                    let label = format!("{}{}", it.name, badge_str);
                    let col = if it.restricted { th.lock } else { th.ink };
                    c.text(indent + 26, ry + 15, &label, col, false, left_w - indent - 34);
                    // Clicking chevron toggles lazy expansion; clicking label selects
                    if *can_expand {
                        c.hit(
                            indent - 2,
                            ry,
                            18,
                            row_h,
                            HitAction::TreeRow { idx, toggle: true },
                        );
                    }
                    c.hit(
                        indent + 16,
                        ry,
                        (left_w - indent - 20).max(20),
                        row_h,
                        HitAction::TreeRow { idx, toggle: false },
                    );
                }
            }
            FlatRow::FsEntry {
                entry,
                depth,
                expanded,
            } => {
                let indent = 12 + (*depth as i32) * 14;
                let can_exp = entry.is_dir && !entry.restricted;
                let chevron = if can_exp {
                    if *expanded {
                        "v"
                    } else {
                        ">"
                    }
                } else {
                    " "
                };
                c.text(indent, ry + 15, chevron, th.muted, false, 14);
                let suffix = if entry.restricted {
                    " [LOCK]".to_string()
                } else if entry.is_dir {
                    "/".to_string()
                } else {
                    entry
                        .size_human
                        .as_deref()
                        .map(|s| format!(" ({})", s))
                        .unwrap_or_default()
                };
                let txt = format!("{}{}", entry.name, suffix);
                let col = if entry.restricted {
                    th.lock
                } else if entry.is_dir {
                    th.accent
                } else {
                    th.muted
                };
                c.text(indent + 16, ry + 15, &txt, col, false, left_w - indent - 24);
                c.hit(
                    4,
                    ry,
                    left_w - 9,
                    row_h,
                    HitAction::TreeRow {
                        idx,
                        toggle: can_exp,
                    },
                );
            }
            FlatRow::FsMessage { text, depth } => {
                let indent = 12 + (*depth as i32) * 14;
                c.text(indent, ry + 15, text, th.muted, false, left_w - indent - 14);
            }
        }
    }

    // === 3. Right Pane (Overview OR Selected Item Inspector + Visual Topology) ===
    render_right_pane(c, st, right_x0 + 12, body_y + 12, right_w - 24, body_h - 24);

    // === 4. Footer Status Bar ===
    let fy = height - footer_h;
    c.fill_rect(0, fy, width, footer_h, th.panel2);
    c.line(0, fy, width, fy, th.border);
    let hint = st.status_toast.as_deref().unwrap_or(
        "Keys: Up/Down navigate | Enter/Right expand | Left collapse | / search | o reorganize (dcue-worker) | c copy | r refresh | Esc quit",
    );
    c.text(10, fy + 16, hint, th.muted, false, width - 20);
}

fn render_right_pane<S: DrawSurface>(
    c: &mut Canvas<'_, S>,
    st: &GuiState,
    x: i32,
    y: i32,
    w: i32,
    _h: i32,
) {
    let th = st.theme;
    match &st.selection {
        Selection::None => {
            if st.snap.domains.is_empty() {
                // Unorganized / first-time workstation OR remote SSH host without dcue setup yet
                let probe = st.active_ssh_probe();
                let mounts = probe
                    .map(|p| p.mounts.as_slice())
                    .unwrap_or(st.local_mounts.as_slice());
                let card_h = (170 + mounts.len().min(8) as i32 * 22).max(200);
                c.fill_rect(x, y, w, card_h, th.panel);
                c.stroke_rect(x, y, w, card_h, th.warn);
                let hdr = if st.active_host == "local" {
                    "UNORGANIZED LOCAL WORKSPACE (READY FOR dcue-worker)".to_string()
                } else {
                    format!(
                        "SSH HOST: {} ({})",
                        st.active_host,
                        probe.map(|p| p.state.as_str()).unwrap_or("unprobed")
                    )
                };
                c.text(x + 12, y + 24, &hdr, th.warn, true, w - 24);
                let route_line = match probe {
                    Some(p) if p.lico_running => format!(
                        "Lico routing: remote Lico host running on {} (dcue-worker runs natively on {})",
                        p.alias, p.alias
                    ),
                    Some(p) => format!(
                        "Lico routing: local Lico session dcue-worker-{} over SSH",
                        p.alias
                    ),
                    None => "Lico routing: local Lico session dcue-worker".to_string(),
                };
                c.text(x + 12, y + 48, &route_line, th.accent, false, w - 24);
                if let Some(err) = probe.and_then(|p| p.error.as_deref()) {
                    c.text(x + 12, y + 68, err, th.err, false, w - 24);
                } else {
                    c.text(
                        x + 12,
                        y + 68,
                        "Click Reorganize to launch dcue-worker: audits disks, shows dry-run plan .md, then executes after approval.",
                        th.muted,
                        false,
                        w - 24,
                    );
                }
                c.chip(
                    x + 12,
                    y + 84,
                    "Reorganize with dcue-worker (dry-run .md -> approve)",
                    true,
                    th.warn,
                    HitAction::Reorganize,
                );
                c.text(x + 12, y + 128, "DETECTED DISK MOUNTS:", th.ink, true, w - 24);
                for (i, m) in mounts.iter().take(8).enumerate() {
                    let mline = format!(
                        "{}   {} / {} ({:.1}%, avail {})",
                        m.mount_point, m.used_human, m.total_human, m.used_pct, m.avail_human
                    );
                    c.text(
                        x + 16,
                        y + 150 + (i as i32) * 22,
                        &mline,
                        th.muted,
                        false,
                        w - 32,
                    );
                }
                return;
            }
            // Card 1: Domain x Kind stacked bar chart
            let card_h = (st.snap.domains.len() as i32 * 32 + 62).max(140);
            c.fill_rect(x, y, w, card_h, th.panel);
            c.stroke_rect(x, y, w, card_h, th.border);
            c.text(
                x + 12,
                y + 22,
                "WORKSPACE OVERVIEW / DOMAIN DISTRIBUTION (click row to filter)",
                th.ink,
                true,
                w - 130,
            );
            if st.domain_filter.is_some() {
                c.chip(
                    x + w - 110,
                    y + 6,
                    "Clear Filter",
                    true,
                    th.accent,
                    HitAction::DomainFilter(None),
                );
            }
            let total = st.snap.counts.total.max(1) as f64;
            let max_bar = (w - 180).max(80);
            for (idx, dom) in st.snap.domains.iter().enumerate() {
                let ry = y + 42 + (idx as i32) * 32;
                let active = st
                    .domain_filter
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(&dom.name));
                if active {
                    c.fill_rect(x + 8, ry - 4, w - 16, 26, th.sel);
                }
                c.text(x + 14, ry + 13, &dom.name, th.ink, true, 96);
                let bw = (((dom.total_items as f64) / total) * (max_bar as f64))
                    .round()
                    .max(8.0) as i32;
                let mut sx = x + 114;
                let mut kind_counts: HashMap<CatalogKind, usize> = HashMap::new();
                for cat in &dom.categories {
                    for it in &cat.items {
                        *kind_counts.entry(it.kind).or_insert(0) += 1;
                    }
                }
                for k in [
                    CatalogKind::Code,
                    CatalogKind::Workspace,
                    CatalogKind::Dataset,
                    CatalogKind::Model,
                    CatalogKind::Archive,
                    CatalogKind::Asset,
                    CatalogKind::Component,
                    CatalogKind::Repo,
                    CatalogKind::Runtime,
                    CatalogKind::Installer,
                ] {
                    if let Some(&cnt) = kind_counts.get(&k) {
                        let seg = (((cnt as f64) / (dom.total_items.max(1) as f64))
                            * (bw as f64))
                            .round()
                            .max(2.0) as i32;
                        c.fill_rect(sx, ry, seg, 16, th.kind_color(k));
                        sx += seg;
                    }
                }
                let count_str = format!("{}", dom.total_items);
                c.text(sx + 8, ry + 13, &count_str, th.muted, false, 50);
                c.hit(
                    x + 8,
                    ry - 4,
                    w - 16,
                    26,
                    HitAction::DomainFilter(if active {
                        None
                    } else {
                        Some(dom.name.clone())
                    }),
                );
            }

            // Card 2: Cross-link & Doctor summary
            let y2 = y + card_h + 12;
            let doc_h = 130 + (st.snap.doctor.findings.len().min(6) as i32 * 20);
            c.fill_rect(x, y2, w, doc_h, th.panel);
            c.stroke_rect(x, y2, w, doc_h, th.border);
            c.text(
                x + 12,
                y2 + 22,
                "ECOSYSTEM HEALTH & LAZY EXPLORER",
                th.ink,
                true,
                w - 24,
            );
            let line1 = format!(
                "Indexed {} items across {} domains  |  {} code/workspace/repo relation edges",
                st.snap.counts.total,
                st.snap.domains.len(),
                st.snap.relations.len()
            );
            c.text(x + 12, y2 + 46, &line1, th.muted, false, w - 24);
            let line2 = "Click '>' on any category or project in the left tree to lazy-load directories on demand.";
            c.text(x + 12, y2 + 66, line2, th.accent, false, w - 24);
            let doc_line = if st.snap.doctor.ok {
                format!(
                    "Doctor: OK ({} roots, {} registered projects, 0 issues)",
                    st.snap.doctor.checked_roots, st.snap.doctor.checked_projects
                )
            } else {
                format!(
                    "Doctor: {} errors / {} warnings",
                    st.snap.doctor.errors, st.snap.doctor.warnings
                )
            };
            c.text(
                x + 12,
                y2 + 92,
                &doc_line,
                if st.snap.doctor.ok { th.ok } else { th.warn },
                true,
                w - 24,
            );
            for (i, f) in st.snap.doctor.findings.iter().take(6).enumerate() {
                let ftxt = format!("[{}/{}] {}", f.severity, f.category, f.message);
                c.text(
                    x + 16,
                    y2 + 116 + (i as i32) * 20,
                    &ftxt,
                    if f.severity == "error" {
                        th.err
                    } else {
                        th.warn
                    },
                    false,
                    w - 32,
                );
            }
        }
        Selection::Fs(ent) => {
            c.fill_rect(x, y, w, 150, th.panel);
            c.stroke_rect(x, y, w, 150, th.border);
            let title = format!(
                "{}{}",
                ent.name,
                if ent.is_dir { "/" } else { "" }
            );
            c.text(x + 12, y + 24, &title, th.ink, true, w - 24);
            let meta = format!(
                "type={}  size={}  restricted={}",
                if ent.is_dir { "directory" } else { "file" },
                ent.size_human.as_deref().unwrap_or("-"),
                if ent.restricted { "LOCK" } else { "no" }
            );
            c.text(
                x + 12,
                y + 48,
                &meta,
                if ent.restricted { th.lock } else { th.muted },
                false,
                w - 24,
            );
            c.fill_rect(x + 12, y + 66, w - 92, 26, th.panel2);
            c.stroke_rect(x + 12, y + 66, w - 92, 26, th.border);
            c.text(x + 20, y + 83, &ent.path, th.ink, false, w - 108);
            c.chip(
                x + w - 72,
                y + 68,
                "Copy",
                false,
                th.accent,
                HitAction::CopyPath(ent.path.clone()),
            );
            if ent.restricted {
                c.text(
                    x + 12,
                    y + 116,
                    "LOCK: Restricted metadata-only directory (inner files are never read).",
                    th.lock,
                    true,
                    w - 24,
                );
            }
        }
        Selection::Item(id) => {
            let Some(it) = st.item_by_id.get(id) else {
                return;
            };
            // Card 1: Item details + paths
            let mut paths: Vec<(&str, &str)> = Vec::new();
            if let Some(ref cp) = it.code_path {
                paths.push(("CODE", cp.as_str()));
            }
            if let Some(ref hp) = it.hot_path {
                paths.push(("HOT", hp.as_str()));
            }
            if let Some(ref wp) = it.warm_path {
                paths.push(("WARM", wp.as_str()));
            }
            if paths.is_empty() && !it.primary_path.is_empty() {
                paths.push(("PATH", it.primary_path.as_str()));
            }
            let card_h = 92 + (paths.len() as i32 * 30) + if it.restricted { 26 } else { 0 };
            c.fill_rect(x, y, w, card_h, th.panel);
            c.stroke_rect(x, y, w, card_h, th.border);
            c.text(x + 12, y + 24, &it.name, th.ink, true, w - 24);
            let sub = format!(
                "kind={}  domain={}  category={}{}{}",
                it.kind.as_str(),
                it.domain,
                it.category,
                it.status
                    .as_deref()
                    .map(|s| format!("  status={}", s))
                    .unwrap_or_default(),
                if it.is_git { "  [git]" } else { "" }
            );
            c.text(x + 12, y + 46, &sub, th.kind_color(it.kind), false, w - 24);
            if !it.summary.is_empty() {
                c.text(x + 12, y + 66, &it.summary, th.muted, false, w - 24);
            }
            let mut py = y + 82;
            if it.restricted {
                c.text(
                    x + 12,
                    py + 12,
                    "LOCK: Restricted metadata-only directory (inner files are never read).",
                    th.lock,
                    true,
                    w - 24,
                );
                py += 26;
            }
            for (lbl, p) in paths {
                c.fill_rect(x + 12, py, w - 92, 24, th.panel2);
                c.stroke_rect(x + 12, py, w - 92, 24, th.border);
                let row_txt = format!("[{}] {}", lbl, p);
                c.text(x + 18, py + 16, &row_txt, th.ink, false, w - 104);
                c.chip(
                    x + w - 72,
                    py + 1,
                    "Copy",
                    false,
                    th.accent,
                    HitAction::CopyPath(p.to_string()),
                );
                py += 30;
            }

            // Card 2: Visual Relationship Topology Diagram
            let ty = y + card_h + 12;
            let mut right_nodes: Vec<(String, u32, Option<String>)> = Vec::new();
            if let Some(ref hp) = it.hot_path {
                right_nodes.push((
                    format!("HOT: {}", hp),
                    th.hot,
                    it.linked_workspaces.first().cloned(),
                ));
            }
            if let Some(ref wp) = it.warm_path {
                right_nodes.push((
                    format!("WARM: {}", wp),
                    th.warm,
                    it.linked_workspaces.first().cloned(),
                ));
            }
            for rid in it.linked_repos.iter().take(5) {
                let lbl = st
                    .item_by_id
                    .get(rid)
                    .map(|r| format!("repo: {}", r.name))
                    .unwrap_or_else(|| rid.clone());
                right_nodes.push((lbl, th.repo, Some(rid.clone())));
            }
            let mut left_nodes: Vec<(String, u32, Option<String>)> = Vec::new();
            for cid in it.linked_components.iter().take(4) {
                let lbl = st
                    .item_by_id
                    .get(cid)
                    .map(|r| format!("comp: {}", r.name))
                    .unwrap_or_else(|| cid.clone());
                left_nodes.push((lbl, th.comp, Some(cid.clone())));
            }

            let rows_n = right_nodes.len().max(left_nodes.len()).max(1) as i32;
            let topo_h = (rows_n * 40 + 64).max(150);
            c.fill_rect(x, ty, w, topo_h, th.panel);
            c.stroke_rect(x, ty, w, topo_h, th.border);
            c.text(
                x + 12,
                ty + 22,
                "RELATIONSHIP TOPOLOGY (click connected node to jump)",
                th.ink,
                true,
                w - 24,
            );

            let box_w = ((w - 84) / 3).clamp(120, 210);
            let cx = x + (w - box_w) / 2;
            let cy = ty + 34 + (topo_h - 46) / 2 - 20;
            let lx = x + 14;
            let rx = x + w - box_w - 14;

            // Draw left connected nodes
            for (i, (lbl, col, target)) in left_nodes.iter().enumerate() {
                let ny = ty + 42 + (i as i32) * 38;
                c.line(lx + box_w, ny + 14, cx, cy + 20, *col);
                c.fill_rect(lx, ny, box_w, 28, th.panel2);
                c.stroke_rect(lx, ny, box_w, 28, *col);
                c.text(lx + 6, ny + 18, lbl, th.ink, false, box_w - 12);
                if let Some(tid) = target {
                    c.hit(lx, ny, box_w, 28, HitAction::JumpItem(tid.clone()));
                }
            }

            // Draw right connected nodes
            for (i, (lbl, col, target)) in right_nodes.iter().enumerate() {
                let ny = ty + 42 + (i as i32) * 38;
                c.line(cx + box_w, cy + 20, rx, ny + 14, *col);
                c.fill_rect(rx, ny, box_w, 28, th.panel2);
                c.stroke_rect(rx, ny, box_w, 28, *col);
                c.text(rx + 6, ny + 18, lbl, th.ink, false, box_w - 12);
                if let Some(tid) = target {
                    c.hit(rx, ny, box_w, 28, HitAction::JumpItem(tid.clone()));
                }
            }

            // Draw center node
            c.fill_rect(cx, cy, box_w, 40, th.bg);
            c.stroke_rect(cx, cy, box_w, 40, th.kind_color(it.kind));
            c.text(cx + 8, cy + 17, &it.name, th.ink, true, box_w - 16);
            let csub = format!("{} / {}", it.kind.as_str(), it.domain);
            c.text(cx + 8, cy + 33, &csub, th.kind_color(it.kind), false, box_w - 16);
        }
    }
}
