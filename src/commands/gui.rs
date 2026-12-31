use crate::commands::catalog::CatalogKind;
use crate::commands::tree::{list_dir_lazy, run_tree, LazyChildEntry, TreeItemNode, TreeOptions, TreeSnapshot};
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::Path;
use std::process::{Child, Command, Stdio};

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

/// Pure-Rust state machine for the lazy-loading 3-pane tree GUI (shared & unit-testable headless).
pub struct GuiState {
    pub ctx: RuntimeContext,
    pub snap: TreeSnapshot,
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
}

impl GuiState {
    pub fn new(ctx: RuntimeContext) -> Result<Self> {
        let snap = run_tree(&ctx, &TreeOptions::default())?;
        let mut st = Self {
            ctx,
            snap,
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
            status_toast: None,
        };
        st.index_snapshot(true);
        st.rebuild_rows();
        Ok(st)
    }

    fn index_snapshot(&mut self, init_domains: bool) {
        self.item_by_id.clear();
        for d in &self.snap.domains {
            if init_domains {
                // Domains open to reveal categories; categories stay lazily collapsed until clicked
                self.expanded_domains.insert(d.name.clone());
            }
            for c in &d.categories {
                for it in &c.items {
                    self.item_by_id.insert(it.id.clone(), it.clone());
                }
            }
        }
    }

    pub fn refresh(&mut self) {
        match run_tree(
            &self.ctx,
            &TreeOptions {
                refresh: true,
                ..TreeOptions::default()
            },
        ) {
            Ok(fresh) => {
                self.snap = fresh;
                self.lazy_cache.clear();
                self.index_snapshot(false);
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
                let res = list_dir_lazy(&self.ctx, Path::new(dir_path))
                    .map(|l| l.entries)
                    .map_err(|e| e.to_string());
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

fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(unix)]
    {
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
    }
    false
}

/// Launches the native desktop GUI (blocking in the calling process).
#[cfg(unix)]
pub fn run_native_gui(ctx: RuntimeContext) -> Result<()> {
    x11::run_native_x11_gui(ctx)
}

#[cfg(not(unix))]
pub fn run_native_gui(_ctx: RuntimeContext) -> Result<()> {
    bail!("native GUI window is currently implemented for X11/Unix; use `dcue tree` or `dcue --web`")
}

#[cfg(unix)]
mod x11 {
    use super::*;
    use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    const RTLD_LAZY: c_int = 1;
    const KEY_PRESS: c_int = 2;
    const BUTTON_PRESS: c_int = 4;
    const EXPOSE: c_int = 12;
    const CONFIGURE_NOTIFY: c_int = 22;
    const CLIENT_MESSAGE: c_int = 33;

    const KEY_PRESS_MASK: c_long = 1 << 0;
    const BUTTON_PRESS_MASK: c_long = 1 << 2;
    const EXPOSURE_MASK: c_long = 1 << 15;
    const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;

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
    }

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
        open_display: FnXOpenDisplay,
        close_display: FnXCloseDisplay,
        default_screen: FnXDefaultScreen,
        root_window: FnXRootWindow,
        default_depth: FnXDefaultDepth,
        default_visual: FnXDefaultVisual,
        create_simple_window: FnXCreateSimpleWindow,
        destroy_window: FnXDestroyWindow,
        store_name: FnXStoreName,
        select_input: FnXSelectInput,
        map_window: FnXMapWindow,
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
            unsafe {
                Some(Self {
                    handle,
                    open_display: sym(handle, b"XOpenDisplay\0")?,
                    close_display: sym(handle, b"XCloseDisplay\0")?,
                    default_screen: sym(handle, b"XDefaultScreen\0")?,
                    root_window: sym(handle, b"XRootWindow\0")?,
                    default_depth: sym(handle, b"XDefaultDepth\0")?,
                    default_visual: sym(handle, b"XDefaultVisual\0")?,
                    create_simple_window: sym(handle, b"XCreateSimpleWindow\0")?,
                    destroy_window: sym(handle, b"XDestroyWindow\0")?,
                    store_name: sym(handle, b"XStoreName\0")?,
                    select_input: sym(handle, b"XSelectInput\0")?,
                    map_window: sym(handle, b"XMapWindow\0")?,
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

    // Palette matching dcue web dashboard (dark theme)
    const COL_BG: u32 = 0x0c1118;
    const COL_PANEL: u32 = 0x131a23;
    const COL_PANEL2: u32 = 0x19222f;
    const COL_SEL: u32 = 0x1f334d;
    const COL_BORDER: u32 = 0x263244;
    const COL_INK: u32 = 0xe6edf5;
    const COL_MUTED: u32 = 0x8c9db4;
    const COL_ACCENT: u32 = 0x58a6ff;
    const COL_OK: u32 = 0x3fb950;
    const COL_WARN: u32 = 0xe3b341;
    const COL_ERR: u32 = 0xf85149;
    const COL_HOT: u32 = 0xff9f43;
    const COL_WARM: u32 = 0x54a0ff;
    const COL_LOCK: u32 = 0xd28eff;
    const COL_REPO: u32 = 0xa371f7;
    const COL_COMP: u32 = 0x2dd4bf;

    fn kind_color(k: CatalogKind) -> u32 {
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

    #[derive(Clone)]
    enum HitAction {
        Overview,
        Refresh,
        SearchBox,
        KindFilter(Option<CatalogKind>),
        DomainFilter(Option<String>),
        TreeRow { idx: usize, toggle: bool },
        JumpItem(String),
        CopyPath(String),
    }

    struct HitBox {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        action: HitAction,
    }

    impl HitBox {
        fn contains(&self, px: i32, py: i32) -> bool {
            px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
        }
    }

    struct Canvas<'a> {
        x11: &'a X11Lib,
        dpy: *mut Display,
        buf: Drawable,
        gc: GC,
        font_reg: Font,
        font_bold: Font,
        char_w: i32,
        cairo: Option<&'a CairoTarget<'a>>,
        hits: Vec<HitBox>,
    }

    fn rgb_f64(rgb: u32) -> (f64, f64, f64) {
        (
            ((rgb >> 16) & 0xff) as f64 / 255.0,
            ((rgb >> 8) & 0xff) as f64 / 255.0,
            (rgb & 0xff) as f64 / 255.0,
        )
    }

    impl<'a> Canvas<'a> {
        fn fill_rect(&self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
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

        fn stroke_rect(&self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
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

        fn line(&self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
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

        fn text(&self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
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

        fn hit(&mut self, x: i32, y: i32, w: i32, h: i32, action: HitAction) {
            self.hits.push(HitBox { x, y, w, h, action });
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
            let w = (label.len() as i32 * self.char_w) + 16;
            let h = 22;
            let bg = if active { COL_SEL } else { COL_PANEL2 };
            let border = if active { accent } else { COL_BORDER };
            let fg = if active { COL_INK } else { COL_MUTED };
            self.fill_rect(x, y, w, h, bg);
            self.stroke_rect(x, y, w, h, border);
            self.text(x + 8, y + 15, label, fg, active, w - 10);
            self.hit(x, y, w, h, action);
            w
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

    fn render_frame(c: &mut Canvas, st: &GuiState, width: i32, height: i32) {
        c.hits.clear();
        c.fill_rect(0, 0, width, height, COL_BG);

        // === 1. Top Header Bar ===
        let header_h = 112;
        c.fill_rect(0, 0, width, header_h, COL_PANEL);
        c.line(0, header_h - 1, width, header_h - 1, COL_BORDER);

        // Brand & controls row
        c.fill_rect(12, 8, 22, 22, COL_ACCENT);
        c.text(19, 23, "d", COL_BG, true, 16);
        let title = format!("dcue v{}  |  {}", st.snap.version, st.snap.registry_dir);
        c.text(42, 23, &title, COL_INK, true, width - 380);

        // Doctor badge
        let doc_lbl = if st.snap.doctor.ok {
            format!("doctor: OK ({})", st.snap.doctor.checked_projects)
        } else {
            format!(
                "doctor: {}E/{}W",
                st.snap.doctor.errors, st.snap.doctor.warnings
            )
        };
        let doc_col = if st.snap.doctor.errors > 0 {
            COL_ERR
        } else if st.snap.doctor.warnings > 0 {
            COL_WARN
        } else {
            COL_OK
        };
        let right_x = (width - 330).max(300);
        let dw = c.chip(right_x, 8, &doc_lbl, false, doc_col, HitAction::Overview);
        let ov_w = c.chip(
            right_x + dw + 6,
            8,
            "Overview",
            matches!(st.selection, Selection::None),
            COL_ACCENT,
            HitAction::Overview,
        );
        c.chip(
            right_x + dw + ov_w + 12,
            8,
            "Refresh",
            false,
            COL_ACCENT,
            HitAction::Refresh,
        );

        // Storage Tier Bars row (y = 38..68)
        let tier_n = st.snap.tiers.len().max(1) as i32;
        let tier_w = ((width - 24 - (tier_n - 1) * 10) / tier_n).max(200);
        for (i, t) in st.snap.tiers.iter().enumerate() {
            let tx = 12 + (i as i32) * (tier_w + 10);
            let ty = 38;
            c.fill_rect(tx, ty, tier_w, 30, COL_PANEL2);
            c.stroke_rect(tx, ty, tier_w, 30, COL_BORDER);
            let hdr = if let Some(ref err) = t.error {
                format!("{}: ERR {}", t.label, err)
            } else {
                format!(
                    "{}  {} / {} ({:.1}% / avail {})",
                    t.label, t.used_human, t.total_human, t.used_pct, t.avail_human
                )
            };
            c.text(tx + 8, ty + 14, &hdr, COL_MUTED, false, tier_w - 16);
            let bar_x = tx + 8;
            let bar_y = ty + 19;
            let bar_w = (tier_w - 16).max(20);
            c.fill_rect(bar_x, bar_y, bar_w, 6, COL_BG);
            let pct = t.used_pct.clamp(0.0, 100.0);
            let fill_w = ((bar_w as f64) * pct / 100.0).round() as i32;
            let fill_col = if t.over_budget {
                COL_ERR
            } else if t.id == "hot" {
                COL_HOT
            } else {
                COL_WARM
            };
            c.fill_rect(bar_x, bar_y, fill_w, 6, fill_col);
            if let Some(b) = t.budget_pct {
                let bx = bar_x + ((bar_w as f64) * (b as f64) / 100.0).round() as i32;
                c.line(bx, bar_y - 2, bx, bar_y + 8, COL_INK);
            }
        }

        // Search box + Kind filter chips row (y = 78..104)
        let search_w = 220;
        c.fill_rect(12, 78, search_w, 24, COL_BG);
        c.stroke_rect(
            12,
            78,
            search_w,
            24,
            if st.search_focused {
                COL_ACCENT
            } else {
                COL_BORDER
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
            94,
            search_txt,
            if st.search_query.is_empty() {
                COL_MUTED
            } else {
                COL_INK
            },
            false,
            search_w - 12,
        );
        c.hit(12, 78, search_w, 24, HitAction::SearchBox);

        let mut cx = 12 + search_w + 8;
        let all_lbl = format!("all({})", st.snap.counts.total);
        cx += c.chip(
            cx,
            79,
            &all_lbl,
            st.kind_filter.is_none(),
            COL_ACCENT,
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
            if cx + (lbl.len() as i32 * c.char_w + 18) > width - 8 {
                break;
            }
            cx += c.chip(
                cx,
                79,
                &lbl,
                st.kind_filter == Some(k),
                kind_color(k),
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
        c.fill_rect(0, body_y, left_w, body_h, COL_PANEL);
        c.line(left_w - 1, body_y, left_w - 1, body_y + body_h, COL_BORDER);
        c.fill_rect(0, body_y, left_w - 1, 24, COL_PANEL2);
        c.line(0, body_y + 23, left_w - 1, body_y + 23, COL_BORDER);
        let tree_hdr = format!(
            "PROJECT TREE (lazy)  rows={}{}",
            st.rows.len(),
            st.domain_filter
                .as_deref()
                .map(|d| format!("  domain={}", d))
                .unwrap_or_default()
        );
        c.text(10, body_y + 16, &tree_hdr, COL_MUTED, true, left_w - 20);

        let row_h = 22;
        let list_y = body_y + 26;
        let max_vis = ((body_h - 28) / row_h).max(1) as usize;
        let start = st.scroll_row.min(st.rows.len());
        let end = (start + max_vis).min(st.rows.len());

        for (offset, idx) in (start..end).enumerate() {
            let ry = list_y + (offset as i32) * row_h;
            let is_sel = idx == st.selected_row;
            if is_sel {
                c.fill_rect(4, ry, left_w - 9, row_h - 1, COL_SEL);
                c.stroke_rect(4, ry, left_w - 9, row_h - 1, COL_ACCENT);
            }

            match &st.rows[idx] {
                FlatRow::Domain {
                    name,
                    shown,
                    warnings,
                    expanded,
                } => {
                    if !is_sel {
                        c.fill_rect(4, ry, left_w - 9, row_h - 2, COL_PANEL2);
                    }
                    let marker = if *expanded { "v" } else { ">" };
                    let warn_str = if *warnings > 0 {
                        format!(" [!{}]", warnings)
                    } else {
                        String::new()
                    };
                    let txt = format!("{} {} ({}){}", marker, name, shown, warn_str);
                    c.text(10, ry + 15, &txt, COL_INK, true, left_w - 20);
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
                    c.text(22, ry + 15, &txt, COL_MUTED, true, left_w - 30);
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
                        c.text(indent, ry + 15, chevron, COL_MUTED, false, 14);
                        c.fill_rect(indent + 14, ry + 7, 7, 7, kind_color(it.kind));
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
                        let col = if it.restricted { COL_LOCK } else { COL_INK };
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
                    c.text(indent, ry + 15, chevron, COL_MUTED, false, 14);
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
                        COL_LOCK
                    } else if entry.is_dir {
                        COL_ACCENT
                    } else {
                        COL_MUTED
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
                    c.text(indent, ry + 15, text, COL_MUTED, false, left_w - indent - 14);
                }
            }
        }

        // === 3. Right Pane (Overview OR Selected Item Inspector + Visual Topology) ===
        render_right_pane(c, st, right_x0 + 12, body_y + 12, right_w - 24, body_h - 24);

        // === 4. Footer Status Bar ===
        let fy = height - footer_h;
        c.fill_rect(0, fy, width, footer_h, COL_PANEL2);
        c.line(0, fy, width, fy, COL_BORDER);
        let hint = st.status_toast.as_deref().unwrap_or(
            "Keys: Up/Down navigate | Enter/Right lazy-expand | Left collapse | / search | c copy path | r refresh | q quit",
        );
        c.text(10, fy + 16, hint, COL_MUTED, false, width - 20);
    }

    fn render_right_pane(c: &mut Canvas, st: &GuiState, x: i32, y: i32, w: i32, _h: i32) {
        match &st.selection {
            Selection::None => {
                // Card 1: Domain x Kind stacked bar chart
                let card_h = (st.snap.domains.len() as i32 * 32 + 62).max(140);
                c.fill_rect(x, y, w, card_h, COL_PANEL);
                c.stroke_rect(x, y, w, card_h, COL_BORDER);
                c.text(
                    x + 12,
                    y + 22,
                    "WORKSPACE OVERVIEW / DOMAIN DISTRIBUTION (click row to filter)",
                    COL_INK,
                    true,
                    w - 130,
                );
                if st.domain_filter.is_some() {
                    c.chip(
                        x + w - 110,
                        y + 6,
                        "Clear Filter",
                        true,
                        COL_ACCENT,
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
                        c.fill_rect(x + 8, ry - 4, w - 16, 26, COL_SEL);
                    }
                    c.text(x + 14, ry + 13, &dom.name, COL_INK, true, 96);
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
                            c.fill_rect(sx, ry, seg, 16, kind_color(k));
                            sx += seg;
                        }
                    }
                    let count_str = format!("{}", dom.total_items);
                    c.text(sx + 8, ry + 13, &count_str, COL_MUTED, false, 50);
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
                c.fill_rect(x, y2, w, doc_h, COL_PANEL);
                c.stroke_rect(x, y2, w, doc_h, COL_BORDER);
                c.text(
                    x + 12,
                    y2 + 22,
                    "ECOSYSTEM HEALTH & LAZY EXPLORER",
                    COL_INK,
                    true,
                    w - 24,
                );
                let line1 = format!(
                    "Indexed {} items across {} domains  |  {} code/workspace/repo relation edges",
                    st.snap.counts.total,
                    st.snap.domains.len(),
                    st.snap.relations.len()
                );
                c.text(x + 12, y2 + 46, &line1, COL_MUTED, false, w - 24);
                let line2 = "Click '>' on any category or project in the left tree to lazy-load directories on demand.";
                c.text(x + 12, y2 + 66, line2, COL_ACCENT, false, w - 24);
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
                    if st.snap.doctor.ok { COL_OK } else { COL_WARN },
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
                            COL_ERR
                        } else {
                            COL_WARN
                        },
                        false,
                        w - 32,
                    );
                }
            }
            Selection::Fs(ent) => {
                c.fill_rect(x, y, w, 150, COL_PANEL);
                c.stroke_rect(x, y, w, 150, COL_BORDER);
                let title = format!(
                    "{}{}",
                    ent.name,
                    if ent.is_dir { "/" } else { "" }
                );
                c.text(x + 12, y + 24, &title, COL_INK, true, w - 24);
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
                    if ent.restricted { COL_LOCK } else { COL_MUTED },
                    false,
                    w - 24,
                );
                c.fill_rect(x + 12, y + 66, w - 92, 26, COL_PANEL2);
                c.stroke_rect(x + 12, y + 66, w - 92, 26, COL_BORDER);
                c.text(x + 20, y + 83, &ent.path, COL_INK, false, w - 108);
                c.chip(
                    x + w - 72,
                    y + 68,
                    "Copy",
                    false,
                    COL_ACCENT,
                    HitAction::CopyPath(ent.path.clone()),
                );
                if ent.restricted {
                    c.text(
                        x + 12,
                        y + 116,
                        "LOCK: Restricted metadata-only directory (inner files are never read).",
                        COL_LOCK,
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
                c.fill_rect(x, y, w, card_h, COL_PANEL);
                c.stroke_rect(x, y, w, card_h, COL_BORDER);
                c.text(x + 12, y + 24, &it.name, COL_INK, true, w - 24);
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
                c.text(x + 12, y + 46, &sub, kind_color(it.kind), false, w - 24);
                if !it.summary.is_empty() {
                    c.text(x + 12, y + 66, &it.summary, COL_MUTED, false, w - 24);
                }
                let mut py = y + 82;
                if it.restricted {
                    c.text(
                        x + 12,
                        py + 12,
                        "LOCK: Restricted metadata-only directory (inner files are never read).",
                        COL_LOCK,
                        true,
                        w - 24,
                    );
                    py += 26;
                }
                for (lbl, p) in paths {
                    c.fill_rect(x + 12, py, w - 92, 24, COL_PANEL2);
                    c.stroke_rect(x + 12, py, w - 92, 24, COL_BORDER);
                    let row_txt = format!("[{}] {}", lbl, p);
                    c.text(x + 18, py + 16, &row_txt, COL_INK, false, w - 104);
                    c.chip(
                        x + w - 72,
                        py + 1,
                        "Copy",
                        false,
                        COL_ACCENT,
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
                        COL_HOT,
                        it.linked_workspaces.first().cloned(),
                    ));
                }
                if let Some(ref wp) = it.warm_path {
                    right_nodes.push((
                        format!("WARM: {}", wp),
                        COL_WARM,
                        it.linked_workspaces.first().cloned(),
                    ));
                }
                for rid in it.linked_repos.iter().take(5) {
                    let lbl = st
                        .item_by_id
                        .get(rid)
                        .map(|r| format!("repo: {}", r.name))
                        .unwrap_or_else(|| rid.clone());
                    right_nodes.push((lbl, COL_REPO, Some(rid.clone())));
                }
                let mut left_nodes: Vec<(String, u32, Option<String>)> = Vec::new();
                for cid in it.linked_components.iter().take(4) {
                    let lbl = st
                        .item_by_id
                        .get(cid)
                        .map(|r| format!("comp: {}", r.name))
                        .unwrap_or_else(|| cid.clone());
                    left_nodes.push((lbl, COL_COMP, Some(cid.clone())));
                }

                let rows_n = right_nodes.len().max(left_nodes.len()).max(1) as i32;
                let topo_h = (rows_n * 40 + 64).max(150);
                c.fill_rect(x, ty, w, topo_h, COL_PANEL);
                c.stroke_rect(x, ty, w, topo_h, COL_BORDER);
                c.text(
                    x + 12,
                    ty + 22,
                    "RELATIONSHIP TOPOLOGY (click connected node to jump)",
                    COL_INK,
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
                    c.fill_rect(lx, ny, box_w, 28, COL_PANEL2);
                    c.stroke_rect(lx, ny, box_w, 28, *col);
                    c.text(lx + 6, ny + 18, lbl, COL_INK, false, box_w - 12);
                    if let Some(tid) = target {
                        c.hit(lx, ny, box_w, 28, HitAction::JumpItem(tid.clone()));
                    }
                }

                // Draw right connected nodes
                for (i, (lbl, col, target)) in right_nodes.iter().enumerate() {
                    let ny = ty + 42 + (i as i32) * 38;
                    c.line(cx + box_w, cy + 20, rx, ny + 14, *col);
                    c.fill_rect(rx, ny, box_w, 28, COL_PANEL2);
                    c.stroke_rect(rx, ny, box_w, 28, *col);
                    c.text(rx + 6, ny + 18, lbl, COL_INK, false, box_w - 12);
                    if let Some(tid) = target {
                        c.hit(rx, ny, box_w, 28, HitAction::JumpItem(tid.clone()));
                    }
                }

                // Draw center node
                c.fill_rect(cx, cy, box_w, 40, COL_BG);
                c.stroke_rect(cx, cy, box_w, 40, kind_color(it.kind));
                c.text(cx + 8, cy + 17, &it.name, COL_INK, true, box_w - 16);
                let csub = format!("{} / {}", it.kind.as_str(), it.domain);
                c.text(cx + 8, cy + 33, &csub, kind_color(it.kind), false, box_w - 16);
            }
        }
    }

    pub fn run_native_x11_gui(ctx: RuntimeContext) -> Result<()> {
        if !has_gui_display() {
            bail!("no X11 DISPLAY available");
        }
        let x11 = X11Lib::open().ok_or_else(|| anyhow::anyhow!("failed to load libX11.so.6"))?;
        let dpy = unsafe { (x11.open_display)(ptr::null()) };
        if dpy.is_null() {
            bail!("XOpenDisplay failed");
        }

        let mut st = GuiState::new(ctx)?;

        let screen = unsafe { (x11.default_screen)(dpy) };
        let root = unsafe { (x11.root_window)(dpy, screen) };
        let depth = unsafe { (x11.default_depth)(dpy, screen) };
        let visual = unsafe { (x11.default_visual)(dpy, screen) };
        let pango_cairo = PangoCairoLib::open();

        let mut width: i32 = 1200;
        let mut height: i32 = 760;

        let win = unsafe {
            (x11.create_simple_window)(
                dpy,
                root,
                80,
                60,
                width as c_uint,
                height as c_uint,
                0,
                COL_BORDER as c_ulong,
                COL_BG as c_ulong,
            )
        };
        let title_c = CString::new("dcue - Project Tree & Storage Map")?;
        unsafe {
            (x11.store_name)(dpy, win, title_c.as_ptr());
            (x11.select_input)(
                dpy,
                win,
                KEY_PRESS_MASK | BUTTON_PRESS_MASK | EXPOSURE_MASK | STRUCTURE_NOTIFY_MASK,
            );
        }

        let mut wm_delete = unsafe { (x11.intern_atom)(dpy, c"WM_DELETE_WINDOW".as_ptr(), 0) };
        unsafe {
            (x11.set_wm_protocols)(dpy, win, &mut wm_delete, 1);
            (x11.map_window)(dpy, win);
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
        let mut running = true;

        while running {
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
                                match act {
                                    HitAction::Overview => {
                                        st.selection = Selection::None;
                                    }
                                    HitAction::Refresh => {
                                        st.refresh();
                                    }
                                    HitAction::SearchBox => {
                                        st.search_focused = true;
                                    }
                                    HitAction::KindFilter(k) => {
                                        st.kind_filter = k;
                                        st.scroll_row = 0;
                                        st.rebuild_rows();
                                    }
                                    HitAction::DomainFilter(d) => {
                                        st.domain_filter = d;
                                        st.scroll_row = 0;
                                        st.rebuild_rows();
                                    }
                                    HitAction::TreeRow { idx, toggle } => {
                                        st.activate_row(idx, toggle);
                                    }
                                    HitAction::JumpItem(id) => {
                                        st.selection = Selection::Item(id);
                                    }
                                    HitAction::CopyPath(p) => {
                                        if copy_to_clipboard(&p) {
                                            st.status_toast = Some(format!("Copied: {}", p));
                                        } else {
                                            st.status_toast = Some(format!("Path: {}", p));
                                        }
                                    }
                                }
                                dirty = true;
                            }
                        }
                    }
                    KEY_PRESS => {
                        let mut kev = unsafe { ev.xkey };
                        let ks = unsafe { (x11.lookup_keysym)(&mut kev, 0) };
                        if st.search_focused {
                            if ks == XK_ESCAPE {
                                st.search_focused = false;
                                st.search_query.clear();
                                st.rebuild_rows();
                            } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                                st.search_focused = false;
                            } else if ks == XK_BACKSPACE {
                                st.search_query.pop();
                                st.scroll_row = 0;
                                st.rebuild_rows();
                            } else if (0x20..=0x7e).contains(&ks) {
                                st.search_query.push((ks as u8) as char);
                                st.scroll_row = 0;
                                st.rebuild_rows();
                            }
                            dirty = true;
                        } else {
                            match ks {
                                XK_ESCAPE | 0x71 => running = false, // Esc or 'q'
                                0x2f => {
                                    // '/'
                                    st.search_focused = true;
                                }
                                0x72 => {
                                    // 'r'
                                    st.refresh();
                                }
                                0x63 => {
                                    // 'c' copy selected path
                                    if let Some(p) = st.selected_path() {
                                        if copy_to_clipboard(&p) {
                                            st.status_toast = Some(format!("Copied: {}", p));
                                        } else {
                                            st.status_toast = Some(format!("Path: {}", p));
                                        }
                                    }
                                }
                                XK_UP if st.selected_row > 0 => {
                                    st.selected_row -= 1;
                                    if st.selected_row < st.scroll_row {
                                        st.scroll_row = st.selected_row;
                                    }
                                    st.select_row_only(st.selected_row);
                                }
                                XK_DOWN if st.selected_row + 1 < st.rows.len() => {
                                    st.selected_row += 1;
                                    let max_vis = ((height - 164) / 22).max(1) as usize;
                                    if st.selected_row >= st.scroll_row + max_vis {
                                        st.scroll_row = st.selected_row + 1 - max_vis;
                                    }
                                    st.select_row_only(st.selected_row);
                                }
                                XK_PAGE_UP => {
                                    st.selected_row = st.selected_row.saturating_sub(15);
                                    st.scroll_row = st.scroll_row.saturating_sub(15);
                                    st.select_row_only(st.selected_row);
                                }
                                XK_PAGE_DOWN if !st.rows.is_empty() => {
                                    st.selected_row =
                                        (st.selected_row + 15).min(st.rows.len() - 1);
                                    let max_vis = ((height - 164) / 22).max(1) as usize;
                                    if st.selected_row >= st.scroll_row + max_vis {
                                        st.scroll_row = st.selected_row + 1 - max_vis;
                                    }
                                    st.select_row_only(st.selected_row);
                                }
                                XK_RETURN | XK_KP_ENTER | XK_RIGHT => {
                                    st.activate_row(st.selected_row, true);
                                }
                                XK_LEFT => {
                                    st.collapse_current();
                                }
                                _ => {}
                            }
                            dirty = true;
                        }
                    }
                    _ => {}
                }
            }

            if dirty {
                let mut canvas = Canvas {
                    x11: &x11,
                    dpy,
                    buf: backbuf,
                    gc,
                    font_reg,
                    font_bold,
                    char_w: 8,
                    cairo: cairo_target.as_ref(),
                    hits: Vec::new(),
                };
                render_frame(&mut canvas, &st, width, height);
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
