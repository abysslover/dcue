//! Pure-Rust zero-dependency Windows Win32 native GUI backend for `dcue`.
//!
//! Shares the exact 3-pane layout, lazy-loading tree, and key/click semantics from `gui::ui`,
//! and enforces the Lico toolbar contract (`M33-P93`):
//! - Named Mutex single-instance guard (`Local\DcueNativeGuiSingleton`) with existing-window focus
//! - `EnumDisplayMonitors` + `DCUE_CALLER_XY` opposite-monitor maximize
//! - Clean `exit 0` on `WM_CLOSE` (`taskkill /PID`) and console control events
//! - Immediate exit on `Esc` key (after unwinding search focus if active)

use super::ui::{self, DrawSurface, GuiKey, HitBox, COL_BG};
use super::{
    caller_xy_from_env, select_target_monitor, ExistingGuiInstance, GuiState, MonitorRect,
};
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Hinstance = *mut c_void;
type Hbrush = *mut c_void;
type Hpen = *mut c_void;
type Hfont = *mut c_void;
type Hbitmap = *mut c_void;
type Hicon = *mut c_void;
type Hcursor = *mut c_void;
type Hmenu = *mut c_void;
type Hgdiobj = *mut c_void;
type Hglobal = *mut c_void;
type Wparam = usize;
type Lparam = isize;
type Lresult = isize;
type Bool = i32;
type Dword = u32;
type Uint = u32;
type ColorRef = u32;

const CS_HREDRAW: Uint = 0x0002;
const CS_VREDRAW: Uint = 0x0001;
const WS_OVERLAPPEDWINDOW: Dword = 0x00CF_0000;
const CW_USEDEFAULT: i32 = -2_147_483_648;
const SW_MAXIMIZE: i32 = 3;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const IDC_ARROW: usize = 32512;
const ERROR_ALREADY_EXISTS: Dword = 183;
const CTRL_C_EVENT: Dword = 0;
const CTRL_BREAK_EVENT: Dword = 1;
const CTRL_CLOSE_EVENT: Dword = 2;

const BASE_DPI: i32 = 96;
const MIN_DPI: i32 = 72;
const MAX_DPI: i32 = 384;
const INIT_LOGICAL_W: i32 = 1440;
const INIT_LOGICAL_H: i32 = 900;
const MIN_LOGICAL_W: i32 = 640;
const MIN_LOGICAL_H: i32 = 420;
const LOGPIXELSX: i32 = 88;
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: *mut c_void = -4isize as *mut c_void;
const SWP_NOMOVE: Uint = 0x0002;
const SWP_NOZORDER: Uint = 0x0004;
const SWP_NOACTIVATE: Uint = 0x0010;

const WM_DESTROY: Uint = 0x0002;
const WM_SIZE: Uint = 0x0005;
const WM_PAINT: Uint = 0x000F;
const WM_CLOSE: Uint = 0x0010;
const WM_ERASEBKGND: Uint = 0x0014;
const WM_GETMINMAXINFO: Uint = 0x0024;
const WM_KEYDOWN: Uint = 0x0100;
const WM_CHAR: Uint = 0x0102;
const WM_LBUTTONDOWN: Uint = 0x0201;
const WM_MOUSEWHEEL: Uint = 0x020A;
const WM_DPICHANGED: Uint = 0x02E0;

const VK_BACK: usize = 0x08;
const VK_RETURN: usize = 0x0D;
const VK_ESCAPE: usize = 0x1B;
const VK_PRIOR: usize = 0x21;
const VK_NEXT: usize = 0x22;
const VK_LEFT: usize = 0x25;
const VK_UP: usize = 0x26;
const VK_RIGHT: usize = 0x27;
const VK_DOWN: usize = 0x28;

const TRANSPARENT: i32 = 1;
const SRCCOPY: Dword = 0x00CC_0020;
const PS_SOLID: i32 = 0;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;
const CLEARTYPE_QUALITY: Dword = 5;
const FIXED_PITCH: Dword = 1;
const FF_MODERN: Dword = 0x30;
const DEFAULT_CHARSET: Dword = 1;
const OUT_DEFAULT_PRECIS: Dword = 0;
const CLIP_DEFAULT_PRECIS: Dword = 0;
const ETO_CLIPPED: Uint = 0x0004;
const GWLP_USERDATA: i32 = -21;
const CF_UNICODETEXT: Uint = 13;
const GMEM_MOVEABLE: Uint = 0x0002;

#[repr(C)]
struct WndClassExW {
    cb_size: Uint,
    style: Uint,
    lpfn_wnd_proc: unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Hinstance,
    h_icon: Hicon,
    h_cursor: Hcursor,
    hbr_background: Hbrush,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: Hicon,
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MinMaxInfo {
    _reserved: Point,
    _max_size: Point,
    _max_position: Point,
    pt_min_track_size: Point,
    _max_track_size: Point,
}

#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: Hwnd,
    message: Uint,
    w_param: Wparam,
    l_param: Lparam,
    time: Dword,
    pt: Point,
    l_private: Dword,
}

#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    f_erase: Bool,
    rc_paint: Rect,
    f_restore: Bool,
    f_inc_update: Bool,
    rgb_reserved: [u8; 32],
}

#[repr(C)]
struct MonitorInfo {
    cb_size: Dword,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: Dword,
}

type MonitorEnumProc = unsafe extern "system" fn(*mut c_void, Hdc, *mut Rect, Lparam) -> Bool;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleA(name: *const std::ffi::c_char) -> Hinstance;
    fn GetModuleHandleW(name: *const u16) -> Hinstance;
    fn GetProcAddress(module: Hinstance, name: *const std::ffi::c_char) -> *mut c_void;
    fn CreateMutexW(attrs: *mut c_void, initial_owner: Bool, name: *const u16) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> Bool;
    fn GetLastError() -> Dword;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(Dword) -> Bool>,
        add: Bool,
    ) -> Bool;
    fn GlobalAlloc(flags: Uint, bytes: usize) -> Hglobal;
    fn GlobalLock(mem: Hglobal) -> *mut c_void;
    fn GlobalUnlock(mem: Hglobal) -> Bool;
    fn GlobalFree(mem: Hglobal) -> Hglobal;
}

#[link(name = "user32")]
extern "system" {
    fn SetProcessDPIAware() -> Bool;
    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Hwnd;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut Dword) -> Dword;
    fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
    fn IsIconic(hwnd: Hwnd) -> Bool;
    fn PostMessageW(hwnd: Hwnd, msg: Uint, wp: Wparam, lp: Lparam) -> Bool;
    fn EnumDisplayMonitors(
        hdc: Hdc,
        clip: *const Rect,
        enum_fn: MonitorEnumProc,
        data: Lparam,
    ) -> Bool;
    fn GetMonitorInfoW(hmonitor: *mut c_void, info: *mut MonitorInfo) -> Bool;
    fn GetCursorPos(pt: *mut Point) -> Bool;
    fn CreateWindowExW(
        ex_style: Dword,
        class_name: *const u16,
        window_name: *const u16,
        style: Dword,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: Hwnd,
        menu: Hmenu,
        instance: Hinstance,
        param: *mut c_void,
    ) -> Hwnd;
    fn ShowWindow(hwnd: Hwnd, n_cmd_show: i32) -> Bool;
    fn UpdateWindow(hwnd: Hwnd) -> Bool;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: Uint, max: Uint) -> Bool;
    fn TranslateMessage(msg: *const Msg) -> Bool;
    fn DispatchMessageW(msg: *const Msg) -> Lresult;
    fn DefWindowProcW(hwnd: Hwnd, msg: Uint, wp: Wparam, lp: Lparam) -> Lresult;
    fn PostQuitMessage(exit_code: i32);
    fn DestroyWindow(hwnd: Hwnd) -> Bool;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: Bool) -> Bool;
    fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> Bool;
    fn BeginPaint(hwnd: Hwnd, ps: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, ps: *const PaintStruct) -> Bool;
    fn FillRect(hdc: Hdc, rect: *const Rect, brush: Hbrush) -> i32;
    fn LoadCursorW(inst: Hinstance, name: *const u16) -> Hcursor;
    fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
    fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn SetWindowPos(
        hwnd: Hwnd,
        hwnd_insert_after: Hwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: Uint,
    ) -> Bool;
    fn OpenClipboard(hwnd: Hwnd) -> Bool;
    fn EmptyClipboard() -> Bool;
    fn SetClipboardData(format: Uint, mem: Hglobal) -> Hglobal;
    fn CloseClipboard() -> Bool;
    fn SetTimer(hwnd: Hwnd, id: usize, elapse: Uint, func: *mut c_void) -> usize;
    fn KillTimer(hwnd: Hwnd, id: usize) -> Bool;
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: Dword,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: Dword,
    bi_size_image: Dword,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: Dword,
    bi_clr_important: Dword,
}

#[repr(C)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [Dword; 1],
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn DeleteDC(hdc: Hdc) -> Bool;
    fn CreateCompatibleBitmap(hdc: Hdc, w: i32, h: i32) -> Hbitmap;
    fn CreateDIBSection(
        hdc: Hdc,
        pbmi: *const BitmapInfo,
        usage: Uint,
        ppv_bits: *mut *mut c_void,
        h_section: *mut c_void,
        offset: Dword,
    ) -> Hbitmap;
    fn GdiFlush() -> Bool;
    fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
    fn DeleteObject(obj: Hgdiobj) -> Bool;
    fn BitBlt(
        dst: Hdc,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        src: Hdc,
        sx: i32,
        sy: i32,
        rop: Dword,
    ) -> Bool;
    fn CreateSolidBrush(color: ColorRef) -> Hbrush;
    fn CreatePen(style: i32, width: i32, color: ColorRef) -> Hpen;
    fn MoveToEx(hdc: Hdc, x: i32, y: i32, prev: *mut Point) -> Bool;
    fn LineTo(hdc: Hdc, x: i32, y: i32) -> Bool;
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    fn SetTextColor(hdc: Hdc, color: ColorRef) -> ColorRef;
    fn ExtTextOutW(
        hdc: Hdc,
        x: i32,
        y: i32,
        options: Uint,
        lprect: *const Rect,
        s: *const u16,
        len: Uint,
        dx: *const i32,
    ) -> Bool;
    fn GetDeviceCaps(hdc: Hdc, index: i32) -> i32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: Dword,
        underline: Dword,
        strikeout: Dword,
        charset: Dword,
        out_prec: Dword,
        clip_prec: Dword,
        quality: Dword,
        pitch_and_family: Dword,
        face: *const u16,
    ) -> Hfont;
}

const WIN_CLASS_NAME: &str = "DcueNativeWindowClass";
const WIN_MUTEX_NAME: &str = "Local\\DcueNativeGuiSingleton";

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn rgb_to_colorref(rgb: u32) -> ColorRef {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    (b << 16) | (g << 8) | r
}

fn scale_px(logical: i32, dpi: i32) -> i32 {
    ((logical as i64 * dpi as i64) + (BASE_DPI as i64 / 2)) as i32 / BASE_DPI
}

fn scale_dim(logical: i32, dpi: i32) -> i32 {
    if logical <= 0 {
        0
    } else {
        scale_px(logical, dpi).max(1)
    }
}

fn unscale_px(physical: i32, dpi: i32) -> i32 {
    let d = dpi.max(MIN_DPI) as i64;
    ((physical as i64 * BASE_DPI as i64) + (d / 2)) as i32 / d as i32
}

fn enable_dpi_awareness() {
    unsafe {
        let user32 = GetModuleHandleA(c"user32.dll".as_ptr());
        if !user32.is_null() {
            let p = GetProcAddress(user32, c"SetProcessDpiAwarenessContext".as_ptr());
            if !p.is_null() {
                let func: unsafe extern "system" fn(*mut c_void) -> Bool =
                    std::mem::transmute(p);
                if func(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
                    return;
                }
            }
        }
        let _ = SetProcessDPIAware();
    }
}

fn query_dpi_for_window(hwnd: Hwnd) -> i32 {
    unsafe {
        if !hwnd.is_null() {
            let user32 = GetModuleHandleA(c"user32.dll".as_ptr());
            if !user32.is_null() {
                let p = GetProcAddress(user32, c"GetDpiForWindow".as_ptr());
                if !p.is_null() {
                    let func: unsafe extern "system" fn(Hwnd) -> Uint = std::mem::transmute(p);
                    let d = func(hwnd) as i32;
                    if (MIN_DPI..=MAX_DPI).contains(&d) {
                        return d;
                    }
                }
            }
        }
        let hdc = GetDC(hwnd);
        if !hdc.is_null() {
            let d = GetDeviceCaps(hdc, LOGPIXELSX);
            let _ = ReleaseDC(hwnd, hdc);
            if (MIN_DPI..=MAX_DPI).contains(&d) {
                return d;
            }
        }
    }
    BASE_DPI
}

fn make_font(px_height: i32, weight: i32) -> Hfont {
    let face = to_wide("Consolas");
    unsafe {
        CreateFontW(
            -px_height.max(10),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            FIXED_PITCH | FF_MODERN,
            face.as_ptr(),
        )
    }
}

pub(super) fn copy_clipboard_win32(text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if mem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(mem);
            let _ = CloseClipboard();
            return false;
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(mem);
        let ok = !SetClipboardData(CF_UNICODETEXT, mem).is_null();
        if !ok {
            let _ = GlobalFree(mem);
        }
        let _ = CloseClipboard();
        ok
    }
}

struct GdiCache {
    brushes: HashMap<u32, Hbrush>,
    pens: HashMap<u32, Hpen>,
}

impl GdiCache {
    fn new() -> Self {
        Self {
            brushes: HashMap::new(),
            pens: HashMap::new(),
        }
    }

    fn brush(&mut self, rgb: u32) -> Hbrush {
        *self
            .brushes
            .entry(rgb)
            .or_insert_with(|| unsafe { CreateSolidBrush(rgb_to_colorref(rgb)) })
    }

    fn pen(&mut self, rgb: u32) -> Hpen {
        *self
            .pens
            .entry(rgb)
            .or_insert_with(|| unsafe { CreatePen(PS_SOLID, 1, rgb_to_colorref(rgb)) })
    }

    fn clear(&mut self) {
        for (_, b) in self.brushes.drain() {
            if !b.is_null() {
                unsafe {
                    let _ = DeleteObject(b);
                }
            }
        }
        for (_, p) in self.pens.drain() {
            if !p.is_null() {
                unsafe {
                    let _ = DeleteObject(p);
                }
            }
        }
    }
}

struct WinSurface<'a> {
    hdc: Hdc,
    dpi: i32,
    font_reg: Hfont,
    font_bold: Hfont,
    gdi: &'a mut GdiCache,
    wide_buf: &'a mut Vec<u16>,
}

impl<'a> DrawSurface for WinSurface<'a> {
    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let px = scale_px(x, self.dpi);
        let py = scale_px(y, self.dpi);
        let pw = scale_dim(w, self.dpi);
        let ph = scale_dim(h, self.dpi);
        let rc = Rect {
            left: px,
            top: py,
            right: px + pw,
            bottom: py + ph,
        };
        let br = self.gdi.brush(rgb);
        if !br.is_null() {
            unsafe {
                let _ = FillRect(self.hdc, &rc, br);
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        let px = scale_px(x, self.dpi);
        let py = scale_px(y, self.dpi);
        let pw = scale_dim(w, self.dpi);
        let ph = scale_dim(h, self.dpi);
        if pw <= 1 || ph <= 1 {
            return;
        }
        let pen = self.gdi.pen(rgb);
        if pen.is_null() {
            return;
        }
        unsafe {
            let old = SelectObject(self.hdc, pen);
            let mut pt = Point::default();
            let _ = MoveToEx(self.hdc, px, py, &mut pt);
            let _ = LineTo(self.hdc, px + pw - 1, py);
            let _ = LineTo(self.hdc, px + pw - 1, py + ph - 1);
            let _ = LineTo(self.hdc, px, py + ph - 1);
            let _ = LineTo(self.hdc, px, py);
            let _ = SelectObject(self.hdc, old);
        }
    }

    fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
        let pen = self.gdi.pen(rgb);
        if pen.is_null() {
            return;
        }
        let px1 = scale_px(x1, self.dpi);
        let py1 = scale_px(y1, self.dpi);
        let px2 = scale_px(x2, self.dpi);
        let py2 = scale_px(y2, self.dpi);
        unsafe {
            let old = SelectObject(self.hdc, pen);
            let mut pt = Point::default();
            let _ = MoveToEx(self.hdc, px1, py1, &mut pt);
            let _ = LineTo(self.hdc, px2, py2);
            let _ = SelectObject(self.hdc, old);
        }
    }

    fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
        if max_px <= 0 || s.is_empty() {
            return;
        }
        self.wide_buf.clear();
        for ch in s.chars() {
            let clean = if ch.is_control() { ' ' } else { ch };
            let mut tmp = [0u16; 2];
            self.wide_buf.extend_from_slice(clean.encode_utf16(&mut tmp));
        }
        if self.wide_buf.is_empty() {
            return;
        }
        let px = scale_px(x, self.dpi);
        // Logical `y` is X11 baseline; top of glyph box is ~13 logical px above baseline
        let py_top = scale_px(y - 13, self.dpi);
        let clip_rc = Rect {
            left: px,
            top: scale_px(y - 15, self.dpi),
            right: px + scale_dim(max_px, self.dpi),
            bottom: scale_px(y + 6, self.dpi),
        };
        let font = if bold && !self.font_bold.is_null() {
            self.font_bold
        } else {
            self.font_reg
        };
        unsafe {
            let old_font = if !font.is_null() {
                SelectObject(self.hdc, font)
            } else {
                ptr::null_mut()
            };
            let _ = SetTextColor(self.hdc, rgb_to_colorref(rgb));
            let _ = ExtTextOutW(
                self.hdc,
                px,
                py_top,
                ETO_CLIPPED,
                &clip_rc,
                self.wide_buf.as_ptr(),
                self.wide_buf.len() as Uint,
                ptr::null(),
            );
            if !old_font.is_null() {
                let _ = SelectObject(self.hdc, old_font);
            }
        }
    }

    fn char_w(&self) -> i32 {
        8
    }
}

static ACTIVE_HWND: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: Dword) -> Bool {
    if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
        let raw = ACTIVE_HWND.load(Ordering::Acquire);
        if raw != 0 {
            let _ = PostMessageW(raw as Hwnd, WM_CLOSE, 0, 0);
            return 1;
        }
    }
    0
}

struct WinInstanceLock {
    handle: *mut c_void,
}

impl Drop for WinInstanceLock {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn focus_existing_win_window() -> Option<ExistingGuiInstance> {
    let class_name = to_wide(WIN_CLASS_NAME);
    let existing = unsafe { FindWindowW(class_name.as_ptr(), ptr::null()) };
    if existing.is_null() {
        return None;
    }
    let mut pid: Dword = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(existing, &mut pid);
        if IsIconic(existing) != 0 {
            let _ = ShowWindow(existing, SW_RESTORE);
        } else {
            let _ = ShowWindow(existing, SW_SHOW);
        }
        let _ = SetForegroundWindow(existing);
    }
    Some(ExistingGuiInstance {
        pid,
        win: existing as usize as u64,
    })
}

fn try_acquire_win_instance_lock() -> Option<WinInstanceLock> {
    let mutex_name = to_wide(WIN_MUTEX_NAME);
    let handle = unsafe { CreateMutexW(ptr::null_mut(), 0, mutex_name.as_ptr()) };
    if handle.is_null() {
        return Some(WinInstanceLock {
            handle: ptr::null_mut(),
        });
    }
    let already = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
    if already {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(WinInstanceLock { handle })
}

pub fn focus_existing_gui_if_running() -> Option<ExistingGuiInstance> {
    match try_acquire_win_instance_lock() {
        Some(lock) => {
            drop(lock);
            None
        }
        None => Some(
            focus_existing_win_window().unwrap_or(ExistingGuiInstance { pid: 0, win: 0 }),
        ),
    }
}

unsafe extern "system" fn enum_monitors_cb(
    hmon: *mut c_void,
    _hdc: Hdc,
    _rc: *mut Rect,
    data: Lparam,
) -> Bool {
    if data == 0 {
        return 0;
    }
    let out = &mut *(data as *mut Vec<MonitorRect>);
    let mut info = MonitorInfo {
        cb_size: std::mem::size_of::<MonitorInfo>() as Dword,
        rc_monitor: Rect::default(),
        rc_work: Rect::default(),
        dw_flags: 0,
    };
    if GetMonitorInfoW(hmon, &mut info) != 0 {
        let w = info.rc_work.right - info.rc_work.left;
        let h = info.rc_work.bottom - info.rc_work.top;
        if w > 0 && h > 0 {
            out.push(MonitorRect {
                x: info.rc_work.left,
                y: info.rc_work.top,
                w,
                h,
                primary: (info.dw_flags & 1) != 0,
            });
        }
    }
    1
}

fn query_win_monitors() -> Vec<MonitorRect> {
    let mut out = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            enum_monitors_cb,
            (&mut out as *mut Vec<MonitorRect>) as Lparam,
        );
    }
    out
}

struct AppContext {
    st: GuiState,
    hits: Vec<HitBox>,
    dpi: i32,
    logical_h: i32,
    font_reg: Hfont,
    font_bold: Hfont,
    gdi: GdiCache,
    wide_buf: Vec<u16>,
}

impl AppContext {
    fn update_dpi(&mut self, new_dpi: i32) {
        self.destroy_fonts();
        self.dpi = new_dpi.clamp(MIN_DPI, MAX_DPI);
        self.font_reg = make_font(scale_dim(14, self.dpi), FW_NORMAL);
        self.font_bold = make_font(scale_dim(14, self.dpi), FW_BOLD);
    }

    fn destroy_fonts(&mut self) {
        if !self.font_reg.is_null() {
            unsafe {
                let _ = DeleteObject(self.font_reg);
            }
            self.font_reg = ptr::null_mut();
        }
        if !self.font_bold.is_null() {
            unsafe {
                let _ = DeleteObject(self.font_bold);
            }
            self.font_bold = ptr::null_mut();
        }
    }
}

pub fn run_native_win_gui(ctx: RuntimeContext) -> Result<()> {
    let Some(_instance_lock) = try_acquire_win_instance_lock() else {
        let _ = focus_existing_win_window();
        eprintln!("dcue: native Win32 GUI already running; focused existing window.");
        return Ok(());
    };
    enable_dpi_awareness();

    let mut st = GuiState::new(ctx)?;
    st.start_ssh_scan_async(false);

    let init_dpi = query_dpi_for_window(ptr::null_mut());
    let font_reg = make_font(scale_dim(14, init_dpi), FW_NORMAL);
    let font_bold = make_font(scale_dim(14, init_dpi), FW_BOLD);
    let cursor_arrow = unsafe { LoadCursorW(ptr::null_mut(), IDC_ARROW as *const u16) };

    let mut app = Box::new(AppContext {
        st,
        hits: Vec::new(),
        dpi: init_dpi,
        logical_h: INIT_LOGICAL_H,
        font_reg,
        font_bold,
        gdi: GdiCache::new(),
        wide_buf: Vec::with_capacity(256),
    });

    let class_name = to_wide(WIN_CLASS_NAME);
    let title = to_wide("dcue - Project Tree & Storage Map");
    let hinst = unsafe { GetModuleHandleW(ptr::null()) };

    let wc = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as Uint,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfn_wnd_proc: wnd_proc,
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: hinst,
        h_icon: ptr::null_mut(),
        h_cursor: cursor_arrow,
        hbr_background: ptr::null_mut(),
        lpsz_menu_name: ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: ptr::null_mut(),
    };

    if unsafe { RegisterClassExW(&wc) } == 0 {
        app.destroy_fonts();
        app.gdi.clear();
        bail!("RegisterClassExW failed");
    }

    let monitors = query_win_monitors();
    let caller_xy = caller_xy_from_env().or_else(|| {
        let mut pt = Point::default();
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    });
    let target_mon = select_target_monitor(&monitors, caller_xy);
    let (init_x, init_y, init_w, init_h) = match target_mon {
        Some(mon) => {
            let w = scale_dim(INIT_LOGICAL_W, init_dpi).min(mon.w.max(480));
            let h = scale_dim(INIT_LOGICAL_H, init_dpi).min(mon.h.max(360));
            let x = mon.x.saturating_add(((mon.w - w) / 2).max(0));
            let y = mon.y.saturating_add(((mon.h - h) / 2).max(0));
            (x, y, w, h)
        }
        None => (
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale_dim(INIT_LOGICAL_W, init_dpi),
            scale_dim(INIT_LOGICAL_H, init_dpi),
        ),
    };

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            init_x,
            init_y,
            init_w,
            init_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        app.destroy_fonts();
        app.gdi.clear();
        bail!("CreateWindowExW failed");
    }

    let actual_dpi = query_dpi_for_window(hwnd);
    if actual_dpi != app.dpi {
        app.update_dpi(actual_dpi);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                ptr::null_mut(),
                0,
                0,
                scale_dim(INIT_LOGICAL_W, actual_dpi),
                scale_dim(INIT_LOGICAL_H, actual_dpi),
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    let app_ptr = Box::into_raw(app);
    ACTIVE_HWND.store(hwnd as usize, Ordering::Release);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);
        let _ = SetTimer(hwnd, 1, 150, ptr::null_mut());
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        let _ = UpdateWindow(hwnd);
    }

    let mut msg = Msg::default();
    while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    ACTIVE_HWND.store(0, Ordering::Release);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let mut app = Box::from_raw(app_ptr);
        app.destroy_fonts();
        app.gdi.clear();
    }
    Ok(())
}

unsafe extern "system" fn wnd_proc(hwnd: Hwnd, msg: Uint, wp: Wparam, lp: Lparam) -> Lresult {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppContext;
    if ptr.is_null() {
        if msg == WM_CLOSE {
            let _ = DestroyWindow(hwnd);
            return 0;
        }
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return 0;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let app = &mut *ptr;

    match msg {
        WM_ERASEBKGND => 1,
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, 1);
            PostQuitMessage(0);
            0
        }
        0x0113 => {
            // WM_TIMER: poll non-blocking background SSH host discovery
            if app.st.poll_ssh_scan() {
                let _ = InvalidateRect(hwnd, ptr::null(), 0);
            }
            0
        }
        WM_GETMINMAXINFO => {
            if lp != 0 {
                let mmi = &mut *(lp as *mut MinMaxInfo);
                mmi.pt_min_track_size.x = scale_dim(MIN_LOGICAL_W, app.dpi);
                mmi.pt_min_track_size.y = scale_dim(MIN_LOGICAL_H, app.dpi);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DPICHANGED => {
            let new_dpi = ((wp & 0xffff) as i32).clamp(MIN_DPI, MAX_DPI);
            app.update_dpi(new_dpi);
            if lp != 0 {
                let suggested = &*(lp as *const Rect);
                let _ = SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_SIZE => {
            let _ = InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let phys_x = ((lp as i32) & 0xffff) as i16 as i32;
            let phys_y = (((lp as i32) >> 16) & 0xffff) as i16 as i32;
            let mx = unscale_px(phys_x, app.dpi);
            let my = unscale_px(phys_y, app.dpi);
            app.st.search_focused = false;
            let mut action = None;
            for h in app.hits.iter().rev() {
                if h.contains(mx, my) {
                    action = Some(h.action.clone());
                    break;
                }
            }
            if let Some(act) = action {
                ui::apply_hit_action(&mut app.st, act);
            }
            let _ = InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let wheel_delta = ((wp >> 16) as u16) as i16;
            let steps = (wheel_delta as i32 / 120).abs().max(1) as usize;
            if wheel_delta > 0 {
                app.st.scroll_row = app.st.scroll_row.saturating_sub(steps * 3);
            } else if wheel_delta < 0 {
                let next = app.st.scroll_row.saturating_add(steps * 3);
                if next < app.st.rows.len() {
                    app.st.scroll_row = next;
                } else if !app.st.rows.is_empty() {
                    app.st.scroll_row = app.st.rows.len() - 1;
                }
            }
            let _ = InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_KEYDOWN => {
            let key = match wp {
                VK_ESCAPE => Some(GuiKey::Escape),
                VK_RETURN => Some(GuiKey::Return),
                VK_BACK => Some(GuiKey::Backspace),
                VK_LEFT => Some(GuiKey::Left),
                VK_UP => Some(GuiKey::Up),
                VK_RIGHT => Some(GuiKey::Right),
                VK_DOWN => Some(GuiKey::Down),
                VK_PRIOR => Some(GuiKey::PageUp),
                VK_NEXT => Some(GuiKey::PageDown),
                _ => None,
            };
            if let Some(k) = key {
                let (quit, redraw) = ui::apply_key(&mut app.st, k, app.logical_h);
                if quit {
                    let _ = DestroyWindow(hwnd);
                } else if redraw {
                    let _ = InvalidateRect(hwnd, ptr::null(), 0);
                }
            }
            0
        }
        WM_CHAR => {
            if let Some(ch) = u32::try_from(wp).ok().and_then(char::from_u32) {
                if !ch.is_control() {
                    let (quit, redraw) =
                        ui::apply_key(&mut app.st, GuiKey::Char(ch), app.logical_h);
                    if quit {
                        let _ = DestroyWindow(hwnd);
                    } else if redraw {
                        let _ = InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
            }
            0
        }
        WM_PAINT => {
            let mut ps: PaintStruct = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if hdc.is_null() {
                let _ = EndPaint(hwnd, &ps);
                return 0;
            }
            let mut rc = Rect::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let phys_w = rc.right - rc.left;
            let phys_h = rc.bottom - rc.top;
            if phys_w <= 0 || phys_h <= 0 {
                let _ = EndPaint(hwnd, &ps);
                return 0;
            }

            let mem_dc = CreateCompatibleDC(hdc);
            if mem_dc.is_null() {
                let _ = EndPaint(hwnd, &ps);
                return 0;
            }
            let bmp = CreateCompatibleBitmap(hdc, phys_w, phys_h);
            if bmp.is_null() {
                let _ = DeleteDC(mem_dc);
                let _ = EndPaint(hwnd, &ps);
                return 0;
            }
            let old_bmp = SelectObject(mem_dc, bmp);
            let _ = SetBkMode(mem_dc, TRANSPARENT);

            let bg_brush = app.gdi.brush(COL_BG);
            if !bg_brush.is_null() {
                let full_rc = Rect {
                    left: 0,
                    top: 0,
                    right: phys_w,
                    bottom: phys_h,
                };
                let _ = FillRect(mem_dc, &full_rc, bg_brush);
            }

            let log_w = unscale_px(phys_w, app.dpi).max(640);
            let log_h = unscale_px(phys_h, app.dpi).max(420);
            app.logical_h = log_h;

            let new_hits = {
                let mut surf = WinSurface {
                    hdc: mem_dc,
                    dpi: app.dpi,
                    font_reg: app.font_reg,
                    font_bold: app.font_bold,
                    gdi: &mut app.gdi,
                    wide_buf: &mut app.wide_buf,
                };
                let mut canvas = ui::Canvas::new(&mut surf);
                ui::render_frame(&mut canvas, &app.st, log_w, log_h);
                canvas.hits
            };
            app.hits = new_hits;

            let _ = BitBlt(hdc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Renders a single frame offscreen into a 32-bit XRGB (`0xFFRRGGBB`) pixel buffer using Win32
/// GDI ClearType (`CreateDIBSection`) with zero OS windows created (for `--embed` mode).
pub(super) fn render_offscreen_dib(
    st: &GuiState,
    phys_w: u32,
    phys_h: u32,
    scale: f64,
    out_pixels: &mut Vec<u32>,
) -> Option<Vec<HitBox>> {
    let pw = phys_w.clamp(1, 4096) as i32;
    let ph = phys_h.clamp(1, 4096) as i32;
    let s = if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.25, 4.0)
    } else {
        1.0
    };
    let dpi = ((BASE_DPI as f64) * s).round().clamp(MIN_DPI as f64, MAX_DPI as f64) as i32;
    let log_w = ((pw as f64) / s).round().max(1.0) as i32;
    let log_h = ((ph as f64) / s).round().max(1.0) as i32;

    unsafe {
        let mem_dc = CreateCompatibleDC(ptr::null_mut());
        if mem_dc.is_null() {
            return None;
        }
        let bmi = BitmapInfo {
            bmi_header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as Dword,
                bi_width: pw,
                bi_height: -ph, // top-down DIB
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: 0, // BI_RGB
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            bmi_colors: [0],
        };
        let mut bits: *mut c_void = ptr::null_mut();
        let dib = CreateDIBSection(mem_dc, &bmi, 0, &mut bits, ptr::null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            if !dib.is_null() {
                let _ = DeleteObject(dib);
            }
            let _ = DeleteDC(mem_dc);
            return None;
        }
        let old_bmp = SelectObject(mem_dc, dib);
        let _ = SetBkMode(mem_dc, TRANSPARENT);

        let font_px = scale_px(13, dpi).max(11);
        let font_reg = make_font(font_px, FW_NORMAL);
        let font_bold = make_font(font_px, FW_BOLD);
        let mut gdi = GdiCache::new();
        let mut wide_buf = Vec::new();

        let hits = {
            let mut surf = WinSurface {
                hdc: mem_dc,
                dpi,
                font_reg,
                font_bold,
                gdi: &mut gdi,
                wide_buf: &mut wide_buf,
            };
            let mut canvas = ui::Canvas::new(&mut surf);
            ui::render_frame(&mut canvas, st, log_w, log_h);
            canvas.hits
        };

        let _ = GdiFlush();
        let total = (pw as usize) * (ph as usize);
        let src = std::slice::from_raw_parts(bits as *const u32, total);
        out_pixels.clear();
        out_pixels.reserve(total);
        for &px in src {
            out_pixels.push(px | 0xff00_0000);
        }

        gdi.clear();
        if !font_reg.is_null() {
            let _ = DeleteObject(font_reg);
        }
        if !font_bold.is_null() {
            let _ = DeleteObject(font_bold);
        }
        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        Some(hits)
    }
}
