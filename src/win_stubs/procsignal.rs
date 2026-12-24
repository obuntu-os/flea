//! Windows process termination helper matching `procsignal` API.
use std::io;

pub fn signal_group(pgid: i32, sig: i32) -> io::Result<()> {
    signal_process(pgid, sig)
}

pub fn signal_process(pid: i32, sig: i32) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal pid {pid}"),
        ));
    }
    if sig == 0 {
        return Ok(());
    }
    let _ = std::process::Command::new("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/F", "/T"])
        .output();
    Ok(())
}
