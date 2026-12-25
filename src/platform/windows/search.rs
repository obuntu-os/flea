//! Native Windows recursive file search (`searchopen`, `searchquery`, `searchcancel`, `searchclose`,
//! `search`, `searchremap`) powered by `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`.

use crate::win_backend::{
    classify_icon_and_kind, filetime_to_unix, flea_to_win, to_wide, wide_name_to_string, RowEntry,
};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Instant;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic, FindExSearchNameMatch,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

const MAX_INDEXED_ENTRIES: usize = 250_000;

#[derive(Clone)]
pub struct IndexedItem {
    /// Relative path using `/` separators (e.g. `src/main.rs` or `Notes.txt`).
    pub rel: String,
    pub rel_lower: String,
    pub base_start: usize,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
}

struct WalkShared {
    items: Mutex<Vec<IndexedItem>>,
    scanned: AtomicUsize,
    done: AtomicBool,
    cancelled: AtomicBool,
    capped: AtomicBool,
}

pub struct SearchSession {
    pub scope_flea: String,
    pub scope_win: PathBuf,
    shared: Arc<WalkShared>,
    last_gen: usize,
    last_query: String,
    last_rows: Vec<String>,
}

impl SearchSession {
    pub fn open(scope_flea: String, scope_win: PathBuf, hidden: bool) -> Self {
        let shared = Arc::new(WalkShared {
            items: Mutex::new(Vec::with_capacity(2048)),
            scanned: AtomicUsize::new(0),
            done: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            capped: AtomicBool::new(false),
        });
        let bg = Arc::clone(&shared);
        let root = scope_win.clone();
        let _ = std::thread::Builder::new()
            .name("flea-win-searchwalk".into())
            .spawn(move || walk_subtree(root, hidden, bg));

        Self {
            scope_flea,
            scope_win,
            shared,
            last_gen: 0,
            last_query: String::new(),
            last_rows: Vec::new(),
        }
    }

    pub fn cancel(&self) {
        self.shared.cancelled.store(true, Ordering::Release);
    }

    pub fn is_walking(&self) -> bool {
        !self.shared.done.load(Ordering::Acquire)
    }

    pub fn scanned(&self) -> usize {
        self.shared.scanned.load(Ordering::Acquire)
    }

    pub fn partial_reason(&self) -> &'static str {
        if self.shared.cancelled.load(Ordering::Acquire) {
            "cancelled"
        } else if self.shared.capped.load(Ordering::Acquire) {
            "limit"
        } else if self.is_walking() {
            "walking"
        } else {
            ""
        }
    }

    pub fn query(&mut self, query: &str, generation: usize) -> (Vec<RowEntry>, usize, f64, bool, &'static str) {
        let t0 = Instant::now();
        self.last_gen = generation;
        self.last_query = query.to_string();

        let q = query.trim().to_ascii_lowercase();
        let tokens: Vec<&str> = q.split_whitespace().collect();

        let scored: Vec<(u32, RowEntry)> = {
            let guard = self.shared.items.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for item in guard.iter() {
                let score = if tokens.is_empty() {
                    Some(100)
                } else {
                    score_item(item, &q, &tokens)
                };
                if let Some(sc) = score {
                    let base = &item.rel[item.base_start..];
                    let (icon, kind) = classify_icon_and_kind(base, item.dir);
                    out.push((
                        sc,
                        RowEntry {
                            name: item.rel.clone(),
                            dir: item.dir,
                            size: item.size,
                            mtime: item.mtime,
                            icon,
                            kind,
                        },
                    ));
                }
            }
            out
        };

        let mut scored = scored;
        scored.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.len().cmp(&b.1.name.len()))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });

        let rows: Vec<RowEntry> = scored.into_iter().map(|(_, r)| r).collect();
        self.last_rows = rows.iter().map(|r| r.name.clone()).collect();
        let scanned = self.scanned();
        let walking = self.is_walking();
        let reason = self.partial_reason();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        (rows, scanned, ms, walking, reason)
    }

    /// Remaps previous row indices onto the latest search result list by relative path.
    pub fn remap(&self, prev_names: &[String], requested: &[usize], cursor: usize) -> (Vec<usize>, Option<usize>) {
        let mut mapped = Vec::new();
        for &idx in requested {
            if let Some(name) = prev_names.get(idx) {
                if let Some(pos) = self.last_rows.iter().position(|cur| cur == name) {
                    mapped.push(pos);
                }
            }
        }
        let mapped_cursor = prev_names
            .get(cursor)
            .and_then(|name| self.last_rows.iter().position(|cur| cur == name));
        (mapped, mapped_cursor)
    }
}

impl Drop for SearchSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn score_item(item: &IndexedItem, q: &str, tokens: &[&str]) -> Option<u32> {
    let base = &item.rel_lower[item.base_start..];
    if tokens.len() == 1 {
        let tok = tokens[0];
        if base == tok {
            return Some(0);
        }
        if base.starts_with(tok) {
            return Some(10);
        }
        if let Some(pos) = base.find(tok) {
            let boundary = pos == 0
                || matches!(
                    base.as_bytes()[pos - 1],
                    b' ' | b'-' | b'_' | b'.' | b'/'
                );
            return Some(if boundary { 20 } else { 30 });
        }
        if item.rel_lower.contains(tok) {
            return Some(50);
        }
        return None;
    }

    // Multi-token query: every token must appear somewhere in the relative path.
    let mut all_in_base = true;
    for &tok in tokens {
        if !item.rel_lower.contains(tok) {
            return None;
        }
        if !base.contains(tok) {
            all_in_base = false;
        }
    }
    if base.starts_with(q) {
        Some(5)
    } else if all_in_base {
        Some(25)
    } else {
        Some(60)
    }
}

fn walk_subtree(root: PathBuf, hidden: bool, shared: Arc<WalkShared>) {
    let mut stack: Vec<(PathBuf, String)> = vec![(root, String::new())];
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let mut batch: Vec<IndexedItem> = Vec::with_capacity(256);

    while let Some((dir, rel_prefix)) = stack.pop() {
        if shared.cancelled.load(Ordering::Acquire) {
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
            if shared.cancelled.load(Ordering::Acquire) {
                break;
            }
            let name = wide_name_to_string(&data.cFileName);
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                let win_hidden = (attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0;
                let is_hidden = name.starts_with('.') || win_hidden;
                if hidden || !is_hidden {
                    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
                    let size = if is_dir {
                        0
                    } else {
                        ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
                    };
                    let mtime = filetime_to_unix(data.ftLastWriteTime);
                    let rel = if rel_prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_prefix}/{name}")
                    };
                    let base_start = if rel_prefix.is_empty() {
                        0
                    } else {
                        rel_prefix.len() + 1
                    };
                    let rel_lower = rel.to_ascii_lowercase();
                    batch.push(IndexedItem {
                        rel: rel.clone(),
                        rel_lower,
                        base_start,
                        dir: is_dir,
                        size,
                        mtime,
                    });
                    if is_dir && !is_reparse {
                        stack.push((dir.join(&name), rel));
                    }
                    let count = shared.scanned.fetch_add(1, Ordering::AcqRel) + 1;
                    if count >= MAX_INDEXED_ENTRIES {
                        shared.capped.store(true, Ordering::Release);
                        break;
                    }
                    if batch.len() >= 256 {
                        if let Ok(mut items) = shared.items.lock() {
                            items.append(&mut batch);
                        }
                    }
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }
        unsafe { FindClose(handle) };
        if shared.capped.load(Ordering::Acquire) {
            break;
        }
    }

    if !batch.is_empty() {
        if let Ok(mut items) = shared.items.lock() {
            items.append(&mut batch);
        }
    }
    shared.done.store(true, Ordering::Release);
}

/// Runs a synchronous one-shot recursive search (for `{"c":"search",...}` requests).
pub fn one_shot(path_flea: &str, query: &str, hidden: bool) -> Option<(Vec<RowEntry>, usize, f64)> {
    let win_dir = flea_to_win(path_flea)?;
    let t0 = Instant::now();
    let shared = Arc::new(WalkShared {
        items: Mutex::new(Vec::with_capacity(512)),
        scanned: AtomicUsize::new(0),
        done: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        capped: AtomicBool::new(false),
    });
    walk_subtree(win_dir, hidden, Arc::clone(&shared));
    let mut sess = SearchSession {
        scope_flea: path_flea.to_string(),
        scope_win: PathBuf::new(),
        shared,
        last_gen: 0,
        last_query: String::new(),
        last_rows: Vec::new(),
    };
    let (rows, scanned, _, _, _) = sess.query(query, 0);
    Some((rows, scanned, t0.elapsed().as_secs_f64() * 1000.0))
}
