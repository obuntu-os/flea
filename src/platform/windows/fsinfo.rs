//! Windows disk-space helper for `crate::backend::fsinfo`.
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut avail, mut total) = (0u64, 0u64);
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, std::ptr::null_mut())
    };
    (ok != 0 && total > 0).then_some((avail, total))
}

pub(crate) fn read_info(path: &Path) -> Option<(String, u64, u64)> {
    let (free, blocks) = disk_space(path)?;
    Some((crate::native::platform::Os::filesystem(path), free, blocks))
}
