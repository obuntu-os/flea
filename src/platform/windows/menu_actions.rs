//! Native Windows context menu action handler (`{"c":"menuaction",...}`).
//! Supports snapshot/close, validate/activate, single & multi-item properties,
//! Win32 Registry Open With application discovery + launch, and confirmed permanent delete.

use crate::win_backend::{
    fast_fs, flea_to_win, open_with_shell, to_wide, wide_name_to_string, win_to_flea,
};
use flea::json::escape;
use flea::jsondoc::Json;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT,
    HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

#[derive(Clone)]
struct MenuItem {
    flea_path: String,
    win_path: PathBuf,
    kind_bits: u32,
    mode_bits: u32,
}

#[derive(Default)]
pub struct MenuActionState {
    id: u64,
    items: Vec<MenuItem>,
    cursor: Option<MenuItem>,
    delete_token: u64,
    next_token: u64,
}

impl MenuActionState {
    fn alloc_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.next_token
    }

    /// Handles one `menuaction` JSON command. Returns `(reply_line, listing_mutated)`.
    pub fn handle(
        &mut self,
        doc: &Json,
        resolved_paths: Vec<String>,
        resolved_cursor: Option<String>,
    ) -> (String, bool) {
        let id = json_u64(doc, "id").unwrap_or(0);
        let op = json_str(doc, "op").unwrap_or("");
        let mut mutated = false;

        let res: Result<String, String> = match op {
            "snapshot" => {
                self.id = 0;
                self.items.clear();
                self.cursor = None;
                self.delete_token = 0;
                if id == 0 || resolved_paths.is_empty() {
                    Err("There are no selected items to inspect.".into())
                } else {
                    let mut items = Vec::with_capacity(resolved_paths.len());
                    for fp in &resolved_paths {
                        match inspect_item(fp) {
                            Ok(it) => items.push(it),
                            Err(e) => return (response(id, op, Err(e)), false),
                        }
                    }
                    self.cursor = resolved_cursor.as_deref().and_then(|c| inspect_item(c).ok());
                    self.items = items;
                    self.id = id;

                    let kinds: Vec<String> =
                        self.items.iter().map(|i| i.kind_bits.to_string()).collect();
                    let modes: Vec<String> =
                        self.items.iter().map(|i| i.mode_bits.to_string()).collect();
                    let names_part = if self.items.len() <= 512 {
                        let names: Vec<String> = self
                            .items
                            .iter()
                            .map(|i| {
                                let n = i
                                    .win_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("");
                                format!("\"{}\"", escape(n))
                            })
                            .collect();
                        let paths: Vec<String> = self
                            .items
                            .iter()
                            .map(|i| format!("\"{}\"", escape(&i.flea_path)))
                            .collect();
                        format!(
                            r#","names":[{}],"paths":[{}]"#,
                            names.join(","),
                            paths.join(",")
                        )
                    } else {
                        String::new()
                    };
                    Ok(format!(
                        r#""count":{},"kinds":[{}],"modes":[{}]{names_part}"#,
                        self.items.len(),
                        kinds.join(","),
                        modes.join(",")
                    ))
                }
            }
            "close" => {
                if self.id == id {
                    self.id = 0;
                    self.items.clear();
                    self.cursor = None;
                    self.delete_token = 0;
                }
                Ok(String::new())
            }
            "validate" | "activate" => {
                if self.id != id || self.items.is_empty() {
                    Err("Selected items changed; reopen the menu.".into())
                } else {
                    let action = json_str(doc, "action").unwrap_or("");
                    let dest = json_str(doc, "dest").unwrap_or("");
                    let paths: Vec<String> = self
                        .items
                        .iter()
                        .map(|i| format!("\"{}\"", escape(&i.flea_path)))
                        .collect();
                    Ok(format!(
                        r#""action":"{}","paths":[{}],"dest":"{}""#,
                        escape(action),
                        paths.join(","),
                        escape(dest)
                    ))
                }
            }
            "properties" => {
                if self.id != id || self.items.is_empty() {
                    Err("Selected items changed; reopen the menu.".into())
                } else if self.items.len() == 1 {
                    properties_single(&self.items[0])
                } else {
                    properties_multi(&self.items)
                }
            }
            "applications" => {
                if self.id != id || self.items.is_empty() {
                    Err("Selected items changed; reopen the menu.".into())
                } else {
                    let item = &self.items[0];
                    let apps = discover_apps_for_file(&item.win_path);
                    let entries: Vec<String> = apps
                        .iter()
                        .map(|a| {
                            format!(
                                r#"{{"id":"{}","label":"{}","icon":"","default":{}}}"#,
                                escape(&a.id),
                                escape(&a.label),
                                a.is_default
                            )
                        })
                        .collect();
                    let ext = item
                        .win_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    let kind = if item.win_path.is_dir() {
                        "Folder".to_string()
                    } else if ext.is_empty() {
                        "File".to_string()
                    } else {
                        format!("{} File", ext.to_ascii_uppercase())
                    };
                    Ok(format!(
                        r#""applications":[{}],"installed":[],"mime":"application/octet-stream","kind":"{}","path":"{}""#,
                        entries.join(","),
                        escape(&kind),
                        escape(&item.flea_path)
                    ))
                }
            }
            "openWith" => {
                if self.id != id || self.items.is_empty() {
                    Err("Selected items changed; reopen the menu.".into())
                } else {
                    let app_id = json_str(doc, "application").unwrap_or("");
                    let item = &self.items[0];
                    if app_id.is_empty() || app_id == "windows-default" {
                        open_with_shell(&item.win_path);
                    } else {
                        launch_progid_or_exe(app_id, &item.win_path);
                    }
                    Ok(format!(r#""path":"{}""#, escape(&item.flea_path)))
                }
            }
            "prepareDelete" | "refreshDelete" => {
                if self.id != id || self.items.is_empty() {
                    Err("Selected items changed; reopen the menu.".into())
                } else {
                    let count = self.items.len();
                    let bytes: u64 = self
                        .items
                        .iter()
                        .filter_map(|i| fs::symlink_metadata(&i.win_path).ok())
                        .filter(|m| m.is_file())
                        .map(|m| m.len())
                        .fold(0u64, u64::saturating_add);
                    let tok = self.alloc_token();
                    self.delete_token = tok;
                    Ok(format!(r#""token":{tok},"count":{count},"bytes":{bytes}"#))
                }
            }
            "checkDelete" => {
                let tok = json_u64(doc, "token").unwrap_or(0);
                let valid = self.id == id && tok != 0 && self.delete_token == tok;
                Ok(format!(r#""valid":{valid}"#))
            }
            "delete" => {
                let tok = json_u64(doc, "token").unwrap_or(0);
                if self.id != id || tok == 0 || self.delete_token != tok {
                    Err("The delete confirmation expired; confirm again.".into())
                } else {
                    self.delete_token = 0;
                    let targets: Vec<PathBuf> =
                        self.items.iter().map(|i| i.win_path.clone()).collect();
                    let done = targets.len();
                    fast_fs::delete_paths_fast(&targets);
                    mutated = true;
                    Ok(format!(r#""done":{done},"failed":0,"failures":[]"#))
                }
            }
            "tagstates" => {
                let tag_id = json_u64(doc, "tagId").unwrap_or(0);
                Ok(format!(r#""tagId":{tag_id},"tags":[]"#))
            }
            "settags" => Ok(String::new()),
            _ => {
                if json_bool(doc, "optional") {
                    Ok(String::new())
                } else {
                    Err("Unknown menu operation.".into())
                }
            }
        };

        (response(id, op, res), mutated)
    }
}

fn response(id: u64, op: &str, result: Result<String, String>) -> String {
    let header = format!(r#""t":"menuaction","id":{id},"op":"{}""#, escape(op));
    match result {
        Ok(fields) if fields.is_empty() => format!("{{{header},\"ok\":true}}"),
        Ok(fields) => format!("{{{header},\"ok\":true,{fields}}}"),
        Err(err) => format!(r#"{{{header},"ok":false,"error":"{}"}}"#, escape(&err)),
    }
}

fn inspect_item(flea_path: &str) -> Result<MenuItem, String> {
    let win_path = flea_to_win(flea_path)
        .ok_or_else(|| "Menu selection requires an item path.".to_string())?;
    let meta = fs::symlink_metadata(&win_path)
        .map_err(|e| format!("Could not inspect {}: {e}", win_path.display()))?;
    let (kind_bits, mode_bits) = if meta.file_type().is_symlink() {
        (0o120000, 0o120777)
    } else if meta.is_dir() {
        (0o040000, 0o040755)
    } else {
        (0o100000, 0o100644)
    };
    Ok(MenuItem {
        flea_path: win_to_flea(&win_path),
        win_path,
        kind_bits,
        mode_bits,
    })
}

fn properties_single(item: &MenuItem) -> Result<String, String> {
    let meta = fs::symlink_metadata(&item.win_path)
        .map_err(|e| format!("Could not inspect {}: {e}", item.win_path.display()))?;
    let is_symlink = meta.file_type().is_symlink();
    let is_dir = meta.is_dir();
    let kind = if is_symlink {
        "Symbolic link"
    } else if is_dir {
        "Directory"
    } else {
        "File"
    };
    let target = if is_symlink {
        fs::read_link(&item.win_path)
            .map(|p| win_to_flea(&p))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let birth = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|| "null".into());
    let owner = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let mode = if is_dir { "0755" } else if meta.permissions().readonly() { "0444" } else { "0644" };

    Ok(format!(
        r#""path":"{}","kind":"{kind}","directory":{is_dir},"symlink":{is_symlink},"target":"{}","bytes":{},"modified":{modified},"birth":{birth},"mode":"{mode}","owner":"{}","uid":0,"group":"","gid":0,"tags":[],"photo":null"#,
        escape(&item.flea_path),
        escape(&target),
        meta.len(),
        escape(&owner)
    ))
}

fn properties_multi(items: &[MenuItem]) -> Result<String, String> {
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut bytes = 0u64;
    for it in items {
        if let Ok(meta) = fs::symlink_metadata(&it.win_path) {
            if meta.is_dir() {
                dirs += 1;
            } else {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    let mut parts = Vec::new();
    if dirs > 0 {
        parts.push(format!("{dirs} {}", if dirs == 1 { "folder" } else { "folders" }));
    }
    if files > 0 {
        parts.push(format!("{files} {}", if files == 1 { "file" } else { "files" }));
    }
    Ok(format!(
        r#""kinds":"{}","bytes":{bytes},"newest":"","oldest":"","partial":false,"done":true"#,
        escape(&parts.join(", "))
    ))
}

struct WinApp {
    id: String,
    label: String,
    is_default: bool,
}

fn reg_read_sz(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let val_w = value_name.map(to_wide);
    let mut reg_type = 0u32;
    let mut bytes = 0u32;
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            std::ptr::null_mut(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if st != 0 || bytes < 2 || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) {
        unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize + 1) / 2];
    let st2 = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            std::ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut bytes,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if st2 != 0 {
        return None;
    }
    let s = wide_name_to_string(&buf);
    (!s.is_empty()).then_some(s)
}

fn discover_apps_for_file(path: &Path) -> Vec<WinApp> {
    let mut out = vec![WinApp {
        id: "windows-default".into(),
        label: "Windows Default App".into(),
        is_default: true,
    }];
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return out;
    };
    let dot_ext = format!(".{}", ext.to_ascii_lowercase());
    let mut seen_progids = Vec::new();

    // UserChoice default ProgId
    let uc_key = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{dot_ext}\UserChoice"
    );
    if let Some(progid) = reg_read_sz(HKEY_CURRENT_USER, &uc_key, Some("ProgId")) {
        seen_progids.push((progid, true));
    }

    // HKCR\.ext default ProgId
    if let Some(progid) = reg_read_sz(HKEY_CLASSES_ROOT, &dot_ext, None) {
        if !seen_progids.iter().any(|(p, _)| p.eq_ignore_ascii_case(&progid)) {
            seen_progids.push((progid, seen_progids.is_empty()));
        }
    }

    // HKCR\.ext\OpenWithProgids value names
    let owp_key = to_wide(&format!(r"{dot_ext}\OpenWithProgids"));
    let mut hkey: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, owp_key.as_ptr(), 0, KEY_READ, &mut hkey) } == 0 {
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let rc = unsafe {
                RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 || idx >= 16 {
                break;
            }
            let progid = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            if !progid.is_empty()
                && !seen_progids.iter().any(|(p, _)| p.eq_ignore_ascii_case(&progid))
            {
                seen_progids.push((progid, false));
            }
            idx += 1;
        }
        unsafe { RegCloseKey(hkey) };
    }

    for (progid, is_def) in seen_progids {
        let cmd_key = format!(r"{progid}\shell\open\command");
        if reg_read_sz(HKEY_CLASSES_ROOT, &cmd_key, None).is_some() {
            let label = reg_read_sz(HKEY_CLASSES_ROOT, &progid, None)
                .unwrap_or_else(|| progid.clone());
            if is_def && !out.is_empty() {
                out[0].is_default = false;
            }
            out.push(WinApp {
                id: progid,
                label,
                is_default: is_def,
            });
        }
    }
    out
}

fn launch_progid_or_exe(progid: &str, file: &Path) {
    let cmd_key = format!(r"{progid}\shell\open\command");
    let Some(template) = reg_read_sz(HKEY_CLASSES_ROOT, &cmd_key, None) else {
        open_with_shell(file);
        return;
    };
    let trimmed = template.trim();
    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    if exe.is_empty() {
        open_with_shell(file);
        return;
    }
    let _ = Command::new(exe)
        .arg(file)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}
