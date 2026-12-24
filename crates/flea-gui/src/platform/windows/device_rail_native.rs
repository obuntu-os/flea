//! Native Windows drive & volume enumeration fast-path for `device_rail` (counterpart to Linux `gio_dbus`).
//! Enumerates mounted drives directly via Win32 (`GetLogicalDrives`, `GetDriveTypeW`,
//! `GetVolumeInformationW`, `GetDiskFreeSpaceExW`) without spawning any child processes.

use super::process::{Control, Event, Job, Outcome, MISSING};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::Ordering;
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};

fn windows_lsblk_json() -> String {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;

    let mask = unsafe { GetLogicalDrives() };
    let mut devices = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let root_w: Vec<u16> = OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
        let (rm, ro, tran, fallback) = match dtype {
            DRIVE_REMOVABLE => (true, false, "usb", format!("USB Drive ({letter}:)")),
            DRIVE_FIXED => (false, false, "sata", format!("Local Disk ({letter}:)")),
            DRIVE_REMOTE => (false, false, "net", format!("Network Drive ({letter}:)")),
            DRIVE_CDROM => (true, true, "sata", format!("CD/DVD ({letter}:)")),
            _ => continue,
        };

        let mut vol_buf = [0u16; 128];
        let mut fs_buf = [0u16; 64];
        let info_ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                vol_buf.as_mut_ptr(),
                vol_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        if info_ok == 0 && (dtype == DRIVE_REMOVABLE || dtype == DRIVE_CDROM) {
            continue;
        }
        let wide_str = |buf: &[u16]| -> String {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..len])
        };
        let vol = if info_ok != 0 {
            wide_str(&vol_buf)
        } else {
            String::new()
        };
        let fstype = if info_ok != 0 {
            wide_str(&fs_buf)
        } else {
            String::new()
        };
        let label = if vol.trim().is_empty() {
            fallback
        } else {
            format!("{} ({letter}:)", vol.trim())
        };

        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let _ = unsafe { GetDiskFreeSpaceExW(root_w.as_ptr(), &mut avail, &mut total, &mut free) };

        let mount = format!("/{letter}:");
        let dev = format!("{letter}:");
        devices.push(format!(
            r#"{{"name":"{}","path":"{}","label":"{}","mountpoints":["{}"],"fsroots":["/"],"rm":{},"ro":{},"tran":"{}","size":{},"type":"part","model":"{}","fstype":"{}","fsver":"","parttypename":"","parttype":"","pttype":"","partn":null,"uuid":""}}"#,
            flea::json::escape(&dev),
            flea::json::escape(&dev),
            flea::json::escape(&label),
            flea::json::escape(&mount),
            rm,
            ro,
            tran,
            total,
            flea::json::escape(&dev),
            flea::json::escape(&fstype),
        ));
    }
    format!(r#"{{"blockdevices":[{}]}}"#, devices.join(","))
}

pub(super) fn run_fast_or(
    job: Job,
    control: &Control,
    send: &async_channel::Sender<Event>,
    fallback: fn(Job, &Control, &async_channel::Sender<Event>),
) {
    if control.kill.load(Ordering::SeqCst) {
        let _ = send.send_blocking(Event::Exited(Outcome::code(-1)));
        return;
    }
    match job.argv.first().map(String::as_str) {
        Some("lsblk") => {
            let _ = send.send_blocking(Event::Started);
            let _ = send.send_blocking(Event::Exited(Outcome {
                code: 0,
                stdout: windows_lsblk_json(),
                stderr: String::new(),
            }));
        }
        Some("gio") => {
            let _ = send.send_blocking(Event::Exited(Outcome {
                code: MISSING,
                stdout: String::new(),
                stderr: String::new(),
            }));
        }
        _ => fallback(job, control, send),
    }
}
