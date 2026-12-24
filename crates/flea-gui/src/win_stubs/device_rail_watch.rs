//! Native Windows logical-drive watcher for the DEVICES rail via `GetLogicalDrives`.
use async_channel::{bounded, Receiver};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

pub(crate) const SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WakeKind(u8);

impl WakeKind {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const DEVICES: Self = Self(1);
    pub(crate) const MOUNTS: Self = Self(2);
    pub(crate) const ALL: Self = Self(3);
    pub(crate) fn devices(self) -> bool {
        self.0 & 1 != 0
    }
    pub(crate) fn mounts(self) -> bool {
        self.0 & 2 != 0
    }
    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub(crate) fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchEvent {
    Armed,
    KernelOnly,
    Wake(WakeKind),
}

pub(crate) struct DeviceWatch {
    stopped: Arc<AtomicBool>,
}

impl DeviceWatch {
    pub(crate) fn exit_flag(&self) -> Arc<AtomicBool> {
        self.stopped.clone()
    }

    pub(crate) fn start() -> (Self, Receiver<WatchEvent>) {
        let (tx, rx) = bounded(8);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_bg = stopped.clone();
        let _ = std::thread::Builder::new()
            .name("flea-win-drives-watch".into())
            .spawn(move || {
                use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
                let mut last_mask = unsafe { GetLogicalDrives() };
                let _ = tx.try_send(WatchEvent::Armed);
                while !stop_bg.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(250));
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let mask = unsafe { GetLogicalDrives() };
                    if mask != last_mask {
                        last_mask = mask;
                        if tx.try_send(WatchEvent::Wake(WakeKind::DEVICES)).is_err()
                            && tx.is_closed()
                        {
                            break;
                        }
                    }
                }
            });
        (Self { stopped }, rx)
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}
