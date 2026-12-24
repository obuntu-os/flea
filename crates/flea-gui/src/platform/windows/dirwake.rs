//! Native Windows event-driven directory watcher matching `dirwake`.
//! Blocks with `INFINITE` timeout (0% idle CPU) when all watched directories are armed via
//! `FindFirstChangeNotificationW`, and falls back to exponential backoff only when a watch is missing.

use crate::backoff::Backoff;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};

#[derive(Default)]
pub(crate) enum MountEvents {
    #[default]
    Off,
    Kernel(flea::mount_table::MountWatch),
}

struct SendHandle(usize);
impl SendHandle {
    fn from_handle(h: HANDLE) -> Self {
        Self(h as usize)
    }
    fn raw(&self) -> HANDLE {
        self.0 as HANDLE
    }
}

#[must_use = "dropping the handle stops the wakes"]
pub(crate) struct DirWake {
    stopped: Arc<AtomicBool>,
    stop_event: SendHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DirWake {
    pub(crate) fn found_change(&self) {}
}

impl Drop for DirWake {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if !self.stop_event.raw().is_null() {
            unsafe { SetEvent(self.stop_event.raw()) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if !self.stop_event.raw().is_null() {
            unsafe { CloseHandle(self.stop_event.raw()) };
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DirWatch {
    pub dir: PathBuf,
    pub filter: Option<OsString>,
}

impl DirWatch {
    pub(crate) fn file(path: &Path) -> Option<Self> {
        Some(Self {
            dir: path.parent()?.to_path_buf(),
            filter: Some(path.file_name()?.to_os_string()),
        })
    }
}

impl From<PathBuf> for DirWatch {
    fn from(dir: PathBuf) -> Self {
        Self { dir, filter: None }
    }
}

pub(crate) fn start(
    name: &'static str,
    dirs: Vec<DirWatch>,
    tick: Duration,
    wake: impl FnMut() -> bool + Send + 'static,
) -> io::Result<DirWake> {
    start_mounts(name, dirs, tick, wake, MountEvents::Off)
}

pub(crate) fn start_events(
    name: &'static str,
    dirs: Vec<DirWatch>,
    tick: Duration,
    wake: impl FnMut(bool) -> bool + Send + 'static,
) -> io::Result<DirWake> {
    start_inner(name, dirs, tick, wake, MountEvents::Off)
}

pub(crate) fn start_mounts(
    name: &'static str,
    dirs: Vec<DirWatch>,
    tick: Duration,
    mut wake: impl FnMut() -> bool + Send + 'static,
    mounts: MountEvents,
) -> io::Result<DirWake> {
    start_inner(name, dirs, tick, move |_| wake(), mounts)
}

fn arm_watches(
    unique: &[PathBuf],
    stop: HANDLE,
    flags: u32,
) -> (Vec<HANDLE>, bool) {
    let mut handles: Vec<HANDLE> = Vec::with_capacity(1 + unique.len().min(32));
    if !stop.is_null() {
        handles.push(stop);
    }
    let mut all_armed = true;
    for dir in unique.iter().take(32) {
        if !dir.is_dir() {
            all_armed = false;
            continue;
        }
        let wide: Vec<u16> = OsStr::new(dir).encode_wide().chain(Some(0)).collect();
        let h = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, flags) };
        if h != INVALID_HANDLE_VALUE && !h.is_null() {
            handles.push(h);
        } else {
            all_armed = false;
        }
    }
    (handles, all_armed)
}

fn start_inner(
    name: &'static str,
    dirs: Vec<DirWatch>,
    tick: Duration,
    mut wake: impl FnMut(bool) -> bool + Send + 'static,
    mut mounts: MountEvents,
) -> io::Result<DirWake> {
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let stop_event = SendHandle::from_handle(stop_raw);
    let stop_bg = stopped.clone();
    let stop_worker = SendHandle::from_handle(stop_raw);

    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let flags = FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_ATTRIBUTES;

            let mut unique: Vec<PathBuf> = dirs.into_iter().map(|w| w.dir).collect();
            unique.sort();
            unique.dedup();

            let has_stop = !stop_worker.raw().is_null();
            let first_dir_idx = usize::from(has_stop);
            let (mut handles, mut all_armed) = arm_watches(&unique, stop_worker.raw(), flags);
            let mut backoff = Backoff::new(tick.max(Duration::from_millis(500)));

            while !stop_bg.load(Ordering::Acquire) {
                let has_mounts = matches!(mounts, MountEvents::Kernel(_));
                let wait_ms = if all_armed && !has_mounts {
                    // Every directory is watched by the kernel: sleep indefinitely at 0% CPU.
                    INFINITE
                } else {
                    backoff
                        .wait()
                        .as_millis()
                        .min(u32::MAX as u128 - 1) as u32
                };

                let wait = if handles.is_empty() {
                    let sleep_for = if wait_ms == INFINITE {
                        Duration::from_secs(60)
                    } else {
                        Duration::from_millis(wait_ms as u64)
                    };
                    std::thread::sleep(sleep_for);
                    WAIT_TIMEOUT
                } else {
                    unsafe {
                        WaitForMultipleObjects(
                            handles.len() as u32,
                            handles.as_ptr(),
                            0,
                            wait_ms,
                        )
                    }
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                if has_stop && wait == WAIT_OBJECT_0 {
                    break;
                }

                let mut event = false;
                if wait >= WAIT_OBJECT_0 + first_dir_idx as u32
                    && wait < WAIT_OBJECT_0 + handles.len() as u32
                {
                    let idx = (wait - WAIT_OBJECT_0) as usize;
                    unsafe { FindNextChangeNotification(handles[idx]) };
                    backoff.reset();
                    event = true;
                } else {
                    // Timeout: retry arming any missing watches and check mount changes.
                    if !all_armed {
                        for &h in &handles[first_dir_idx..] {
                            unsafe { FindCloseChangeNotification(h) };
                        }
                        let (next_h, next_armed) = arm_watches(&unique, stop_worker.raw(), flags);
                        handles = next_h;
                        all_armed = next_armed;
                    }
                    if let MountEvents::Kernel(ref mut mw) = mounts {
                        if mw.changed(0) {
                            event = true;
                        }
                    }
                    backoff.grow();
                }

                // Only wake the consumer when an actual event happened or a watch is missing.
                if event || !all_armed {
                    if !wake(event) {
                        break;
                    }
                }
            }

            for &h in &handles[first_dir_idx..] {
                unsafe { FindCloseChangeNotification(h) };
            }
        })?;
    Ok(DirWake {
        stopped,
        stop_event,
        thread: Some(thread),
    })
}
