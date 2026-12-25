//! Native Windows handlers for `permissions`, `permissionsBatch`, `actions`, `printoptions`,
//! `print`, `link`, and `linktarget`.

use crate::win_backend::{flea_to_win, to_wide, undo::UndoStep, wide_name_to_string, win_to_flea};
use flea::json::escape;
use flea::jsondoc::Json;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[link(name = "winspool")]
unsafe extern "system" {
    fn GetDefaultPrinterW(psz_buffer: *mut u16, pcch_buffer: *mut u32) -> i32;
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

/// Inspects or updates Windows file read-only attributes via Flea's `permissions` wire protocol.
pub fn handle_permissions(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let op = json_str(doc, "op").unwrap_or("");
    match op {
        "close" => format!(r#"{{"t":"permissions","id":{id},"op":"close","ok":true}}"#),
        "inspect" => {
            let path_flea = json_str(doc, "path").unwrap_or("");
            let Some(wp) = flea_to_win(path_flea) else {
                return format!(
                    r#"{{"t":"permissions","id":{id},"op":"inspect","ok":false,"error":"Invalid path."}}"#
                );
            };
            let Ok(meta) = fs::symlink_metadata(&wp) else {
                return format!(
                    r#"{{"t":"permissions","id":{id},"op":"inspect","ok":false,"error":"Could not inspect item."}}"#
                );
            };
            let is_dir = meta.is_dir();
            let ro = meta.permissions().readonly();
            let mode = match (is_dir, ro) {
                (true, false) => "0755",
                (true, true) => "0555",
                (false, false) => "0644",
                (false, true) => "0444",
            };
            let owner = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
            format!(
                r#"{{"t":"permissions","id":{id},"op":"inspect","ok":true,"path":"{}","directory":{is_dir},"mode":"{mode}","uid":0,"gid":0,"owner":"{}","group":"","reason":""}}"#,
                escape(&win_to_flea(&wp)),
                escape(&owner)
            )
        }
        "apply" => {
            let path_flea = json_str(doc, "path").unwrap_or("");
            let mode_str = json_str(doc, "mode").unwrap_or("0644");
            let Some(wp) = flea_to_win(path_flea) else {
                return format!(
                    r#"{{"t":"permissions","id":{id},"op":"apply","ok":false,"error":"Invalid path."}}"#
                );
            };
            let mode_val = u32::from_str_radix(mode_str.trim_start_matches('0'), 8).unwrap_or(0o644);
            let want_readonly = (mode_val & 0o222) == 0;
            let Ok(meta) = fs::metadata(&wp) else {
                return format!(
                    r#"{{"t":"permissions","id":{id},"op":"apply","ok":false,"error":"Could not read item."}}"#
                );
            };
            let mut perms = meta.permissions();
            perms.set_readonly(want_readonly);
            match fs::set_permissions(&wp, perms) {
                Ok(()) => format!(
                    r#"{{"t":"permissions","id":{id},"op":"apply","ok":true,"mode":"{mode_str}"}}"#
                ),
                Err(e) => format!(
                    r#"{{"t":"permissions","id":{id},"op":"apply","ok":false,"error":"{}"}}"#,
                    escape(&e.to_string())
                ),
            }
        }
        _ => format!(
            r#"{{"t":"permissions","id":{id},"op":"{}","ok":false,"error":"Unknown permissions operation."}}"#,
            escape(op)
        ),
    }
}

pub fn handle_permissions_batch(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let mut mode_out = String::from("0644");
    if let (Some(Json::Arr(paths)), Some(Json::Arr(modes))) = (doc.get("paths"), doc.get("modes")) {
        for (p, m) in paths.iter().zip(modes.iter()) {
            let (Some(ps), Some(ms)) = (p.as_str(), m.as_str()) else { continue };
            mode_out = ms.to_string();
            let Some(wp) = flea_to_win(ps) else { continue };
            let mode_val = u32::from_str_radix(ms.trim_start_matches('0'), 8).unwrap_or(0o644);
            let want_ro = (mode_val & 0o222) == 0;
            if let Ok(meta) = fs::metadata(&wp) {
                let mut perms = meta.permissions();
                perms.set_readonly(want_ro);
                let _ = fs::set_permissions(&wp, perms);
            }
        }
    }
    format!(
        r#"{{"t":"permissions","id":{id},"op":"applyMany","ok":true,"mode":"{}","error":""}}"#,
        escape(&mode_out)
    )
}

/// Discovers user scripts under `%APPDATA%\flea\scripts` and native Windows actions.
pub fn handle_actions(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let op = json_str(doc, "op").unwrap_or("list");
    if op == "run" {
        let action_id = json_str(doc, "action").unwrap_or("");
        let mut win_paths: Vec<PathBuf> = Vec::new();
        if let Some(Json::Arr(arr)) = doc.get("paths") {
            for p in arr {
                if let Some(wp) = p.as_str().and_then(flea_to_win) {
                    win_paths.push(wp);
                }
            }
        }
        if action_id == "win:terminal" {
            let dir = win_paths
                .first()
                .map(|p| if p.is_dir() { p.as_path() } else { p.parent().unwrap_or(p) })
                .unwrap_or_else(|| Path::new("."));
            launch_windows_terminal(dir);
            return format!(r#"{{"t":"actions","id":{id},"ok":true,"actions":[],"errors":[],"error":""}}"#);
        }
        if action_id == "win:explorer" {
            if let Some(first) = win_paths.first() {
                let _ = Command::new("explorer.exe")
                    .arg(format!("/select,{}", first.display()))
                    .spawn();
            }
            return format!(r#"{{"t":"actions","id":{id},"ok":true,"actions":[],"errors":[],"error":""}}"#);
        }
        if let Some(script_name) = action_id.strip_prefix("script:") {
            if let Ok(cfg) = flea::userfile::config_home() {
                let script_path = cfg.join("flea").join("scripts").join(script_name);
                if script_path.is_file() {
                    let mut cmd = Command::new(&script_path);
                    for p in &win_paths {
                        cmd.arg(p);
                    }
                    let _ = cmd.creation_flags(CREATE_NO_WINDOW).spawn();
                }
            }
        }
        return format!(r#"{{"t":"actions","id":{id},"ok":true,"actions":[],"errors":[],"error":""}}"#);
    }

    let mut actions = vec![
        r#"{"id":"win:terminal","name":"Open in Terminal","mode":"terminal","script":false}"#.to_string(),
        r#"{"id":"win:explorer","name":"Reveal in Explorer","mode":"background","script":false}"#.to_string(),
    ];
    if let Ok(cfg) = flea::userfile::config_home() {
        if let Ok(rd) = fs::read_dir(cfg.join("flea").join("scripts")) {
            for entry in rd.flatten().take(64) {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(ext.as_str(), "bat" | "cmd" | "ps1" | "exe") {
                    let label = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&name);
                    actions.push(format!(
                        r#"{{"id":"script:{}","name":"{}","mode":"background","script":true}}"#,
                        escape(&name),
                        escape(label)
                    ));
                }
            }
        }
    }
    format!(
        r#"{{"t":"actions","id":{id},"actions":[{}],"errors":[],"error":""}}"#,
        actions.join(",")
    )
}

fn launch_windows_terminal(dir: &Path) {
    if Command::new("wt.exe").arg("-d").arg(dir).spawn().is_ok() {
        return;
    }
    if Command::new("pwsh.exe")
        .arg("-NoExit")
        .current_dir(dir)
        .spawn()
        .is_ok()
    {
        return;
    }
    let _ = Command::new("powershell.exe")
        .arg("-NoExit")
        .current_dir(dir)
        .spawn();
}

pub fn handle_print_options(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let default_printer = if unsafe { GetDefaultPrinterW(buf.as_mut_ptr(), &mut len) } != 0 {
        wide_name_to_string(&buf)
    } else {
        String::new()
    };
    if default_printer.is_empty() {
        format!(
            r#"{{"t":"printoptions","id":{id},"ok":true,"destinations":[],"printer":"","printerName":"","duplex":false,"twoSided":false,"color":true,"grayscale":false,"message":"No default printer configured.","setupArgv":[],"err":""}}"#
        )
    } else {
        let ep = escape(&default_printer);
        format!(
            r#"{{"t":"printoptions","id":{id},"ok":true,"destinations":[{{"name":"{ep}","default":true}}],"printer":"{ep}","printerName":"{ep}","duplex":false,"twoSided":false,"color":true,"grayscale":false,"message":"","setupArgv":[],"err":""}}"#
        )
    }
}

pub fn handle_print(doc: &Json) -> Vec<String> {
    let request_id = json_u64(doc, "requestId").unwrap_or(0);
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(Json::Arr(arr)) = doc.get("paths") {
        for p in arr {
            if let Some(wp) = p.as_str().and_then(flea_to_win) {
                paths.push(wp);
            }
        }
    } else if let Some(wp) = json_str(doc, "path").and_then(flea_to_win) {
        paths.push(wp);
    }

    let mut out = Vec::new();
    let verb = to_wide("print");
    let mut sent = 0usize;
    for p in &paths {
        let path_w = to_wide(&p.to_string_lossy());
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                path_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOW,
            )
        };
        let ok = (rc as isize) > 32;
        if ok {
            sent += 1;
        }
        out.push(format!(
            r#"{{"t":"printed","id":1,"requestId":{request_id},"path":"{}","ok":{ok},"message":""}}"#,
            escape(&win_to_flea(p))
        ));
    }
    out.push(format!(
        r#"{{"t":"printdone","id":1,"requestId":{request_id},"ok":{},"sent":{sent},"message":"","err":""}}"#,
        sent == paths.len()
    ));
    out
}

pub fn handle_link(
    op: &str,
    src_paths: &[PathBuf],
    dest_dir: &Path,
) -> (String, Vec<UndoStep>) {
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut steps = Vec::new();

    for src in src_paths {
        let Some(name) = src.file_name() else {
            failed += 1;
            continue;
        };
        let dst = dest_dir.join(name);
        if dst.symlink_metadata().is_ok() {
            skipped += 1;
            continue;
        }
        let res = if op == "hard" {
            fs::hard_link(src, &dst)
        } else if src.is_dir() {
            std::os::windows::fs::symlink_dir(src, &dst)
        } else {
            std::os::windows::fs::symlink_file(src, &dst)
        };
        match res {
            Ok(()) => {
                ok += 1;
                steps.push(UndoStep::Created { path: dst });
            }
            Err(_) => {
                failed += 1;
            }
        }
    }
    (
        format!(r#"{{"t":"linked","ok":{ok},"failed":{failed},"skipped":{skipped}}}"#),
        steps,
    )
}

pub fn handle_link_target(doc: &Json) -> String {
    let id = json_u64(doc, "id").unwrap_or(0);
    let path_flea = json_str(doc, "path").unwrap_or("");
    let Some(wp) = flea_to_win(path_flea) else {
        return format!(
            r#"{{"t":"error","where":"linktarget","path":"{}","msg":"Invalid path.","mode":0}}"#,
            escape(path_flea)
        );
    };
    let Ok(target) = fs::read_link(&wp) else {
        return format!(
            r#"{{"t":"error","where":"linktarget","path":"{}","msg":"Not a symbolic link.","mode":0}}"#,
            escape(path_flea)
        );
    };
    let resolved = if target.is_absolute() {
        target
    } else {
        wp.parent().unwrap_or_else(|| Path::new(".")).join(target)
    };
    let dir = resolved
        .parent()
        .map(win_to_flea)
        .unwrap_or_else(|| "/".into());
    let name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    format!(
        r#"{{"t":"linktarget","path":"{}","directory":"{}","name":"{}","id":{id}}}"#,
        escape(path_flea),
        escape(&dir),
        escape(name)
    )
}
