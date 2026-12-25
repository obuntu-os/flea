//! Native Windows archive extraction and compression using Windows 10/11's built-in libarchive
//! `tar.exe` (discovered dynamically via `SystemRoot` / `PATH`, zero hardcoded paths).
//! Supports `.zip`, `.tar`, `.tar.gz`, `.tgz`, `.tar.xz`, `.txz`, `.tar.bz2`, `.tar.zst`, `.7z`, `.rar`.

use crate::win_backend::{flea_to_win, win_to_flea, write_line};
use flea::json::escape;
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Discovers `tar.exe` dynamically from `%SystemRoot%\System32` or `PATH` (never hardcodes `C:\Windows`).
pub fn find_tar_exe() -> Option<PathBuf> {
    if let Ok(sys_root) = std::env::var("SystemRoot") {
        let candidate = PathBuf::from(sys_root).join("System32").join("tar.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("tar.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn formats_line() -> String {
    if find_tar_exe().is_some() {
        r#"{"t":"formats","archive":["zip","tar","tar.gz"],"convert":false,"extract":{"archive":true,"sevenZip":true,"zip":true}}"#
            .to_string()
    } else {
        r#"{"t":"formats","archive":[],"convert":false,"extract":{"archive":false,"sevenZip":false,"zip":false}}"#
            .to_string()
    }
}

pub fn extract_async(
    id: u64,
    archive_flea: String,
    dest_flea: String,
    writer: Arc<Mutex<io::Stdout>>,
    watch_refresh_path: String,
) {
    let Some(archive_win) = flea_to_win(&archive_flea) else {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"Invalid archive path"}}"#
            ),
        );
        return;
    };
    let Some(dest_win) = flea_to_win(&dest_flea) else {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"Invalid destination path"}}"#
            ),
        );
        return;
    };
    let Some(tar_exe) = find_tar_exe() else {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"Windows tar.exe not found"}}"#
            ),
        );
        return;
    };

    write_line(&writer, &format!(r#"{{"t":"archivestarted","id":{id}}}"#));
    write_line(&writer, &format!(r#"{{"t":"extractstarted","id":{id}}}"#));

    let _ = std::thread::Builder::new()
        .name("flea-win-extract".into())
        .spawn(move || {
            let res = run_extract(&tar_exe, &archive_win, &dest_win);
            match res {
                Ok(landed) => {
                    let landed_flea = win_to_flea(&landed);
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"archivedone","id":{id},"ok":true,"verified":true,"err":"","path":"{}","dest":"{}","landed":"{}"}}"#,
                            escape(&archive_flea),
                            escape(&dest_flea),
                            escape(&landed_flea)
                        ),
                    );
                    write_line(
                        &writer,
                        &format!(r#"{{"t":"changed","path":"{}"}}"#, escape(&watch_refresh_path)),
                    );
                }
                Err(err) => {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"{}"}}"#,
                            escape(&err)
                        ),
                    );
                }
            }
        });
}

fn run_extract(tar_exe: &Path, archive: &Path, dest: &Path) -> Result<PathBuf, String> {
    if !archive.is_file() {
        return Err(format!("Archive not found: {}", archive.display()));
    }
    fs::create_dir_all(dest).map_err(|e| format!("Could not create destination: {e}"))?;
    let output = Command::new(tar_exe)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to start tar.exe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("Extraction failed (exit {:?})", output.status.code())
        } else {
            stderr
        });
    }
    Ok(dest.to_path_buf())
}

pub fn compress_async(
    id: u64,
    paths_flea: Vec<String>,
    format: String,
    dest_flea: String,
    writer: Arc<Mutex<io::Stdout>>,
    watch_refresh_path: String,
) {
    let Some(dest_win) = flea_to_win(&dest_flea) else {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"Invalid archive destination"}}"#
            ),
        );
        return;
    };
    let Some(tar_exe) = find_tar_exe() else {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"Windows tar.exe not found"}}"#
            ),
        );
        return;
    };

    let win_paths: Vec<PathBuf> = paths_flea
        .iter()
        .filter_map(|p| flea_to_win(p))
        .collect();
    if win_paths.is_empty() {
        write_line(
            &writer,
            &format!(
                r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"No items to compress"}}"#
            ),
        );
        return;
    }

    write_line(&writer, &format!(r#"{{"t":"archivestarted","id":{id}}}"#));

    let _ = std::thread::Builder::new()
        .name("flea-win-compress".into())
        .spawn(move || {
            let res = run_compress(&tar_exe, &win_paths, &format, &dest_win);
            match res {
                Ok(()) => {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"archivedone","id":{id},"ok":true,"verified":true,"err":""}}"#
                        ),
                    );
                    write_line(
                        &writer,
                        &format!(r#"{{"t":"changed","path":"{}"}}"#, escape(&watch_refresh_path)),
                    );
                }
                Err(err) => {
                    write_line(
                        &writer,
                        &format!(
                            r#"{{"t":"archivedone","id":{id},"ok":false,"verified":true,"err":"{}"}}"#,
                            escape(&err)
                        ),
                    );
                }
            }
        });
}

fn run_compress(
    tar_exe: &Path,
    sources: &[PathBuf],
    format: &str,
    dest: &Path,
) -> Result<(), String> {
    let parent = sources
        .first()
        .and_then(|p| p.parent())
        .ok_or_else(|| "Items must be inside a folder".to_string())?;
    let mut names = Vec::with_capacity(sources.len());
    for s in sources {
        if s.parent() != Some(parent) {
            return Err("Items to compress must be in one folder".into());
        }
        let name = s
            .file_name()
            .ok_or_else(|| "Invalid source filename".to_string())?
            .to_os_string();
        names.push(name);
    }

    let mut cmd = Command::new(tar_exe);
    match format {
        "tar.gz" | "tgz" => {
            cmd.arg("-czf");
        }
        "tar" => {
            cmd.arg("-cf");
        }
        _ => {
            // `-a` auto-selects zip/7z/gzip/etc. from output extension in Windows bsdtar.
            cmd.arg("-a").arg("-cf");
        }
    }
    cmd.arg(dest).arg("-C").arg(parent);
    for name in &names {
        cmd.arg(name);
    }
    let output = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to start tar.exe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("Compression failed (exit {:?})", output.status.code())
        } else {
            stderr
        });
    }
    Ok(())
}
