//! Windows mount table watcher stub.
use std::path::Path;

#[derive(Default)]
pub struct MountWatch;

impl MountWatch {
    pub const EVENTS: i16 = 0;
    pub fn descriptor(&mut self) -> (i32, bool) {
        (-1, false)
    }
    pub fn changed(&mut self, _events: i16) -> bool {
        false
    }
}

pub fn inotify_reliable(_path: &Path) -> bool {
    true
}
