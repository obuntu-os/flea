// The wire's JSON: read one named field out of one line, and escape one string into one.
use std::fmt::Write as _;

// The short escapes are matched first, so this is the boundary for all the rest.
const FIRST_PRINTABLE: u8 = 0x20;

// A name may hold any JSON metacharacter, so every one must survive intact.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    write_escaped(&mut out, s);
    out
}

fn needs_escape(byte: u8) -> bool {
    byte < FIRST_PRINTABLE || byte == b'"' || byte == b'\\'
}

// The same bytes escape answers, onto a line already being built. A clean string is one copy.
pub fn write_escaped(out: &mut String, s: &str) {
    // Without an early exit the whole check runs in vector registers.
    if !s
        .bytes()
        .fold(false, |found, byte| found | needs_escape(byte))
    {
        return out.push_str(s);
    }
    let mut clean = 0;
    for (at, byte) in s
        .bytes()
        .enumerate()
        .filter(|(_, byte)| needs_escape(*byte))
    {
        out.push_str(&s[clean..at]);
        clean = at + 1;
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            byte => {
                let _ = write!(out, "\\u{byte:04x}");
            }
        }
    }
    out.push_str(&s[clean..]);
}

// `, "names":[...]` with each path's file name, or nothing past `cap` paths so a huge selection stays one short line.
pub fn names_field<'a>(
    paths: impl ExactSizeIterator<Item = &'a std::path::Path>,
    cap: usize,
) -> String {
    if paths.len() > cap {
        return String::new();
    }
    let names: Vec<String> = paths
        .map(|p| {
            format!(
                "\"{}\"",
                escape(p.file_name().and_then(|n| n.to_str()).unwrap_or(""))
            )
        })
        .collect();
    format!(r#", "names":[{}]"#, names.join(","))
}

// Skips any "<key>": that falls inside a string value using a two-state scan with O(1) length-gate rejection.
fn value_start(line: &str, key: &str) -> Option<usize> {
    #[cfg(test)]
    LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
    let bytes = line.as_bytes();
    let key = key.as_bytes();
    let klen = key.len();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let body = i + 1;
        let close = body + klen;
        if close + 1 < len
            && bytes[close] == b'"'
            && bytes[close + 1] == b':'
            && &bytes[body..close] == key
        {
            return Some(close + 2);
        }
        i = body;
        while i < len {
            let b = bytes[i];
            i += 1;
            if b == b'"' {
                break;
            }
            if b == b'\\' {
                i += 1;
            }
        }
    }
    None
}

// Sample input: "/tmp/two\nlines" or "café", the value only, quotes included.
pub fn field_str(line: &str, key: &str) -> Option<String> {
    let start = value_start(line, key)?;
    let rest = line[start..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    // Issue 87, nixfred: this had its own copy of the escapes and called char::from_u32 on each four
    // digit escape alone, so a surrogate half made the whole field answer None and its caller read
    // that as absent. src/jsonstring.rs is the reader src/jsondoc.rs already uses, and it pairs them.
    let mut at = 0;
    crate::jsonstring::parse_string(rest.as_bytes(), &mut at).ok()
}

pub fn field_usize(line: &str, key: &str) -> Option<usize> {
    let start = value_start(line, key)?;
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let first = i;
    let mut val = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        val = val
            .checked_mul(10)?
            .checked_add(usize::from(bytes[i] - b'0'))?;
        i += 1;
    }
    (i > first).then_some(val)
}

// Sample input: "rows":[2,17,140]; a missing, empty or malformed array is an empty vector.
pub fn field_usize_array(line: &str, key: &str) -> Vec<usize> {
    let rest = value_start(line, key)
        .map(|s| line[s..].trim_start())
        .unwrap_or("");
    let body = rest
        .strip_prefix('[')
        .and_then(|r| r.split(']').next())
        .unwrap_or("");
    body.split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

// Sample input: "paths":["/home/gm/a.txt","/home/gm/b, [odd].txt"]; a path may hold a comma or a
// bracket, so the scan tracks quotes and escapes instead of splitting on either character.
pub fn field_str_array(line: &str, key: &str) -> Vec<String> {
    let rest = match value_start(line, key) {
        Some(s) => line[s..].trim_start(),
        None => return Vec::new(),
    };
    let body = match rest.strip_prefix('[') {
        Some(b) => b,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    // Only ASCII quote and backslash end a step, and a UTF-8 continuation byte is never either, so every index here is a char boundary.
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b']' => return out,
            b'"' => {
                let open = i;
                match crate::jsonstring::parse_string(bytes, &mut i) {
                    Ok(v) => out.push(v),
                    Err(_) => {
                        // Skip malformed element to its closing quote; an unterminated element ends the array.
                        match closing_quote(bytes, open) {
                            Some(close) => i = close + 1,
                            None => return out,
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    out
}

// The index of the quote that ends the element opening at `open`, stepping over an escaped quote rather than stopping on it.
fn closing_quote(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

pub fn field_bool(line: &str, key: &str) -> bool {
    match value_start(line, key) {
        Some(start) => line[start..].trim_start().starts_with("true"),
        None => false,
    }
}

// One JSON array of quoted strings, each escaped the way escape writes them.
pub fn string_array(paths: &[String]) -> String {
    let mut out = String::from("[");
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        write_escaped(&mut out, p);
        out.push('"');
    }
    out.push(']');
    out
}

#[cfg(test)]
thread_local! {
    static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
// How many fields this thread has searched a wire line for.
#[cfg(test)]
pub fn test_lookups() -> usize {
    LOOKUPS.with(|lookups| lookups.get())
}

#[cfg(test)]
#[path = "json_tests.rs"]
mod tests;
