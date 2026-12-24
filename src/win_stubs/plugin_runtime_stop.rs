//! Windows stop flag matching `plugin_runtime::stop::Stop`.
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Stop {
    flag: AtomicBool,
}

impl Stop {
    pub(super) fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
        }
    }
    pub(super) fn set(&self) -> bool {
        self.flag.swap(true, Ordering::AcqRel)
    }
    pub(super) fn is_set(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}
