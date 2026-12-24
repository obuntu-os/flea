//! Windows Recycle Bin monitor stub (matches trash_monitor API cleanly).
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Arc::new(AtomicBool::new(false))))
    }
    pub fn wake(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub enum Next {
    Count(u64),
    Handover,
    Stopped,
}

pub struct Watch {
    stop: Stop,
}

impl Watch {
    pub fn open(_home: PathBuf, _mounts: File) -> io::Result<(Self, Stop, u64)> {
        let stop = Stop::new()?;
        Ok((Self { stop: stop.clone() }, stop, 0))
    }
    pub fn open_stoppable(_home: PathBuf, _mounts: File, stop: Stop) -> io::Result<(Self, u64)> {
        Ok((Self { stop }, 0))
    }
    pub fn next_count(&mut self) -> io::Result<Next> {
        while !self.stop.is_stopped() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        Ok(Next::Stopped)
    }
}
