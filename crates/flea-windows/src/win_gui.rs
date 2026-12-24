//! Native Win32 GUI for Obuntu Flea (`obuntu-win-files.exe`).
//!
//! Full Obuntu / Flea 0.6.0 parity:
//! - Reads `~/.config/flea/colors.toml` (hot-reloaded), `config.toml`, `tags.json`, and `plugins/`
//! - Double-buffered flicker-free obsidian rendering with crisp vector icons (zero `[DIR]` ASCII)
//! - Tabs (`Ctrl+T`/`Ctrl+W`), Back/Forward/Up navigation, clickable Breadcrumb bar
//! - 4 Flea view modes: List (`1`), Grid (`2`), Miller Columns (`3`), Dual-Pane (`F3`/`Tab`)
//! - Left Sidebar Rail: Favorites, Live Windows Drives, Color Tags, and live `rail-section` Plugins
//! - Right Quick Look preview pane (`Space`) with text/hex AND inline GDI+ image preview
//! - Shelf staging bar (`S`) for cross-folder Copy/Move
//! - Native right-click context menu with live Flea Protocol v1 `menu-action` plugins
//! - Settings > Plugins drawer (`Ctrl+,`) to inspect & toggle Flea plugins live

use crate::browser::{
    format_date_short, format_size, list_directory, walk_dir_size, BrowserState, FileEntry,
    WalkedSize,
};
use crate::compat::{
    disable_flea_plugin, enable_flea_plugin, flea_plugins_dir, list_flea_plugins, load_flea_tags,
    load_flea_theme, menu_action_matches, query_flea_rail_section, run_flea_menu_action,
    save_flea_tags, FleaConfig, FleaInstalledPlugin, FleaRailRow, FleaViewMode, FLEA_TAG_COLORS,
};
use crate::compat::{flea_config_dir, hex_to_colorref, on_color, Theme};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Mutex, OnceLock};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, FillRect, InvalidateRect, LineTo,
    MoveToEx, RoundRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, HDC, HFONT,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT, BeginPaint, EndPaint,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows_sys::Win32::UI::Shell::{
    SHFileOperationW, ShellExecuteW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FO_DELETE, SHFILEOPSTRUCTW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetClientRect, GetMessageW, KillTimer, PostQuitMessage, RegisterClassW, SetTimer,
    SetWindowTextW, ShowWindow, TrackPopupMenu, TranslateMessage, MF_SEPARATOR, MF_STRING, MSG,
    SW_SHOW, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, WM_CHAR, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_RBUTTONDOWN, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const DWMWA_CAPTION_COLOR_VAL: u32 = 35;
const DWMWA_TEXT_COLOR_VAL: u32 = 36;

const TABBAR_H: i32 = 28;
const TOOLBAR_H: i32 = 36;
const SIDEBAR_W: i32 = 204;
const FOOTER_H: i32 = 24;
const SHELF_H: i32 = 30;
const ROW_H: i32 = 26;
const GRID_CELL_W: i32 = 128;
const GRID_CELL_H: i32 = 96;
const TIMER_FLEA_REFRESH: usize = 7;

#[derive(Clone)]
struct FleaTab {
    browser: BrowserState,
    history_back: Vec<PathBuf>,
    history_fwd: Vec<PathBuf>,
}

impl FleaTab {
    fn new(start: PathBuf, show_hidden: bool, show_preview: bool) -> Self {
        let mut browser = BrowserState::open(start);
        browser.show_hidden = show_hidden;
        browser.show_preview = show_preview;
        browser.reload();
        Self {
            browser,
            history_back: Vec::new(),
            history_fwd: Vec::new(),
        }
    }

    fn navigate_push(&mut self, dir: PathBuf) {
        if dir.is_dir() && dir != self.browser.cwd {
            self.history_back.push(self.browser.cwd.clone());
            self.history_fwd.clear();
            self.browser.navigate(dir);
        }
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.history_back.pop() {
            self.history_fwd.push(self.browser.cwd.clone());
            self.browser.navigate(prev);
        }
    }

    fn go_forward(&mut self) {
        if let Some(next) = self.history_fwd.pop() {
            self.history_back.push(self.browser.cwd.clone());
            self.browser.navigate(next);
        }
    }
}

#[derive(Clone)]
enum HitAction {
    SwitchTab(usize),
    CloseTab(usize),
    NewTab,
    GoBack,
    GoForward,
    GoUp,
    Breadcrumb(PathBuf),
    SetView(FleaViewMode),
    TogglePreview,
    ToggleShelf,
    TogglePluginsDrawer,
    OpenPlace(PathBuf),
    FilterTag(Option<String>),
    OpenRailUri(String),
    ShelfCopyHere,
    ShelfMoveHere,
    ShelfClear,
    TogglePluginEnabled(String),
}

struct RailSectionData {
    title: String,
    rows: Vec<FleaRailRow>,
}

struct GuiApp {
    tabs: Vec<FleaTab>,
    active_tab: usize,
    secondary_pane: BrowserState,
    active_pane: usize, // 0 = left/primary, 1 = right (in Dual mode)
    view_mode: FleaViewMode,
    show_sidebar: bool,
    show_shelf: bool,
    show_plugins_drawer: bool,
    shelf: Vec<PathBuf>,
    tags: BTreeMap<String, String>,
    active_tag_filter: Option<String>,
    plugins: Vec<FleaInstalledPlugin>,
    rail_sections: Vec<RailSectionData>,
    theme: Theme,
    ui_font: String,
    mono_font: String,
    yanked_path: Option<PathBuf>,
    hover_x: i32,
    hover_y: i32,
    hitboxes: Vec<(RECT, HitAction)>,
    list_item_boxes: Vec<(RECT, usize, usize)>, // (rect, pane_idx, entry_idx)
}

impl GuiApp {
    fn cur_tab(&self) -> &FleaTab {
        &self.tabs[self.active_tab.min(self.tabs.len().saturating_sub(1))]
    }

    fn cur_tab_mut(&mut self) -> &mut FleaTab {
        let idx = self.active_tab.min(self.tabs.len().saturating_sub(1));
        &mut self.tabs[idx]
    }

    fn active_browser(&self) -> &BrowserState {
        if self.view_mode == FleaViewMode::Dual && self.active_pane == 1 {
            &self.secondary_pane
        } else {
            &self.cur_tab().browser
        }
    }

    fn active_browser_mut(&mut self) -> &mut BrowserState {
        if self.view_mode == FleaViewMode::Dual && self.active_pane == 1 {
            &mut self.secondary_pane
        } else {
            &mut self.cur_tab_mut().browser
        }
    }

    fn filtered_entries(&self, pane: usize) -> Vec<FileEntry> {
        let b = if pane == 1 && self.view_mode == FleaViewMode::Dual {
            &self.secondary_pane
        } else {
            &self.cur_tab().browser
        };
        if let Some(ref want_tag) = self.active_tag_filter {
            b.filtered
                .iter()
                .filter(|e| {
                    self.tags
                        .get(&e.path.display().to_string())
                        .map(|t| t == want_tag)
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        } else {
            b.filtered.clone()
        }
    }
}

static APP: OnceLock<Mutex<GuiApp>> = OnceLock::new();
static RAIL_CACHE: OnceLock<Mutex<Vec<RailSectionData>>> = OnceLock::new();
static DIR_SIZES: OnceLock<Mutex<HashMap<PathBuf, WalkedSize>>> = OnceLock::new();
static DIR_QUEUED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static DIR_TX: OnceLock<Mutex<mpsc::Sender<PathBuf>>> = OnceLock::new();

fn start_dir_size_worker() {
    let cache = DIR_SIZES.get_or_init(|| Mutex::new(HashMap::new()));
    let _ = DIR_QUEUED.get_or_init(|| Mutex::new(HashSet::new()));
    let (tx, rx) = mpsc::channel::<PathBuf>();
    let _ = DIR_TX.set(Mutex::new(tx));
    let _ = cache;
    std::thread::spawn(move || {
        while let Ok(path) = rx.recv() {
            let walked = walk_dir_size(&path, 35_000);
            if let Some(m) = DIR_SIZES.get() {
                if let Ok(mut map) = m.lock() {
                    map.insert(path, walked);
                }
            }
        }
    });
}

fn request_dir_size(path: &Path) -> Option<WalkedSize> {
    if let Some(m) = DIR_SIZES.get() {
        if let Ok(map) = m.lock() {
            if let Some(&sz) = map.get(path) {
                return Some(sz);
            }
        }
    }
    if let Some(q) = DIR_QUEUED.get() {
        if let Ok(mut set) = q.lock() {
            if set.insert(path.to_path_buf()) {
                if let Some(tx_m) = DIR_TX.get() {
                    if let Ok(tx) = tx_m.lock() {
                        let _ = tx.send(path.to_path_buf());
                    }
                }
            }
        }
    }
    None
}

fn pick_installed_font(preferred: &str, fallback: &str) -> String {
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(la).join(r"Microsoft\Windows\Fonts");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let key = preferred.replace(' ', "").to_ascii_lowercase();
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                if n.contains(&key) {
                    return preferred.to_string();
                }
            }
        }
    }
    fallback.to_string()
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn to_double_null_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0, 0]).collect()
}

fn ctrl_down() -> bool {
    unsafe { (GetKeyState(0x11) as u16 & 0x8000) != 0 }
}

fn point_in(x: i32, y: i32, rc: &RECT) -> bool {
    x >= rc.left && x <= rc.right && y >= rc.top && y <= rc.bottom
}

fn make_font(height: i32, bold: bool, face_name: &str) -> HFONT {
    let face = to_wide(face_name);
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 },
            0,
            0,
            0,
            0,
            0,
            0,
            5,
            0,
            face.as_ptr(),
        )
    }
}

fn fill_round_rect(hdc: HDC, rc: &RECT, radius: i32, fill_hex: &str, border_hex: Option<&str>) {
    unsafe {
        let brush = CreateSolidBrush(hex_to_colorref(fill_hex));
        let pen = match border_hex {
            Some(bh) => CreatePen(PS_SOLID as i32, 1, hex_to_colorref(bh)),
            None => CreatePen(PS_SOLID as i32, 1, hex_to_colorref(fill_hex)),
        };
        let old_b = SelectObject(hdc, brush as _);
        let old_p = SelectObject(hdc, pen as _);
        RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        DeleteObject(brush as _);
        DeleteObject(pen as _);
    }
}

fn draw_line(hdc: HDC, x1: i32, y1: i32, x2: i32, y2: i32, color: u32, width: i32) {
    unsafe {
        let pen = CreatePen(PS_SOLID as i32, width, color);
        let old = SelectObject(hdc, pen as _);
        MoveToEx(hdc, x1, y1, std::ptr::null_mut());
        LineTo(hdc, x2, y2);
        SelectObject(hdc, old);
        DeleteObject(pen as _);
    }
}

/// Crisp vector icons matching Flea 0.6.0 monochrome stroke aesthetic (zero `[DIR]` ASCII).
fn draw_entry_icon(hdc: HDC, x: i32, y: i32, entry: &FileEntry, color_hex: &str, bg_hex: &str) {
    let col = hex_to_colorref(color_hex);
    if entry.is_dir {
        // Minimal clean folder outline (matching Dock.qml / Flea folder glyph)
        let body = RECT {
            left: x,
            top: y + 4,
            right: x + 15,
            bottom: y + 14,
        };
        fill_round_rect(hdc, &body, 3, bg_hex, Some(color_hex));
        let tab = RECT {
            left: x,
            top: y + 2,
            right: x + 7,
            bottom: y + 6,
        };
        fill_round_rect(hdc, &tab, 2, color_hex, Some(color_hex));
    } else if is_image_ext(&entry.path) {
        let box_rc = RECT {
            left: x + 1,
            top: y + 2,
            right: x + 14,
            bottom: y + 14,
        };
        fill_round_rect(hdc, &box_rc, 2, bg_hex, Some(color_hex));
        draw_line(hdc, x + 3, y + 12, x + 6, y + 8, col, 1);
        draw_line(hdc, x + 6, y + 8, x + 9, y + 11, col, 1);
        draw_line(hdc, x + 9, y + 11, x + 12, y + 7, col, 1);
    } else {
        // Clean document icon with folded corner + 2 lines
        let doc = RECT {
            left: x + 2,
            top: y + 1,
            right: x + 13,
            bottom: y + 15,
        };
        fill_round_rect(hdc, &doc, 2, bg_hex, Some(color_hex));
        draw_line(hdc, x + 4, y + 6, x + 11, y + 6, col, 1);
        draw_line(hdc, x + 4, y + 9, x + 10, y + 9, col, 1);
        draw_line(hdc, x + 4, y + 12, x + 8, y + 12, col, 1);
    }
}

fn draw_tag_dot(hdc: HDC, cx: i32, cy: i32, r: i32, color_hex: &str) {
    unsafe {
        let c = hex_to_colorref(color_hex);
        let br = CreateSolidBrush(c);
        let pen = CreatePen(PS_SOLID as i32, 1, c);
        let ob = SelectObject(hdc, br as _);
        let op = SelectObject(hdc, pen as _);
        Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(br as _);
        DeleteObject(pen as _);
    }
}

fn open_path_shell(path: &Path) {
    let p_w = to_wide(&path.display().to_string());
    let op_w = to_wide("open");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op_w.as_ptr(),
            p_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOW,
        );
    }
}

fn open_uri_target(uri: &str) {
    // Convert smb://host/share -> \\host\share for native Windows browsing
    let target = if let Some(rest) = uri.strip_prefix("smb://") {
        format!("\\\\{}", rest.trim_end_matches('/').replace('/', "\\"))
    } else {
        uri.to_string()
    };
    let p_w = to_wide(&target);
    let op_w = to_wide("open");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op_w.as_ptr(),
            p_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOW,
        );
    }
}

fn send_to_recycle_bin(path: &Path) -> bool {
    let from = to_double_null_wide(&path.display().to_string());
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION) as u16;
    unsafe { SHFileOperationW(&mut op) == 0 }
}

fn is_image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "ico"
            )
        })
        .unwrap_or(false)
}

fn is_text_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "txt"
                    | "md"
                    | "toml"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "ini"
                    | "cfg"
                    | "conf"
                    | "log"
                    | "rs"
                    | "py"
                    | "ps1"
                    | "sh"
                    | "csv"
                    | "qml"
            )
        })
        .unwrap_or(false)
}

fn sibling_exe(name: &str) -> PathBuf {
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let cand = dir.join(name);
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(name)
}

fn update_window_title(app: &GuiApp, hwnd: HWND) {
    let title = to_wide(&format!("Flea — {}", app.active_browser().cwd.display()));
    unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
}

fn open_selected(app: &mut GuiApp, hwnd: HWND) {
    let entries = app.filtered_entries(app.active_pane);
    let sel_idx = app.active_browser().selected;
    if let Some(entry) = entries.get(sel_idx).cloned() {
        if entry.is_dir {
            if app.view_mode == FleaViewMode::Dual && app.active_pane == 1 {
                app.secondary_pane.navigate(entry.path);
            } else {
                app.cur_tab_mut().navigate_push(entry.path);
            }
            update_window_title(app, hwnd);
        } else if is_image_ext(&entry.path) {
            if let Ok(cur) = std::env::current_exe() {
                let _ = Command::new(cur).arg("--view").arg(&entry.path).spawn();
            }
        } else if is_text_ext(&entry.path) {
            let _ = Command::new(sibling_exe("obuntu-win-shell.exe"))
                .arg("--notes")
                .arg(&entry.path)
                .spawn();
        } else {
            open_path_shell(&entry.path);
        }
    }
}

fn spawn_rail_plugin_worker() {
    let _ = RAIL_CACHE.set(Mutex::new(Vec::new()));
    std::thread::spawn(|| loop {
        let plugins = list_flea_plugins(&flea_plugins_dir());
        let mut sections = Vec::new();
        for p in plugins {
            if !p.enabled {
                continue;
            }
            if let Some(ref rs) = p.manifest.rail_section {
                if let Ok(rows) = query_flea_rail_section(&p) {
                    if !rows.is_empty() {
                        sections.push(RailSectionData {
                            title: rs.title.clone(),
                            rows,
                        });
                    }
                }
            }
        }
        if let Some(lock) = RAIL_CACHE.get() {
            if let Ok(mut guard) = lock.lock() {
                *guard = sections;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(30));
    });
}

fn draw_inline_image_preview(hdc: HDC, path: &Path, area: &RECT) -> bool {
    let dll = unsafe { LoadLibraryW(to_wide("gdiplus.dll").as_ptr()) };
    if dll.is_null() {
        return false;
    }
    macro_rules! sym {
        ($name:expr, $ty:ty) => {{
            match unsafe { GetProcAddress(dll, concat!($name, "\0").as_ptr()) } {
                Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                None => return false,
            }
        }};
    }
    let startup = sym!("GdiplusStartup", FnGdiplusStartup);
    let shutdown = sym!("GdiplusShutdown", FnGdiplusShutdown);
    let create_from_hdc = sym!("GdipCreateFromHDC", FnGdipCreateFromHDC);
    let delete_graphics = sym!("GdipDeleteGraphics", FnGdipDeleteGraphics);
    let load_image = sym!("GdipLoadImageFromFile", FnGdipLoadImageFromFile);
    let dispose_image = sym!("GdipDisposeImage", FnGdipDisposeImage);
    let get_w = sym!("GdipGetImageWidth", FnGdipGetImageWidth);
    let get_h = sym!("GdipGetImageHeight", FnGdipGetImageHeight);
    let draw_rect = sym!("GdipDrawImageRectI", FnGdipDrawImageRectI);

    let mut token: usize = 0;
    let input = GdiplusStartupInput {
        gdiplus_version: 1,
        debug_event_callback: 0,
        suppress_background_thread: 0,
        suppress_external_codecs: 0,
    };
    if unsafe { startup(&mut token, &input, std::ptr::null_mut()) } != 0 {
        return false;
    }
    let mut image: *mut std::ffi::c_void = std::ptr::null_mut();
    let pw = to_wide(&path.display().to_string());
    let mut ok = false;
    if unsafe { load_image(pw.as_ptr(), &mut image) } == 0 && !image.is_null() {
        let mut iw = 0u32;
        let mut ih = 0u32;
        unsafe {
            get_w(image, &mut iw);
            get_h(image, &mut ih);
        }
        if iw > 0 && ih > 0 {
            let aw = (area.right - area.left).max(1) as f64;
            let ah = (area.bottom - area.top).max(1) as f64;
            let scale = (aw / iw as f64).min(ah / ih as f64).min(1.0);
            let dw = ((iw as f64 * scale) as i32).max(1);
            let dh = ((ih as f64 * scale) as i32).max(1);
            let dx = area.left + ((area.right - area.left) - dw) / 2;
            let dy = area.top + ((area.bottom - area.top) - dh) / 2;
            let mut gfx: *mut std::ffi::c_void = std::ptr::null_mut();
            if unsafe { create_from_hdc(hdc, &mut gfx) } == 0 && !gfx.is_null() {
                unsafe {
                    draw_rect(gfx, image, dx, dy, dw, dh);
                    delete_graphics(gfx);
                }
                ok = true;
            }
        }
        unsafe { dispose_image(image) };
    }
    unsafe { shutdown(token) };
    ok
}

fn show_context_menu(hwnd: HWND, client_x: i32, client_y: i32) {
    let mut pt = POINT {
        x: client_x,
        y: client_y,
    };
    unsafe { ClientToScreen(hwnd, &mut pt) };

    let (selected_entry, plugin_actions): (Option<FileEntry>, Vec<(FleaInstalledPlugin, String, String)>) = {
        let Some(lock) = APP.get() else { return };
        let Ok(app) = lock.lock() else { return };
        let entries = app.filtered_entries(app.active_pane);
        let sel = entries.get(app.active_browser().selected).cloned();
        let mut acts = Vec::new();
        if let Some(ref e) = sel {
            let sel_vec = vec![(e.path.clone(), e.is_dir)];
            for p in &app.plugins {
                if !p.enabled {
                    continue;
                }
                for ma in &p.manifest.menu_actions {
                    if menu_action_matches(&ma.when, &sel_vec) {
                        acts.push((p.clone(), ma.id.clone(), ma.label.clone()));
                    }
                }
            }
        }
        (sel, acts)
    };

    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let add = |id: usize, label: &str| {
            let w = to_wide(label);
            AppendMenuW(menu, MF_STRING, id, w.as_ptr());
        };
        let sep = || {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        };

        if selected_entry.is_some() {
            add(1, "Open");
            add(2, "Copy");
            add(4, "Add to Shelf");
            sep();
            add(10, "Tag: Red");
            add(11, "Tag: Orange");
            add(12, "Tag: Yellow");
            add(13, "Tag: Green");
            add(14, "Tag: Blue");
            add(15, "Tag: Purple");
            add(16, "Clear Tag");
            sep();
        }
        add(3, "Paste Here");
        add(5, "New Folder");
        add(6, "Open Terminal Here");
        if selected_entry.is_some() {
            sep();
            add(7, "Move to Recycle Bin");
        }
        if !plugin_actions.is_empty() {
            sep();
            for (i, (_, _, label)) in plugin_actions.iter().enumerate() {
                add(100 + i, &format!("Plugin: {label}"));
            }
        }

        let chosen = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as usize;
        DestroyMenu(menu);

        if chosen == 0 {
            return;
        }
        if let Some(lock) = APP.get() {
            if let Ok(mut app) = lock.lock() {
                match chosen {
                    1 => open_selected(&mut app, hwnd),
                    2 => {
                        if let Some(e) = selected_entry {
                            app.active_browser_mut().status_msg = format!("Copied: {}", e.name);
                            app.yanked_path = Some(e.path);
                        }
                    }
                    3 => {
                        if let Some(src) = app.yanked_path.clone() {
                            if let Err(err) = app.active_browser_mut().copy_item_to_cwd(&src) {
                                app.active_browser_mut().status_msg = err;
                            }
                        }
                    }
                    4 => {
                        if let Some(e) = selected_entry {
                            if !app.shelf.contains(&e.path) {
                                app.shelf.push(e.path);
                            }
                            app.show_shelf = true;
                            app.active_browser_mut().status_msg =
                                format!("Staged on Shelf ({} items)", app.shelf.len());
                        }
                    }
                    5 => {
                        if let Err(err) = app.active_browser_mut().create_new_folder() {
                            app.active_browser_mut().status_msg = err;
                        }
                    }
                    6 => {
                        let cwd = app.active_browser().cwd.clone();
                        if Command::new("wt.exe")
                            .args(["-d", &cwd.display().to_string()])
                            .spawn()
                            .is_err()
                        {
                            let _ = Command::new("powershell.exe").current_dir(&cwd).spawn();
                        }
                    }
                    7 => {
                        if let Some(e) = selected_entry {
                            if send_to_recycle_bin(&e.path) {
                                app.active_browser_mut().reload();
                                app.active_browser_mut().status_msg = format!("Recycled {}", e.name);
                            }
                        }
                    }
                    10..=16 => {
                        if let Some(e) = selected_entry {
                            let key = e.path.display().to_string();
                            if chosen == 16 {
                                app.tags.remove(&key);
                            } else if let Some((tag_name, _)) = FLEA_TAG_COLORS.get(chosen - 10) {
                                app.tags.insert(key, (*tag_name).into());
                            }
                            let _ = save_flea_tags(&flea_config_dir(), &app.tags);
                        }
                    }
                    id if id >= 100 => {
                        if let (Some(e), Some((plugin, action_id, _))) =
                            (selected_entry, plugin_actions.get(id - 100))
                        {
                            match run_flea_menu_action(plugin, action_id, &[e.path]) {
                                Ok(msg) => app.active_browser_mut().status_msg = msg,
                                Err(err) => app.active_browser_mut().status_msg = format!("Plugin error: {err}"),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

fn draw_pane_entries(
    hdc: HDC,
    app: &mut GuiApp,
    pane_idx: usize,
    area: RECT,
    font_ui: HFONT,
    font_sm: HFONT,
) {
    let c = app.theme.colors.clone();
    let entries = app.filtered_entries(pane_idx);
    let is_active_pane = app.view_mode != FleaViewMode::Dual || app.active_pane == pane_idx;
    let (selected, scroll_init) = if pane_idx == 1 && app.view_mode == FleaViewMode::Dual {
        (app.secondary_pane.selected, app.secondary_pane.scroll)
    } else {
        (app.cur_tab().browser.selected, app.cur_tab().browser.scroll)
    };

    if app.view_mode == FleaViewMode::Grid {
        let cols = ((area.right - area.left - 16) / GRID_CELL_W).max(1) as usize;
        let vis_rows = ((area.bottom - area.top - 12) / GRID_CELL_H).max(1) as usize;
        let scroll = scroll_init;
        let start = scroll * cols;
        for (i, entry) in entries.iter().skip(start).take(cols * vis_rows).enumerate() {
            let idx = start + i;
            let col = i % cols;
            let row = i / cols;
            let cx = area.left + 8 + (col as i32) * GRID_CELL_W;
            let cy = area.top + 8 + (row as i32) * GRID_CELL_H;
            let card = RECT {
                left: cx,
                top: cy,
                right: cx + GRID_CELL_W - 8,
                bottom: cy + GRID_CELL_H - 8,
            };
            let hovered = point_in(app.hover_x, app.hover_y, &card);
            let sel = is_active_pane && idx == selected;
            if sel {
                fill_round_rect(hdc, &card, 6, &c.surface, Some(&c.accent));
            } else if hovered {
                fill_round_rect(hdc, &card, 6, &c.surface, Some(&c.border));
            }
            let icon_col = if entry.is_dir { &c.accent } else { &c.fg };
            draw_entry_icon(
                hdc,
                card.left + (card.right - card.left) / 2 - 8,
                card.top + 18,
                entry,
                icon_col,
                if sel || hovered { &c.surface } else { &c.bg },
            );
            if let Some(tag_name) = app.tags.get(&entry.path.display().to_string()) {
                if let Some((_, hex)) = FLEA_TAG_COLORS.iter().find(|(n, _)| *n == tag_name) {
                    draw_tag_dot(hdc, card.right - 10, card.top + 10, 4, hex);
                }
            }
            unsafe {
                SelectObject(hdc, font_sm as _);
                SetTextColor(hdc, hex_to_colorref(if sel { &c.fg } else { &c.muted }));
                let mut trc = RECT {
                    left: card.left + 4,
                    top: card.top + 48,
                    right: card.right - 4,
                    bottom: card.bottom - 4,
                };
                let nw = to_wide(&entry.name);
                DrawTextW(
                    hdc,
                    nw.as_ptr(),
                    -1,
                    &mut trc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
            app.list_item_boxes.push((card, pane_idx, idx));
        }
        return;
    }

    // List (or Dual-pane list, or active column in Columns view) — exact Flea columns: Name | Size | Modified
    let hdr_h = 24;
    let show_date = (area.right - area.left) >= 420;
    let date_w = if show_date { 116 } else { 0 };
    let size_w = 84;
    let hdr_rc = RECT {
        left: area.left + 6,
        top: area.top + 2,
        right: area.right - 6,
        bottom: area.top + 2 + hdr_h,
    };
    unsafe {
        let hbg = CreateSolidBrush(hex_to_colorref(&c.surface));
        FillRect(hdc, &hdr_rc, hbg);
        DeleteObject(hbg as _);
        let pen = CreatePen(PS_SOLID as i32, 1, hex_to_colorref(&c.border));
        let old_p = SelectObject(hdc, pen as _);
        MoveToEx(hdc, hdr_rc.left, hdr_rc.bottom - 1, std::ptr::null_mut());
        LineTo(hdc, hdr_rc.right, hdr_rc.bottom - 1);
        SelectObject(hdc, old_p);
        DeleteObject(pen as _);

        SelectObject(hdc, font_sm as _);
        SetTextColor(hdc, hex_to_colorref(&c.muted));
        let mut h_name = RECT {
            left: hdr_rc.left + 30,
            top: hdr_rc.top,
            right: hdr_rc.right - date_w - size_w - 14,
            bottom: hdr_rc.bottom,
        };
        let nw = to_wide("Name");
        DrawTextW(hdc, nw.as_ptr(), -1, &mut h_name, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

        let mut h_size = RECT {
            left: hdr_rc.right - date_w - size_w - 8,
            top: hdr_rc.top,
            right: hdr_rc.right - date_w - 10,
            bottom: hdr_rc.bottom,
        };
        let sw = to_wide("Size");
        DrawTextW(hdc, sw.as_ptr(), -1, &mut h_size, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

        if show_date {
            let mut h_mod = RECT {
                left: hdr_rc.right - date_w - 4,
                top: hdr_rc.top,
                right: hdr_rc.right - 8,
                bottom: hdr_rc.bottom,
            };
            let mw = to_wide("Modified");
            DrawTextW(hdc, mw.as_ptr(), -1, &mut h_mod, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        }
    }

    let list_top = hdr_rc.bottom + 2;
    let visible_rows = ((area.bottom - list_top - 4) / ROW_H).max(1) as usize;
    let mut scroll = scroll_init;
    if selected >= scroll + visible_rows {
        scroll = selected + 1 - visible_rows;
        if pane_idx == 1 && app.view_mode == FleaViewMode::Dual {
            app.secondary_pane.scroll = scroll;
        } else {
            app.cur_tab_mut().browser.scroll = scroll;
        }
    }

    let mut ly = list_top;
    for (offset, entry) in entries.iter().skip(scroll).take(visible_rows).enumerate() {
        let idx = scroll + offset;
        let sel = is_active_pane && idx == selected;
        let rrc = RECT {
            left: area.left + 6,
            top: ly,
            right: area.right - 6,
            bottom: ly + ROW_H - 2,
        };
        let hovered = point_in(app.hover_x, app.hover_y, &rrc);
        let row_bg = if sel {
            fill_round_rect(hdc, &rrc, 5, &c.surface, None);
            // Clean 2px left accent bar (Obuntu / Flea signature)
            let bar = RECT {
                left: rrc.left,
                top: rrc.top + 3,
                right: rrc.left + 2,
                bottom: rrc.bottom - 3,
            };
            unsafe {
                let ab = CreateSolidBrush(hex_to_colorref(&c.accent));
                FillRect(hdc, &bar, ab);
                DeleteObject(ab as _);
            }
            c.surface.as_str()
        } else if hovered {
            fill_round_rect(hdc, &rrc, 5, &c.surface, None);
            c.surface.as_str()
        } else {
            c.bg.as_str()
        };

        let icon_col = if sel {
            &c.accent
        } else if entry.is_dir {
            &c.cyan
        } else {
            &c.muted
        };
        draw_entry_icon(hdc, rrc.left + 8, rrc.top + 4, entry, icon_col, row_bg);

        let mut text_left = rrc.left + 30;
        if let Some(tag_name) = app.tags.get(&entry.path.display().to_string()) {
            if let Some((_, hex)) = FLEA_TAG_COLORS.iter().find(|(n, _)| *n == tag_name) {
                draw_tag_dot(hdc, text_left + 4, (rrc.top + rrc.bottom) / 2, 4, hex);
                text_left += 14;
            }
        }

        // Exact Flea Row.qml sizeText(): file bytes, folder walked size (or `>` partial), or `·` while walking
        let size_label = if entry.is_dir {
            match request_dir_size(&entry.path) {
                None => "\u{00B7}".to_string(),
                Some(ws) if ws.partial && ws.bytes == 0 => "--".to_string(),
                Some(ws) if ws.partial => format!(">{}", format_size(ws.bytes)),
                Some(ws) => format_size(ws.bytes),
            }
        } else {
            format_size(entry.size_bytes)
        };

        unsafe {
            SelectObject(hdc, font_ui as _);
            SetTextColor(hdc, hex_to_colorref(&c.fg));
            let mut nrc = RECT {
                left: text_left,
                top: rrc.top,
                right: rrc.right - date_w - size_w - 14,
                bottom: rrc.bottom,
            };
            let nw = to_wide(&entry.name);
            DrawTextW(
                hdc,
                nw.as_ptr(),
                -1,
                &mut nrc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            SelectObject(hdc, font_sm as _);
            SetTextColor(
                hdc,
                hex_to_colorref(if sel { &c.fg } else { &c.muted }),
            );
            let mut src = RECT {
                left: rrc.right - date_w - size_w - 8,
                top: rrc.top,
                right: rrc.right - date_w - 10,
                bottom: rrc.bottom,
            };
            let sw = to_wide(&size_label);
            DrawTextW(
                hdc,
                sw.as_ptr(),
                -1,
                &mut src,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            if show_date {
                let mut mrc = RECT {
                    left: rrc.right - date_w - 4,
                    top: rrc.top,
                    right: rrc.right - 8,
                    bottom: rrc.bottom,
                };
                let mw = to_wide(&format_date_short(entry.modified_unix));
                DrawTextW(
                    hdc,
                    mw.as_ptr(),
                    -1,
                    &mut mrc,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
        }
        app.list_item_boxes.push((rrc, pane_idx, idx));
        ly += ROW_H;
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1, // Double-buffered paint prevents flicker
        WM_TIMER => {
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    app.theme = load_flea_theme();
                    app.plugins = list_flea_plugins(&flea_plugins_dir());
                    if let Some(rl) = RAIL_CACHE.get() {
                        if let Ok(guard) = rl.lock() {
                            app.rail_sections = guard
                                .iter()
                                .map(|s| RailSectionData {
                                    title: s.title.clone(),
                                    rows: s.rows.clone(),
                                })
                                .collect();
                        }
                    }
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    app.hover_x = x;
                    app.hover_y = y;
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as u16) as i16;
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    let len = app.filtered_entries(app.active_pane).len();
                    let b = app.active_browser_mut();
                    if delta < 0 && b.selected + 1 < len {
                        b.selected = (b.selected + 3).min(len - 1);
                    } else if delta > 0 {
                        b.selected = b.selected.saturating_sub(3);
                    }
                    if b.selected < b.scroll {
                        b.scroll = b.selected;
                    }
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_RBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    for (rc, pane, idx) in app.list_item_boxes.clone() {
                        if point_in(x, y, &rc) {
                            app.active_pane = pane;
                            app.active_browser_mut().selected = idx;
                            break;
                        }
                    }
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            show_context_menu(hwnd, x, y);
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut hit_act = None;
            let mut hit_item = None;
            if let Some(lock) = APP.get() {
                if let Ok(app) = lock.lock() {
                    for (rc, act) in &app.hitboxes {
                        if point_in(x, y, rc) {
                            hit_act = Some(act.clone());
                            break;
                        }
                    }
                    if hit_act.is_none() {
                        for (rc, pane, idx) in &app.list_item_boxes {
                            if point_in(x, y, rc) {
                                hit_item = Some((*pane, *idx));
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    if let Some(act) = hit_act {
                        match act {
                            HitAction::SwitchTab(i) => {
                                if i < app.tabs.len() {
                                    app.active_tab = i;
                                    update_window_title(&app, hwnd);
                                }
                            }
                            HitAction::CloseTab(i) => {
                                if app.tabs.len() > 1 && i < app.tabs.len() {
                                    app.tabs.remove(i);
                                    if app.active_tab >= app.tabs.len() {
                                        app.active_tab = app.tabs.len() - 1;
                                    }
                                    update_window_title(&app, hwnd);
                                }
                            }
                            HitAction::NewTab => {
                                let cwd = app.cur_tab().browser.cwd.clone();
                                let sh = app.cur_tab().browser.show_hidden;
                                let sp = app.cur_tab().browser.show_preview;
                                app.tabs.push(FleaTab::new(cwd, sh, sp));
                                app.active_tab = app.tabs.len() - 1;
                            }
                            HitAction::GoBack => {
                                app.cur_tab_mut().go_back();
                                update_window_title(&app, hwnd);
                            }
                            HitAction::GoForward => {
                                app.cur_tab_mut().go_forward();
                                update_window_title(&app, hwnd);
                            }
                            HitAction::GoUp => {
                                if let Some(parent) = app.active_browser().cwd.parent().map(Path::to_path_buf) {
                                    if app.view_mode == FleaViewMode::Dual && app.active_pane == 1 {
                                        app.secondary_pane.navigate(parent);
                                    } else {
                                        app.cur_tab_mut().navigate_push(parent);
                                    }
                                    update_window_title(&app, hwnd);
                                }
                            }
                            HitAction::Breadcrumb(p) | HitAction::OpenPlace(p) => {
                                app.active_tag_filter = None;
                                if app.view_mode == FleaViewMode::Dual && app.active_pane == 1 {
                                    app.secondary_pane.navigate(p);
                                } else {
                                    app.cur_tab_mut().navigate_push(p);
                                }
                                update_window_title(&app, hwnd);
                            }
                            HitAction::SetView(vm) => {
                                app.view_mode = vm;
                                if vm != FleaViewMode::Dual {
                                    app.active_pane = 0;
                                }
                            }
                            HitAction::TogglePreview => {
                                let cur = app.cur_tab().browser.show_preview;
                                app.cur_tab_mut().browser.show_preview = !cur;
                            }
                            HitAction::ToggleShelf => {
                                app.show_shelf = !app.show_shelf;
                            }
                            HitAction::TogglePluginsDrawer => {
                                app.show_plugins_drawer = !app.show_plugins_drawer;
                                app.plugins = list_flea_plugins(&flea_plugins_dir());
                            }
                            HitAction::FilterTag(tag) => {
                                if app.active_tag_filter == tag {
                                    app.active_tag_filter = None;
                                } else {
                                    app.active_tag_filter = tag;
                                }
                                app.active_browser_mut().selected = 0;
                                app.active_browser_mut().scroll = 0;
                            }
                            HitAction::OpenRailUri(uri) => {
                                open_uri_target(&uri);
                                app.active_browser_mut().status_msg = format!("Opening {uri}");
                            }
                            HitAction::ShelfCopyHere => {
                                let items = app.shelf.clone();
                                let mut copied = 0usize;
                                for src in items {
                                    if app.active_browser_mut().copy_item_to_cwd(&src).is_ok() {
                                        copied += 1;
                                    }
                                }
                                app.active_browser_mut().status_msg =
                                    format!("Copied {copied} shelf item(s)");
                            }
                            HitAction::ShelfMoveHere => {
                                let items = std::mem::take(&mut app.shelf);
                                let cwd = app.active_browser().cwd.clone();
                                let mut moved = 0usize;
                                for src in items {
                                    if let Some(fname) = src.file_name() {
                                        let dst = cwd.join(fname);
                                        if std::fs::rename(&src, &dst).is_ok() {
                                            moved += 1;
                                        } else if app.active_browser_mut().copy_item_to_cwd(&src).is_ok() {
                                            let _ = send_to_recycle_bin(&src);
                                            moved += 1;
                                        }
                                    }
                                }
                                app.active_browser_mut().reload();
                                app.active_browser_mut().status_msg =
                                    format!("Moved {moved} shelf item(s)");
                            }
                            HitAction::ShelfClear => {
                                app.shelf.clear();
                                app.active_browser_mut().status_msg = "Shelf cleared".into();
                            }
                            HitAction::TogglePluginEnabled(id) => {
                                let store = flea_plugins_dir();
                                let cur_enabled = app
                                    .plugins
                                    .iter()
                                    .find(|p| p.manifest.id == id)
                                    .map(|p| p.enabled)
                                    .unwrap_or(false);
                                if cur_enabled {
                                    let _ = disable_flea_plugin(&store, &id);
                                } else {
                                    let _ = enable_flea_plugin(&store, &id);
                                }
                                app.plugins = list_flea_plugins(&store);
                            }
                        }
                    } else if let Some((pane, idx)) = hit_item {
                        app.active_pane = pane;
                        app.active_browser_mut().selected = idx;
                        if msg == WM_LBUTTONDBLCLK {
                            open_selected(&mut app, hwnd);
                        }
                    }
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u32;
            let ctrl = ctrl_down();
            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    if app.active_browser().filter_mode {
                        match vk {
                            0x1B => {
                                let b = app.active_browser_mut();
                                b.filter_mode = false;
                                b.filter.clear();
                                b.apply_filter();
                            }
                            0x0D => {
                                app.active_browser_mut().filter_mode = false;
                            }
                            0x08 => {
                                let b = app.active_browser_mut();
                                b.filter.pop();
                                b.apply_filter();
                            }
                            _ => {}
                        }
                    } else if ctrl {
                        match vk {
                            0x54 => {
                                // Ctrl+T: New Tab
                                let cwd = app.cur_tab().browser.cwd.clone();
                                let sh = app.cur_tab().browser.show_hidden;
                                let sp = app.cur_tab().browser.show_preview;
                                app.tabs.push(FleaTab::new(cwd, sh, sp));
                                app.active_tab = app.tabs.len() - 1;
                            }
                            0x57 => {
                                // Ctrl+W: Close Tab
                                if app.tabs.len() > 1 {
                                    let idx = app.active_tab;
                                    app.tabs.remove(idx);
                                    if app.active_tab >= app.tabs.len() {
                                        app.active_tab = app.tabs.len() - 1;
                                    }
                                    update_window_title(&app, hwnd);
                                }
                            }
                            0x46 => {
                                // Ctrl+F: Filter
                                let b = app.active_browser_mut();
                                b.filter_mode = true;
                                b.filter.clear();
                            }
                            0xBC => {
                                // Ctrl+,: Settings > Plugins drawer
                                app.show_plugins_drawer = !app.show_plugins_drawer;
                                app.plugins = list_flea_plugins(&flea_plugins_dir());
                            }
                            0x31..=0x36 => {
                                // Ctrl+1..6: Quick Color Tag
                                let entries = app.filtered_entries(app.active_pane);
                                let sel = app.active_browser().selected;
                                if let Some(e) = entries.get(sel) {
                                    if let Some((tag_name, _)) = FLEA_TAG_COLORS.get((vk - 0x31) as usize) {
                                        let key = e.path.display().to_string();
                                        if app.tags.get(&key).map(|t| t.as_str()) == Some(*tag_name) {
                                            app.tags.remove(&key);
                                        } else {
                                            app.tags.insert(key, (*tag_name).into());
                                        }
                                        let _ = save_flea_tags(&flea_config_dir(), &app.tags);
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else {
                        let len = app.filtered_entries(app.active_pane).len();
                        match vk {
                            0x1B => {
                                app.show_plugins_drawer = false;
                                app.active_tag_filter = None;
                            }
                            0x31 => {
                                app.view_mode = FleaViewMode::List;
                                app.active_pane = 0;
                            }
                            0x32 => {
                                app.view_mode = FleaViewMode::Grid;
                                app.active_pane = 0;
                            }
                            0x33 => {
                                app.view_mode = FleaViewMode::Columns;
                                app.active_pane = 0;
                            }
                            0x72 => {
                                // F3: Dual-Pane toggle
                                app.view_mode = if app.view_mode == FleaViewMode::Dual {
                                    app.active_pane = 0;
                                    FleaViewMode::List
                                } else {
                                    FleaViewMode::Dual
                                };
                            }
                            0x09 if app.view_mode == FleaViewMode::Dual => {
                                // Tab: switch active pane in Dual-Pane mode
                                app.active_pane = 1 - app.active_pane;
                                update_window_title(&app, hwnd);
                            }
                            0x74 if app.view_mode == FleaViewMode::Dual => {
                                // F5: copy selected item to opposite pane
                                let entries = app.filtered_entries(app.active_pane);
                                let sel = app.active_browser().selected;
                                if let Some(entry) = entries.get(sel).cloned() {
                                    let res = if app.active_pane == 0 {
                                        app.secondary_pane.copy_item_to_cwd(&entry.path)
                                    } else {
                                        app.cur_tab_mut().browser.copy_item_to_cwd(&entry.path)
                                    };
                                    if let Err(err) = res {
                                        app.active_browser_mut().status_msg = err;
                                    }
                                }
                            }
                            0x26 | 0x4B => {
                                let b = app.active_browser_mut();
                                b.selected = b.selected.saturating_sub(1);
                                if b.selected < b.scroll {
                                    b.scroll = b.selected;
                                }
                            }
                            0x28 | 0x4A => {
                                let b = app.active_browser_mut();
                                if b.selected + 1 < len {
                                    b.selected += 1;
                                }
                            }
                            0x0D => open_selected(&mut app, hwnd),
                            0x08 => {
                                if let Some(parent) = app.active_browser().cwd.parent().map(Path::to_path_buf) {
                                    if app.view_mode == FleaViewMode::Dual && app.active_pane == 1 {
                                        app.secondary_pane.navigate(parent);
                                    } else {
                                        app.cur_tab_mut().navigate_push(parent);
                                    }
                                    update_window_title(&app, hwnd);
                                }
                            }
                            0x20 => {
                                let cur = app.cur_tab().browser.show_preview;
                                app.cur_tab_mut().browser.show_preview = !cur;
                            }
                            0x53 => {
                                // S: Stage selected item to Shelf
                                let entries = app.filtered_entries(app.active_pane);
                                let sel = app.active_browser().selected;
                                if let Some(e) = entries.get(sel) {
                                    if !app.shelf.contains(&e.path) {
                                        app.shelf.push(e.path.clone());
                                    }
                                    app.show_shelf = true;
                                    app.active_browser_mut().status_msg =
                                        format!("Staged '{}' on Shelf ({})", e.name, app.shelf.len());
                                }
                            }
                            0x48 => {
                                let b = app.active_browser_mut();
                                b.show_hidden = !b.show_hidden;
                                b.reload();
                            }
                            0x52 => {
                                app.active_browser_mut().reload();
                            }
                            0x4E => {
                                if let Err(e) = app.active_browser_mut().create_new_folder() {
                                    app.active_browser_mut().status_msg = e;
                                }
                            }
                            0x43 => {
                                let entries = app.filtered_entries(app.active_pane);
                                let sel = app.active_browser().selected;
                                if let Some(entry) = entries.get(sel).cloned() {
                                    app.active_browser_mut().status_msg = format!("Copied: {}", entry.name);
                                    app.yanked_path = Some(entry.path);
                                }
                            }
                            0x50 => {
                                if let Some(src) = app.yanked_path.clone() {
                                    if let Err(e) = app.active_browser_mut().copy_item_to_cwd(&src) {
                                        app.active_browser_mut().status_msg = e;
                                    }
                                }
                            }
                            0x54 => {
                                let cwd = app.active_browser().cwd.clone();
                                if Command::new("wt.exe")
                                    .args(["-d", &cwd.display().to_string()])
                                    .spawn()
                                    .is_err()
                                {
                                    let _ = Command::new("powershell.exe").current_dir(&cwd).spawn();
                                }
                            }
                            0x2E => {
                                let entries = app.filtered_entries(app.active_pane);
                                let sel = app.active_browser().selected;
                                if let Some(entry) = entries.get(sel).cloned() {
                                    if send_to_recycle_bin(&entry.path) {
                                        app.active_browser_mut().reload();
                                        app.active_browser_mut().status_msg =
                                            format!("Recycled {}", entry.name);
                                    }
                                }
                            }
                            0xBF => {
                                let b = app.active_browser_mut();
                                b.filter_mode = true;
                                b.filter.clear();
                            }
                            _ => {}
                        }
                    }
                }
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam as u32) {
                if !ch.is_control() {
                    if let Some(lock) = APP.get() {
                        if let Ok(mut app) = lock.lock() {
                            if app.active_browser().filter_mode && ch != '/' {
                                let b = app.active_browser_mut();
                                b.filter.push(ch);
                                b.apply_filter();
                                InvalidateRect(hwnd, std::ptr::null(), 0);
                            }
                        }
                    }
                }
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let real_hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 1180,
                bottom: 720,
            };
            GetClientRect(hwnd, &mut rc);
            let w = (rc.right - rc.left).max(1);
            let h = (rc.bottom - rc.top).max(1);

            // Double-buffered offscreen DC for zero-flicker Flea rendering
            let hdc = CreateCompatibleDC(real_hdc);
            let bmp = CreateCompatibleBitmap(real_hdc, w, h);
            let old_bmp = SelectObject(hdc, bmp as _);

            if let Some(lock) = APP.get() {
                if let Ok(mut app) = lock.lock() {
                    let c = app.theme.colors.clone();
                    app.hitboxes.clear();
                    app.list_item_boxes.clear();

                    let bg_brush = CreateSolidBrush(hex_to_colorref(&c.bg));
                    let surf_brush = CreateSolidBrush(hex_to_colorref(&c.surface));
                    let border_brush = CreateSolidBrush(hex_to_colorref(&c.border));
                    let accent_brush = CreateSolidBrush(hex_to_colorref(&c.accent));

                    FillRect(hdc, &rc, bg_brush);
                    SetBkMode(hdc, TRANSPARENT as i32);

                    let font_ui = make_font(13, false, &app.ui_font);
                    let font_bold = make_font(12, true, &app.ui_font);
                    let font_sm = make_font(11, false, &app.ui_font);
                    let font_mono = make_font(12, false, &app.mono_font);

                    // ---- 1. TAB BAR ----
                    let tab_rc = RECT { left: 0, top: 0, right: w, bottom: TABBAR_H };
                    FillRect(hdc, &tab_rc, surf_brush);
                    let mut tx = 8;
                    let tab_names: Vec<String> = app
                        .tabs
                        .iter()
                        .map(|tab| {
                            tab.browser
                                .cwd
                                .file_name()
                                .and_then(|s| s.to_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| tab.browser.cwd.display().to_string())
                        })
                        .collect();
                    let tab_count = tab_names.len();
                    for (i, name) in tab_names.iter().enumerate() {
                        let is_act = i == app.active_tab;
                        let tw = 152;
                        let trc = RECT { left: tx, top: 3, right: tx + tw, bottom: TABBAR_H };
                        if is_act {
                            fill_round_rect(hdc, &trc, 4, &c.bg, Some(&c.border));
                            let uline = RECT { left: trc.left + 8, top: TABBAR_H - 2, right: trc.right - 8, bottom: TABBAR_H };
                            FillRect(hdc, &uline, accent_brush);
                        }
                        SelectObject(hdc, if is_act { font_bold } else { font_sm } as _);
                        SetTextColor(hdc, hex_to_colorref(if is_act { &c.fg } else { &c.muted }));
                        let mut tlabel = RECT { left: trc.left + 8, top: trc.top, right: trc.right - 22, bottom: trc.bottom };
                        let nw = to_wide(name);
                        DrawTextW(hdc, nw.as_ptr(), -1, &mut tlabel, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                        if tab_count > 1 {
                            let xrc = RECT { left: trc.right - 20, top: trc.top + 3, right: trc.right - 4, bottom: trc.bottom - 3 };
                            SetTextColor(hdc, hex_to_colorref(&c.muted));
                            let xw = to_wide("×");
                            let mut xd = xrc;
                            DrawTextW(hdc, xw.as_ptr(), -1, &mut xd, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                            app.hitboxes.push((xrc, HitAction::CloseTab(i)));
                        }
                        app.hitboxes.push((trc, HitAction::SwitchTab(i)));
                        tx += tw + 4;
                    }
                    let new_tab_rc = RECT { left: tx, top: 4, right: tx + 24, bottom: TABBAR_H - 3 };
                    SelectObject(hdc, font_bold as _);
                    SetTextColor(hdc, hex_to_colorref(&c.muted));
                    let plus_w = to_wide("+");
                    let mut pd = new_tab_rc;
                    DrawTextW(hdc, plus_w.as_ptr(), -1, &mut pd, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    app.hitboxes.push((new_tab_rc, HitAction::NewTab));

                    // ---- 2. TOOLBAR (Back/Fwd/Up + Breadcrumbs + View Modes + Preview + Shelf + Plugins) ----
                    let tb_top = TABBAR_H;
                    let tb_bot = TABBAR_H + TOOLBAR_H;
                    let tb_rc = RECT { left: 0, top: tb_top, right: w, bottom: tb_bot };
                    FillRect(hdc, &tb_rc, bg_brush);
                    let tb_line = RECT { left: 0, top: tb_bot - 1, right: w, bottom: tb_bot };
                    FillRect(hdc, &tb_line, border_brush);

                    let mut bx = 8;
                    for (glyph, act) in [
                        ("<", HitAction::GoBack),
                        (">", HitAction::GoForward),
                        ("^", HitAction::GoUp),
                    ] {
                        let brc = RECT { left: bx, top: tb_top + 6, right: bx + 26, bottom: tb_bot - 6 };
                        if point_in(app.hover_x, app.hover_y, &brc) {
                            fill_round_rect(hdc, &brc, 4, &c.surface, None);
                        }
                        SelectObject(hdc, font_mono as _);
                        SetTextColor(hdc, hex_to_colorref(&c.fg));
                        let gw = to_wide(glyph);
                        let mut gd = brc;
                        DrawTextW(hdc, gw.as_ptr(), -1, &mut gd, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        app.hitboxes.push((brc, act));
                        bx += 28;
                    }

                    // Right-side toolbar controls
                    let mut rx = w - 10;
                    let draw_tb_btn = |rx: &mut i32, label: &str, active: bool, act: HitAction, app: &mut GuiApp| {
                        let bw = (label.len() as i32 * 7 + 16).max(34);
                        let brc = RECT { left: *rx - bw, top: tb_top + 6, right: *rx, bottom: tb_bot - 6 };
                        let hov = point_in(app.hover_x, app.hover_y, &brc);
                        if active {
                            fill_round_rect(hdc, &brc, 4, &c.surface, Some(&c.accent));
                        } else if hov {
                            fill_round_rect(hdc, &brc, 4, &c.surface, Some(&c.border));
                        }
                        SelectObject(hdc, font_sm as _);
                        SetTextColor(hdc, hex_to_colorref(if active { &c.accent } else { &c.muted }));
                        let lw = to_wide(label);
                        let mut ld = brc;
                        DrawTextW(hdc, lw.as_ptr(), -1, &mut ld, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                        app.hitboxes.push((brc, act));
                        *rx -= bw + 4;
                    };

                    let p_label = format!("Plugins ({})", app.plugins.len());
                    draw_tb_btn(&mut rx, &p_label, app.show_plugins_drawer, HitAction::TogglePluginsDrawer, &mut app);
                    let shelf_lbl = if app.shelf.is_empty() { "Shelf".into() } else { format!("Shelf ({})", app.shelf.len()) };
                    draw_tb_btn(&mut rx, &shelf_lbl, app.show_shelf, HitAction::ToggleShelf, &mut app);
                    draw_tb_btn(&mut rx, "Preview", app.cur_tab().browser.show_preview, HitAction::TogglePreview, &mut app);
                    rx -= 6;
                    for vm in [FleaViewMode::Dual, FleaViewMode::Columns, FleaViewMode::Grid, FleaViewMode::List] {
                        draw_tb_btn(&mut rx, vm.label(), app.view_mode == vm, HitAction::SetView(vm), &mut app);
                    }

                    // Clickable Breadcrumbs (or Filter box) between bx+6 and rx-8
                    let bc_rc = RECT { left: bx + 6, top: tb_top + 5, right: (rx - 8).max(bx + 80), bottom: tb_bot - 5 };
                    fill_round_rect(
                        hdc,
                        &bc_rc,
                        5,
                        &c.surface,
                        Some(if app.active_browser().filter_mode { &c.accent } else { &c.border }),
                    );
                    if app.active_browser().filter_mode || !app.active_browser().filter.is_empty() {
                        SelectObject(hdc, font_mono as _);
                        SetTextColor(hdc, hex_to_colorref(&c.fg));
                        let ftxt = format!(
                            " / {}{}",
                            app.active_browser().filter,
                            if app.active_browser().filter_mode { "_" } else { "" }
                        );
                        let mut fd = bc_rc;
                        let fw = to_wide(&ftxt);
                        DrawTextW(hdc, fw.as_ptr(), -1, &mut fd, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                    } else {
                        let cwd = app.active_browser().cwd.clone();
                        let mut crumbs: Vec<(String, PathBuf)> = Vec::new();
                        let mut cur = Some(cwd.as_path());
                        while let Some(p) = cur {
                            let seg = p
                                .file_name()
                                .and_then(|s| s.to_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| p.display().to_string());
                            crumbs.push((seg, p.to_path_buf()));
                            cur = p.parent();
                        }
                        crumbs.reverse();
                        let mut cx = bc_rc.left + 8;
                        SelectObject(hdc, font_sm as _);
                        for (i, (label, path)) in crumbs.iter().enumerate() {
                            if cx + 40 > bc_rc.right {
                                break;
                            }
                            let is_last = i + 1 == crumbs.len();
                            let sw = (label.len() as i32 * 7 + 10).clamp(24, 140);
                            let crc = RECT { left: cx, top: bc_rc.top + 2, right: (cx + sw).min(bc_rc.right - 4), bottom: bc_rc.bottom - 2 };
                            if point_in(app.hover_x, app.hover_y, &crc) {
                                fill_round_rect(hdc, &crc, 3, &c.bg, None);
                            }
                            SetTextColor(hdc, hex_to_colorref(if is_last { &c.fg } else { &c.muted }));
                            let lw = to_wide(label);
                            let mut cd = crc;
                            DrawTextW(hdc, lw.as_ptr(), -1, &mut cd, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                            app.hitboxes.push((crc, HitAction::Breadcrumb(path.clone())));
                            cx = crc.right + 2;
                            if !is_last && cx + 10 < bc_rc.right {
                                SetTextColor(hdc, hex_to_colorref(&c.muted));
                                let sep_w = to_wide("›");
                                let mut sd = RECT { left: cx, top: bc_rc.top, right: cx + 10, bottom: bc_rc.bottom };
                                DrawTextW(hdc, sep_w.as_ptr(), -1, &mut sd, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                                cx += 11;
                            }
                        }
                    }

                    // ---- 3. CONTENT BODY AREA ----
                    let shelf_offset = if app.show_shelf { SHELF_H } else { 0 };
                    let body_top = tb_bot;
                    let body_bot = h - FOOTER_H - shelf_offset;
                    let sb_w = if app.show_sidebar { SIDEBAR_W } else { 0 };

                    // Left Sidebar Rail: Favorites, Devices, Tags, Live Flea `rail-section` Plugins
                    if sb_w > 0 {
                        let sb_rc = RECT { left: 0, top: body_top, right: sb_w, bottom: body_bot };
                        FillRect(hdc, &sb_rc, surf_brush);
                        let sb_div = RECT { left: sb_w, top: body_top, right: sb_w + 1, bottom: body_bot };
                        FillRect(hdc, &sb_div, border_brush);

                        let mut sy = body_top + 10;
                        let draw_sec_hdr = |sy: &mut i32, title: &str| {
                            SelectObject(hdc, font_bold as _);
                            SetTextColor(hdc, hex_to_colorref(&c.muted));
                            let mut hrc = RECT { left: 12, top: *sy, right: sb_w - 8, bottom: *sy + 18 };
                            let tw = to_wide(title);
                            DrawTextW(hdc, tw.as_ptr(), -1, &mut hrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                            *sy += 20;
                        };

                        let places = app.cur_tab().browser.places.clone();
                        draw_sec_hdr(&mut sy, "FAVORITES");
                        for place in places.iter().filter(|p| p.kind == "place") {
                            let active = app.active_tag_filter.is_none() && app.active_browser().cwd == place.path;
                            let prc = RECT { left: 8, top: sy, right: sb_w - 8, bottom: sy + 24 };
                            let hov = point_in(app.hover_x, app.hover_y, &prc);
                            if active {
                                fill_round_rect(hdc, &prc, 5, &c.bg, Some(&c.accent));
                            } else if hov {
                                fill_round_rect(hdc, &prc, 5, &c.bg, None);
                            }
                            SelectObject(hdc, font_ui as _);
                            SetTextColor(hdc, hex_to_colorref(if active { &c.accent } else { &c.fg }));
                            let mut td = RECT { left: prc.left + 10, top: prc.top, right: prc.right - 6, bottom: prc.bottom };
                            let pw = to_wide(&place.label);
                            DrawTextW(hdc, pw.as_ptr(), -1, &mut td, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                            app.hitboxes.push((prc, HitAction::OpenPlace(place.path.clone())));
                            sy += 25;
                        }

                        sy += 6;
                        draw_sec_hdr(&mut sy, "DEVICES");
                        for place in places.iter().filter(|p| p.kind != "place") {
                            if sy + 25 > body_bot - 90 {
                                break;
                            }
                            let active = app.active_browser().cwd == place.path;
                            let prc = RECT { left: 8, top: sy, right: sb_w - 8, bottom: sy + 24 };
                            if active {
                                fill_round_rect(hdc, &prc, 5, &c.bg, Some(&c.accent));
                            } else if point_in(app.hover_x, app.hover_y, &prc) {
                                fill_round_rect(hdc, &prc, 5, &c.bg, None);
                            }
                            SelectObject(hdc, font_sm as _);
                            SetTextColor(hdc, hex_to_colorref(if active { &c.accent } else { &c.fg }));
                            let mut td = RECT { left: prc.left + 10, top: prc.top, right: prc.right - 6, bottom: prc.bottom };
                            let pw = to_wide(&place.label);
                            DrawTextW(hdc, pw.as_ptr(), -1, &mut td, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                            app.hitboxes.push((prc, HitAction::OpenPlace(place.path.clone())));
                            sy += 25;
                        }

                        sy += 6;
                        draw_sec_hdr(&mut sy, "TAGS");
                        let mut tag_x = 14;
                        for (tag_name, tag_hex) in FLEA_TAG_COLORS {
                            let active = app.active_tag_filter.as_deref() == Some(*tag_name);
                            let trc = RECT { left: tag_x - 8, top: sy, right: tag_x + 14, bottom: sy + 22 };
                            if active {
                                fill_round_rect(hdc, &trc, 4, &c.bg, Some(tag_hex));
                            }
                            draw_tag_dot(hdc, tag_x + 3, sy + 11, 5, tag_hex);
                            app.hitboxes.push((trc, HitAction::FilterTag(Some((*tag_name).into()))));
                            tag_x += 28;
                        }
                        sy += 28;

                        // Live Flea `rail-section` plugins (e.g., Tailscale peers)
                        let rail_sections: Vec<(String, Vec<FleaRailRow>)> = app
                            .rail_sections
                            .iter()
                            .map(|s| (s.title.clone(), s.rows.clone()))
                            .collect();
                        for (title, rows) in rail_sections {
                            if sy + 40 > body_bot {
                                break;
                            }
                            sy += 4;
                            draw_sec_hdr(&mut sy, &title.to_ascii_uppercase());
                            for row in rows {
                                if sy + 24 > body_bot {
                                    break;
                                }
                                let rrc = RECT { left: 8, top: sy, right: sb_w - 8, bottom: sy + 22 };
                                if point_in(app.hover_x, app.hover_y, &rrc) {
                                    fill_round_rect(hdc, &rrc, 4, &c.bg, None);
                                }
                                let dot_col = if row.state == "on" { &c.green } else { &c.muted };
                                draw_tag_dot(hdc, rrc.left + 10, (rrc.top + rrc.bottom) / 2, 3, dot_col);
                                SelectObject(hdc, font_sm as _);
                                SetTextColor(hdc, hex_to_colorref(&c.fg));
                                let mut ld = RECT { left: rrc.left + 20, top: rrc.top, right: rrc.right - 6, bottom: rrc.bottom };
                                let lw = to_wide(&row.label);
                                DrawTextW(hdc, lw.as_ptr(), -1, &mut ld, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                                app.hitboxes.push((rrc, HitAction::OpenRailUri(row.opens)));
                                sy += 23;
                            }
                        }
                    }

                    // Main Workspace (Plugins Drawer OR Dual-Pane OR Columns OR List/Grid + Quick Look Preview)
                    let content_left = sb_w + 1;
                    if app.show_plugins_drawer {
                        let mut py = body_top + 16;
                        SelectObject(hdc, font_bold as _);
                        SetTextColor(hdc, hex_to_colorref(&c.fg));
                        let mut hrc = RECT { left: content_left + 18, top: py, right: w - 18, bottom: py + 24 };
                        let hw = to_wide(&format!(
                            "Settings > Plugins  ({})",
                            flea_plugins_dir().display()
                        ));
                        DrawTextW(hdc, hw.as_ptr(), -1, &mut hrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                        py += 32;

                        if app.plugins.is_empty() {
                            SelectObject(hdc, font_ui as _);
                            SetTextColor(hdc, hex_to_colorref(&c.muted));
                            let mut erc = RECT { left: content_left + 18, top: py, right: w - 18, bottom: py + 44 };
                            let ew = to_wide("No Flea plugins installed yet. Add one with: flea plugin add <folder> && flea plugin enable <id>");
                            DrawTextW(hdc, ew.as_ptr(), -1, &mut erc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                        } else {
                            let plugins_clone = app.plugins.clone();
                            for p in plugins_clone {
                                if py + 62 > body_bot {
                                    break;
                                }
                                let card = RECT { left: content_left + 16, top: py, right: w - 16, bottom: py + 56 };
                                fill_round_rect(hdc, &card, 6, &c.surface, Some(&c.border));
                                SelectObject(hdc, font_bold as _);
                                SetTextColor(hdc, hex_to_colorref(&c.fg));
                                let mut nrc = RECT { left: card.left + 14, top: card.top + 6, right: card.right - 120, bottom: card.top + 26 };
                                let nw = to_wide(&format!("{}  v{}  [{}]", p.manifest.name, p.manifest.version, p.manifest.kinds.join(", ")));
                                DrawTextW(hdc, nw.as_ptr(), -1, &mut nrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

                                SelectObject(hdc, font_sm as _);
                                SetTextColor(hdc, hex_to_colorref(&c.muted));
                                let mut drc = RECT { left: card.left + 14, top: card.top + 28, right: card.right - 120, bottom: card.bottom - 6 };
                                let dw = to_wide(&p.manifest.description);
                                DrawTextW(hdc, dw.as_ptr(), -1, &mut drc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);

                                let tog = RECT { left: card.right - 98, top: card.top + 14, right: card.right - 14, bottom: card.bottom - 14 };
                                fill_round_rect(
                                    hdc,
                                    &tog,
                                    4,
                                    if p.enabled { &c.accent } else { &c.bg },
                                    Some(if p.enabled { &c.accent } else { &c.border }),
                                );
                                SelectObject(hdc, font_bold as _);
                                SetTextColor(
                                    hdc,
                                    hex_to_colorref(if p.enabled { on_color(&c.accent) } else { &c.muted }),
                                );
                                let tw = to_wide(if p.enabled { "Enabled" } else { "Disabled" });
                                let mut td = tog;
                                DrawTextW(hdc, tw.as_ptr(), -1, &mut td, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                                app.hitboxes.push((tog, HitAction::TogglePluginEnabled(p.manifest.id)));
                                py += 64;
                            }
                        }
                    } else if app.view_mode == FleaViewMode::Dual {
                        let mid = content_left + (w - content_left) / 2;
                        let left_area = RECT { left: content_left, top: body_top, right: mid - 1, bottom: body_bot };
                        let right_area = RECT { left: mid + 1, top: body_top, right: w, bottom: body_bot };
                        let div = RECT { left: mid - 1, top: body_top, right: mid + 1, bottom: body_bot };
                        FillRect(hdc, &div, border_brush);
                        draw_pane_entries(hdc, &mut app, 0, left_area, font_ui, font_sm);
                        draw_pane_entries(hdc, &mut app, 1, right_area, font_ui, font_sm);
                    } else if app.view_mode == FleaViewMode::Columns {
                        let col_w = ((w - content_left) / 3).max(180);
                        // Column 1: Parent directory
                        let col1 = RECT { left: content_left, top: body_top, right: content_left + col_w, bottom: body_bot };
                        let div1 = RECT { left: col1.right, top: body_top, right: col1.right + 1, bottom: body_bot };
                        FillRect(hdc, &div1, border_brush);
                        if let Some(parent) = app.cur_tab().browser.cwd.parent().map(Path::to_path_buf) {
                            let parent_items = list_directory(&parent, app.cur_tab().browser.show_hidden);
                            let cur_cwd = app.cur_tab().browser.cwd.clone();
                            let mut py = body_top + 6;
                            for pe in parent_items.into_iter().take(((body_bot - body_top) / ROW_H) as usize) {
                                let prc = RECT { left: col1.left + 6, top: py, right: col1.right - 6, bottom: py + ROW_H - 2 };
                                let active = pe.path == cur_cwd;
                                if active {
                                    fill_round_rect(hdc, &prc, 4, &c.surface, Some(&c.accent));
                                }
                                SelectObject(hdc, font_sm as _);
                                SetTextColor(hdc, hex_to_colorref(if active { &c.accent } else { &c.muted }));
                                let mut td = RECT { left: prc.left + 8, top: prc.top, right: prc.right - 6, bottom: prc.bottom };
                                let pw = to_wide(&pe.name);
                                DrawTextW(hdc, pw.as_ptr(), -1, &mut td, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                                if pe.is_dir {
                                    app.hitboxes.push((prc, HitAction::OpenPlace(pe.path)));
                                }
                                py += ROW_H;
                            }
                        }
                        // Column 2: Active directory
                        let col2 = RECT { left: col1.right + 1, top: body_top, right: col1.right + 1 + col_w, bottom: body_bot };
                        let div2 = RECT { left: col2.right, top: body_top, right: col2.right + 1, bottom: body_bot };
                        FillRect(hdc, &div2, border_brush);
                        draw_pane_entries(hdc, &mut app, 0, col2, font_ui, font_sm);

                        // Column 3: Child directory or Quick Look preview
                        let col3 = RECT { left: col2.right + 1, top: body_top, right: w, bottom: body_bot };
                        let lines = app.cur_tab().browser.preview_lines(((body_bot - body_top) / 18) as usize);
                        let mut py = body_top + 10;
                        SelectObject(hdc, font_mono as _);
                        for (i, line) in lines.iter().enumerate() {
                            SetTextColor(hdc, hex_to_colorref(if i < 2 { &c.fg } else { &c.muted }));
                            let mut lrc = RECT { left: col3.left + 12, top: py, right: col3.right - 10, bottom: py + 18 };
                            let lw = to_wide(line);
                            DrawTextW(hdc, lw.as_ptr(), -1, &mut lrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                            py += 18;
                        }
                    } else {
                        // List or Grid + optional Right Quick Look Preview Pane
                        let preview_w = if app.cur_tab().browser.show_preview && w > 780 { 320 } else { 0 };
                        let list_right = w - preview_w;
                        let list_area = RECT { left: content_left, top: body_top, right: list_right, bottom: body_bot };
                        draw_pane_entries(hdc, &mut app, 0, list_area, font_ui, font_sm);

                        if preview_w > 0 {
                            let pdiv = RECT { left: list_right, top: body_top, right: list_right + 1, bottom: body_bot };
                            FillRect(hdc, &pdiv, border_brush);
                            let mut py = body_top + 12;
                            let sel_entry = app.filtered_entries(0).get(app.cur_tab().browser.selected).cloned();
                            if let Some(ref e) = sel_entry {
                                if !e.is_dir && is_image_ext(&e.path) {
                                    let img_box = RECT {
                                        left: list_right + 14,
                                        top: py,
                                        right: w - 14,
                                        bottom: (py + 220).min(body_bot - 60),
                                    };
                                    fill_round_rect(hdc, &img_box, 6, &c.surface, Some(&c.border));
                                    let inner = RECT {
                                        left: img_box.left + 6,
                                        top: img_box.top + 6,
                                        right: img_box.right - 6,
                                        bottom: img_box.bottom - 6,
                                    };
                                    draw_inline_image_preview(hdc, &e.path, &inner);
                                    py = img_box.bottom + 10;
                                }
                            }
                            SelectObject(hdc, font_mono as _);
                            let vis_lines = ((body_bot - py) / 18).max(1) as usize;
                            let lines = app.cur_tab().browser.preview_lines(vis_lines);
                            for (i, line) in lines.iter().enumerate() {
                                SetTextColor(hdc, hex_to_colorref(if i < 2 { &c.fg } else { &c.muted }));
                                let mut lrc = RECT { left: list_right + 12, top: py, right: w - 10, bottom: py + 18 };
                                let lw = to_wide(line);
                                DrawTextW(hdc, lw.as_ptr(), -1, &mut lrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                                py += 18;
                            }
                        }
                    }

                    // ---- 4. OPTIONAL SHELF STAGING BAR ----
                    if app.show_shelf {
                        let s_rc = RECT { left: 0, top: body_bot, right: w, bottom: body_bot + SHELF_H };
                        FillRect(hdc, &s_rc, surf_brush);
                        let s_top = RECT { left: 0, top: body_bot, right: w, bottom: body_bot + 1 };
                        FillRect(hdc, &s_top, border_brush);
                        SelectObject(hdc, font_sm as _);
                        SetTextColor(hdc, hex_to_colorref(&c.cyan));
                        let mut stxt = RECT { left: 12, top: s_rc.top, right: w - 260, bottom: s_rc.bottom };
                        let names: Vec<String> = app
                            .shelf
                            .iter()
                            .take(4)
                            .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(|s| s.to_string()))
                            .collect();
                        let slbl = if app.shelf.is_empty() {
                            "Shelf: press S on any file to stage across folders".into()
                        } else {
                            format!("Shelf ({}): {}", app.shelf.len(), names.join(", "))
                        };
                        let sw = to_wide(&slbl);
                        DrawTextW(hdc, sw.as_ptr(), -1, &mut stxt, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);

                        let mut sbx = w - 10;
                        for (lbl, act) in [
                            ("Clear", HitAction::ShelfClear),
                            ("Move Here", HitAction::ShelfMoveHere),
                            ("Copy Here", HitAction::ShelfCopyHere),
                        ] {
                            let bw = (lbl.len() as i32 * 7 + 14).max(52);
                            let brc = RECT { left: sbx - bw, top: s_rc.top + 4, right: sbx, bottom: s_rc.bottom - 4 };
                            fill_round_rect(hdc, &brc, 4, &c.bg, Some(&c.border));
                            SetTextColor(hdc, hex_to_colorref(&c.fg));
                            let bw_w = to_wide(lbl);
                            let mut bd = brc;
                            DrawTextW(hdc, bw_w.as_ptr(), -1, &mut bd, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                            app.hitboxes.push((brc, act));
                            sbx -= bw + 6;
                        }
                    }

                    // ---- 5. FOOTER STATUS BAR ----
                    let foot_rc = RECT { left: 0, top: h - FOOTER_H, right: w, bottom: h };
                    FillRect(hdc, &foot_rc, surf_brush);
                    let fline = RECT { left: 0, top: h - FOOTER_H, right: w, bottom: h - FOOTER_H + 1 };
                    FillRect(hdc, &fline, border_brush);
                    SelectObject(hdc, font_sm as _);
                    SetTextColor(hdc, hex_to_colorref(&c.muted));
                    let foot_text = format!(
                        " {}   ·   1/2/3/F3: Views · Ctrl+T/W: Tabs · /: Filter · Space: Preview · S: Shelf · Ctrl+1-6: Tag · Ctrl+,: Plugins · Right-Click: Menu",
                        app.active_browser().status_msg
                    );
                    let mut ftxt = foot_rc;
                    let fw = to_wide(&foot_text);
                    DrawTextW(hdc, fw.as_ptr(), -1, &mut ftxt, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);

                    DeleteObject(font_ui as _);
                    DeleteObject(font_bold as _);
                    DeleteObject(font_sm as _);
                    DeleteObject(font_mono as _);
                    DeleteObject(bg_brush as _);
                    DeleteObject(surf_brush as _);
                    DeleteObject(border_brush as _);
                    DeleteObject(accent_brush as _);
                }
            }

            BitBlt(real_hdc, 0, 0, w, h, hdc, 0, 0, SRCCOPY);
            SelectObject(hdc, old_bmp);
            DeleteObject(bmp as _);
            DeleteDC(hdc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_FLEA_REFRESH);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run(start_dir: PathBuf) -> Result<(), String> {
    unsafe {
        let _ = windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let theme = load_flea_theme();
    let fdir = flea_config_dir();
    let fcfg = FleaConfig::load_or_default(&fdir);
    let ui_font = pick_installed_font("Inter", "Segoe UI");
    let mono_font = pick_installed_font("JetBrains Mono", "Consolas");
    start_dir_size_worker();

    let tab0 = FleaTab::new(start_dir.clone(), fcfg.show_hidden, fcfg.show_preview);
    let title = format!("Flea — {}", tab0.browser.cwd.display());
    let mut secondary = BrowserState::open(start_dir);
    secondary.show_hidden = fcfg.show_hidden;
    secondary.reload();

    let _ = APP.set(Mutex::new(GuiApp {
        tabs: vec![tab0],
        active_tab: 0,
        secondary_pane: secondary,
        active_pane: 0,
        view_mode: fcfg.default_view,
        show_sidebar: fcfg.show_sidebar,
        show_shelf: fcfg.show_shelf,
        show_plugins_drawer: false,
        shelf: Vec::new(),
        tags: load_flea_tags(&fdir),
        active_tag_filter: None,
        plugins: list_flea_plugins(&flea_plugins_dir()),
        rail_sections: Vec::new(),
        theme: theme.clone(),
        ui_font,
        mono_font,
        yanked_path: None,
        hover_x: -1,
        hover_y: -1,
        hitboxes: Vec::new(),
        list_item_boxes: Vec::new(),
    }));
    spawn_rail_plugin_worker();

    let class_name = to_wide("FleaWindowClass");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        lpszClassName: class_name.as_ptr(),
        style: 0x0008, // CS_DBLCLKS
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassW(&wc) };

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide(&title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            60,
            1180,
            720,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err("CreateWindowExW for flea-gui failed".into());
    }

    let dark: BOOL = if theme.is_light { 0 } else { 1 };
    let corner = DWMWCP_ROUND as u32;
    let border = hex_to_colorref(&theme.colors.border);
    let caption = hex_to_colorref(&theme.colors.surface);
    let text = hex_to_colorref(&theme.colors.fg);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &border as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR_VAL,
            &caption as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR_VAL,
            &text as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        SetTimer(hwnd, TIMER_FLEA_REFRESH, 400, None);
        ShowWindow(hwnd, SW_SHOW);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

// ============================================================================
// Native Lightweight Win32/GDI+ Image Viewer (Replaces Windows Photos & Paint)
// ============================================================================

#[repr(C)]
struct GdiplusStartupInput {
    gdiplus_version: u32,
    debug_event_callback: usize,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

type FnGdiplusStartup =
    unsafe extern "system" fn(*mut usize, *const GdiplusStartupInput, *mut std::ffi::c_void) -> i32;
type FnGdiplusShutdown = unsafe extern "system" fn(usize);
type FnGdipCreateFromHDC =
    unsafe extern "system" fn(HDC, *mut *mut std::ffi::c_void) -> i32;
type FnGdipDeleteGraphics = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
type FnGdipLoadImageFromFile =
    unsafe extern "system" fn(*const u16, *mut *mut std::ffi::c_void) -> i32;
type FnGdipDisposeImage = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;
type FnGdipGetImageWidth = unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32;
type FnGdipGetImageHeight = unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32;
type FnGdipDrawImageRectI =
    unsafe extern "system" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, i32, i32, i32, i32) -> i32;

struct ImageViewerState {
    theme: Theme,
    path: PathBuf,
    image: *mut std::ffi::c_void,
    img_w: u32,
    img_h: u32,
    create_from_hdc: FnGdipCreateFromHDC,
    delete_graphics: FnGdipDeleteGraphics,
    draw_image_rect: FnGdipDrawImageRectI,
}

unsafe impl Send for ImageViewerState {}

static IMG_VIEWER: OnceLock<Mutex<ImageViewerState>> = OnceLock::new();

unsafe extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_KEYDOWN => {
            let vk = wparam as u32;
            if vk == 0x1B || vk == b'Q' as u32 {
                PostQuitMessage(0);
                return 0;
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT { left: 0, top: 0, right: 800, bottom: 600 };
            GetClientRect(hwnd, &mut rc);
            if let Some(lock) = IMG_VIEWER.get() {
                if let Ok(st) = lock.lock() {
                    let bg = CreateSolidBrush(hex_to_colorref(&st.theme.colors.bg));
                    FillRect(hdc, &rc, bg);
                    DeleteObject(bg as _);

                    let avail_w = (rc.right - rc.left - 24).max(1);
                    let avail_h = (rc.bottom - rc.top - 48).max(1);
                    if !st.image.is_null() && st.img_w > 0 && st.img_h > 0 {
                        let scale = (avail_w as f64 / st.img_w as f64)
                            .min(avail_h as f64 / st.img_h as f64)
                            .min(1.0);
                        let dw = ((st.img_w as f64 * scale) as i32).max(1);
                        let dh = ((st.img_h as f64 * scale) as i32).max(1);
                        let dx = (rc.right - dw) / 2;
                        let dy = ((rc.bottom - 24) - dh) / 2;

                        let mut gfx: *mut std::ffi::c_void = std::ptr::null_mut();
                        if (st.create_from_hdc)(hdc, &mut gfx) == 0 && !gfx.is_null() {
                            (st.draw_image_rect)(gfx, st.image, dx, dy, dw, dh);
                            (st.delete_graphics)(gfx);
                        }
                    }

                    let surf = CreateSolidBrush(hex_to_colorref(&st.theme.colors.surface));
                    let foot = RECT { left: 0, top: rc.bottom - 24, right: rc.right, bottom: rc.bottom };
                    FillRect(hdc, &foot, surf);
                    DeleteObject(surf as _);
                    let font = make_font(12, false, "Segoe UI");
                    SelectObject(hdc, font as _);
                    SetBkMode(hdc, TRANSPARENT as i32);
                    SetTextColor(hdc, hex_to_colorref(&st.theme.colors.muted));
                    let info = format!(
                        " {}  ({}x{})   |   Esc / Q: Close  —  Obuntu Flea Native Image Viewer",
                        st.path.file_name().and_then(|s| s.to_str()).unwrap_or("image"),
                        st.img_w,
                        st.img_h
                    );
                    let mut irc = foot;
                    let iw = to_wide(&info);
                    DrawTextW(hdc, iw.as_ptr(), -1, &mut irc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                    DeleteObject(font as _);
                }
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_image_viewer(path: PathBuf) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("image not found: {}", path.display()));
    }
    let dll = unsafe { LoadLibraryW(to_wide("gdiplus.dll").as_ptr()) };
    if dll.is_null() {
        return Err("failed to load gdiplus.dll".into());
    }

    macro_rules! load_fn {
        ($name:expr, $ty:ty) => {{
            let sym = unsafe { GetProcAddress(dll, concat!($name, "\0").as_ptr()) };
            match sym {
                Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                None => return Err(format!("gdiplus missing {}", $name)),
            }
        }};
    }

    let startup = load_fn!("GdiplusStartup", FnGdiplusStartup);
    let shutdown = load_fn!("GdiplusShutdown", FnGdiplusShutdown);
    let create_from_hdc = load_fn!("GdipCreateFromHDC", FnGdipCreateFromHDC);
    let delete_graphics = load_fn!("GdipDeleteGraphics", FnGdipDeleteGraphics);
    let load_image = load_fn!("GdipLoadImageFromFile", FnGdipLoadImageFromFile);
    let dispose_image = load_fn!("GdipDisposeImage", FnGdipDisposeImage);
    let get_w = load_fn!("GdipGetImageWidth", FnGdipGetImageWidth);
    let get_h = load_fn!("GdipGetImageHeight", FnGdipGetImageHeight);
    let draw_rect = load_fn!("GdipDrawImageRectI", FnGdipDrawImageRectI);

    let mut token: usize = 0;
    let input = GdiplusStartupInput {
        gdiplus_version: 1,
        debug_event_callback: 0,
        suppress_background_thread: 0,
        suppress_external_codecs: 0,
    };
    if unsafe { startup(&mut token, &input, std::ptr::null_mut()) } != 0 {
        return Err("GdiplusStartup failed".into());
    }

    let mut image: *mut std::ffi::c_void = std::ptr::null_mut();
    let pw = to_wide(&path.display().to_string());
    if unsafe { load_image(pw.as_ptr(), &mut image) } != 0 || image.is_null() {
        unsafe { shutdown(token) };
        return Err(format!("failed to decode image: {}", path.display()));
    }

    let mut img_w = 0u32;
    let mut img_h = 0u32;
    unsafe {
        get_w(image, &mut img_w);
        get_h(image, &mut img_h);
    }

    let theme = load_flea_theme();
    let title = format!(
        "Obuntu View — {} ({}x{})",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("image"),
        img_w,
        img_h
    );

    let _ = IMG_VIEWER.set(Mutex::new(ImageViewerState {
        theme: theme.clone(),
        path,
        image,
        img_w,
        img_h,
        create_from_hdc,
        delete_graphics,
        draw_image_rect: draw_rect,
    }));

    let class_name = to_wide("ObuntuWinImageViewerClass");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(viewer_wnd_proc),
        lpszClassName: class_name.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassW(&wc) };

    let win_w = (img_w as i32 + 48).clamp(480, 1280);
    let win_h = (img_h as i32 + 72).clamp(360, 860);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide(&title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            140,
            90,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if !hwnd.is_null() {
        let dark: BOOL = if theme.is_light { 0 } else { 1 };
        let corner = DWMWCP_ROUND as u32;
        let border = hex_to_colorref(&theme.colors.border);
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                &dark as *const BOOL as *const _,
                std::mem::size_of::<BOOL>() as u32,
            );
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                &border as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
            ShowWindow(hwnd, SW_SHOW);
        }
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe {
        dispose_image(image);
        shutdown(token);
    }
    Ok(())
}
