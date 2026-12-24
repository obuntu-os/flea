//! Native Windows event-driven directory watcher matching `dirwake`.
//! Uses Win32 `FindFirstChangeNotificationW` + `WaitForMultipleObjects` + `CreateEventW`
//! for instant wakeups with immediate cancellation on Drop.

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
    CreateEventW, SetEvent, WaitForMultipleObjects,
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
    let timeout_ms = tick
        .max(Duration::from_millis(250))
        .as_millis()
        .min(u32::MAX as u128 - 1) as u32;

    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let flags = FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_ATTRIBUTES;

            // Keep unique existing directories, capped to fit WaitForMultipleObjects (64 max - 1 stop handle).
            let mut unique: Vec<PathBuf> = dirs.into_iter().map(|w| w.dir).collect();
            unique.sort();
            unique.dedup();
            let mut handles: Vec<HANDLE> = Vec::with_capacity(1 + unique.len().min(32));
            if !stop_worker.raw().is_null() {
                handles.push(stop_worker.raw());
            }
            for dir in unique.into_iter().take(32) {
                if !dir.is_dir() {
                    continue;
                }
                let wide: Vec<u16> = OsStr::new(&dir).encode_wide().chain(Some(0)).collect();
                let h = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, flags) };
                if h != INVALID_HANDLE_VALUE && !h.is_null() {
                    handles.push(h);
                }
            }

            let has_stop = !stop_worker.raw().is_null();
            let first_dir_idx = usize::from(has_stop);

            while !stop_bg.load(Ordering::Acquire) {
                let wait = if handles.is_empty() {
                    std::thread::sleep(Duration::from_millis(timeout_ms as u64));
                    WAIT_TIMEOUT
                } else {
                    unsafe {
                        WaitForMultipleObjects(
                            handles.len() as u32,
                            handles.as_ptr(),
                            0,
                            timeout_ms,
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
                    event = true;
                } else if let MountEvents::Kernel(ref mut mw) = mounts {
                    if mw.changed(0) {
                        event = true;
                    }
                }
                if !wake(event) {
                    break;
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
