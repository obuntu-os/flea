//! Native Windows Recycle Bin browser (`trashbrowse` wire protocol).
//! Parses `$Recycle.Bin\<SID>\$I*` metadata headers (v1 Vista/7/8 and v2 Win10/11) paired with
//! `$R*` payloads directly via `FindFirstFileExW` for instant browse, restore, delete, and empty.

use super::fast_fs;
use flea::json::escape;
use flea::jsondoc::Json;
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic, FindExSearchNameMatch,
    GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, FILE_ATTRIBUTE_DIRECTORY,
    FIND_FIRST_EX_LARGE_FETCH, INVALID_FILE_ATTRIBUTES, WIN32_FIND_DATAW,
};

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHEmptyRecycleBinW(
        hwnd: *mut core::ffi::c_void,
        psz_root_path: *const u16,
        dw_flags: u32,
    ) -> i32;
}

#[derive(Clone, Debug)]
pub(crate) struct BinItem {
    pub uri: String,
    pub original_win: PathBuf,
    pub original_flea: String,
    pub size: u64,
    pub deleted_unix: i64,
    pub deleted_iso: String,
    pub directory: bool,
    pub icon: &'static str,
    pub identity: String,
    pub info_path: PathBuf,
    pub data_path: PathBuf,
}

#[derive(Default)]
struct PreparedDelete {
    token: u64,
    all: bool,
    uris: Vec<String>,
    excluded: Vec<String>,
}

#[derive(Default)]
pub(crate) struct RecycleBinState {
    items: Vec<BinItem>,
    next_token: u64,
    selection_token: u64,
    prepared: Option<PreparedDelete>,
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn wide_name(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn win_to_flea(path: &Path) -> String {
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

fn filetime_to_unix(ticks: u64) -> i64 {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    (ticks / 10_000_000).saturating_sub(EPOCH_DIFF_SECS) as i64
}

/// Converts Unix timestamp (UTC) into `YYYY-MM-DDTHH:MM:SS` using Howard Hinnant's civil-from-days algorithm.
fn unix_to_iso8601(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}")
}

fn classify_icon(name: &str, dir: bool) -> &'static str {
    if dir {
        return "folder";
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff" => {
            "image"
        }
        "mp4" | "mkv" | "webm" | "mov" | "avi" => "video",
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "opus" => "audio",
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "zst" => "archive",
        "rs" | "py" | "js" | "ts" | "tsx" | "c" | "cpp" | "h" | "go" | "json" | "toml" | "html"
        | "css" => "file-code",
        "pdf" | "md" | "txt" | "log" | "csv" => "file-text",
        "exe" | "msi" | "bat" | "cmd" => "terminal",
        _ => "file",
    }
}

/// Parses a Windows `$I*` Recycle Bin metadata file (v1 Vista/7/8 or v2 Win10/11).
fn parse_dollar_i(bytes: &[u8]) -> Option<(u64, i64, PathBuf)> {
    if bytes.len() < 28 {
        return None;
    }
    let version = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let size = i64::from_le_bytes(bytes[8..16].try_into().ok()?).max(0) as u64;
    let ft = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
    let deleted_unix = filetime_to_unix(ft);

    let wide_slice: &[u8] = if version >= 2 {
        let char_len = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;
        let byte_len = char_len.saturating_mul(2).min(bytes.len().saturating_sub(28));
        &bytes[28..28 + byte_len]
    } else if version == 1 {
        &bytes[24..]
    } else {
        return None;
    };

    let mut u16s = Vec::with_capacity(wide_slice.len() / 2);
    for chunk in wide_slice.chunks_exact(2) {
        let code = u16::from_le_bytes([chunk[0], chunk[1]]);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    if u16s.is_empty() {
        return None;
    }
    let path_str = String::from_utf16_lossy(&u16s);
    Some((size, deleted_unix, PathBuf::from(path_str)))
}

fn scan_recycle_bin() -> Vec<BinItem> {
    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    let mut items = Vec::new();
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };

    for i in 0..26u32 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root_w = to_wide(&format!("{letter}:\\"));
        if unsafe { GetDriveTypeW(root_w.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        let rb_root = PathBuf::from(format!("{letter}:\\$Recycle.Bin"));
        let Ok(sid_dirs) = fs::read_dir(&rb_root) else {
            continue;
        };
        for sid_entry in sid_dirs.flatten() {
            let sid_dir = sid_entry.path();
            if !sid_dir.is_dir() {
                continue;
            }
            let pattern = format!("{}\\$I*", sid_dir.to_string_lossy());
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
                let iname = wide_name(&data.cFileName);
                if let Some(suffix) = iname.strip_prefix("$I") {
                    let info_path = sid_dir.join(&iname);
                    let data_path = sid_dir.join(format!("$R{suffix}"));
                    let data_attrs =
                        unsafe { GetFileAttributesW(to_wide(&data_path.to_string_lossy()).as_ptr()) };
                    if data_attrs != INVALID_FILE_ATTRIBUTES {
                        if let Ok(raw) = fs::read(&info_path) {
                            if let Some((size, deleted_unix, original_win)) = parse_dollar_i(&raw) {
                                let directory = (data_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                                let original_flea = win_to_flea(&original_win);
                                let leaf = original_win
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or(&iname);
                                let icon = classify_icon(leaf, directory);
                                let uri = format!("trash:///{}", win_to_flea(&data_path).trim_start_matches('/'));
                                let identity = format!("{deleted_unix}:{size}:{iname}");
                                items.push(BinItem {
                                    uri,
                                    original_win,
                                    original_flea,
                                    size,
                                    deleted_unix,
                                    deleted_iso: unix_to_iso8601(deleted_unix),
                                    directory,
                                    icon,
                                    identity,
                                    info_path,
                                    data_path,
                                });
                            }
                        }
                    }
                }
                if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                    break;
                }
            }
            unsafe { FindClose(handle) };
        }
    }

    // Newest deleted first (matches Flea's Trash view ordering).
    items.sort_unstable_by(|a, b| {
        b.deleted_unix
            .cmp(&a.deleted_unix)
            .then_with(|| a.original_flea.cmp(&b.original_flea))
    });
    items
}

fn encode_trash_row(item: &BinItem) -> String {
    format!(
        r#"{{"uri":"{}","original":"{}","size":{},"deleted":"{}","directory":{},"icon":"{}","identity":"{}","bulkSelected":false,"storageClass":""}}"#,
        escape(&item.uri),
        escape(&item.original_flea),
        item.size,
        escape(&item.deleted_iso),
        item.directory,
        escape(item.icon),
        escape(&item.identity),
    )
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

fn json_bool(doc: &Json, key: &str) -> bool {
    doc.get(key).and_then(Json::as_bool).unwrap_or(false)
}

fn json_strings(doc: &Json, key: &str) -> Vec<String> {
    doc.get(key)
        .and_then(Json::as_array)
        .unwrap_or(&[])
        .iter()
        .filter_map(Json::as_str)
        .map(String::from)
        .collect()
}

fn unique_restore_target(dst: &Path) -> PathBuf {
    if !dst.exists() {
        return dst.to_path_buf();
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let stem = dst
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("restored");
    let ext = dst
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for n in 1..=999usize {
        let candidate = parent.join(format!("{stem} (restored {n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dst.to_path_buf()
}

impl RecycleBinState {
    fn next_tok(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    pub(crate) fn handle(&mut self, doc: &Json) -> String {
        let id = json_u64(doc, "id").unwrap_or(0);
        let op = json_str(doc, "op").unwrap_or("list");

        match op {
            "list" => {
                self.items = scan_recycle_bin();
                let total = self.items.len();
                let start = (json_u64(doc, "start").unwrap_or(0) as usize).min(total);
                let count = json_u64(doc, "count").unwrap_or(100) as usize;
                let end = start.saturating_add(count).min(total);
                let rows: Vec<String> = self.items[start..end]
                    .iter()
                    .map(encode_trash_row)
                    .collect();
                let requested = json_strings(doc, "uris");
                let present: Vec<String> = requested
                    .into_iter()
                    .filter(|u| self.items.iter().any(|it| &it.uri == u))
                    .map(|u| format!("\"{}\"", escape(&u)))
                    .collect();
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"list","ok":true,"total":{total},"start":{start},"rows":[{}],"present":[{}],"selectionToken":{},"selectionCount":{total},"selectionStale":false}}"#,
                    rows.join(","),
                    present.join(","),
                    self.selection_token,
                )
            }
            "window" => {
                let total = self.items.len();
                let start = (json_u64(doc, "start").unwrap_or(0) as usize).min(total);
                let count = json_u64(doc, "count").unwrap_or(100) as usize;
                let end = start.saturating_add(count).min(total);
                let rows: Vec<String> = self.items[start..end]
                    .iter()
                    .map(encode_trash_row)
                    .collect();
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"window","ok":true,"total":{total},"start":{start},"rows":[{}],"selectionToken":{},"selectionCount":{total},"selectionStale":false}}"#,
                    rows.join(","),
                    self.selection_token,
                )
            }
            "summary" => {
                if self.items.is_empty() {
                    self.items = scan_recycle_bin();
                }
                let bytes: u64 = self.items.iter().map(|i| i.size).fold(0u64, u64::saturating_add);
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"summary","ok":true,"bytes":{bytes},"partial":false}}"#
                )
            }
            "select" => {
                if self.items.is_empty() {
                    self.items = scan_recycle_bin();
                }
                let all = json_bool(doc, "all");
                if all {
                    let tok = self.next_tok();
                    self.selection_token = tok;
                    let cnt = self.items.len();
                    format!(
                        r#"{{"t":"trashbrowse","id":{id},"op":"select","ok":true,"selectionToken":{tok},"selectionCount":{cnt}}}"#
                    )
                } else {
                    self.selection_token = 0;
                    format!(
                        r#"{{"t":"trashbrowse","id":{id},"op":"select","ok":true,"selectionToken":0,"selectionCount":0}}"#
                    )
                }
            }
            "prepare" => {
                self.items = scan_recycle_bin();
                let all = json_bool(doc, "all") || json_bool(doc, "emptyTrash");
                let uris = json_strings(doc, "uris");
                let excluded = json_strings(doc, "exclude");
                let selected: Vec<&BinItem> = if all {
                    self.items
                        .iter()
                        .filter(|it| !excluded.iter().any(|ex| ex == &it.uri))
                        .collect()
                } else {
                    self.items
                        .iter()
                        .filter(|it| uris.iter().any(|u| u == &it.uri))
                        .collect()
                };
                let count = selected.len();
                let bytes: u64 = selected.iter().map(|i| i.size).fold(0u64, u64::saturating_add);
                let token = self.next_tok();
                self.prepared = Some(PreparedDelete {
                    token,
                    all,
                    uris,
                    excluded,
                });
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"prepare","ok":true,"token":{token},"all":{all},"count":{count},"bytes":{bytes},"partial":false}}"#
                )
            }
            "check" => {
                let tok = json_u64(doc, "token").unwrap_or(0);
                let valid = self.prepared.as_ref().is_some_and(|p| p.token == tok);
                format!(r#"{{"t":"trashbrowse","id":{id},"op":"check","ok":true,"valid":{valid}}}"#)
            }
            "cancel" => {
                self.prepared = None;
                if json_bool(doc, "clearSelection") {
                    self.selection_token = 0;
                }
                format!(r#"{{"t":"trashbrowse","id":{id},"op":"cancel","ok":true}}"#)
            }
            "restore" => {
                if self.items.is_empty() {
                    self.items = scan_recycle_bin();
                }
                let all = json_bool(doc, "all");
                let uris = json_strings(doc, "uris");
                let excluded = json_strings(doc, "exclude");
                let targets: Vec<BinItem> = if all {
                    self.items
                        .iter()
                        .filter(|it| !excluded.iter().any(|ex| ex == &it.uri))
                        .cloned()
                        .collect()
                } else {
                    self.items
                        .iter()
                        .filter(|it| uris.iter().any(|u| u == &it.uri))
                        .cloned()
                        .collect()
                };
                let mut done = 0usize;
                let mut failures = Vec::new();
                for item in &targets {
                    if let Some(parent) = item.original_win.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let dst = unique_restore_target(&item.original_win);
                    let moved: std::io::Result<()> = fs::rename(&item.data_path, &dst).or_else(|_| {
                        fast_fs::copy_tree_fast(&item.data_path, &dst)?;
                        fast_fs::delete_paths_fast(&[item.data_path.clone()]);
                        Ok(())
                    });
                    match moved {
                        Ok(()) => {
                            let _ = fs::remove_file(&item.info_path);
                            done += 1;
                        }
                        Err(err) => {
                            failures.push(format!(
                                r#"{{"uri":"{}","identity":"{}","name":"{}","error":"{}"}}"#,
                                escape(&item.uri),
                                escape(&item.identity),
                                escape(
                                    item.original_win
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("")
                                ),
                                escape(&err.to_string())
                            ));
                        }
                    }
                }
                self.items = scan_recycle_bin();
                let failed = failures.len();
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"restore","ok":true,"done":{done},"failed":{failed},"failures":[{}],"skipped":0,"cancelled":false,"leftover":0}}"#,
                    failures.join(",")
                )
            }
            "delete" => {
                if self.items.is_empty() {
                    self.items = scan_recycle_bin();
                }
                let tok = json_u64(doc, "token").unwrap_or(0);
                let prep = self.prepared.take().filter(|p| tok == 0 || p.token == tok);
                let (all, uris, excluded) = match prep {
                    Some(p) => (p.all, p.uris, p.excluded),
                    None => (
                        json_bool(doc, "all") || json_bool(doc, "emptyTrash"),
                        json_strings(doc, "uris"),
                        json_strings(doc, "exclude"),
                    ),
                };
                let mut done = 0usize;
                if all && excluded.is_empty() {
                    done = self.items.len();
                    unsafe {
                        SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), 7);
                    }
                } else {
                    let mut to_remove = Vec::new();
                    for item in &self.items {
                        let wanted = if all {
                            !excluded.iter().any(|ex| ex == &item.uri)
                        } else {
                            uris.iter().any(|u| u == &item.uri)
                        };
                        if wanted {
                            to_remove.push(item.data_path.clone());
                            to_remove.push(item.info_path.clone());
                            done += 1;
                        }
                    }
                    fast_fs::delete_paths_fast(&to_remove);
                }
                self.items = scan_recycle_bin();
                flea::heap::give_back();
                format!(
                    r#"{{"t":"trashbrowse","id":{id},"op":"delete","ok":true,"done":{done},"failed":0,"failures":[],"skipped":0,"cancelled":false,"leftover":0}}"#
                )
            }
            _ => format!(r#"{{"t":"trashbrowse","id":{id},"op":"{op}","ok":true}}"#),
        }
    }

    /// Restores the most recently deleted Recycle Bin item matching `original_win` (used by Undo).
    pub fn restore_by_original_path(&mut self, original_win: &Path) -> bool {
        self.items = scan_recycle_bin();
        let wanted = original_win.to_string_lossy().to_ascii_lowercase();
        let Some(item) = self
            .items
            .iter()
            .find(|it| it.original_win.to_string_lossy().to_ascii_lowercase() == wanted)
            .cloned()
        else {
            return false;
        };
        if let Some(parent) = item.original_win.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let dst = unique_restore_target(&item.original_win);
        let moved: std::io::Result<()> = fs::rename(&item.data_path, &dst).or_else(|_| {
            fast_fs::copy_tree_fast(&item.data_path, &dst)?;
            fast_fs::delete_paths_fast(&[item.data_path.clone()]);
            Ok(())
        });
        if moved.is_ok() {
            let _ = fs::remove_file(&item.info_path);
            self.items = scan_recycle_bin();
            return true;
        }
        false
    }
}
