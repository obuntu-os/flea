//! Windows custom folder icons stub.
use std::io;
use std::path::Path;

pub fn can_edit_directory(path: &Path) -> bool {
    path.is_dir()
}

pub fn folder_icon(_path: &Path) -> Option<String> {
    None
}

pub fn probe_folder_icon(_path: &Path) -> Option<Option<String>> {
    Some(None)
}

pub(crate) fn edit(_path: &Path, _value: Option<&str>) -> io::Result<()> {
    Ok(())
}
