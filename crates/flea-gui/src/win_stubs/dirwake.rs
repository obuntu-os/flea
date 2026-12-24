//! Windows polling directory watcher matching `dirwake`.
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

#[derive(Default)]
pub(crate) enum MountEvents {
    #[default]
    Off,
    Kernel(flea::mount_table::MountWatch),
}

#[must_use = "dropping the handle stops the wakes"]
pub(crate) struct DirWake {
    stopped: Arc<AtomicBool>,
}

impl DirWake {
    pub(crate) fn found_change(&self) {}
}

impl Drop for DirWake {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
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
    _dirs: Vec<DirWatch>,
    tick: Duration,
    mut wake: impl FnMut(bool) -> bool + Send + 'static,
) -> io::Result<DirWake> {
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = stopped.clone();
    let sleep_step = tick.max(Duration::from_millis(500));
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !flag.load(Ordering::Acquire) {
                std::thread::sleep(sleep_step);
                if flag.load(Ordering::Acquire) || !wake(false) {
                    break;
                }
            }
        })?;
    Ok(DirWake { stopped })
}

pub(crate) fn start_mounts(
    name: &'static str,
    dirs: Vec<DirWatch>,
    tick: Duration,
    mut wake: impl FnMut() -> bool + Send + 'static,
    _mounts: MountEvents,
) -> io::Result<DirWake> {
    start_events(name, dirs, tick, move |_| wake())
}
