//! High-speed native Win32 parallel copy, delete, and batched Recycle Bin engine.
//! Replaces slow single-threaded `std::fs::copy` / `fs::remove_dir_all` / per-item `SHFileOperationW`
//! with `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)` discovery + bounded parallel worker threads,
//! reusable I/O buffers, `FILE_FLAG_SEQUENTIAL_SCAN`, and NTFS pre-allocation (`SetEndOfFile`).

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileExW, CreateDirectoryW, CreateFileW, DeleteFileW, FindClose, FindFirstFileExW,
    FindNextFileW, FindExInfoBasic, FindExSearchNameMatch, GetFileAttributesW, ReadFile,
    RemoveDirectoryW, SetEndOfFile, SetFileAttributesW, SetFilePointerEx, WriteFile,
    CREATE_ALWAYS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BEGIN, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FIND_FIRST_EX_LARGE_FETCH, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FO_DELETE, SHFILEOPSTRUCTW,
};

const SMALL_BUF_BYTES: usize = 256 * 1024;
const LARGE_BUF_BYTES: usize = 4 * 1024 * 1024;
const PREALLOC_THRESHOLD: u64 = 256 * 1024;
const KERNEL_COPY_THRESHOLD: u64 = 1024 * 1024;

struct AutoHandle(HANDLE);
impl Drop for AutoHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn to_wide(p: &Path) -> Vec<u16> {
    OsStr::new(p).encode_wide().chain(Some(0)).collect()
}

fn wide_name_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn worker_count(work_items: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cpus.saturating_mul(2)).clamp(2, 16).min(work_items)
}

fn copy_file_kernel(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide(src);
    let dst_w = to_wide(dst);
    let ok = unsafe {
        CopyFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            None,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn copy_file_with_buf(
    src: &Path,
    dst: &Path,
    known_size: Option<u64>,
    buf: &mut Vec<u8>,
) -> io::Result<()> {
    let size_hint = known_size.or_else(|| std::fs::metadata(src).ok().map(|m| m.len()));
    if size_hint.is_some_and(|sz| sz >= KERNEL_COPY_THRESHOLD) {
        return copy_file_kernel(src, dst);
    }

    let src_w = to_wide(src);
    let src_raw = unsafe {
        CreateFileW(
            src_w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if src_raw == INVALID_HANDLE_VALUE || src_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let src_h = AutoHandle(src_raw);

    let dst_w = to_wide(dst);
    let dst_raw = unsafe {
        CreateFileW(
            dst_w.as_ptr(),
            GENERIC_WRITE,
            0,
            std::ptr::null(),
            CREATE_ALWAYS,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if dst_raw == INVALID_HANDLE_VALUE || dst_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let dst_h = AutoHandle(dst_raw);

    // Pre-allocate destination extents for medium files to avoid NTFS fragmentation & MFT growth stalls.
    if let Some(sz) = size_hint {
        if sz >= PREALLOC_THRESHOLD && sz <= i64::MAX as u64 {
            unsafe {
                if SetFilePointerEx(dst_h.0, sz as i64, std::ptr::null_mut(), FILE_BEGIN) != 0 {
                    let _ = SetEndOfFile(dst_h.0);
                    let _ = SetFilePointerEx(dst_h.0, 0, std::ptr::null_mut(), FILE_BEGIN);
                }
            }
        }
        if sz >= LARGE_BUF_BYTES as u64 && buf.len() < LARGE_BUF_BYTES {
            buf.resize(LARGE_BUF_BYTES, 0);
        }
    }

    loop {
        let mut n_read = 0u32;
        let ok = unsafe {
            ReadFile(
                src_h.0,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut n_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if n_read == 0 {
            break;
        }
        let mut written_total = 0usize;
        let target = n_read as usize;
        while written_total < target {
            let mut n_written = 0u32;
            let wok = unsafe {
                WriteFile(
                    dst_h.0,
                    buf[written_total..target].as_ptr(),
                    (target - written_total) as u32,
                    &mut n_written,
                    std::ptr::null_mut(),
                )
            };
            if wok == 0 || n_written == 0 {
                return Err(io::Error::last_os_error());
            }
            written_total += n_written as usize;
        }
    }
    Ok(())
}

/// Fast native Win32 file or directory tree copy.
/// Scans directory trees with `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)`, creates all target
/// subdirectories upfront, and copies files in parallel using reusable per-thread Win32 I/O buffers.
pub(crate) fn copy_tree_fast(src: &Path, dst: &Path) -> io::Result<()> {
    let attrs = unsafe { GetFileAttributesW(to_wide(src).as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        let size = std::fs::metadata(src).ok().map(|m| m.len());
        let cap = if size.unwrap_or(0) >= PREALLOC_THRESHOLD {
            LARGE_BUF_BYTES
        } else {
            SMALL_BUF_BYTES
        };
        let mut buf = vec![0u8; cap];
        return copy_file_with_buf(src, dst, size, &mut buf);
    }

    std::fs::create_dir_all(dst)?;
    let mut stack: Vec<(PathBuf, PathBuf)> = vec![(src.to_path_buf(), dst.to_path_buf())];
    let mut files: Vec<(PathBuf, PathBuf, u64)> = Vec::with_capacity(256);
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };

    while let Some((cur_src, cur_dst)) = stack.pop() {
        let mut pattern = cur_src.to_string_lossy().into_owned();
        if !pattern.ends_with('\\') {
            pattern.push('\\');
        }
        pattern.push('*');
        let pattern_w: Vec<u16> = OsStr::new(&pattern).encode_wide().chain(Some(0)).collect();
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
            let name = wide_name_to_string(&data.cFileName);
            if name != "." && name != ".." {
                let s_child = cur_src.join(&name);
                let d_child = cur_dst.join(&name);
                let c_attrs = data.dwFileAttributes;
                if (c_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    if (c_attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                        let d_w = to_wide(&d_child);
                        let _ = unsafe { CreateDirectoryW(d_w.as_ptr(), std::ptr::null()) };
                        stack.push((s_child, d_child));
                    }
                } else {
                    let sz = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    files.push((s_child, d_child, sz));
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }
        unsafe { FindClose(handle) };
    }

    if files.is_empty() {
        return Ok(());
    }
    if files.len() < 4 {
        let mut buf = vec![0u8; SMALL_BUF_BYTES];
        for (s, d, sz) in &files {
            let _ = copy_file_with_buf(s, d, Some(*sz), &mut buf);
        }
        return Ok(());
    }

    let threads = worker_count(files.len());
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut buf = vec![0u8; SMALL_BUF_BYTES];
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some((s, d, sz)) = files.get(idx) else {
                        break;
                    };
                    let _ = copy_file_with_buf(s, d, Some(*sz), &mut buf);
                }
            });
        }
    });
    Ok(())
}

fn unlink_file_win(path: &Path) {
    let w = to_wide(path);
    if unsafe { DeleteFileW(w.as_ptr()) } == 0 {
        // Clear read-only attribute and retry once if access was denied.
        let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
        if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
            unsafe {
                SetFileAttributesW(w.as_ptr(), FILE_ATTRIBUTE_NORMAL);
                DeleteFileW(w.as_ptr());
            }
        }
    }
}

fn remove_dir_win(path: &Path) {
    let w = to_wide(path);
    if unsafe { RemoveDirectoryW(w.as_ptr()) } == 0 {
        let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
        if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
            unsafe {
                SetFileAttributesW(w.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY);
                RemoveDirectoryW(w.as_ptr());
            }
        }
    }
}

/// Fast native Win32 parallel permanent deletion.
/// Walks trees via `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)`, unlinks all files across a
/// bounded worker pool, and removes directories bottom-up per depth level. Never recurses into junctions.
pub(crate) fn delete_paths_fast(paths: &[PathBuf]) {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs_by_depth: Vec<Vec<PathBuf>> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();

    for p in paths {
        let attrs = unsafe { GetFileAttributesW(to_wide(p).as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            continue;
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                // Junction or directory symlink: remove the link itself without recursing.
                remove_dir_win(p);
            } else {
                stack.push((p.clone(), 0));
            }
        } else {
            files.push(p.clone());
        }
    }

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    while let Some((dir, depth)) = stack.pop() {
        if dirs_by_depth.len() <= depth {
            dirs_by_depth.resize_with(depth + 1, Vec::new);
        }
        dirs_by_depth[depth].push(dir.clone());

        let mut pattern = dir.to_string_lossy().into_owned();
        if !pattern.ends_with('\\') {
            pattern.push('\\');
        }
        pattern.push('*');
        let pattern_w: Vec<u16> = OsStr::new(&pattern).encode_wide().chain(Some(0)).collect();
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
            let name = wide_name_to_string(&data.cFileName);
            if name != "." && name != ".." {
                let child = dir.join(&name);
                let c_attrs = data.dwFileAttributes;
                if (c_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    if (c_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                        let d = depth + 1;
                        if dirs_by_depth.len() <= d {
                            dirs_by_depth.resize_with(d + 1, Vec::new);
                        }
                        dirs_by_depth[d].push(child);
                    } else {
                        stack.push((child, depth + 1));
                    }
                } else {
                    files.push(child);
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }
        unsafe { FindClose(handle) };
    }

    // Phase 1: unlink all files in parallel.
    if files.len() < 8 {
        for f in &files {
            unlink_file_win(f);
        }
    } else {
        let threads = worker_count(files.len());
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = files.get(idx) else { break };
                    unlink_file_win(path);
                });
            }
        });
    }

    // Phase 2: remove empty directories bottom-up (deepest first).
    for level in dirs_by_depth.iter().rev() {
        if level.len() < 8 {
            for d in level {
                remove_dir_win(d);
            }
        } else {
            let threads = worker_count(level.len());
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = level.get(idx) else { break };
                        remove_dir_win(path);
                    });
                }
            });
        }
    }
}

/// Batched single-call Win32 Recycle Bin move (10x-50x faster than calling `SHFileOperationW` per item).
pub(crate) fn send_many_to_recycle_bin(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return true;
    }
    let mut from: Vec<u16> = Vec::with_capacity(paths.len() * 64);
    for p in paths {
        from.extend(OsStr::new(p).encode_wide());
        from.push(0);
    }
    from.push(0);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION) as u16;
    unsafe { SHFileOperationW(&mut op) == 0 }
}
