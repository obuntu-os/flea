//! Native Windows backend & CLI for Flea (`flea.exe --backend`, `flea.exe plugin ...`, `flea.exe [dir]`).
//! Speaks Flea's exact JSON-lines wire protocol to the real GPU-accelerated GPUI `flea-gui.exe`
//! (zero separate UI — 100% real `crates/flea-gui` on top of D3D11 + DirectWrite!).

#[path = "platform/windows/archive.rs"]
pub(crate) mod archive;
#[path = "platform/windows/clip_image.rs"]
mod clip_image;
#[path = "platform/windows/code_preview.rs"]
mod code_preview;
#[path = "platform/windows/fast_fs.rs"]
pub(crate) mod fast_fs;
#[path = "platform/windows/git.rs"]
mod git;
#[path = "platform/windows/menu_actions.rs"]
mod menu_actions;
#[path = "platform/windows/meta_probe.rs"]
mod meta_probe;
#[path = "platform/windows/print_actions.rs"]
mod print_actions;
#[path = "platform/windows/recycle_bin.rs"]
pub(crate) mod recycle_bin;
#[path = "platform/windows/search.rs"]
mod search;
#[path = "platform/windows/thumbs.rs"]
mod thumbs;
#[path = "platform/windows/undo.rs"]
pub(crate) mod undo;

use flea::json::escape;
use flea::jsondoc::{self, Json};
use flea::ui_logic_plugin_settings::{
    manifest,
    store as plugin_store,
    wire::{self as plugin_wire, Listing as PluginListing, Outcome as PluginOutcome, Plugin, Source},
};
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Instant, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic,
    FindExSearchNameMatch, GetDiskFreeSpaceExW, GetLogicalDrives, GetVolumeInformationW,
    ReadDirectoryChangesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::UI::Shell::{DragQueryFileW, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

const CF_HDROP: u32 = 15;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;

#[repr(C)]
struct DropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHEmptyRecycleBinW(hwnd: *mut core::ffi::c_void, psz_root_path: *const u16, dw_flags: u32) -> i32;
}

const DIRSIZE_MAX_ENTRIES: usize = 60_000;
const DIRSIZE_MAX_MS: u128 = 1500;

pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Converts a Flea POSIX-style path (`/C:/Users/Jordan` or `/`) into a native Windows path.
/// Returns `None` for the virtual drive-root `/` (which enumerates all mounted Windows drives).
pub fn flea_to_win(path: &str) -> Option<PathBuf> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            let mut s = rest.replace('/', "\\");
            if s.len() == 2 {
                s.push('\\');
            }
            return Some(PathBuf::from(s));
        }
    }
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        let mut s = trimmed.replace('/', "\\");
        if s.len() == 2 {
            s.push('\\');
        }
        return Some(PathBuf::from(s));
    }
    Some(PathBuf::from(trimmed.replace('/', "\\")))
}

/// Converts a native Windows path (`C:\Users\Jordan`) into Flea's canonical `/C:/Users/Jordan`.
pub fn win_to_flea(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/');
    if s.is_empty() {
        return "/".into();
    }
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        format!("/{s}")
    } else if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{s}")
    }
}

fn home_flea_path() -> String {
    if let Ok(h) = flea::userfile::home() {
        return win_to_flea(&h);
    }
    "/C:".into()
}

#[derive(Clone, Debug)]
pub(crate) struct RowEntry {
    pub(crate) name: String,
    pub(crate) dir: bool,
    pub(crate) size: u64,
    pub(crate) mtime: i64,
    pub(crate) icon: &'static str,
    pub(crate) kind: &'static str,
}

pub(crate) fn classify_icon_and_kind(name: &str, dir: bool) -> (&'static str, &'static str) {
    if dir {
        return ("folder", "Folder");
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff" => {
            ("image", "Image")
        }
        "mp4" | "mkv" | "webm" | "mov" | "avi" => ("video", "Video"),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "opus" => ("audio", "Audio"),
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "zst" | "deb" => ("archive", "Archive"),
        "pdf" => ("file-text", "PDF Document"),
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "go" | "java" | "sh"
        | "ps1" | "qml" | "toml" | "json" | "yaml" | "yml" | "html" | "css" => {
            ("file-code", "Source Code")
        }
        "md" | "txt" | "log" | "csv" | "ini" | "conf" => ("file-text", "Text Document"),
        "exe" | "msi" | "bat" | "cmd" | "lnk" => ("terminal", "Application"),
        _ => ("file", "File"),
    }
}

fn list_windows_drives() -> Vec<RowEntry> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let name = format!("{letter}:");
            out.push(RowEntry {
                name,
                dir: true,
                size: 0,
                mtime: 0,
                icon: "drive",
                kind: "Drive",
            });
        }
    }
    out
}

pub(crate) fn filetime_to_unix(ft: FILETIME) -> i64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    // Windows FILETIME epoch (1601-01-01) -> Unix epoch (1970-01-01) in 100ns units
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    let secs = ticks / 10_000_000;
    secs.saturating_sub(EPOCH_DIFF_SECS) as i64
}

pub(crate) fn wide_name_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Fast single-syscall directory enumeration via `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`.
/// Eliminates the per-file `entry.metadata()` syscall + Windows Defender file-open AV hook (5x–20x faster on NTFS).
fn read_dir_entries(flea_path: &str, show_hidden: bool) -> io::Result<Vec<RowEntry>> {
    let Some(win_dir) = flea_to_win(flea_path) else {
        return Ok(list_windows_drives());
    };
    let mut pattern = win_dir.to_string_lossy().into_owned();
    if !pattern.ends_with('\\') {
        pattern.push('\\');
    }
    pattern.push('*');
    let pattern_w = to_wide(&pattern);

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            pattern_w.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    let mut rows = Vec::with_capacity(128);
    loop {
        let name = wide_name_to_string(&data.cFileName);
        if name != "." && name != ".." {
            let attrs = data.dwFileAttributes;
            let win_hidden = (attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0;
            let hidden = name.starts_with('.') || win_hidden;
            if show_hidden || !hidden {
                let dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                let size = if dir {
                    0
                } else {
                    ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
                };
                let mtime = filetime_to_unix(data.ftLastWriteTime);
                let (icon, kind) = classify_icon_and_kind(&name, dir);
                rows.push(RowEntry {
                    name,
                    dir,
                    size,
                    mtime,
                    icon,
                    kind,
                });
            }
        }
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    unsafe { FindClose(handle) };
    Ok(rows)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Size,
    Mtime,
    Kind,
}

impl SortBy {
    fn parse(s: &str) -> Self {
        match s {
            "size" => Self::Size,
            "mtime" | "modified" | "date" => Self::Mtime,
            "kind" | "type" | "ext" => Self::Kind,
            _ => Self::Name,
        }
    }
}

fn cmp_name_ci(a: &str, b: &str) -> std::cmp::Ordering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn cmp_rows(a: &RowEntry, b: &RowEntry, by: SortBy, desc: bool, dirs_first: bool) -> std::cmp::Ordering {
    if dirs_first && a.dir != b.dir {
        return b.dir.cmp(&a.dir);
    }
    let ord = match by {
        SortBy::Name => cmp_name_ci(&a.name, &b.name),
        SortBy::Size => a.size.cmp(&b.size),
        SortBy::Mtime => a.mtime.cmp(&b.mtime),
        SortBy::Kind => a.kind.cmp(b.kind).then_with(|| cmp_name_ci(&a.name, &b.name)),
    };
    if desc {
        ord.reverse()
    } else {
        ord
    }
}

fn sort_rows(rows: &mut [RowEntry], by: SortBy, desc: bool, dirs_first: bool) {
    rows.sort_unstable_by(|a, b| cmp_rows(a, b, by, desc, dirs_first));
}

fn sort_indices(indices: &mut [usize], rows: &[RowEntry], by: SortBy, desc: bool, dirs_first: bool) {
    indices.sort_unstable_by(|&ia, &ib| cmp_rows(&rows[ia], &rows[ib], by, desc, dirs_first));
}

fn encode_row(r: &RowEntry, kinds: &mut Vec<&'static str>) -> String {
    let k_idx = if let Some(pos) = kinds.iter().position(|&k| k == r.kind) {
        pos
    } else {
        kinds.push(r.kind);
        kinds.len() - 1
    };
    let mode = if r.dir { 0o755 } else { 0o644 };
    format!(
        r#"{{"n":"{}","d":{},"s":{},"m":{},"p":{},"i":"{}","k":{},"x":false,"t":false}}"#,
        escape(&r.name),
        r.dir,
        r.size,
        r.mtime,
        mode,
        r.icon,
        k_idx
    )
}

fn format_rows_indexed(start: usize, listing_id: usize, all_rows: &[RowEntry], indices: &[usize]) -> String {
    let mut kinds: Vec<&'static str> = Vec::new();
    let encoded: Vec<String> = indices
        .iter()
        .map(|&idx| encode_row(&all_rows[idx], &mut kinds))
        .collect();
    let kinds_json: Vec<String> = kinds.iter().map(|k| format!("\"{}\"", escape(k))).collect();
    format!(
        r#"{{"t":"rows","start":{start},"listing":{listing_id},"kinds":[{}],"rows":[{}]}}"#,
        kinds_json.join(","),
        encoded.join(",")
    )
}

fn free_disk_bytes(flea_path: &str) -> u64 {
    let Some(win) = flea_to_win(flea_path) else {
        return 0;
    };
    let w = to_wide(&win.to_string_lossy());
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok != 0 { avail } else { 0 }
}

fn volume_fs_name(flea_path: &str) -> String {
    let Some(win) = flea_to_win(flea_path) else {
        return "Drives".into();
    };
    let s = win.to_string_lossy();
    let root = if s.len() >= 2 && s.as_bytes()[1] == b':' {
        format!("{}:\\", s.chars().next().unwrap_or('C'))
    } else {
        return "NTFS".into();
    };
    let root_w = to_wide(&root);
    let mut fs_buf = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            root_w.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    if ok != 0 {
        let name = wide_name_to_string(&fs_buf);
        if !name.is_empty() {
            return name;
        }
    }
    "NTFS".into()
}

fn recent_folders_path() -> PathBuf {
    flea::userfile::config_home()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("flea")
        .join("recent.json")
}

fn load_recent_folders() -> Vec<String> {
    let Ok(raw) = fs::read_to_string(recent_folders_path()) else {
        return Vec::new();
    };
    let Ok(Json::Arr(items)) = jsondoc::parse(&raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

fn record_recent_folder(flea_path: &str) {
    if flea_path.is_empty() || flea_path == "/" {
        return;
    }
    let mut list = load_recent_folders();
    list.retain(|p| !p.eq_ignore_ascii_case(flea_path));
    list.insert(0, flea_path.to_string());
    list.truncate(24);
    let path = recent_folders_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body: Vec<String> = list.iter().map(|p| format!("\"{}\"", escape(p))).collect();
    let _ = fs::write(path, format!("[{}]", body.join(",")));
}

fn windows_favourite_folders() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(home) = flea::userfile::home() {
        out.push(win_to_flea(&home));
        for sub in ["Desktop", "Documents", "Downloads", "Pictures", "Videos", "Music"] {
            let p = home.join(sub);
            if p.is_dir() {
                out.push(win_to_flea(&p));
            }
        }
    }
    out
}

fn query_zoxide_folders() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("zoxide.exe")
        .args(["query", "-l"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(30)
                .map(|l| win_to_flea(Path::new(l)))
                .collect()
        })
        .unwrap_or_default()
}

fn win32_clip_get_files() -> (String, Vec<String>) {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return ("none".into(), Vec::new());
        }
        let hdrop = GetClipboardData(CF_HDROP);
        let mut paths = Vec::new();
        if !hdrop.is_null() {
            let count = DragQueryFileW(hdrop as _, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
            for i in 0..count {
                let needed = DragQueryFileW(hdrop as _, i, std::ptr::null_mut(), 0);
                if needed > 0 && needed < 32768 {
                    let mut buf = vec![0u16; (needed as usize) + 1];
                    DragQueryFileW(hdrop as _, i, buf.as_mut_ptr(), buf.len() as u32);
                    let s = wide_name_to_string(&buf);
                    if !s.is_empty() {
                        paths.push(win_to_flea(Path::new(&s)));
                    }
                }
            }
        }
        let mut op = if paths.is_empty() { "none" } else { "copy" };
        if !paths.is_empty() {
            let fmt_w = to_wide("Preferred DropEffect");
            let fmt = RegisterClipboardFormatW(fmt_w.as_ptr());
            if fmt != 0 {
                let heff = GetClipboardData(fmt);
                if !heff.is_null() {
                    let ptr = GlobalLock(heff) as *const u32;
                    if !ptr.is_null() {
                        let effect = *ptr;
                        GlobalUnlock(heff);
                        if (effect & DROPEFFECT_MOVE) != 0 {
                            op = "cut";
                        }
                    }
                }
            }
        }
        CloseClipboard();
        (op.into(), paths)
    }
}

fn win32_clip_set_files(op: &str, flea_paths: &[String]) -> Result<(), String> {
    let mut wide_list: Vec<u16> = Vec::new();
    for p in flea_paths {
        if let Some(wp) = flea_to_win(p) {
            wide_list.extend(OsStr::new(&wp).encode_wide());
            wide_list.push(0);
        }
    }
    if wide_list.is_empty() {
        return Err("no valid paths for clipboard".into());
    }
    wide_list.push(0);

    let hdr_size = std::mem::size_of::<DropFilesHeader>();
    let total_bytes = hdr_size + wide_list.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("OpenClipboard failed".into());
        }
        EmptyClipboard();
        let hdrop = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes);
        if hdrop.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc(CF_HDROP) failed".into());
        }
        let ptr = GlobalLock(hdrop) as *mut u8;
        if !ptr.is_null() {
            let hdr = ptr as *mut DropFilesHeader;
            (*hdr).p_files = hdr_size as u32;
            (*hdr).f_wide = 1;
            std::ptr::copy_nonoverlapping(
                wide_list.as_ptr() as *const u8,
                ptr.add(hdr_size),
                wide_list.len() * 2,
            );
            GlobalUnlock(hdrop);
            SetClipboardData(CF_HDROP, hdrop);
        }
        let fmt_w = to_wide("Preferred DropEffect");
        let fmt = RegisterClipboardFormatW(fmt_w.as_ptr());
        if fmt != 0 {
            let heff = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, std::mem::size_of::<u32>());
            if !heff.is_null() {
                let eptr = GlobalLock(heff) as *mut u32;
                if !eptr.is_null() {
                    *eptr = if op == "cut" { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };
                    GlobalUnlock(heff);
                    SetClipboardData(fmt, heff);
                }
            }
        }
        CloseClipboard();
    }
    Ok(())
}

fn duplicate_path(src: &Path) -> io::Result<PathBuf> {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("copy");
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for n in 1..=999usize {
        let candidate_name = if n == 1 {
            format!("{stem} (copy){ext}")
        } else {
            format!("{stem} (copy {n}){ext}")
        };
        let dst = parent.join(candidate_name);
        if !dst.exists() {
            copy_recursive(src, &dst)?;
            return Ok(dst);
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many copies"))
}

/// High-speed bounded recursive folder size walker using `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`.
/// Zero per-file `metadata()` syscalls, skips junctions/reparse points cleanly, cancels immediately on gen bump.
fn walk_dir_size_bounded(root: &Path, cancel_token: &AtomicU64, my_gen: u64) -> (u64, bool) {
    let start = Instant::now();
    let mut total = 0u64;
    let mut count = 0usize;
    let mut partial = false;
    let mut stack = vec![root.to_path_buf()];
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };

    while let Some(dir) = stack.pop() {
        if cancel_token.load(Ordering::Acquire) != my_gen {
            return (total, true);
        }
        if count >= DIRSIZE_MAX_ENTRIES || start.elapsed().as_millis() >= DIRSIZE_MAX_MS {
            partial = true;
            break;
        }
        let mut pattern = dir.to_string_lossy().into_owned();
        if !pattern.ends_with('\\') {
            pattern.push('\\');
        }
        pattern.push('*');
        let pattern_w = to_wide(&pattern);
        let handle = unsafe {
            FindFirstFileExW(
                pattern_w.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }
        loop {
            let name = wide_name_to_string(&data.cFileName);
            if name != "." && name != ".." {
                count += 1;
                if count >= DIRSIZE_MAX_ENTRIES {
                    partial = true;
                    break;
                }
                let attrs = data.dwFileAttributes;
                if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                        stack.push(dir.join(&name));
                    }
                } else {
                    let sz = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    total = total.saturating_add(sz);
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }
        unsafe { FindClose(handle) };
    }
    (total, partial)
}

pub(crate) fn open_with_shell(path: &Path) {
    let w = to_wide(&path.to_string_lossy());
    let op = to_wide("open");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOW,
        );
    }
}

fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fast_fs::copy_tree_fast(src, dst)
}

fn flea_plugins_dir() -> PathBuf {
    flea::userfile::config_home()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("flea")
        .join("plugins")
}

fn flea_plugins_state_path() -> PathBuf {
    flea::userfile::config_home()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("flea")
        .join("plugins.json")
}

fn load_plugins_state() -> Json {
    fs::read_to_string(flea_plugins_state_path())
        .ok()
        .and_then(|s| jsondoc::parse(&s).ok())
        .unwrap_or_else(|| Json::Obj(Vec::new()))
}

fn save_plugin_enabled(id: &str, on: bool) -> io::Result<()> {
    let path = flea_plugins_state_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let state = load_plugins_state();
    let mut map: Vec<(String, bool)> = Vec::new();
    if let Some(Json::Obj(entries)) = state.get(plugin_store::KEY) {
        for (k, v) in entries {
            if k != id {
                let en = v
                    .get("enabled")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                map.push((k.clone(), en));
            }
        }
    }
    map.push((id.to_string(), on));
    map.sort_by(|a, b| a.0.cmp(&b.0));
    let body: Vec<String> = map
        .into_iter()
        .map(|(k, en)| format!(r#""{}":{{"enabled":{}}}"#, escape(&k), en))
        .collect();
    fs::write(path, format!(r#"{{"plugins":{{{}}}}}"#, body.join(",")))
}

fn remove_plugin_state(id: &str) -> io::Result<()> {
    let path = flea_plugins_state_path();
    if !path.is_file() {
        return Ok(());
    }
    let state = load_plugins_state();
    let mut map: Vec<(String, bool)> = Vec::new();
    if let Some(Json::Obj(entries)) = state.get(plugin_store::KEY) {
        for (k, v) in entries {
            if k != id {
                let en = v
                    .get("enabled")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                map.push((k.clone(), en));
            }
        }
    }
    let body: Vec<String> = map
        .into_iter()
        .map(|(k, en)| format!(r#""{}":{{"enabled":{}}}"#, escape(&k), en))
        .collect();
    fs::write(path, format!(r#"{{"plugins":{{{}}}}}"#, body.join(",")))
}

fn discover_flea_plugins() -> Vec<Plugin> {
    let dir = flea_plugins_dir();
    let state = load_plugins_state();
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    let mut folders: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    folders.sort();
    for folder in folders {
        let mpath = folder.join("manifest.json");
        let Ok(raw) = fs::read_to_string(&mpath) else {
            continue;
        };
        if let Ok(m) = manifest::parse(&raw, false) {
            let id = m.id.clone();
            let enabled = plugin_store::enabled(&state, &id, id == "obuntu.tailscale");
            out.push(Plugin {
                identity: id,
                manifest: m,
                source: Source::Unknown,
                enabled,
                failure: None,
                mark_path: String::new(),
                settings: Vec::new(),
                shelf: None,
            });
        }
    }
    out
}

fn json_str<'a>(doc: &'a Json, key: &str) -> Option<&'a str> {
    doc.get(key).and_then(Json::as_str)
}

fn json_u64(doc: &Json, key: &str) -> Option<u64> {
    match doc.get(key) {
        Some(Json::Num(n)) => n.parse::<u64>().ok(),
        _ => None,
    }
}

fn json_bool(doc: &Json, key: &str) -> Option<bool> {
    doc.get(key).and_then(Json::as_bool)
}

struct SendHandle(usize);
impl SendHandle {
    fn from_handle(h: HANDLE) -> Self {
        Self(h as usize)
    }
    fn raw(&self) -> HANDLE {
        self.0 as HANDLE
    }
}

/// Live NTFS/FAT directory watcher using overlapped `ReadDirectoryChangesW`.
/// Cancels in <1 ms on directory change or quit without leaking threads or handles.
struct DirWatcher {
    stop_event: SendHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DirWatcher {
    fn start(win_dir: PathBuf, flea_path: String, writer: Arc<Mutex<io::Stdout>>) -> Option<Self> {
        let stop_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if stop_raw.is_null() {
            return None;
        }
        let dir_w = to_wide(&win_dir.to_string_lossy());
        let dir_raw = unsafe {
            CreateFileW(
                dir_w.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if dir_raw == INVALID_HANDLE_VALUE || dir_raw.is_null() {
            unsafe { CloseHandle(stop_raw) };
            return None;
        }
        let io_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if io_raw.is_null() {
            unsafe {
                CloseHandle(dir_raw);
                CloseHandle(stop_raw);
            }
            return None;
        }
        let stop_bg = SendHandle::from_handle(stop_raw);
        let dir_bg = SendHandle::from_handle(dir_raw);
        let io_bg = SendHandle::from_handle(io_raw);

        let thread = std::thread::Builder::new()
            .name("flea-win-dirwatch".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                let flags = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES;
                let handles = [stop_bg.raw(), io_bg.raw()];
                loop {
                    unsafe { ResetEvent(io_bg.raw()) };
                    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
                    ov.hEvent = io_bg.raw();
                    let mut bytes = 0u32;
                    let ok = unsafe {
                        ReadDirectoryChangesW(
                            dir_bg.raw(),
                            buf.as_mut_ptr() as *mut _,
                            buf.len() as u32,
                            0,
                            flags,
                            &mut bytes,
                            &mut ov,
                            None,
                        )
                    };
                    if ok == 0 {
                        break;
                    }
                    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        unsafe { CancelIoEx(dir_bg.raw(), &ov) };
                        let mut dummy = 0u32;
                        unsafe { GetOverlappedResult(dir_bg.raw(), &ov, &mut dummy, 1) };
                        break;
                    }
                    if wait != WAIT_OBJECT_0 + 1 {
                        break;
                    }
                    let mut transferred = 0u32;
                    let res = unsafe { GetOverlappedResult(dir_bg.raw(), &ov, &mut transferred, 0) };
                    if res == 0 {
                        break;
                    }
                    let notice = format!(r#"{{"t":"changed","path":"{}"}}"#, escape(&flea_path));
                    write_line(&writer, &notice);
                }
                unsafe {
                    CloseHandle(io_bg.raw());
                    CloseHandle(dir_bg.raw());
                }
            })
            .ok();

        if thread.is_none() {
            unsafe {
                CloseHandle(io_raw);
                CloseHandle(dir_raw);
                CloseHandle(stop_raw);
            }
            return None;
        }
        Some(Self {
            stop_event: SendHandle::from_handle(stop_raw),
            thread,
        })
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop_event.raw()) };
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        unsafe { CloseHandle(self.stop_event.raw()) };
    }
}

struct TrackedJob {
    id: u64,
    kind: String,
    head: String,
    file: String,
    done: usize,
    total: usize,
    state: &'static str,
    undo: bool,
}

impl TrackedJob {
    fn json(&self) -> String {
        format!(
            r#"{{"id":{},"kind":"{}","head":"{}","file":"{}","done":{},"total":{},"bytes":0,"totalBytes":0,"itemBytes":0,"rate":0,"left":null,"state":"{}","reason":"","output":[],"undo":{},"cancelled":false}}"#,
            self.id,
            escape(&self.kind),
            escape(&self.head),
            escape(&self.file),
            self.done,
            self.total,
            self.state,
            self.undo
        )
    }
}

struct BackendState {
    path: String,
    win_dir: Option<PathBuf>,
    last_recent: String,
    all_rows: Vec<RowEntry>,
    visible: Vec<usize>,
    listing_id: usize,
    hidden: bool,
    sort_by: SortBy,
    desc: bool,
    dirs_first: bool,
    filter: String,
    dirsize_gen: Arc<AtomicU64>,
    dirsize_cache: Arc<Mutex<HashMap<String, (u64, bool)>>>,
    watcher: Option<DirWatcher>,
    recycle_bin: recycle_bin::RecycleBinState,
    thumbs: thumbs::ThumbPool,
    search: Option<search::SearchSession>,
    prev_search_names: Vec<String>,
    menu: menu_actions::MenuActionState,
    undo: undo::UndoJournal,
    git: git::GitState,
    jobs: Vec<TrackedJob>,
    outline_open: BTreeSet<String>,
    outline_disabled: bool,
    listed_open_names: Vec<String>,
    next_job_id: u64,
}

impl BackendState {
    fn new(writer: Arc<Mutex<io::Stdout>>) -> Self {
        let path = home_flea_path();
        let win_dir = flea_to_win(&path);
        Self {
            path,
            win_dir,
            last_recent: String::new(),
            all_rows: Vec::new(),
            visible: Vec::new(),
            listing_id: 0,
            hidden: false,
            sort_by: SortBy::Name,
            desc: false,
            dirs_first: true,
            filter: String::new(),
            dirsize_gen: Arc::new(AtomicU64::new(1)),
            dirsize_cache: Arc::new(Mutex::new(HashMap::new())),
            watcher: None,
            recycle_bin: recycle_bin::RecycleBinState::default(),
            thumbs: thumbs::ThumbPool::new(writer),
            search: None,
            prev_search_names: Vec::new(),
            menu: menu_actions::MenuActionState::default(),
            undo: undo::UndoJournal::default(),
            git: git::GitState::default(),
            jobs: Vec::new(),
            outline_open: BTreeSet::new(),
            outline_disabled: false,
            listed_open_names: Vec::new(),
            next_job_id: 1,
        }
    }

    fn expand_outline_rows(&mut self, mut top: Vec<RowEntry>) -> Vec<RowEntry> {
        self.listed_open_names.clear();
        sort_rows(&mut top, self.sort_by, self.desc, self.dirs_first);
        if self.outline_disabled || self.outline_open.is_empty() {
            return top;
        }
        let base_prefix = format!("{}/", self.path.trim_end_matches('/'));
        let has_any = self
            .outline_open
            .iter()
            .any(|p| p.to_ascii_lowercase().starts_with(&base_prefix.to_ascii_lowercase()));
        if !has_any {
            return top;
        }
        let mut out = Vec::with_capacity(top.len() + 32);
        let mut open_names = Vec::new();
        self.append_outline_level(&base_prefix, "", top, 0, &mut out, &mut open_names);
        self.listed_open_names = open_names;
        out
    }

    fn append_outline_level(
        &self,
        base_prefix: &str,
        rel_prefix: &str,
        entries: Vec<RowEntry>,
        depth: usize,
        out: &mut Vec<RowEntry>,
        open_names: &mut Vec<String>,
    ) {
        if depth > 12 {
            return;
        }
        for mut row in entries {
            let rel_name = if rel_prefix.is_empty() {
                row.name.clone()
            } else {
                format!("{rel_prefix}/{}", row.name)
            };
            let is_dir = row.dir;
            row.name = rel_name.clone();
            out.push(row);
            if is_dir {
                let full_flea = format!("{base_prefix}{rel_name}");
                let is_open = self
                    .outline_open
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&full_flea));
                if is_open {
                    open_names.push(rel_name.clone());
                    if let Ok(mut children) = read_dir_entries(&full_flea, self.hidden) {
                        sort_rows(&mut children, self.sort_by, self.desc, self.dirs_first);
                        self.append_outline_level(
                            base_prefix,
                            &rel_name,
                            children,
                            depth + 1,
                            out,
                            open_names,
                        );
                    }
                }
            }
        }
    }

    fn record_job(&mut self, job: TrackedJob) -> String {
        let line = format!(r#"{{"t":"job","job":{},"unfinished":0}}"#, job.json());
        if let Some(existing) = self.jobs.iter_mut().find(|j| j.id == job.id) {
            *existing = job;
        } else {
            self.jobs.push(job);
            if self.jobs.len() > 32 {
                self.jobs.remove(0);
            }
        }
        line
    }

    fn reload_current(&mut self, writer: &Arc<Mutex<io::Stdout>>) {
        if let Ok(entries) = read_dir_entries(&self.path, self.hidden) {
            self.all_rows = self.expand_outline_rows(entries);
            if self.listed_open_names.is_empty() {
                self.apply_sort_and_filter();
            } else {
                self.visible = (0..self.all_rows.len()).collect();
            }
            self.emit_listing(writer, 120, None, None);
        }
    }

    fn alloc_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        id
    }

    fn visible_row(&self, idx: usize) -> Option<&RowEntry> {
        self.visible.get(idx).and_then(|&raw| self.all_rows.get(raw))
    }

    fn visible_win_path(&self, idx: usize) -> Option<PathBuf> {
        let row = self.visible_row(idx)?;
        match &self.win_dir {
            Some(dir) => {
                if row.name.contains('/') {
                    Some(dir.join(row.name.replace('/', "\\")))
                } else {
                    Some(dir.join(&row.name))
                }
            }
            None => Some(PathBuf::from(format!("{}\\", row.name))),
        }
    }

    fn watch_current(&mut self, writer: &Arc<Mutex<io::Stdout>>) {
        self.watcher = None;
        if let Some(win_dir) = self.win_dir.clone() {
            self.watcher = DirWatcher::start(win_dir, self.path.clone(), writer.clone());
        }
    }

    fn apply_sort_and_filter(&mut self) {
        self.visible.clear();
        if self.filter.is_empty() {
            self.visible.extend(0..self.all_rows.len());
        } else {
            let q = self.filter.to_ascii_lowercase();
            for (i, r) in self.all_rows.iter().enumerate() {
                if r.name.to_ascii_lowercase().contains(&q) {
                    self.visible.push(i);
                }
            }
        }
        sort_indices(
            &mut self.visible,
            &self.all_rows,
            self.sort_by,
            self.desc,
            self.dirs_first,
        );
    }

    fn emit_listing(
        &mut self,
        writer: &Arc<Mutex<io::Stdout>>,
        first: usize,
        gen_num: Option<u64>,
        picker_gen: Option<u64>,
    ) {
        self.listing_id += 1;
        let total = self.visible.len();
        let mut extra = String::new();
        if let Some(g) = gen_num {
            extra.push_str(&format!(r#","gen":{g}"#));
        }
        if let Some(pg) = picker_gen {
            extra.push_str(&format!(r#","pickerGen":{pg}"#));
        }
        if !self.listed_open_names.is_empty() {
            let open_json: Vec<String> = self
                .listed_open_names
                .iter()
                .map(|n| format!(r#"{{"n":"{}","w":true}}"#, escape(n)))
                .collect();
            extra.push_str(&format!(r#","open":[{}]"#, open_json.join(",")));
        }
        let listed = format!(
            r#"{{"t":"listed","path":"{}","n":{total},"w":true,"class":""{extra}}}"#,
            escape(&self.path)
        );
        let take = first.max(80).min(total);
        let rows_line = format_rows_indexed(0, self.listing_id, &self.all_rows, &self.visible[..take]);
        write_line(writer, &listed);
        write_line(writer, &rows_line);
    }
}

pub(crate) fn write_line(writer: &Arc<Mutex<io::Stdout>>, line: &str) {
    if let Ok(mut out) = writer.lock() {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn unique_keep_path(dest_dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let base = dest_dir.join(name);
    if !base.exists() {
        return base;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for n in 1..=9999usize {
        let candidate = dest_dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

fn run_backend() -> i32 {
    let writer = Arc::new(Mutex::new(io::stdout()));
    let mut state = BackendState::new(Arc::clone(&writer));
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());

    for raw in reader.lines() {
        let Ok(line) = raw else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(doc) = jsondoc::parse(line) else {
            continue;
        };
        let cmd = json_str(&doc, "c").unwrap_or("");
        match cmd {
            "quit" => {
                // Cancel any background dirsize walker, thumbs, search, and watcher immediately so flea-gui closes in <10ms!
                state.dirsize_gen.fetch_add(1, Ordering::AcqRel);
                state.thumbs.shutdown();
                state.search = None;
                state.watcher = None;
                std::process::exit(0);
            }
            "list" => {
                state.search = None;
                state.thumbs.reset();
                let raw_path = json_str(&doc, "path").unwrap_or("/");
                let normalized = if raw_path.len() >= 2 && raw_path.as_bytes()[1] == b':' {
                    format!("/{}", raw_path.replace('\\', "/"))
                } else {
                    raw_path.replace('\\', "/")
                };
                if let Some(h) = json_bool(&doc, "hidden") {
                    state.hidden = h;
                }
                if let Some(ord) = json_str(&doc, "order") {
                    state.sort_by = SortBy::parse(ord);
                }
                if let Some(d) = json_bool(&doc, "desc") {
                    state.desc = d;
                }
                if let Some(df) = json_bool(&doc, "dirsFirst") {
                    state.dirs_first = df;
                }
                let first = json_u64(&doc, "first").unwrap_or(120) as usize;
                let gen_num = json_u64(&doc, "gen");
                let picker_gen = json_u64(&doc, "pickerGen");
                state.dirsize_gen.fetch_add(1, Ordering::AcqRel);
                match read_dir_entries(&normalized, state.hidden) {
                    Ok(entries) => {
                        let new_path = if normalized.is_empty() { "/".into() } else { normalized };
                        let changed_dir = new_path != state.path || state.watcher.is_none();
                        state.path = new_path;
                        state.win_dir = flea_to_win(&state.path);
                        let prev_len = state.all_rows.len();
                        state.all_rows = state.expand_outline_rows(entries);
                        state.filter.clear();
                        if state.listed_open_names.is_empty() {
                            state.apply_sort_and_filter();
                        } else {
                            state.visible = (0..state.all_rows.len()).collect();
                        }
                        state.emit_listing(&writer, first, gen_num, picker_gen);
                        if !state.last_recent.eq_ignore_ascii_case(&state.path) {
                            state.last_recent = state.path.clone();
                            record_recent_folder(&state.path);
                        }
                        if changed_dir {
                            state.watch_current(&writer);
                        }
                        if prev_len > 2000 && state.all_rows.len() < 512 {
                            state.all_rows.shrink_to_fit();
                            state.visible.shrink_to_fit();
                            flea::heap::give_back();
                        }
                    }
                    Err(err) => {
                        let e = format!(
                            r#"{{"t":"error","where":"list","path":"{}","msg":"{}","mode":0}}"#,
                            escape(&normalized),
                            escape(&err.to_string())
                        );
                        write_line(&writer, &e);
                    }
                }
            }
            "outline" => {
                if json_bool(&doc, "undo").unwrap_or(false) {
                    write_line(&writer, r#"{"t":"outlineundone"}"#);
                } else if doc.get("settle").is_some() {
                    write_line(
                        &writer,
                        &format!(r#"{{"t":"outlinedrew","listing":{},"drawn":[],"left":[]}}"#, state.listing_id),
                    );
                } else {
                    if let Some(en) = json_bool(&doc, "enabled") {
                        state.outline_disabled = !en;
                    }
                    let open = json_bool(&doc, "open").unwrap_or(true);
                    let mut req_rows = Vec::new();
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    req_rows.push(idx);
                                }
                            }
                        }
                    } else if let Some(idx) = json_u64(&doc, "row") {
                        req_rows.push(idx as usize);
                    }
                    let mut changed = false;
                    for idx in req_rows {
                        if let (Some(row), Some(wp)) = (state.visible_row(idx), state.visible_win_path(idx)) {
                            if row.dir {
                                let fp = win_to_flea(&wp);
                                if open {
                                    state.outline_open.insert(fp);
                                } else {
                                    let prefix = format!("{}/", fp.to_ascii_lowercase());
                                    state.outline_open.retain(|p| {
                                        let pl = p.to_ascii_lowercase();
                                        pl != fp.to_ascii_lowercase() && !pl.starts_with(&prefix)
                                    });
                                }
                                changed = true;
                            }
                        }
                    }
                    if changed || doc.get("enabled").is_some() {
                        let first = json_u64(&doc, "first").unwrap_or(320) as usize;
                        let picker_gen = json_u64(&doc, "pickerGen");
                        if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                            state.all_rows = state.expand_outline_rows(entries);
                            if state.listed_open_names.is_empty() {
                                state.apply_sort_and_filter();
                            } else {
                                state.visible = (0..state.all_rows.len()).collect();
                            }
                            state.emit_listing(&writer, first, None, picker_gen);
                        }
                    }
                }
            }
            "window" => {
                let start = json_u64(&doc, "start").unwrap_or(0) as usize;
                let count = json_u64(&doc, "count").unwrap_or(100) as usize;
                let end = start.saturating_add(count).min(state.visible.len());
                let slice = if start < end {
                    &state.visible[start..end]
                } else {
                    &[]
                };
                let rows_line = format_rows_indexed(start, state.listing_id, &state.all_rows, slice);
                write_line(&writer, &rows_line);
            }
            "sort" => {
                if let Some(ord) = json_str(&doc, "by").or_else(|| json_str(&doc, "order")) {
                    state.sort_by = SortBy::parse(ord);
                }
                if let Some(d) = json_bool(&doc, "desc") {
                    state.desc = d;
                }
                if let Some(df) = json_bool(&doc, "foldersFirst").or_else(|| json_bool(&doc, "dirsFirst")) {
                    state.dirs_first = df;
                }
                if let Some(h) = json_bool(&doc, "hidden") {
                    if h != state.hidden {
                        state.hidden = h;
                        if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                            state.all_rows = entries;
                        }
                    }
                }
                let first = json_u64(&doc, "first").unwrap_or(120) as usize;
                let gen_num = json_u64(&doc, "gen");
                state.apply_sort_and_filter();
                state.emit_listing(&writer, first, gen_num, None);
            }
            "listpaths" => {
                let first = json_u64(&doc, "first").unwrap_or(120) as usize;
                let mut rows = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for item in arr {
                        let Some(p_str) = item.as_str() else { continue };
                        let Some(wp) = flea_to_win(p_str) else { continue };
                        let Ok(meta) = fs::symlink_metadata(&wp) else { continue };
                        let dir = meta.is_dir();
                        let size = if dir { 0 } else { meta.len() };
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let leaf = wp
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(p_str);
                        let (icon, kind) = classify_icon_and_kind(leaf, dir);
                        rows.push(RowEntry {
                            name: win_to_flea(&wp),
                            dir,
                            size,
                            mtime,
                            icon,
                            kind,
                        });
                    }
                }
                state.search = None;
                state.thumbs.reset();
                state.all_rows = rows;
                state.visible = (0..state.all_rows.len()).collect();
                state.emit_listing(&writer, first, None, None);
            }
            "filter" => {
                let started = Instant::now();
                let query = json_str(&doc, "query")
                    .or_else(|| json_str(&doc, "text"))
                    .unwrap_or("");
                let id = json_u64(&doc, "id").unwrap_or(0);
                let total = state.visible.len();
                let narrowed = flea::ui_logic_listing_filter::narrow(
                    query,
                    state
                        .visible
                        .iter()
                        .enumerate()
                        .map(|(row, &raw_idx)| (row, state.all_rows[raw_idx].name.as_str())),
                );
                let mut reply = format!(
                    r#"{{"t":"filtered","id":{id},"query":"{}","n":{total},"rows":"#,
                    escape(query)
                );
                match narrowed {
                    None => reply.push_str("null"),
                    Some(narrowed) => {
                        reply.push('[');
                        for (at, row) in narrowed.exact.iter().enumerate() {
                            if at > 0 {
                                reply.push(',');
                            }
                            use std::fmt::Write as _;
                            let _ = write!(reply, "{row}");
                        }
                        reply.push(']');
                        if narrowed.exact.is_empty() && !narrowed.close.is_empty() {
                            reply.push_str(r#","close":["#);
                            for (at, row) in narrowed.close.iter().enumerate() {
                                if at > 0 {
                                    reply.push(',');
                                }
                                use std::fmt::Write as _;
                                let _ = write!(reply, "{row}");
                            }
                            reply.push(']');
                        }
                    }
                }
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                reply.push_str(&format!(r#","ms":{ms:.3},"listing":{}}}"#, state.listing_id));
                write_line(&writer, &reply);
            }
            "code" => {
                let reply = code_preview::handle(&doc);
                write_line(&writer, &reply);
            }
            "thumbwarm" => {}
            "thumbcancel" => {
                let mut rows = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                rows.push(idx);
                            }
                        }
                    }
                }
                if rows.is_empty() {
                    state.thumbs.reset();
                } else {
                    state.thumbs.cancel_rows(&rows);
                }
            }
            "thumb" => {
                let cache_only = json_bool(&doc, "cacheOnly").unwrap_or(false);
                let refresh = json_bool(&doc, "refresh").unwrap_or(false);
                let tag = match (
                    json_str(&doc, "thumbToken"),
                    json_str(&doc, "thumbPath"),
                    json_u64(&doc, "thumbListing"),
                ) {
                    (Some(token), Some(path), Some(listing)) if !token.is_empty() => {
                        Some(thumbs::ThumbTag {
                            token: token.to_string(),
                            path: path.to_string(),
                            listing,
                        })
                    }
                    _ => None,
                };
                let generation = state.thumbs.current_gen();
                let mut rows = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                rows.push(idx);
                            }
                        }
                    }
                }
                for row_idx in rows {
                    let started = Instant::now();
                    let Some(row) = state.visible_row(row_idx) else {
                        continue;
                    };
                    let Some(win_path) = state.visible_win_path(row_idx) else {
                        continue;
                    };
                    if row.dir || !thumbs::ThumbPool::is_thumbnailable_name(&row.name) {
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        write_line(
                            &writer,
                            &thumbs::format_thumbed(row_idx, "", ms, tag.as_ref()),
                        );
                        continue;
                    }
                    state.thumbs.submit(thumbs::ThumbJob {
                        generation,
                        row: row_idx,
                        trash_id: None,
                        win_path,
                        mtime: row.mtime,
                        size: row.size,
                        cache_only,
                        refresh,
                        tag: tag.clone(),
                        started,
                    });
                }
            }
            "trashthumbcancel" => {}
            "trashthumb" => {
                let id = json_u64(&doc, "id").unwrap_or(0) as usize;
                let cache_only = json_bool(&doc, "cacheOnly").unwrap_or(false);
                let original = json_str(&doc, "original").unwrap_or("");
                let raw_path = json_str(&doc, "path").unwrap_or("");
                let data_path = raw_path
                    .strip_prefix("trash://")
                    .unwrap_or(raw_path);
                let leaf = original.rsplit('/').next().unwrap_or(original);
                if !thumbs::ThumbPool::is_thumbnailable_name(leaf) {
                    write_line(&writer, &thumbs::format_trashthumbed(id, ""));
                } else if let Some(wp) = flea_to_win(data_path) {
                    if let Ok(meta) = fs::metadata(&wp) {
                        if meta.is_file() {
                            let mtime = json_u64(&doc, "mtime").unwrap_or(0) as i64;
                            state.thumbs.submit(thumbs::ThumbJob {
                                generation: state.thumbs.current_gen(),
                                row: id,
                                trash_id: Some(id),
                                win_path: wp,
                                mtime,
                                size: meta.len(),
                                cache_only,
                                refresh: false,
                                tag: None,
                                started: Instant::now(),
                            });
                        } else {
                            write_line(&writer, &thumbs::format_trashthumbed(id, ""));
                        }
                    } else {
                        write_line(&writer, &thumbs::format_trashthumbed(id, ""));
                    }
                } else {
                    write_line(&writer, &thumbs::format_trashthumbed(id, ""));
                }
            }
            "searchopen" => {
                let raw_path = json_str(&doc, "path").unwrap_or(&state.path);
                let normalized = if raw_path.len() >= 2 && raw_path.as_bytes()[1] == b':' {
                    format!("/{}", raw_path.replace('\\', "/"))
                } else {
                    raw_path.replace('\\', "/")
                };
                let hidden = json_bool(&doc, "hidden").unwrap_or(state.hidden);
                state.search = None;
                if let Some(win_dir) = flea_to_win(&normalized) {
                    state.search = Some(search::SearchSession::open(
                        normalized.clone(),
                        win_dir,
                        hidden,
                    ));
                }
                write_line(
                    &writer,
                    &format!(r#"{{"t":"searchopened","path":"{}"}}"#, escape(&normalized)),
                );
            }
            "searchquery" => {
                let query = json_str(&doc, "query").unwrap_or("");
                let generation = json_u64(&doc, "gen").unwrap_or(0) as usize;
                let count = json_u64(&doc, "count").unwrap_or(120) as usize;
                if let Some(sess) = state.search.as_mut() {
                    state.prev_search_names = state.all_rows.iter().map(|r| r.name.clone()).collect();
                    let (rows, scanned, ms, walking, reason) = sess.query(query, generation);
                    let scope_flea = sess.scope_flea.clone();
                    let scope_win = sess.scope_win.clone();
                    state.path = scope_flea;
                    state.win_dir = Some(scope_win);
                    state.thumbs.reset();
                    state.all_rows = rows;
                    state.visible = (0..state.all_rows.len()).collect();
                    let total = state.visible.len();
                    state.emit_listing(&writer, count, Some(generation as u64), None);
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"searched","n":{total},"scanned":{scanned},"ms":{ms:.3},"cancelled":false,"gen":{generation},"walking":{walking},"partial":{},"partial_reason":"{reason}"}}"#,
                            !reason.is_empty()
                        ),
                    );
                }
            }
            "searchcancel" => {
                if let Some(sess) = state.search.as_ref() {
                    sess.cancel();
                    let scanned = sess.scanned();
                    let total = state.visible.len();
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"searched","n":{total},"scanned":{scanned},"ms":0.100,"cancelled":true,"gen":0,"walking":false,"partial":true,"partial_reason":"cancelled"}}"#
                        ),
                    );
                }
            }
            "searchclose" => {
                let closed_path = state
                    .search
                    .take()
                    .map(|s| s.scope_flea.clone())
                    .unwrap_or_else(|| state.path.clone());
                state.prev_search_names.clear();
                flea::heap::give_back();
                write_line(
                    &writer,
                    &format!(r#"{{"t":"searchclosed","path":"{}"}}"#, escape(&closed_path)),
                );
            }
            "searchremap" => {
                let generation = json_u64(&doc, "gen").unwrap_or(0);
                let from = json_u64(&doc, "from").unwrap_or(0);
                let cursor = json_u64(&doc, "cursor").unwrap_or(u64::MAX) as usize;
                let mut req_rows = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                req_rows.push(idx);
                            }
                        }
                    }
                }
                let (mapped, mapped_cursor) = if let Some(sess) = state.search.as_ref() {
                    sess.remap(&state.prev_search_names, &req_rows, cursor)
                } else {
                    (Vec::new(), None)
                };
                let rows_s: Vec<String> = mapped.iter().map(|r| r.to_string()).collect();
                let cursor_json = mapped_cursor
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".into());
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"searchremap","ok":true,"gen":{generation},"from":{from},"listing":{},"rows":[{}],"cursor":{cursor_json}}}"#,
                        state.listing_id,
                        rows_s.join(",")
                    ),
                );
            }
            "search" => {
                let raw_path = json_str(&doc, "path").unwrap_or(&state.path);
                let query = json_str(&doc, "query").unwrap_or("");
                let hidden = json_bool(&doc, "hidden").unwrap_or(state.hidden);
                if let Some((rows, scanned, ms)) = search::one_shot(raw_path, query, hidden) {
                    state.path = raw_path.replace('\\', "/");
                    state.win_dir = flea_to_win(&state.path);
                    state.thumbs.reset();
                    state.all_rows = rows;
                    state.visible = (0..state.all_rows.len()).collect();
                    let total = state.visible.len();
                    state.emit_listing(&writer, 120, None, None);
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"searched","n":{total},"scanned":{scanned},"ms":{ms:.3},"cancelled":false,"walking":false,"partial":false,"partial_reason":""}}"#
                        ),
                    );
                }
            }
            "fsinfo" => {
                let free = free_disk_bytes(&state.path);
                let fs_name = volume_fs_name(&state.path);
                let line = format!(
                    r#"{{"t":"fsinfo","fs":"{}","free":{free},"path":"{}","class":"","tagable":false}}"#,
                    escape(&fs_name),
                    escape(&state.path)
                );
                write_line(&writer, &line);
            }
            "dirsizecancel" => {
                state.dirsize_gen.fetch_add(1, Ordering::AcqRel);
            }
            "dirsize" => {
                let req_listing = json_u64(&doc, "listing").map(|v| v as usize).unwrap_or(state.listing_id);
                let mut indices: Vec<usize> = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                indices.push(idx);
                            }
                        }
                    }
                } else if let Some(idx) = json_u64(&doc, "row") {
                    indices.push(idx as usize);
                }
                let my_gen = state.dirsize_gen.load(Ordering::Acquire);
                let mut tasks: Vec<(usize, String, PathBuf)> = Vec::new();
                for idx in indices {
                    if let Some(row) = state.visible_row(idx) {
                        if row.dir {
                            if let Some(full_win) = state.visible_win_path(idx) {
                                let key = full_win.to_string_lossy().into_owned();
                                let cached = state
                                    .dirsize_cache
                                    .lock()
                                    .ok()
                                    .and_then(|c| c.get(&key).copied());
                                if let Some((bytes, partial)) = cached {
                                    let reply = format!(
                                        r#"{{"t":"dirsized","listing":{req_listing},"row":{idx},"bytes":{bytes},"partial":{partial},"ms":0.1}}"#
                                    );
                                    write_line(&writer, &reply);
                                } else {
                                    tasks.push((idx, key, full_win));
                                }
                            }
                        }
                    }
                }
                if !tasks.is_empty() {
                    let w = writer.clone();
                    let cancel = state.dirsize_gen.clone();
                    let cache = state.dirsize_cache.clone();
                    std::thread::spawn(move || {
                        for (idx, key, path) in tasks {
                            if cancel.load(Ordering::Acquire) != my_gen {
                                break;
                            }
                            let t0 = Instant::now();
                            let (bytes, partial) = walk_dir_size_bounded(&path, &cancel, my_gen);
                            if cancel.load(Ordering::Acquire) != my_gen {
                                break;
                            }
                            if let Ok(mut map) = cache.lock() {
                                if map.len() > 2048 {
                                    map.clear();
                                }
                                map.insert(key, (bytes, partial));
                            }
                            let ms = t0.elapsed().as_secs_f64() * 1000.0;
                            let reply = format!(
                                r#"{{"t":"dirsized","listing":{req_listing},"row":{idx},"bytes":{bytes},"partial":{partial},"ms":{ms:.3}}}"#
                            );
                            write_line(&w, &reply);
                        }
                    });
                }
            }
            "paths" => {
                let mut paths_out = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                if let Some(full_win) = state.visible_win_path(idx) {
                                    paths_out.push(format!("\"{}\"", escape(&win_to_flea(&full_win))));
                                }
                            }
                        }
                    }
                }
                write_line(&writer, &format!(r#"{{"t":"paths","paths":[{}]}}"#, paths_out.join(",")));
            }
            "peek" => {
                let p = json_str(&doc, "path").unwrap_or("/");
                let hidden = json_bool(&doc, "hidden").unwrap_or(false);
                let mut dirs = Vec::new();
                if let Ok(entries) = read_dir_entries(p, hidden) {
                    for e in entries.into_iter().filter(|e| e.dir).take(128) {
                        dirs.push(format!("\"{}\"", escape(&e.name)));
                    }
                }
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"peeked","path":"{}","hidden":{hidden},"failed":false,"mode":0,"dirs":[{}]}}"#,
                        escape(p),
                        dirs.join(",")
                    ),
                );
            }
            "jump" => {
                let t0 = Instant::now();
                let id = json_u64(&doc, "id").unwrap_or(0);
                let favs: Vec<String> = windows_favourite_folders()
                    .iter()
                    .map(|p| format!("\"{}\"", escape(p)))
                    .collect();
                let zox: Vec<String> = query_zoxide_folders()
                    .iter()
                    .map(|p| format!("\"{}\"", escape(p)))
                    .collect();
                let rec: Vec<String> = load_recent_folders()
                    .iter()
                    .map(|p| format!("\"{}\"", escape(p)))
                    .collect();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"jumped","id":{id},"favourites":[{}],"zoxide":[{}],"recent":[{}],"frecency":{{}},"ms":{ms:.3}}}"#,
                        favs.join(","),
                        zox.join(","),
                        rec.join(",")
                    ),
                );
            }
            "duplicate" => {
                if let Some(src) = json_str(&doc, "path").and_then(flea_to_win) {
                    match duplicate_path(&src) {
                        Ok(dst) => {
                            let flea_dst = win_to_flea(&dst);
                            state.undo.record("duplicate", vec![undo::UndoStep::Created { path: dst }]);
                            write_line(
                                &writer,
                                &format!(r#"{{"t":"duplicated","ok":true,"path":"{}"}}"#, escape(&flea_dst)),
                            );
                            state.reload_current(&writer);
                        }
                        Err(err) => {
                            write_line(
                                &writer,
                                &format!(
                                    r#"{{"t":"error","where":"duplicate","path":"{}","msg":"{}","mode":0}}"#,
                                    escape(&win_to_flea(&src)),
                                    escape(&err.to_string())
                                ),
                            );
                        }
                    }
                }
            }
            "delete" => {
                let mut targets = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                if let Some(full_win) = state.visible_win_path(idx) {
                                    targets.push(full_win);
                                }
                            }
                        }
                    }
                }
                fast_fs::delete_paths_fast(&targets);
                if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                    state.all_rows = entries;
                    state.apply_sort_and_filter();
                    state.emit_listing(&writer, 120, None, None);
                }
                flea::heap::give_back();
            }
            "emptytrash" => {
                // SHERB_NOCONFIRMATION (1) | SHERB_NOPROGRESSUI (2) | SHERB_NOSOUND (4)
                unsafe {
                    SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), 7);
                }
            }
            "trashbrowse" => {
                let reply = state.recycle_bin.handle(&doc);
                write_line(&writer, &reply);
            }
            "meta" => {
                let row_idx = json_u64(&doc, "row").unwrap_or(0) as usize;
                let token = json_u64(&doc, "token").unwrap_or(0);
                let want_archive = json_bool(&doc, "archive").unwrap_or(false);
                let want_text = json_bool(&doc, "text").unwrap_or(true);
                let owner = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
                let mut details = meta_probe::MetaDetails::default();
                if let (Some(r), Some(full_win)) = (state.visible_row(row_idx), state.visible_win_path(row_idx)) {
                    if let Some((target, target_dir)) = meta_probe::probe_symlink(&full_win) {
                        details.target = target;
                        details.target_dir = target_dir;
                    }
                    if r.dir {
                        if let Ok(sub) = read_dir_entries(&win_to_flea(&full_win), state.hidden) {
                            details.entries = sub.len();
                            for item in sub.iter().take(24) {
                                details.names_json.push(format!(
                                    r#"{{"n":"{}","d":{}}}"#,
                                    escape(&item.name),
                                    item.dir
                                ));
                            }
                        }
                    } else {
                        if let Some((w, h)) = meta_probe::sniff_image_dimensions(&full_win) {
                            details.w = w;
                            details.h = h;
                        } else if want_archive && meta_probe::is_archive_name(&r.name) {
                            match meta_probe::probe_archive(&full_win) {
                                Ok((cnt, names)) => {
                                    details.entries = cnt;
                                    details.names_json = names;
                                }
                                Err(()) => {
                                    details.afailed = true;
                                }
                            }
                        } else if want_text && r.size <= 512 * 1024 {
                            if let Ok(text) = fs::read_to_string(&full_win) {
                                details.lines = text.lines().count();
                            }
                        }
                    }
                }
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"meta","row":{row_idx},"token":{token},"w":{},"h":{},"orient":1,"ms":0,"rate":0,"entries":{},"unpacked":0,"afailed":{},"names":[{}],"lines":{},"partial":false,"lfailed":false,"frames":0,"photo":null,"target":"{}","targetdir":{},"raw":null,"owner":"{}"}}"#,
                        details.w,
                        details.h,
                        details.entries,
                        details.afailed,
                        details.names_json.join(","),
                        details.lines,
                        escape(&details.target),
                        details.target_dir,
                        escape(&owner)
                    ),
                );
            }
            "owner" => {
                let row_idx = json_u64(&doc, "row").unwrap_or(0);
                let token = json_u64(&doc, "token").unwrap_or(0);
                let owner = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"owner","row":{row_idx},"token":{token},"owner":"{}"}}"#,
                        escape(&owner)
                    ),
                );
            }
            "shebang" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &format!(r#"{{"t":"shebang","id":{id},"executable":false,"shebang":""}}"#));
            }
            "devs" => {
                let id = json_u64(&doc, "id");
                let mut pairs = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        let Some(ps) = p.as_str() else { continue };
                        let dev_id: u64 = flea_to_win(ps)
                            .and_then(|wp| {
                                let s = wp.to_string_lossy();
                                let b = s.as_bytes();
                                if b.len() >= 2 && b[1] == b':' {
                                    Some(u64::from(b[0].to_ascii_uppercase()))
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        pairs.push(format!(r#""{}":{dev_id}"#, escape(ps)));
                    }
                }
                let id_part = id.map(|i| format!(r#","id":{i}"#)).unwrap_or_default();
                write_line(&writer, &format!(r#"{{"t":"devs","devs":{{{}}}{id_part}}}"#, pairs.join(",")));
            }
            "locate" => {
                if let Some(p_str) = json_str(&doc, "path") {
                    let target_lower = p_str.replace('\\', "/").to_ascii_lowercase();
                    let found_idx = (0..state.visible.len()).find(|&idx| {
                        state
                            .visible_win_path(idx)
                            .is_some_and(|wp| win_to_flea(&wp).to_ascii_lowercase() == target_lower)
                    });
                    let idx_json = found_idx
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "-1".into());
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"located","directory":"{}","path":"{}","index":{idx_json}}}"#,
                            escape(&state.path),
                            escape(p_str)
                        ),
                    );
                } else {
                    let id = json_u64(&doc, "id").unwrap_or(0);
                    let transfer_id = json_u64(&doc, "transferId").unwrap_or(0);
                    let mut matches = Vec::new();
                    if let Some(Json::Arr(arr)) = doc.get("paths") {
                        for p in arr {
                            let Some(ps) = p.as_str() else { continue };
                            let target_lower = ps.replace('\\', "/").to_ascii_lowercase();
                            if let Some(idx) = (0..state.visible.len()).find(|&i| {
                                state
                                    .visible_win_path(i)
                                    .is_some_and(|wp| win_to_flea(&wp).to_ascii_lowercase() == target_lower)
                            }) {
                                matches.push(format!(r#"{{"path":"{}","index":{idx}}}"#, escape(ps)));
                            }
                        }
                    }
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"located","directory":"{}","id":{id},"transferId":{transfer_id},"matches":[{}],"ok":true,"error":""}}"#,
                            escape(&state.path),
                            matches.join(",")
                        ),
                    );
                }
            }
            "mkdir" => {
                let parent_win = json_str(&doc, "path")
                    .and_then(flea_to_win)
                    .or_else(|| flea_to_win(&state.path));
                if let (Some(base), Some(name)) = (parent_win, json_str(&doc, "name")) {
                    if !undo::valid_leaf_for_create(name) {
                        write_line(
                            &writer,
                            &format!(r#"{{"t":"error","where":"mkdir","path":"{}","msg":"Invalid folder name.","mode":0}}"#, escape(name)),
                        );
                    } else {
                        let target = base.join(name);
                        match fs::create_dir(&target) {
                            Ok(()) => {
                                let flea_dst = win_to_flea(&target);
                                state.undo.record("mkdir", vec![undo::UndoStep::Created { path: target }]);
                                write_line(
                                    &writer,
                                    &format!(r#"{{"t":"made","ok":true,"path":"{}"}}"#, escape(&flea_dst)),
                                );
                                state.reload_current(&writer);
                            }
                            Err(err) => {
                                write_line(
                                    &writer,
                                    &format!(
                                        r#"{{"t":"error","where":"mkdir","path":"{}","msg":"{}","mode":0}}"#,
                                        escape(name),
                                        escape(&err.to_string())
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            "newfile" => {
                let parent_win = json_str(&doc, "path")
                    .and_then(flea_to_win)
                    .or_else(|| flea_to_win(&state.path));
                if let (Some(base), Some(name)) = (parent_win, json_str(&doc, "name")) {
                    if !undo::valid_leaf_for_create(name) {
                        write_line(
                            &writer,
                            &format!(r#"{{"t":"error","where":"newfile","path":"{}","msg":"Invalid file name.","mode":0}}"#, escape(name)),
                        );
                    } else {
                        let target = base.join(name);
                        match fs::OpenOptions::new().write(true).create_new(true).open(&target) {
                            Ok(_) => {
                                let flea_dst = win_to_flea(&target);
                                state.undo.record("newfile", vec![undo::UndoStep::Created { path: target }]);
                                write_line(
                                    &writer,
                                    &format!(r#"{{"t":"made","ok":true,"path":"{}"}}"#, escape(&flea_dst)),
                                );
                                state.reload_current(&writer);
                            }
                            Err(err) => {
                                write_line(
                                    &writer,
                                    &format!(
                                        r#"{{"t":"error","where":"newfile","path":"{}","msg":"{}","mode":0}}"#,
                                        escape(name),
                                        escape(&err.to_string())
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            "rename" => {
                if let (Some(from), Some(to)) = (
                    json_str(&doc, "from").or_else(|| json_str(&doc, "path")),
                    json_str(&doc, "to").or_else(|| json_str(&doc, "name")),
                ) {
                    if let Some(src) = flea_to_win(from) {
                        let dst = if to.contains('/') || to.contains('\\') {
                            flea_to_win(to).unwrap_or_else(|| src.with_file_name(to))
                        } else {
                            src.with_file_name(to)
                        };
                        match fs::rename(&src, &dst) {
                            Ok(()) => {
                                let flea_dst = win_to_flea(&dst);
                                state.undo.record(
                                    "rename",
                                    vec![undo::UndoStep::Moved { from: src, to: dst }],
                                );
                                write_line(
                                    &writer,
                                    &format!(r#"{{"t":"renamed","ok":true,"path":"{}"}}"#, escape(&flea_dst)),
                                );
                                state.reload_current(&writer);
                            }
                            Err(err) => {
                                write_line(
                                    &writer,
                                    &format!(
                                        r#"{{"t":"error","where":"rename","path":"{}","msg":"{}","mode":0}}"#,
                                        escape(from),
                                        escape(&err.to_string())
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            "bulkrename" => {
                let mut paths = Vec::new();
                let mut names = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(s) = p.as_str() {
                            paths.push(s.to_string());
                        }
                    }
                }
                if let Some(Json::Arr(arr)) = doc.get("names") {
                    for n in arr {
                        if let Some(s) = n.as_str() {
                            names.push(s.to_string());
                        }
                    }
                }
                let (reply, undo_entry) = undo::bulk_rename(&paths, &names);
                if let Some(entry) = undo_entry {
                    state.undo.record(entry.op, entry.steps);
                    write_line(&writer, &reply);
                    state.reload_current(&writer);
                } else {
                    write_line(&writer, &reply);
                }
            }
            "undo" => {
                let reply = state.undo.undo(&mut state.recycle_bin);
                write_line(&writer, &reply);
                if reply.contains(r#""ok":true"#) {
                    state.reload_current(&writer);
                }
            }
            "redo" => {
                let reply = state.undo.redo(&mut state.recycle_bin);
                write_line(&writer, &reply);
                if reply.contains(r#""ok":true"#) {
                    state.reload_current(&writer);
                }
            }
            "trash" => {
                let req_id = json_u64(&doc, "id").unwrap_or(0);
                let mut targets = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(wp) = p.as_str().and_then(flea_to_win) {
                            targets.push(wp);
                        }
                    }
                }
                if targets.is_empty() {
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    if let Some(full_win) = state.visible_win_path(idx) {
                                        targets.push(full_win);
                                    }
                                }
                            }
                        }
                    }
                }
                let ok_bool = fast_fs::send_many_to_recycle_bin(&targets);
                if ok_bool {
                    let moved_json: Vec<String> = targets
                        .iter()
                        .map(|p| format!("\"{}\"", escape(&win_to_flea(p))))
                        .collect();
                    let undo_steps: Vec<undo::UndoStep> = targets
                        .iter()
                        .map(|p| undo::UndoStep::Trashed {
                            original_win: p.clone(),
                        })
                        .collect();
                    state.undo.record("trash", undo_steps);
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"trashed","id":{req_id},"ok":{},"failed":0,"moved":[{}]}}"#,
                            targets.len(),
                            moved_json.join(",")
                        ),
                    );
                } else {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"trashed","id":{req_id},"ok":0,"failed":{},"err":"Could not move items to Recycle Bin.","moved":[]}}"#,
                            targets.len()
                        ),
                    );
                }
                state.reload_current(&writer);
            }
            "collisions" | "mergecollisions" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                let dest_dir = json_str(&doc, "dest").and_then(flea_to_win);
                let mut srcs: Vec<PathBuf> = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(s) = p.as_str().and_then(flea_to_win) {
                            srcs.push(s);
                        }
                    }
                }
                if srcs.is_empty() {
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    if let Some(wp) = state.visible_win_path(idx) {
                                        srcs.push(wp);
                                    }
                                }
                            }
                        }
                    }
                }
                let mut names = Vec::new();
                let mut total = 0usize;
                let mut mergeable = false;
                if let Some(dest) = dest_dir {
                    for src in &srcs {
                        let Some(name_os) = src.file_name() else {
                            continue;
                        };
                        let dst = dest.join(name_os);
                        if dst.eq(src) || !dst.exists() {
                            continue;
                        }
                        total += 1;
                        let is_dir = src.is_dir();
                        if is_dir && dst.is_dir() {
                            mergeable = true;
                        }
                        if names.len() < 12 {
                            let name_str = name_os.to_string_lossy();
                            let (icon, _) = classify_icon_and_kind(&name_str, is_dir);
                            names.push(format!(
                                r#"{{"n":"{}","d":{is_dir},"i":"{icon}"}}"#,
                                escape(&name_str)
                            ));
                        }
                    }
                }
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"collisions","id":{id},"total":{total},"names":[{}],"mergeable":{mergeable}}}"#,
                        names.join(",")
                    ),
                );
            }
            "transfer" => {
                let op = json_str(&doc, "op").unwrap_or("copy");
                let collide = json_str(&doc, "collide").unwrap_or("overwrite");
                let dest_dir = json_str(&doc, "dest").and_then(flea_to_win);
                let mut src_paths: Vec<PathBuf> = Vec::new();
                for key in ["paths", "sources"] {
                    if let Some(Json::Arr(arr)) = doc.get(key) {
                        for s in arr {
                            if let Some(wp) = s.as_str().and_then(flea_to_win) {
                                src_paths.push(wp);
                            }
                        }
                    }
                }
                if src_paths.is_empty() {
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    if let Some(wp) = state.visible_win_path(idx) {
                                        src_paths.push(wp);
                                    }
                                }
                            }
                        }
                    }
                }
                let job_id = state.alloc_job_id();
                let moving = op == "move";
                let total_items = src_paths.len();
                let mut ok_count = 0usize;
                let mut failed_count = 0usize;
                let mut undo_steps = Vec::new();
                let last_name = src_paths
                    .first()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(dest_dir) = dest_dir {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"transferstarted","id":{job_id},"n":{total_items},"moving":{moving}}}"#
                        ),
                    );
                    let mut moved_to_delete = Vec::new();
                    for src in src_paths {
                        let Some(name) = src.file_name() else {
                            failed_count += 1;
                            continue;
                        };
                        let mut dst = dest_dir.join(name);
                        if dst.exists() {
                            match collide {
                                "skip" => continue,
                                "keep" => dst = unique_keep_path(&dest_dir, name),
                                _ => {}
                            }
                        }
                        if moving {
                            if fs::rename(&src, &dst).is_ok() {
                                ok_count += 1;
                                undo_steps.push(undo::UndoStep::Moved { from: src, to: dst });
                            } else if fast_fs::copy_tree_fast(&src, &dst).is_ok() {
                                moved_to_delete.push(src.clone());
                                ok_count += 1;
                                undo_steps.push(undo::UndoStep::Moved { from: src, to: dst });
                            } else {
                                failed_count += 1;
                            }
                        } else if fast_fs::copy_tree_fast(&src, &dst).is_ok() {
                            ok_count += 1;
                            undo_steps.push(undo::UndoStep::Created { path: dst });
                        } else {
                            failed_count += 1;
                        }
                    }
                    if !moved_to_delete.is_empty() {
                        fast_fs::delete_paths_fast(&moved_to_delete);
                    }
                    let kind_label = if moving { "move" } else { "copy" };
                    let has_undo = !undo_steps.is_empty();
                    if has_undo {
                        state.undo.record(kind_label, undo_steps);
                    }
                    let head = if moving {
                        format!(
                            "Moved {ok_count} {}",
                            if ok_count == 1 { "item" } else { "items" }
                        )
                    } else {
                        format!(
                            "Copied {ok_count} {}",
                            if ok_count == 1 { "item" } else { "items" }
                        )
                    };
                    let job_line = state.record_job(TrackedJob {
                        id: job_id,
                        kind: kind_label.into(),
                        head,
                        file: last_name,
                        done: ok_count,
                        total: total_items,
                        state: if failed_count > 0 && ok_count == 0 { "failed" } else { "done" },
                        undo: has_undo,
                    });
                    write_line(&writer, &job_line);
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"transferdone","id":{job_id},"ok":{ok_count},"failed":{failed_count}}}"#
                        ),
                    );
                }
                state.reload_current(&writer);
                flea::heap::give_back();
            }
            "transfercancel" => {}
            "jobs" => {
                let op = json_str(&doc, "op").unwrap_or("list");
                if op == "dismiss" {
                    if let Some(id) = json_u64(&doc, "id") {
                        state.jobs.retain(|j| j.id != id);
                    }
                }
                let rows: Vec<String> = state.jobs.iter().rev().map(TrackedJob::json).collect();
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"jobs","jobs":[{}],"unfinished":0,"newest":null,"head":""}}"#,
                        rows.join(",")
                    ),
                );
            }
            "link" => {
                let op = json_str(&doc, "op").unwrap_or("relative");
                let dest_dir = json_str(&doc, "dest").and_then(flea_to_win);
                let mut srcs = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(wp) = p.as_str().and_then(flea_to_win) {
                            srcs.push(wp);
                        }
                    }
                }
                if srcs.is_empty() {
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    if let Some(wp) = state.visible_win_path(idx) {
                                        srcs.push(wp);
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(dest) = dest_dir {
                    let (reply, steps) = print_actions::handle_link(op, &srcs, &dest);
                    if !steps.is_empty() {
                        state.undo.record("link", steps);
                    }
                    write_line(&writer, &reply);
                    state.reload_current(&writer);
                }
            }
            "linktarget" => {
                let reply = print_actions::handle_link_target(&doc);
                write_line(&writer, &reply);
            }
            "permissions" => {
                let reply = print_actions::handle_permissions(&doc);
                write_line(&writer, &reply);
            }
            "permissionsBatch" => {
                let reply = print_actions::handle_permissions_batch(&doc);
                write_line(&writer, &reply);
            }
            "actions" => {
                let reply = print_actions::handle_actions(&doc);
                write_line(&writer, &reply);
            }
            "printoptions" => {
                let reply = print_actions::handle_print_options(&doc);
                write_line(&writer, &reply);
            }
            "print" => {
                for line in print_actions::handle_print(&doc) {
                    write_line(&writer, &line);
                }
            }
            "gitstatus" | "gitrows" | "gitchanges" => {
                let reply = state.git.handle(cmd, &doc);
                write_line(&writer, &reply);
            }
            "clipImage" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &clip_image::handle_clip_image(id));
            }
            "pasteimage" => {
                let dest = json_str(&doc, "dest").unwrap_or(&state.path);
                let name = json_str(&doc, "name").unwrap_or("Pasted image.png");
                let expected = json_str(&doc, "sha256");
                let (reply, step) = clip_image::handle_paste_image(dest, name, expected);
                if let Some(s) = step {
                    state.undo.record("pasteimage", vec![s]);
                    write_line(&writer, &reply);
                    state.reload_current(&writer);
                } else {
                    write_line(&writer, &reply);
                }
            }
            "menuaction" => {
                let mut resolved_paths: Vec<String> = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(s) = p.as_str() {
                            resolved_paths.push(s.to_string());
                        }
                    }
                }
                if resolved_paths.is_empty() {
                    if let Some(Json::Arr(arr)) = doc.get("rows") {
                        for item in arr {
                            if let Json::Num(n) = item {
                                if let Ok(idx) = n.parse::<usize>() {
                                    if let Some(wp) = state.visible_win_path(idx) {
                                        resolved_paths.push(win_to_flea(&wp));
                                    }
                                }
                            }
                        }
                    }
                }
                let resolved_cursor = json_str(&doc, "cursorPath")
                    .map(String::from)
                    .or_else(|| {
                        json_u64(&doc, "cursor")
                            .and_then(|idx| state.visible_win_path(idx as usize))
                            .map(|wp| win_to_flea(&wp))
                    });
                let (reply, mutated) = state.menu.handle(&doc, resolved_paths, resolved_cursor);
                write_line(&writer, &reply);
                if mutated {
                    if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                        state.all_rows = entries;
                        state.apply_sort_and_filter();
                        state.emit_listing(&writer, 120, None, None);
                    }
                    flea::heap::give_back();
                }
            }
            "archive" => {
                let op = json_str(&doc, "op").unwrap_or("");
                let job_id = state.alloc_job_id();
                if op == "extract" {
                    let archive_path = json_str(&doc, "path").unwrap_or("").to_string();
                    let dest_path = json_str(&doc, "dest").unwrap_or("").to_string();
                    archive::extract_async(
                        job_id,
                        archive_path,
                        dest_path,
                        Arc::clone(&writer),
                        state.path.clone(),
                    );
                } else if op == "compress" {
                    let mut paths = Vec::new();
                    if let Some(Json::Arr(arr)) = doc.get("paths") {
                        for p in arr {
                            if let Some(s) = p.as_str() {
                                paths.push(s.to_string());
                            }
                        }
                    }
                    let fmt = json_str(&doc, "format").unwrap_or("zip").to_string();
                    let dest_path = json_str(&doc, "dest").unwrap_or("").to_string();
                    archive::compress_async(
                        job_id,
                        paths,
                        fmt,
                        dest_path,
                        Arc::clone(&writer),
                        state.path.clone(),
                    );
                } else {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"archivedone","id":{job_id},"ok":false,"verified":true,"err":"op must be compress or extract"}}"#
                        ),
                    );
                }
            }
            "open" | "activate" => {
                if let Some(p) = json_str(&doc, "path").and_then(flea_to_win) {
                    open_with_shell(&p);
                }
            }
            "plugins" => {
                let reply = handle_plugins_doc(&doc);
                write_line(&writer, &reply);
            }
            "tagstates" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &format!(r#"{{"t":"tagstates","id":{id},"tags":[]}}"#));
            }
            "formats" => {
                write_line(&writer, &archive::formats_line());
            }
            "clipGet" => {
                let (clip_op, paths) = win32_clip_get_files();
                let paths_json: Vec<String> = paths
                    .iter()
                    .map(|p| format!("\"{}\"", escape(p)))
                    .collect();
                write_line(
                    &writer,
                    &format!(
                        r#"{{"t":"clip","op":"get","ok":true,"clip":"{}","paths":[{}],"token":"","skipped":0}}"#,
                        escape(&clip_op),
                        paths_json.join(",")
                    ),
                );
            }
            "clipSet" => {
                let clip_op = json_str(&doc, "op").unwrap_or("copy");
                let mut paths = Vec::new();
                if let Some(Json::Arr(arr)) = doc.get("paths") {
                    for p in arr {
                        if let Some(s) = p.as_str() {
                            paths.push(s.to_string());
                        }
                    }
                }
                match win32_clip_set_files(clip_op, &paths) {
                    Ok(()) => {
                        let tok = format!(
                            "win-{}",
                            std::time::SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis())
                                .unwrap_or(0)
                        );
                        write_line(
                            &writer,
                            &format!(r#"{{"t":"clip","op":"set","ok":true,"token":"{tok}"}}"#),
                        );
                    }
                    Err(e) => {
                        write_line(
                            &writer,
                            &format!(
                                r#"{{"t":"clip","op":"set","ok":false,"error":"{}"}}"#,
                                escape(&e)
                            ),
                        );
                    }
                }
            }
            "clipClear" => {
                unsafe {
                    if OpenClipboard(std::ptr::null_mut()) != 0 {
                        EmptyClipboard();
                        CloseClipboard();
                    }
                }
                write_line(&writer, r#"{"t":"clip","op":"clear","ok":true,"cleared":true}"#);
            }
            _ => {}
        }
    }
    0
}

fn run_plugin_cli(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let as_json = args.iter().any(|a| a == "--json");
            let plugins = discover_flea_plugins();
            if as_json {
                let items: Vec<String> = plugins
                    .iter()
                    .map(|p| {
                        let kinds: Vec<String> = p
                            .manifest
                            .kinds
                            .iter()
                            .map(|k| format!("\"{}\"", k.as_str()))
                            .collect();
                        format!(
                            r#"{{"id":"{}","name":"{}","version":"{}","state":"{}","kinds":[{}]}}"#,
                            escape(&p.identity),
                            escape(&p.manifest.name),
                            escape(&p.manifest.version),
                            if p.enabled { "enabled" } else { "disabled" },
                            kinds.join(",")
                        )
                    })
                    .collect();
                println!("[{}]", items.join(","));
            } else {
                for p in &plugins {
                    println!(
                        "{:<24} {:<10} {}",
                        p.identity,
                        if p.enabled { "enabled" } else { "disabled" },
                        p.manifest.name
                    );
                }
            }
            0
        }
        "validate" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: flea plugin validate <dir>");
                return 2;
            };
            let mpath = Path::new(path).join("manifest.json");
            match fs::read_to_string(&mpath)
                .map_err(|e| e.to_string())
                .and_then(|s| manifest::parse(&s, false).map_err(|e| format!("{e:?}")))
            {
                Ok(m) => {
                    println!("valid: {} ({})", m.id, m.version);
                    0
                }
                Err(e) => {
                    eprintln!("invalid plugin: {e}");
                    1
                }
            }
        }
        "add" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: flea plugin add <dir>");
                return 2;
            };
            let src = Path::new(path);
            let mpath = src.join("manifest.json");
            let parsed = match fs::read_to_string(&mpath)
                .map_err(|e| e.to_string())
                .and_then(|s| manifest::parse(&s, false).map_err(|e| format!("{e:?}")))
            {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("invalid plugin: {e}");
                    return 1;
                }
            };
            let dst = flea_plugins_dir().join(&parsed.id);
            if dst.exists() {
                let _ = fs::remove_dir_all(&dst);
            }
            if let Err(e) = copy_recursive(src, &dst) {
                eprintln!("failed to copy plugin: {e}");
                return 1;
            }
            println!("added: {} ({})", parsed.id, parsed.version);
            0
        }
        "enable" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin enable <id>");
                return 2;
            };
            if let Err(e) = save_plugin_enabled(id, true) {
                eprintln!("failed to enable {id}: {e}");
                return 1;
            }
            println!("enabled: {id}");
            0
        }
        "disable" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin disable <id>");
                return 2;
            };
            if let Err(e) = save_plugin_enabled(id, false) {
                eprintln!("failed to disable {id}: {e}");
                return 1;
            }
            println!("disabled: {id}");
            0
        }
        "remove" => {
            let Some(id) = args.get(1) else {
                eprintln!("usage: flea plugin remove <id>");
                return 2;
            };
            let dst = flea_plugins_dir().join(id);
            if dst.exists() {
                let _ = fs::remove_dir_all(&dst);
            }
            let _ = remove_plugin_state(id);
            println!("removed: {id}");
            0
        }
        _ => {
            println!("flea plugin list [--json] | validate <dir> | add <dir> | enable <id> | disable <id> | remove <id>");
            0
        }
    }
}

fn run_list_cli(dir: &str, as_json: bool) -> i32 {
    let fpath = win_to_flea(Path::new(dir));
    let mut rows = match read_dir_entries(&fpath, false) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("flea: failed to list {dir}: {e}");
            return 1;
        }
    };
    sort_rows(&mut rows, SortBy::Name, false, true);
    if as_json {
        let items: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    r#"{{"name":"{}","is_dir":{},"size":{},"modified_unix":{}}}"#,
                    escape(&r.name),
                    r.dir,
                    r.size,
                    r.mtime
                )
            })
            .collect();
        println!("[{}]", items.join(","));
    } else {
        for r in &rows {
            println!("{}{}", r.name, if r.dir { "/" } else { "" });
        }
    }
    0
}

fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(format!("RegCreateKeyExW({subkey}) failed with {status}"));
    }
    let val_w = value_name.map(to_wide);
    let data_w = to_wide(data);
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            val_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            0,
            REG_SZ,
            data_w.as_ptr() as *const u8,
            (data_w.len() * 2) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if set_status != 0 {
        return Err(format!("RegSetValueExW({subkey}) failed with {set_status}"));
    }
    Ok(())
}

fn find_gui_exe() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("flea-gui.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("flea-gui.exe"))
}

/// User-level HKCU folder default handler (`--default` / `--default off`).
/// Never writes HKLM and never modifies Explorer's built-in `open` verb, so rollback is 100% clean.
fn run_default_cli(off: bool) -> i32 {
    if off {
        let shell_w = to_wide(r"Software\Classes\Directory\shell");
        let mut hkey: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, shell_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) } == 0 {
            unsafe {
                RegDeleteValueW(hkey, std::ptr::null());
                RegCloseKey(hkey);
            }
        }
        let sub1 = to_wide(r"Software\Classes\Directory\shell\flea");
        let sub2 = to_wide(r"Software\Classes\Directory\Background\shell\flea");
        unsafe {
            RegDeleteTreeW(HKEY_CURRENT_USER, sub1.as_ptr());
            RegDeleteTreeW(HKEY_CURRENT_USER, sub2.as_ptr());
        }
        return 0;
    }

    let gui_exe = find_gui_exe();
    let gui_str = gui_exe.to_string_lossy().into_owned();
    let icon_val = format!("{gui_str},0");
    let cmd_dir = format!("\"{gui_str}\" \"%1\"");
    let cmd_bg = format!("\"{gui_str}\" \"%V\"");

    let steps = [
        reg_set_sz(r"Software\Classes\Directory\shell\flea", None, "Open with Flea"),
        reg_set_sz(r"Software\Classes\Directory\shell\flea", Some("Icon"), &icon_val),
        reg_set_sz(r"Software\Classes\Directory\shell\flea\command", None, &cmd_dir),
        reg_set_sz(r"Software\Classes\Directory\Background\shell\flea", None, "Open in Flea"),
        reg_set_sz(r"Software\Classes\Directory\Background\shell\flea", Some("Icon"), &icon_val),
        reg_set_sz(r"Software\Classes\Directory\Background\shell\flea\command", None, &cmd_bg),
        reg_set_sz(r"Software\Classes\Directory\shell", None, "flea"),
    ];
    for res in steps {
        if let Err(e) = res {
            eprintln!("flea: {e}");
            return 1;
        }
    }
    0
}

fn extract_commit_from_body(body: &str) -> Option<String> {
    let idx = body.find('@')?;
    let rest = body[idx + 1..].trim_start();
    let sha: String = rest
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    (sha.len() >= 7 && sha.len() <= 40).then_some(sha.to_ascii_lowercase())
}

fn run_update_cli(check: bool) -> i32 {
    const RELEASE_URL: &str = "https://github.com/obuntu-os/flea/releases/tag/win-latest";
    const API_URL: &str = "https://api.github.com/repos/obuntu-os/flea/releases/tags/win-latest";

    if !check {
        let url_w = to_wide(RELEASE_URL);
        let op_w = to_wide("open");
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op_w.as_ptr(),
                url_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOW,
            )
        };
        return if (rc as isize) > 32 { 0 } else { 1 };
    }

    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let pkg_ver = env!("CARGO_PKG_VERSION");
    let local_commit = option_env!("FLEA_BUILD_COMMIT").unwrap_or("unknown").to_ascii_lowercase();
    let local_date = option_env!("FLEA_BUILD_DATE").unwrap_or("2026-01-01");
    let installed_label = if local_commit != "unknown" && local_commit.len() >= 7 {
        format!("{pkg_ver}-{}", &local_commit[..7])
    } else {
        pkg_ver.to_string()
    };

    let output = Command::new("curl.exe")
        .args([
            "-fsSL",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: flea-windows",
            API_URL,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(out) = output else {
        println!("failed release {installed_label} -");
        return 0;
    };
    if !out.status.success() {
        println!("failed release {installed_label} -");
        return 0;
    }
    let body_text = String::from_utf8_lossy(&out.stdout);
    let Ok(doc) = jsondoc::parse(&body_text) else {
        println!("failed release {installed_label} -");
        return 0;
    };
    let release_body = json_str(&doc, "body").unwrap_or("");
    let published = json_str(&doc, "published_at").unwrap_or("");
    let published_date = published.get(..10).unwrap_or(local_date);

    if let Some(remote_sha) = extract_commit_from_body(release_body) {
        let same = local_commit != "unknown"
            && (remote_sha.starts_with(&local_commit) || local_commit.starts_with(&remote_sha));
        let remote_short = &remote_sha[..remote_sha.len().min(7)];
        let remote_label = format!("{pkg_ver}-{remote_short}");
        if same || published_date < local_date {
            println!("current release {installed_label} {remote_label}");
        } else {
            println!("available release {installed_label} {remote_label}");
        }
    } else if published_date > local_date {
        println!("available release {installed_label} {pkg_ver}-{published_date}");
    } else {
        println!("current release {installed_label} {installed_label}");
    }
    0
}

fn handle_plugins_doc(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let op = json_str(doc, "op").unwrap_or("list");
    if op == "list" {
        let plugins = discover_flea_plugins();
        plugin_wire::listing_line(&PluginListing { id, plugins })
    } else {
        let plugin_id = json_str(doc, "plugin").unwrap_or("").to_string();
        let _ = match op {
            "enable" => save_plugin_enabled(&plugin_id, true),
            "disable" => save_plugin_enabled(&plugin_id, false),
            "remove" => {
                let dir = flea_plugins_dir().join(&plugin_id);
                let _ = fs::remove_dir_all(&dir);
                remove_plugin_state(&plugin_id)
            }
            _ => Ok(()),
        };
        plugin_wire::outcome_line(&PluginOutcome {
            id,
            op: op.to_string(),
            plugin: plugin_id,
            error: None,
            version: "1.0.0".into(),
        })
    }
}

fn run_plugin_host() -> i32 {
    let writer = Arc::new(Mutex::new(io::stdout()));
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());
    for raw in reader.lines() {
        let Ok(line) = raw else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(doc) = jsondoc::parse(line) else {
            break;
        };
        match json_str(&doc, "c") {
            Some("plugins") => {
                let reply = handle_plugins_doc(&doc);
                write_line(&writer, &reply);
            }
            Some("quit") => break,
            _ => break,
        }
    }
    0
}

fn run_ui_state_cli(patch: Option<&str>) -> i32 {
    let store = match flea::uistore::Store::user() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("flea: {e}");
            return 2;
        }
    };
    let state = match patch {
        None => store.read(),
        Some(raw) => match jsondoc::parse(raw)
            .map_err(|e| format!("the ui.json patch is not JSON ({e})"))
            .and_then(|p| store.update_preferences(&p))
        {
            Ok(next) => next,
            Err(e) => {
                eprintln!("flea: {e}");
                return 2;
            }
        },
    };
    print!("{}", jsondoc::render(&state));
    0
}

fn run_favourites_cli(raw_op: &str) -> i32 {
    let Ok(op_doc) = jsondoc::parse(raw_op) else {
        eprintln!("flea: favourites operation is not valid JSON");
        return 2;
    };
    let store = match flea::uistore::Store::user() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("flea: {e}");
            return 2;
        }
    };
    let op = json_str(&op_doc, "op").unwrap_or("");
    if op == "inspect" {
        let state = store.read();
        let records = state
            .get("places")
            .and_then(|p| p.get("favourites"))
            .and_then(Json::as_array)
            .unwrap_or(&[]);
        let mut statuses = Vec::new();
        if let Some(Json::Arr(indices)) = op_doc.get("indices") {
            for item in indices.iter().take(128) {
                let Some(idx) = item.as_f64().map(|n| n as usize) else { continue };
                let Some(rec) = records.get(idx) else { continue };
                let mut err = String::new();
                if let Some(p) = rec.get("path").and_then(Json::as_str) {
                    if let Some(wp) = flea_to_win(p) {
                        match fs::metadata(&wp) {
                            Ok(m) if m.is_dir() => {}
                            Ok(_) => err = "not a directory".into(),
                            Err(e) => err = format!("unavailable ({:?})", e.kind()),
                        }
                    }
                }
                statuses.push(Json::Obj(vec![
                    ("index".into(), Json::Num(idx.to_string())),
                    ("record".into(), rec.clone()),
                    ("error".into(), Json::Str(err)),
                ]));
            }
        }
        print!(
            "{}",
            jsondoc::render(&Json::Obj(vec![("statuses".into(), Json::Arr(statuses))]))
        );
        return 0;
    }

    let result = store.transform(|state| {
        let current = state
            .get("places")
            .and_then(|p| p.get("favourites"))
            .and_then(Json::as_array)
            .unwrap_or(&[]);
        let mut next = current.to_vec();
        match op {
            "add" => {
                let path = json_str(&op_doc, "path").unwrap_or("").to_string();
                let label = json_str(&op_doc, "label")
                    .map(String::from)
                    .unwrap_or_else(|| {
                        path.trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or(&path)
                            .to_string()
                    });
                if !path.is_empty()
                    && !next.iter().any(|r| {
                        r.get("path")
                            .and_then(Json::as_str)
                            .is_some_and(|p| p.eq_ignore_ascii_case(&path))
                    })
                {
                    next.push(Json::Obj(vec![
                        ("label".into(), Json::Str(label)),
                        ("path".into(), Json::Str(path)),
                    ]));
                }
            }
            "remove" => {
                if let Some(idx) = json_u64(&op_doc, "index").map(|i| i as usize) {
                    if idx < next.len() {
                        next.remove(idx);
                    }
                } else if let Some(path) = json_str(&op_doc, "path") {
                    next.retain(|r| {
                        r.get("path")
                            .and_then(Json::as_str)
                            .is_none_or(|p| !p.eq_ignore_ascii_case(path))
                    });
                }
            }
            "rename" => {
                if let (Some(idx), Some(label)) = (
                    json_u64(&op_doc, "index").map(|i| i as usize),
                    json_str(&op_doc, "label"),
                ) {
                    if let Some(Json::Obj(fields)) = next.get_mut(idx) {
                        fields.retain(|(k, _)| k != "label");
                        fields.insert(0, ("label".into(), Json::Str(label.to_string())));
                    }
                }
            }
            "reorder" => {
                if let (Some(from), Some(to)) = (
                    json_u64(&op_doc, "from").map(|i| i as usize),
                    json_u64(&op_doc, "to").map(|i| i as usize),
                ) {
                    if from < next.len() && to < next.len() {
                        let item = next.remove(from);
                        next.insert(to, item);
                    }
                }
            }
            _ => return Err(format!("unknown favourites op '{op}'")),
        }
        let mut root = match state.clone() {
            Json::Obj(fields) => fields,
            _ => Vec::new(),
        };
        let mut places = match root
            .iter()
            .find(|(k, _)| k == "places")
            .and_then(|(_, v)| match v {
                Json::Obj(f) => Some(f.clone()),
                _ => None,
            }) {
            Some(p) => p,
            None => Vec::new(),
        };
        places.retain(|(k, _)| k != "favourites");
        places.push(("favourites".into(), Json::Arr(next)));
        root.retain(|(k, _)| k != "places");
        root.push(("places".into(), Json::Obj(places)));
        Ok(Json::Obj(root))
    });
    match result {
        Ok(doc) => {
            print!("{}", jsondoc::render(&doc));
            0
        }
        Err(e) => {
            eprintln!("flea: {e}");
            2
        }
    }
}

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--backend") {
        std::process::exit(run_backend());
    }
    if args.iter().any(|a| a == "--plugin-host") {
        std::process::exit(run_plugin_host());
    }
    if args.first().map(String::as_str) == Some("--ui-state") {
        std::process::exit(run_ui_state_cli(args.get(1).map(String::as_str)));
    }
    if args.first().map(String::as_str) == Some("--favourites") {
        let Some(op) = args.get(1) else {
            eprintln!("flea: --favourites takes one JSON operation");
            std::process::exit(2);
        };
        std::process::exit(run_favourites_cli(op));
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flea {} (windows-native, GPUI + D3D11, protocol v1)", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--default") {
        let off = args.get(pos + 1).is_some_and(|a| a == "off");
        std::process::exit(run_default_cli(off));
    }
    if let Some(pos) = args.iter().position(|a| a == "--update") {
        let check = args.get(pos + 1).is_some_and(|a| a == "check");
        std::process::exit(run_update_cli(check));
    }
    if let Some(pos) = args.iter().position(|a| a == "--list") {
        let dir = args.get(pos + 1).map(String::as_str).unwrap_or("C:\\");
        let as_json = args.iter().any(|a| a == "--json");
        std::process::exit(run_list_cli(dir, as_json));
    }
    if args.first().map(String::as_str) == Some("plugin") {
        std::process::exit(run_plugin_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("keys") {
        let keys_raw = include_str!("../keys.toml");
        println!("{keys_raw}");
        return;
    }
    // Default: launch the real GPUI `flea-gui.exe` right beside `flea.exe`!
    // Strip `--gui` if passed by tab tear-off so `flea-gui.exe` opens the target folder directly.
    let forwarded: Vec<&String> = args.iter().filter(|a| a.as_str() != "--gui").collect();
    let gui_exe = find_gui_exe();
    match Command::new(&gui_exe).args(&forwarded).spawn() {
        Ok(_) => {}
        Err(e) => {
            eprintln!("flea: could not launch {}: {e}", gui_exe.display());
            std::process::exit(1);
        }
    }
}
