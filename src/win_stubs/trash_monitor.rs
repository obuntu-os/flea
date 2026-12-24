//! Real Windows Recycle Bin monitor using Win32 `SHQueryRecycleBinW`.
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[repr(C)]
struct ShQueryRbInfo {
    cb_size: u32,
    i64_size: i64,
    i64_num_items: i64,
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHQueryRecycleBinW(psz_root_path: *const u16, p_sh_query_rb_info: *mut ShQueryRbInfo) -> i32;
}

fn query_recycle_bin_count() -> u64 {
    let mut info = ShQueryRbInfo {
        cb_size: std::mem::size_of::<ShQueryRbInfo>() as u32,
        i64_size: 0,
        i64_num_items: 0,
    };
    let hr = unsafe { SHQueryRecycleBinW(std::ptr::null(), &mut info) };
    if hr == 0 && info.i64_num_items >= 0 {
        info.i64_num_items as u64
    } else {
        0
    }
}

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
    last_count: u64,
}

impl Watch {
    pub fn open(_home: PathBuf, _mounts: File) -> io::Result<(Self, Stop, u64)> {
        let stop = Stop::new()?;
        let count = query_recycle_bin_count();
        Ok((
            Self {
                stop: stop.clone(),
                last_count: count,
            },
            stop,
            count,
        ))
    }

    pub fn open_stoppable(_home: PathBuf, _mounts: File, stop: Stop) -> io::Result<(Self, u64)> {
        let count = query_recycle_bin_count();
        Ok((
            Self {
                stop,
                last_count: count,
            },
            count,
        ))
    }

    pub fn next_count(&mut self) -> io::Result<Next> {
        let mut last_poll = Instant::now();
        while !self.stop.is_stopped() {
            std::thread::sleep(Duration::from_millis(200));
            if self.stop.is_stopped() {
                break;
            }
            if last_poll.elapsed() >= Duration::from_secs(2) {
                last_poll = Instant::now();
                let count = query_recycle_bin_count();
                if count != self.last_count {
                    self.last_count = count;
                    return Ok(Next::Count(count));
                }
            }
        }
        Ok(Next::Stopped)
    }
}
