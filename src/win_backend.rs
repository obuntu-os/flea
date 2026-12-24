//! Native Windows backend & CLI for Flea (`flea.exe --backend`, `flea.exe plugin ...`, `flea.exe [dir]`).
//! Speaks Flea's exact JSON-lines wire protocol to the real GPU-accelerated GPUI `flea-gui.exe`
//! (zero separate UI — 100% real `crates/flea-gui` on top of D3D11 + DirectWrite!).

use flea::json::escape;
use flea::jsondoc::{self, Json};
use flea::ui_logic_plugin_settings::{
    manifest,
    store as plugin_store,
    wire::{self as plugin_wire, Listing as PluginListing, Outcome as PluginOutcome, Plugin, Source},
};
use std::collections::HashMap;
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

use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic, FindExSearchNameMatch,
    GetDiskFreeSpaceExW, GetLogicalDrives, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_LARGE_FETCH,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::UI::Shell::{
    SHFileOperationW, ShellExecuteW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FO_DELETE, SHFILEOPSTRUCTW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

const DIRSIZE_MAX_ENTRIES: usize = 60_000;
const DIRSIZE_MAX_MS: u128 = 1500;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn to_double_null_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0, 0]).collect()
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
struct RowEntry {
    name: String,
    full_win: PathBuf,
    dir: bool,
    size: u64,
    mtime: i64,
    icon: &'static str,
    kind: &'static str,
}

fn classify_icon_and_kind(name: &str, dir: bool) -> (&'static str, &'static str) {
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
            let full_win = PathBuf::from(format!("{letter}:\\"));
            out.push(RowEntry {
                name,
                full_win,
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

fn filetime_to_unix(ft: FILETIME) -> i64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    // Windows FILETIME epoch (1601-01-01) -> Unix epoch (1970-01-01) in 100ns units
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    let secs = ticks / 10_000_000;
    secs.saturating_sub(EPOCH_DIFF_SECS) as i64
}

fn wide_name_to_string(buf: &[u16]) -> String {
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
                    full_win: win_dir.join(&name),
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

fn sort_rows(rows: &mut [RowEntry], by: SortBy, desc: bool, dirs_first: bool) {
    rows.sort_unstable_by(|a, b| {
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
    });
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

fn format_rows_line(start: usize, listing_id: usize, slice: &[RowEntry]) -> String {
    let mut kinds: Vec<&'static str> = Vec::new();
    let encoded: Vec<String> = slice.iter().map(|r| encode_row(r, &mut kinds)).collect();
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

fn send_to_recycle_bin(path: &Path) -> bool {
    let from = to_double_null_wide(&path.to_string_lossy());
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION) as u16;
    unsafe { SHFileOperationW(&mut op) == 0 }
}

fn open_with_shell(path: &Path) {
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
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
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

struct BackendState {
    path: String,
    all_rows: Vec<RowEntry>,
    visible_rows: Vec<RowEntry>,
    listing_id: usize,
    hidden: bool,
    sort_by: SortBy,
    desc: bool,
    dirs_first: bool,
    filter: String,
    dirsize_gen: Arc<AtomicU64>,
    dirsize_cache: Arc<Mutex<HashMap<String, (u64, bool)>>>,
}

impl BackendState {
    fn new() -> Self {
        Self {
            path: home_flea_path(),
            all_rows: Vec::new(),
            visible_rows: Vec::new(),
            listing_id: 0,
            hidden: false,
            sort_by: SortBy::Name,
            desc: false,
            dirs_first: true,
            filter: String::new(),
            dirsize_gen: Arc::new(AtomicU64::new(1)),
            dirsize_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn apply_sort_and_filter(&mut self) {
        let q = self.filter.to_ascii_lowercase();
        let mut rows: Vec<RowEntry> = if q.is_empty() {
            self.all_rows.clone()
        } else {
            self.all_rows
                .iter()
                .filter(|r| r.name.to_ascii_lowercase().contains(&q))
                .cloned()
                .collect()
        };
        sort_rows(&mut rows, self.sort_by, self.desc, self.dirs_first);
        self.visible_rows = rows;
    }

    fn emit_listing(
        &mut self,
        writer: &Arc<Mutex<io::Stdout>>,
        first: usize,
        gen_num: Option<u64>,
        picker_gen: Option<u64>,
    ) {
        self.listing_id += 1;
        let total = self.visible_rows.len();
        let mut extra = String::new();
        if let Some(g) = gen_num {
            extra.push_str(&format!(r#","gen":{g}"#));
        }
        if let Some(pg) = picker_gen {
            extra.push_str(&format!(r#","pickerGen":{pg}"#));
        }
        let listed = format!(
            r#"{{"t":"listed","path":"{}","n":{total},"w":true,"class":""{extra}}}"#,
            escape(&self.path)
        );
        let take = first.max(80).min(total);
        let rows_line = format_rows_line(0, self.listing_id, &self.visible_rows[..take]);
        write_line(writer, &listed);
        write_line(writer, &rows_line);
    }
}

fn write_line(writer: &Arc<Mutex<io::Stdout>>, line: &str) {
    if let Ok(mut out) = writer.lock() {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn run_backend() -> i32 {
    let writer = Arc::new(Mutex::new(io::stdout()));
    let mut state = BackendState::new();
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
                // Cancel any background dirsize walker immediately and terminate cleanly so flea-gui closes in <10ms!
                state.dirsize_gen.fetch_add(1, Ordering::AcqRel);
                std::process::exit(0);
            }
            "list" => {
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
                        state.path = if normalized.is_empty() { "/".into() } else { normalized };
                        state.all_rows = entries;
                        state.filter.clear();
                        state.apply_sort_and_filter();
                        state.emit_listing(&writer, first, gen_num, picker_gen);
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
            "window" => {
                let start = json_u64(&doc, "start").unwrap_or(0) as usize;
                let count = json_u64(&doc, "count").unwrap_or(100) as usize;
                let end = start.saturating_add(count).min(state.visible_rows.len());
                let slice = if start < end {
                    &state.visible_rows[start..end]
                } else {
                    &[]
                };
                let rows_line = format_rows_line(start, state.listing_id, slice);
                write_line(&writer, &rows_line);
            }
            "sort" => {
                if let Some(ord) = json_str(&doc, "order") {
                    state.sort_by = SortBy::parse(ord);
                }
                if let Some(d) = json_bool(&doc, "desc") {
                    state.desc = d;
                }
                if let Some(df) = json_bool(&doc, "dirsFirst") {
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
            "filter" => {
                state.filter = json_str(&doc, "text")
                    .or_else(|| json_str(&doc, "query"))
                    .unwrap_or("")
                    .to_string();
                let first = json_u64(&doc, "first").unwrap_or(120) as usize;
                let gen_num = json_u64(&doc, "gen");
                state.apply_sort_and_filter();
                state.emit_listing(&writer, first, gen_num, None);
            }
            "fsinfo" => {
                let free = free_disk_bytes(&state.path);
                let line = format!(
                    r#"{{"t":"fsinfo","fs":"NTFS","free":{free},"path":"{}","class":"","tagable":false}}"#,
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
                    if let Some(row) = state.visible_rows.get(idx) {
                        if row.dir {
                            let key = row.full_win.to_string_lossy().into_owned();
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
                                tasks.push((idx, key, row.full_win.clone()));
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
                                if let Some(r) = state.visible_rows.get(idx) {
                                    paths_out.push(format!("\"{}\"", escape(&win_to_flea(&r.full_win))));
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
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(
                    &writer,
                    &format!(r#"{{"t":"jumped","id":{id},"favourites":[],"zoxide":[],"recent":[],"frecency":[]}}"#),
                );
            }
            "mkdir" => {
                if let Some(name) = json_str(&doc, "name") {
                    if let Some(base) = flea_to_win(&state.path) {
                        let _ = fs::create_dir_all(base.join(name));
                        if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                            state.all_rows = entries;
                            state.apply_sort_and_filter();
                            state.emit_listing(&writer, 120, None, None);
                        }
                    }
                }
            }
            "newfile" => {
                if let Some(name) = json_str(&doc, "name") {
                    if let Some(base) = flea_to_win(&state.path) {
                        let _ = fs::OpenOptions::new().write(true).create_new(true).open(base.join(name));
                        if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                            state.all_rows = entries;
                            state.apply_sort_and_filter();
                            state.emit_listing(&writer, 120, None, None);
                        }
                    }
                }
            }
            "rename" => {
                if let (Some(from), Some(to)) = (json_str(&doc, "from").or_else(|| json_str(&doc, "path")), json_str(&doc, "to").or_else(|| json_str(&doc, "name"))) {
                    if let Some(src) = flea_to_win(from) {
                        let dst = if to.contains('/') || to.contains('\\') {
                            flea_to_win(to).unwrap_or_else(|| src.with_file_name(to))
                        } else {
                            src.with_file_name(to)
                        };
                        let _ = fs::rename(&src, &dst);
                        if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                            state.all_rows = entries;
                            state.apply_sort_and_filter();
                            state.emit_listing(&writer, 120, None, None);
                        }
                    }
                }
            }
            "trash" => {
                if let Some(Json::Arr(arr)) = doc.get("rows") {
                    for item in arr {
                        if let Json::Num(n) = item {
                            if let Ok(idx) = n.parse::<usize>() {
                                if let Some(r) = state.visible_rows.get(idx) {
                                    send_to_recycle_bin(&r.full_win);
                                }
                            }
                        }
                    }
                }
                if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                    state.all_rows = entries;
                    state.apply_sort_and_filter();
                    state.emit_listing(&writer, 120, None, None);
                }
            }
            "transfer" => {
                let op = json_str(&doc, "op").unwrap_or("copy");
                let dest_dir = json_str(&doc, "dest").and_then(flea_to_win);
                if let (Some(dest_dir), Some(Json::Arr(srcs))) = (dest_dir, doc.get("sources")) {
                    for s in srcs {
                        if let Some(src_str) = s.as_str() {
                            if let Some(src) = flea_to_win(src_str) {
                                if let Some(name) = src.file_name() {
                                    let dst = dest_dir.join(name);
                                    if op == "move" {
                                        if fs::rename(&src, &dst).is_err() {
                                            if copy_recursive(&src, &dst).is_ok() {
                                                let _ = if src.is_dir() { fs::remove_dir_all(&src) } else { fs::remove_file(&src) };
                                            }
                                        }
                                    } else {
                                        let _ = copy_recursive(&src, &dst);
                                    }
                                }
                            }
                        }
                    }
                }
                if let Ok(entries) = read_dir_entries(&state.path, state.hidden) {
                    state.all_rows = entries;
                    state.apply_sort_and_filter();
                    state.emit_listing(&writer, 120, None, None);
                }
            }
            "open" | "activate" => {
                if let Some(p) = json_str(&doc, "path").and_then(flea_to_win) {
                    open_with_shell(&p);
                }
            }
            "plugins" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                let op = json_str(&doc, "op").unwrap_or("list");
                if op == "list" {
                    let plugins = discover_flea_plugins();
                    let line = plugin_wire::listing_line(&PluginListing { id, plugins });
                    write_line(&writer, &line);
                } else {
                    let plugin_id = json_str(&doc, "plugin").unwrap_or("").to_string();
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
                    let line = plugin_wire::outcome_line(&PluginOutcome {
                        id,
                        op: op.to_string(),
                        plugin: plugin_id,
                        error: None,
                        version: "1.0.0".into(),
                    });
                    write_line(&writer, &line);
                }
            }
            "tagstates" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &format!(r#"{{"t":"tagstates","id":{id},"tags":[]}}"#));
            }
            "formats" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &format!(r#"{{"t":"formats","id":{id},"formats":[]}}"#));
            }
            "clipGet" => {
                let id = json_u64(&doc, "id").unwrap_or(0);
                write_line(&writer, &format!(r#"{{"t":"clip","id":{id},"op":"","paths":[]}}"#));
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

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--backend") {
        std::process::exit(run_backend());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flea {} (windows-native, GPUI + D3D11, protocol v1)", env!("CARGO_PKG_VERSION"));
        return;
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
    let gui_exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("flea-gui.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("flea-gui.exe"));
    match Command::new(&gui_exe).args(&args).spawn() {
        Ok(_) => {}
        Err(e) => {
            eprintln!("flea: could not launch {}: {e}", gui_exe.display());
            std::process::exit(1);
        }
    }
}
