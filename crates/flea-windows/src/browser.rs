//! Cross-platform Flea directory browser, filter, drive list, and Quick Look preview engine.

fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() { return Some(0); }
    let t = text.to_ascii_lowercase();
    if t.contains(&q) { return Some(100 - (t.len() as i32).min(90)); }
    let mut qi = q.chars().peekable();
    let mut score = 0i32;
    for ch in t.chars() {
        if qi.peek() == Some(&ch) { qi.next(); score += 5; }
    }
    if qi.peek().is_none() { Some(score) } else { None }
}
use serde::Serialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub size_bytes: u64,
    #[serde(default)]
    pub modified_unix: u64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct WalkedSize {
    pub bytes: u64,
    pub partial: bool,
}

/// Fast, symlink/reparse-point-safe recursive folder size walker matching Flea's `DirSizes`.
/// Caps at `max_entries` so massive directories like `C:\Windows` respond quickly with `partial: true` (`>size`).
pub fn walk_dir_size(root: &Path, max_entries: usize) -> WalkedSize {
    let mut stack = vec![root.to_path_buf()];
    let mut bytes = 0u64;
    let mut visited = 0usize;
    let mut partial = false;

    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            partial = true;
            continue;
        };
        for item in rd.flatten() {
            visited += 1;
            if visited > max_entries {
                partial = true;
                return WalkedSize { bytes, partial };
            }
            let p = item.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    WalkedSize { bytes, partial }
}

/// Formats a Unix timestamp as `YYYY-MM-DD HH:MM` (UTC/local compact form matching Flea's Modified column).
pub fn format_date_short(ts: u64) -> String {
    if ts == 0 {
        return "--".into();
    }
    let days = (ts / 86_400) as i64;
    let rem = (ts % 86_400) as u32;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DrivePlace {
    pub label: String,
    pub path: PathBuf,
    pub kind: String,
    pub free_gb: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BrowserState {
    pub cwd: PathBuf,
    pub entries: Vec<FileEntry>,
    pub filtered: Vec<FileEntry>,
    pub selected: usize,
    pub scroll: usize,
    pub show_hidden: bool,
    pub show_preview: bool,
    pub filter: String,
    pub filter_mode: bool,
    pub status_msg: String,
    pub places: Vec<DrivePlace>,
}

#[allow(dead_code)]
impl BrowserState {
    pub fn open(start: PathBuf) -> Self {
        let cwd = if start.is_dir() {
            start
        } else {
            default_home_dir()
        };
        let mut st = Self {
            cwd,
            entries: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            show_hidden: false,
            show_preview: true,
            filter: String::new(),
            filter_mode: false,
            status_msg: String::new(),
            places: collect_places(),
        };
        st.reload();
        st
    }

    pub fn reload(&mut self) {
        self.entries = list_directory(&self.cwd, self.show_hidden);
        self.apply_filter();
        self.status_msg = format!("{} items", self.filtered.len());
    }

    pub fn apply_filter(&mut self) {
        if self.filter.trim().is_empty() {
            self.filtered = self.entries.clone();
        } else {
            let mut scored: Vec<(i32, FileEntry)> = self
                .entries
                .iter()
                .filter_map(|e| fuzzy_score(&self.filter, &e.name).map(|s| (s, e.clone())))
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
            self.filtered = scored.into_iter().map(|(_, e)| e).collect();
        }
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        if self.scroll > self.selected {
            self.scroll = self.selected;
        }
    }

    pub fn navigate(&mut self, dir: PathBuf) {
        if dir.is_dir() {
            self.cwd = dir;
            self.filter.clear();
            self.filter_mode = false;
            self.selected = 0;
            self.scroll = 0;
            self.reload();
        }
    }

    pub fn go_parent(&mut self) {
        if let Some(parent) = self.cwd.parent().map(Path::to_path_buf) {
            self.navigate(parent);
        }
    }

    pub fn create_new_folder(&mut self) -> Result<PathBuf, String> {
        let mut idx = 0usize;
        let target = loop {
            let name = if idx == 0 {
                "New Folder".to_string()
            } else {
                format!("New Folder ({idx})")
            };
            let cand = self.cwd.join(&name);
            if !cand.exists() {
                break cand;
            }
            idx += 1;
        };
        fs::create_dir(&target).map_err(|e| format!("create folder: {e}"))?;
        self.reload();
        if let Some(pos) = self.filtered.iter().position(|e| e.path == target) {
            self.selected = pos;
        }
        self.status_msg = format!("Created {}", target.file_name().unwrap_or_default().to_string_lossy());
        Ok(target)
    }

    pub fn copy_item_to_cwd(&mut self, src: &Path) -> Result<PathBuf, String> {
        let fname = src
            .file_name()
            .ok_or_else(|| "invalid source path".to_string())?
            .to_string_lossy()
            .to_string();
        let mut dst = self.cwd.join(&fname);
        if dst.exists() {
            dst = self.cwd.join(format!("copy-of-{fname}"));
        }
        if src.is_dir() {
            copy_dir_recursive(src, &dst)?;
        } else {
            fs::copy(src, &dst).map_err(|e| format!("copy file: {e}"))?;
        }
        self.reload();
        self.status_msg = format!("Copied -> {}", dst.file_name().unwrap_or_default().to_string_lossy());
        Ok(dst)
    }

    pub fn selected_entry(&self) -> Option<&FileEntry> {
        self.filtered.get(self.selected)
    }

    pub fn preview_lines(&self, max_lines: usize) -> Vec<String> {
        let Some(entry) = self.selected_entry() else {
            return vec!["(empty folder)".into()];
        };
        if entry.is_dir {
            let children = list_directory(&entry.path, self.show_hidden);
            let mut lines = vec![
                format!("Folder: {}", entry.name),
                format!("Items:  {}", children.len()),
                String::new(),
            ];
            for ch in children.into_iter().take(max_lines.saturating_sub(3)) {
                let tag = if ch.is_dir { "[DIR] " } else { "      " };
                lines.push(format!("{tag}{}", ch.name));
            }
            return lines;
        }

        let mut lines = vec![
            format!("File: {}", entry.name),
            format!("Size: {}", format_size(entry.size_bytes)),
            String::new(),
        ];

        if entry.size_bytes == 0 {
            lines.push("(empty file)".into());
            return lines;
        }

        if let Ok(mut f) = fs::File::open(&entry.path) {
            let mut buf = vec![0u8; 4096];
            if let Ok(n) = f.read(&mut buf) {
                buf.truncate(n);
                let is_text = !buf.contains(&0);
                if is_text {
                    let text = String::from_utf8_lossy(&buf);
                    for l in text.lines().take(max_lines.saturating_sub(3)) {
                        lines.push(l.chars().take(72).collect());
                    }
                } else {
                    lines.push("Binary file (first 64 bytes hex):".into());
                    for chunk in buf.iter().take(64).collect::<Vec<_>>().chunks(16) {
                        let hex: Vec<String> = chunk.iter().map(|b| format!("{:02x}", b)).collect();
                        lines.push(hex.join(" "));
                    }
                }
            }
        } else {
            lines.push("(unreadable or locked)".into());
        }
        lines
    }
}

pub fn default_home_dir() -> PathBuf {
    if let Ok(p) = std::env::var("USERPROFILE") {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("HOME") {
        return PathBuf::from(p);
    }
    PathBuf::from(".")
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn list_directory(dir: &Path, show_hidden: bool) -> Vec<FileEntry> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let is_hidden = is_entry_hidden(&path, &name);
        if !show_hidden && is_hidden {
            continue;
        }
        let meta = item.metadata().ok();
        let is_dir = meta.as_ref().map_or(false, |m| m.is_dir());
        let size_bytes = if is_dir {
            0
        } else {
            meta.as_ref().map_or(0, |m| m.len())
        };
        let modified_unix = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(FileEntry {
            name,
            path,
            is_dir,
            is_hidden,
            size_bytes,
            modified_unix,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    entries
}

#[cfg(windows)]
fn is_entry_hidden(path: &Path, name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    if name.starts_with('.') {
        return true;
    }
    fs::metadata(path)
        .map(|m| (m.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0)
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn is_entry_hidden(_path: &Path, name: &str) -> bool {
    name.starts_with('.')
}

pub fn collect_places() -> Vec<DrivePlace> {
    let mut places = Vec::new();
    let home = default_home_dir();
    for (label, sub) in [
        ("Home", ""),
        ("Desktop", "Desktop"),
        ("Downloads", "Downloads"),
        ("Documents", "Documents"),
        ("Pictures", "Pictures"),
    ] {
        let p = if sub.is_empty() {
            home.clone()
        } else {
            home.join(sub)
        };
        if p.is_dir() {
            places.push(DrivePlace {
                label: label.into(),
                path: p,
                kind: "place".into(),
                free_gb: None,
            });
        }
    }

    #[cfg(windows)]
    {
        places.extend(collect_windows_drives());
    }
    #[cfg(not(windows))]
    {
        places.push(DrivePlace {
            label: "/".into(),
            path: PathBuf::from("/"),
            kind: "drive".into(),
            free_gb: None,
        });
    }
    places
}

#[cfg(windows)]
fn collect_windows_drives() -> Vec<DrivePlace> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    };

    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root_str = format!("{letter}:\\");
        let wide: Vec<u16> = OsStr::new(&root_str).encode_wide().chain(Some(0)).collect();
        let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
        let kind = match dtype {
            2 => "USB",
            3 => "Disk",
            4 => "Net",
            5 => "CD",
            _ => "Drive",
        };
        let mut free_bytes = 0u64;
        let mut total_bytes = 0u64;
        let mut total_free = 0u64;
        let free_gb = if unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_bytes,
                &mut total_bytes,
                &mut total_free,
            )
        } != 0
        {
            Some(free_bytes / (1024 * 1024 * 1024))
        } else {
            None
        };
        drives.push(DrivePlace {
            label: match free_gb {
                Some(gb) => format!("{letter}: ({kind}, {gb}G)"),
                None => format!("{letter}: ({kind})"),
            },
            path: PathBuf::from(root_str),
            kind: kind.into(),
            free_gb,
        });
    }
    drives
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("readdir: {e}"))?.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_sorts_filters_and_previews_files() {
        let tmp = std::env::temp_dir().join(format!("obuntu-win-files-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("alpha_dir")).unwrap();
        fs::write(tmp.join("zeta.txt"), "hello obuntu flea\nline 2\n").unwrap();
        fs::write(tmp.join(".hidden"), "secret").unwrap();

        let mut st = BrowserState::open(tmp.clone());
        assert_eq!(st.filtered.len(), 2);
        assert!(st.filtered[0].is_dir);
        assert_eq!(st.filtered[0].name, "alpha_dir");
        assert_eq!(st.filtered[1].name, "zeta.txt");

        st.selected = 1;
        let preview = st.preview_lines(10);
        assert!(preview.iter().any(|l| l.contains("hello obuntu flea")));

        st.filter = "zet".into();
        st.apply_filter();
        assert_eq!(st.filtered.len(), 1);
        assert_eq!(st.filtered[0].name, "zeta.txt");

        st.filter.clear();
        st.show_hidden = true;
        st.reload();
        assert_eq!(st.filtered.len(), 3);

        let nf = st.create_new_folder().unwrap();
        assert!(nf.is_dir());
        let copied = st.copy_item_to_cwd(&tmp.join("zeta.txt")).unwrap();
        assert!(copied.is_file());

        let _ = fs::remove_dir_all(&tmp);
    }
}
