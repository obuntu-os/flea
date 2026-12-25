//! Fast header-only image dimension sniffer, archive entry lister (`tar.exe -tf`), and symlink probe
//! for the Windows `meta` wire command.

use crate::win_backend::{archive, win_to_flea};
use flea::json::escape;
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const HEADER_SNIFF_BYTES: usize = 64 * 1024;

pub struct MetaDetails {
    pub w: u32,
    pub h: u32,
    pub entries: usize,
    pub names_json: Vec<String>,
    pub lines: usize,
    pub target: String,
    pub target_dir: bool,
    pub afailed: bool,
}

impl Default for MetaDetails {
    fn default() -> Self {
        Self {
            w: 0,
            h: 0,
            entries: 0,
            names_json: Vec::new(),
            lines: 0,
            target: String::new(),
            target_dir: false,
            afailed: false,
        }
    }
}

pub fn sniff_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; HEADER_SNIFF_BYTES];
    let n = f.read(&mut buf).ok()?;
    let data = &buf[..n];
    if data.len() < 12 {
        return None;
    }

    // PNG: 8-byte signature + IHDR chunk (width @ 16..20, height @ 20..24)
    if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes(data[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(data[20..24].try_into().ok()?);
        return (w > 0 && h > 0).then_some((w, h));
    }

    // GIF87a / GIF89a
    if (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) && data.len() >= 10 {
        let w = u16::from_le_bytes(data[6..8].try_into().ok()?) as u32;
        let h = u16::from_le_bytes(data[8..10].try_into().ok()?) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }

    // BMP
    if data.starts_with(b"BM") && data.len() >= 26 {
        let w = i32::from_le_bytes(data[18..22].try_into().ok()?);
        let h = i32::from_le_bytes(data[22..26].try_into().ok()?);
        if w > 0 && h != 0 {
            return Some((w as u32, h.unsigned_abs()));
        }
    }

    // WebP (VP8X / VP8L / VP8 )
    if data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" && data.len() >= 30 {
        let chunk = &data[12..16];
        if chunk == b"VP8X" && data.len() >= 30 {
            let w = 1 + u32::from_le_bytes([data[24], data[25], data[26], 0]);
            let h = 1 + u32::from_le_bytes([data[27], data[28], data[29], 0]);
            return Some((w, h));
        }
        if chunk == b"VP8L" && data.len() >= 25 && data[20] == 0x2f {
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return Some((w, h));
        }
        if chunk == b"VP8 " && data.len() >= 30 && &data[23..26] == b"\x9d\x01\x2a" {
            let w = (u16::from_le_bytes([data[26], data[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([data[28], data[29]]) & 0x3FFF) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
    }

    // ICO (first directory entry)
    if data.starts_with(b"\x00\x00\x01\x00") && data.len() >= 10 {
        let w = if data[6] == 0 { 256 } else { data[6] as u32 };
        let h = if data[7] == 0 { 256 } else { data[7] as u32 };
        return Some((w, h));
    }

    // JPEG: scan SOI + markers until SOF0..SOF3 / SOF5..SOF7 / SOF9..SOF11 / SOF13..SOF15
    if data.starts_with(b"\xff\xd8") {
        let mut i = 2usize;
        while i + 4 < data.len() {
            if data[i] != 0xff {
                i += 1;
                continue;
            }
            while i < data.len() && data[i] == 0xff {
                i += 1;
            }
            if i >= data.len() {
                break;
            }
            let marker = data[i];
            i += 1;
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            if (0xd0..=0xd8).contains(&marker) || marker == 0x01 {
                continue;
            }
            if i + 2 > data.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > data.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
            );
            if is_sof && i + 7 <= data.len() {
                let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
                let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += seg_len;
        }
    }

    None
}

pub fn is_archive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tar.zst", ".7z", ".rar"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

pub fn probe_archive(path: &Path) -> Result<(usize, Vec<String>), ()> {
    let tar_exe = archive::find_tar_exe().ok_or(())?;
    let out = Command::new(tar_exe)
        .arg("-tf")
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| ())?;
    if !out.status.success() {
        return Err(());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut count = 0usize;
    let mut names_json = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        count += 1;
        if names_json.len() < 48 {
            let is_dir = line.ends_with('/') || line.ends_with('\\');
            let clean = line.trim_end_matches(['/', '\\']);
            names_json.push(format!(r#"{{"n":"{}","d":{is_dir}}}"#, escape(clean)));
        }
    }
    Ok((count, names_json))
}

pub fn probe_symlink(path: &Path) -> Option<(String, bool)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let link = fs::read_link(path).ok()?;
    let target_dir = fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
    Some((win_to_flea(&link), target_dir))
}
