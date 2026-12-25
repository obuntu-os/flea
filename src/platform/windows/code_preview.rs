//! Native Windows text and source-code preview handler (`{"c":"code",...}`).
//! Matches Linux `src/backend/codereply.rs` wire schema exactly, using Flea's shared
//! `flea::textdecode::into_utf8` decoder and 128-bit FNV-1a revision hash.

use crate::win_backend::flea_to_win;
use flea::json::escape;
use flea::jsondoc::Json;
use std::borrow::Cow;
use std::fs::File;
use std::io::Read;

const LARGE_BYTES: usize = 2 * 1024 * 1024;
const NUL_WINDOW: usize = 8192;
const MAX_LINES_PER_PAGE: usize = 2000;
const FNV1A_128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

fn json_str<'a>(doc: &'a Json, key: &str) -> Option<&'a str> {
    doc.get(key).and_then(Json::as_str)
}

fn json_u64(doc: &Json, key: &str) -> Option<u64> {
    match doc.get(key) {
        Some(Json::Num(n)) => n.parse::<u64>().ok(),
        _ => None,
    }
}

fn line_count(data: &[u8]) -> usize {
    data.iter().filter(|&&b| b == b'\n').count()
        + usize::from(!data.is_empty() && !data.ends_with(b"\n"))
}

fn source_revision(source: &[u8]) -> u128 {
    let mut hash = FNV1A_128_OFFSET;
    for byte in source
        .iter()
        .copied()
        .chain((source.len() as u64).to_le_bytes())
    {
        hash = (hash ^ u128::from(byte)).wrapping_mul(FNV1A_128_PRIME);
    }
    hash
}

fn reply_json(
    token: u64,
    slot: &str,
    state: &str,
    first: usize,
    total: usize,
    lines: &[Option<&str>],
    source: Option<&[u8]>,
) -> String {
    let mut out = format!(
        r#"{{"t":"code","token":{token},"slot":"{}","state":"{state}","first":{first},"total":{total}"#,
        escape(slot)
    );
    if let Some(src) = source {
        use std::fmt::Write as _;
        let _ = write!(out, r#","rev":"{:032x}""#, source_revision(src));
    }
    out.push_str(r#","lines":["#);
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match line {
            None => out.push_str("[]"),
            Some(text) => {
                out.push_str("[0,\"");
                out.push_str(&escape(text));
                out.push_str("\"]");
            }
        }
    }
    out.push_str("]}");
    out
}

pub fn handle(doc: &Json) -> String {
    let token = json_u64(doc, "token").unwrap_or(0);
    let slot = json_str(doc, "slot").unwrap_or("column");
    let first = (json_u64(doc, "first").unwrap_or(1) as usize).max(1);
    let count = (json_u64(doc, "count").unwrap_or(120) as usize).clamp(1, MAX_LINES_PER_PAGE);

    let data: Cow<'_, [u8]> = if let Some(inline_text) = json_str(doc, "text") {
        Cow::Borrowed(inline_text.as_bytes())
    } else if let Some(path_str) = json_str(doc, "path") {
        let Some(win_path) = flea_to_win(path_str) else {
            return reply_json(token, slot, "failed", first, 0, &[], None);
        };
        let Ok(meta) = std::fs::metadata(&win_path) else {
            return reply_json(token, slot, "failed", first, 0, &[], None);
        };
        if !meta.is_file() {
            return reply_json(token, slot, "failed", first, 0, &[], None);
        }
        if meta.len() > LARGE_BYTES as u64 {
            return reply_json(token, slot, "large", first, 0, &[], None);
        }
        let Ok(file) = File::open(&win_path) else {
            return reply_json(token, slot, "failed", first, 0, &[], None);
        };
        let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        if file
            .take(LARGE_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .is_err()
        {
            return reply_json(token, slot, "failed", first, 0, &[], None);
        }
        if buf.len() > LARGE_BYTES {
            return reply_json(token, slot, "large", first, 0, &[], None);
        }
        Cow::Owned(flea::textdecode::into_utf8(buf))
    } else {
        return reply_json(token, slot, "failed", first, 0, &[], None);
    };

    if data.len() > LARGE_BYTES {
        return reply_json(token, slot, "large", first, 0, &[], None);
    }
    if data[..data.len().min(NUL_WINDOW)].contains(&0) {
        return reply_json(token, slot, "binary", first, 0, &[], None);
    }

    let total = line_count(&data);
    let body = data.strip_suffix(b"\n").unwrap_or(&data);
    let mut owned_lines: Vec<Option<String>> = Vec::new();
    if !data.is_empty() {
        for raw_line in body.split(|&b| b == b'\n').skip(first - 1).take(count) {
            let clean = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if clean.is_empty() {
                owned_lines.push(None);
            } else {
                owned_lines.push(Some(String::from_utf8_lossy(clean).into_owned()));
            }
        }
    }
    let refs: Vec<Option<&str>> = owned_lines.iter().map(|o| o.as_deref()).collect();
    reply_json(token, slot, "plain", first, total, &refs, Some(&data))
}
