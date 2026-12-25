//! Native Win32 clipboard image reader for `clipImage` and `pasteimage`.
//! Supports registered `"PNG"` format directly plus `CF_DIBV5` / `CF_DIB` (24-bit BGR & 32-bit BGRA,
//! bottom-up & top-down) encoded cleanly to PNG using the `png` crate.

use crate::win_backend::{flea_to_win, to_wide, undo::UndoStep, win_to_flea};
use flea::json::escape;
use flea::ui_logic_file_clipboard::image_hash;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_BITFIELDS, BI_RGB};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_DIM: u32 = 16_384;

/// Reads the current Windows clipboard image as PNG bytes, or `Ok(Vec::new())` if no image is present.
pub fn read_clipboard_png() -> Result<Vec<u8>, String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Ok(Vec::new());
        }

        // 1. Prefer raw "PNG" format when the source app offers it directly (zero re-encode).
        let png_fmt_w = to_wide("PNG");
        let png_fmt = RegisterClipboardFormatW(png_fmt_w.as_ptr());
        if png_fmt != 0 {
            let h = GetClipboardData(png_fmt);
            if !h.is_null() {
                let sz = GlobalSize(h);
                if sz > 8 && sz <= MAX_IMAGE_BYTES {
                    let ptr = GlobalLock(h) as *const u8;
                    if !ptr.is_null() {
                        let slice = std::slice::from_raw_parts(ptr, sz);
                        let is_png = slice.starts_with(b"\x89PNG\r\n\x1a\n");
                        let owned = if is_png { Some(slice.to_vec()) } else { None };
                        GlobalUnlock(h);
                        if let Some(bytes) = owned {
                            CloseClipboard();
                            return Ok(bytes);
                        }
                    }
                }
            }
        }

        // 2. Fallback to CF_DIBV5 or CF_DIB and encode pixels to PNG.
        let mut dib_bytes: Option<Vec<u8>> = None;
        for fmt in [CF_DIBV5, CF_DIB] {
            let h = GetClipboardData(fmt);
            if h.is_null() {
                continue;
            }
            let sz = GlobalSize(h);
            if sz >= std::mem::size_of::<BITMAPINFOHEADER>() && sz <= MAX_IMAGE_BYTES {
                let ptr = GlobalLock(h) as *const u8;
                if !ptr.is_null() {
                    let slice = std::slice::from_raw_parts(ptr, sz);
                    dib_bytes = Some(slice.to_vec());
                    GlobalUnlock(h);
                    break;
                }
            }
        }
        CloseClipboard();

        let Some(dib) = dib_bytes else {
            return Ok(Vec::new());
        };
        dib_to_png(&dib)
    }
}

fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    let hdr_min = std::mem::size_of::<BITMAPINFOHEADER>();
    if dib.len() < hdr_min {
        return Err("Clipboard bitmap header is truncated.".into());
    }
    let hdr: BITMAPINFOHEADER =
        unsafe { std::ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let header_size = hdr.biSize as usize;
    if header_size < hdr_min || header_size > dib.len() {
        return Err("Clipboard bitmap header size is invalid.".into());
    }
    let width = hdr.biWidth;
    let height_raw = hdr.biHeight;
    if width <= 0 || height_raw == 0 {
        return Err("Clipboard bitmap has invalid dimensions.".into());
    }
    let w = width as u32;
    let h = height_raw.unsigned_abs();
    let top_down = height_raw < 0;
    if w > MAX_DIM || h > MAX_DIM {
        return Err("Clipboard image exceeds maximum supported dimensions.".into());
    }

    let bpp = hdr.biBitCount;
    if bpp != 24 && bpp != 32 {
        return Err(format!("Unsupported clipboard bitmap depth ({bpp}-bit)."));
    }
    if hdr.biCompression != BI_RGB && hdr.biCompression != BI_BITFIELDS {
        return Err("Unsupported clipboard bitmap compression.".into());
    }

    // BI_BITFIELDS adds 3 DWORD colour masks right after BITMAPINFOHEADER (when header is 40 bytes).
    let extra_masks = if hdr.biCompression == BI_BITFIELDS && header_size == 40 {
        12
    } else {
        0
    };
    let palette_entries = if hdr.biClrUsed > 0 {
        (hdr.biClrUsed as usize) * 4
    } else {
        0
    };
    let pixel_offset = header_size + extra_masks + palette_entries;
    let bytes_per_px = (bpp / 8) as usize;
    let stride = ((w as usize) * bytes_per_px + 3) & !3;
    let needed = pixel_offset
        .checked_add(stride.checked_mul(h as usize).ok_or("Bitmap overflow")?)
        .ok_or("Bitmap overflow")?;
    if dib.len() < needed {
        return Err("Clipboard bitmap pixel data is truncated.".into());
    }

    let src = &dib[pixel_offset..needed];
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut any_alpha = false;

    for row in 0..(h as usize) {
        let src_row = if top_down { row } else { (h as usize) - 1 - row };
        let src_line = &src[src_row * stride..src_row * stride + (w as usize) * bytes_per_px];
        let dst_line = &mut rgba[row * (w as usize) * 4..(row + 1) * (w as usize) * 4];
        if bpp == 32 {
            for x in 0..(w as usize) {
                let s = x * 4;
                let d = x * 4;
                dst_line[d] = src_line[s + 2];
                dst_line[d + 1] = src_line[s + 1];
                dst_line[d + 2] = src_line[s];
                let a = src_line[s + 3];
                if a != 0 {
                    any_alpha = true;
                }
                dst_line[d + 3] = a;
            }
        } else {
            any_alpha = true;
            for x in 0..(w as usize) {
                let s = x * 3;
                let d = x * 4;
                dst_line[d] = src_line[s + 2];
                dst_line[d + 1] = src_line[s + 1];
                dst_line[d + 2] = src_line[s];
                dst_line[d + 3] = 255;
            }
        }
    }
    if !any_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    let mut out = Cursor::new(Vec::new());
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("PNG header failed: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("PNG encode failed: {e}"))?;
    }
    Ok(out.into_inner())
}

pub fn handle_clip_image(id: u64) -> String {
    match read_clipboard_png() {
        Ok(png) if png.is_empty() => format!(r#"{{"t":"clip","op":"image","id":{id},"ok":true,"sha256":""}}"#),
        Ok(png) => format!(
            r#"{{"t":"clip","op":"image","id":{id},"ok":true,"sha256":"{}"}}"#,
            image_hash(&png)
        ),
        Err(err) => format!(
            r#"{{"t":"clip","op":"image","id":{id},"ok":false,"error":"{}"}}"#,
            escape(&err)
        ),
    }
}

fn unique_png_path(dest_dir: &Path, name: &str) -> PathBuf {
    let base = dest_dir.join(name);
    if !base.exists() {
        return base;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Pasted image");
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_else(|| ".png".into());
    for n in 2..=999usize {
        let cand = dest_dir.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    base
}

pub fn handle_paste_image(
    dest_flea: &str,
    name: &str,
    expected_sha256: Option<&str>,
) -> (String, Option<UndoStep>) {
    let fail = |msg: &str| {
        (
            format!(
                r#"{{"t":"error","where":"pasteimage","path":"{}","msg":"{}","mode":0}}"#,
                escape(name),
                escape(msg)
            ),
            None,
        )
    };
    let Some(dest_dir) = flea_to_win(dest_flea) else {
        return fail("Destination folder is invalid.");
    };
    if !dest_dir.is_dir() {
        return fail("Destination folder does not exist.");
    }
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) {
        return fail("Invalid filename for pasted image.");
    }
    let bytes = match read_clipboard_png() {
        Ok(b) if b.is_empty() => {
            return (
                format!(
                    r#"{{"t":"error","where":"pasteimage","path":"{}","msg":"the clipboard holds no image","mode":0,"code":"emptyclipboard"}}"#,
                    escape(name)
                ),
                None,
            );
        }
        Ok(b) => b,
        Err(e) => return fail(&e),
    };
    if let Some(expected) = expected_sha256 {
        if !expected.is_empty() && image_hash(&bytes) != expected {
            return fail("the clipboard image changed before it was pasted");
        }
    }
    let target = unique_png_path(&dest_dir, name);
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&target) {
        Ok(f) => f,
        Err(e) => return fail(&format!("Could not create {}: {e}", target.display())),
    };
    if let Err(e) = file.write_all(&bytes) {
        let _ = fs::remove_file(&target);
        return fail(&format!("Could not write {}: {e}", target.display()));
    }
    let flea_path = win_to_flea(&target);
    (
        format!(r#"{{"t":"made","ok":true,"path":"{}"}}"#, escape(&flea_path)),
        Some(UndoStep::Created { path: target }),
    )
}
