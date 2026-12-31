//! Native Windows BitLocker unlock/lock support via `manage-bde.exe` (`CREATE_NO_WINDOW`).
//! Hooks cleanly into Flea's existing upstream `device_rail` unlock/lock UI without UI changes.

use crate::g2::device_rail::process::Outcome;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

// Win32 FVE_E_LOCKED_VOLUME (0x80310000): volume is locked by BitLocker Drive Encryption.
pub(super) const FVE_E_LOCKED_VOLUME: i32 = 0x8031_0000_u32 as i32;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) fn drive_letter(dev_arg: &str) -> Option<char> {
    let cleaned = dev_arg
        .trim()
        .trim_start_matches("/dev/bitlocker-")
        .trim_start_matches('/');
    cleaned
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
}

fn is_recovery_key(bytes: &[u8]) -> bool {
    let digits = bytes.iter().filter(|b| b.is_ascii_digit()).count();
    let valid = bytes
        .iter()
        .all(|b| b.is_ascii_digit() || *b == b'-' || b.is_ascii_whitespace());
    digits == 48 && valid
}

pub(super) fn unlock(dev_arg: &str, passphrase: &[u8]) -> Outcome {
    let Some(letter) = drive_letter(dev_arg) else {
        return Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("Invalid BitLocker drive identifier: {dev_arg}\n"),
        };
    };
    let drive = format!("{letter}:");
    let mut trimmed = passphrase;
    while matches!(trimmed.last(), Some(b'\r' | b'\n')) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let mut cmd = Command::new("manage-bde.exe");
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if is_recovery_key(trimmed) {
        let key: String = trimmed
            .iter()
            .filter(|b| b.is_ascii_digit() || **b == b'-')
            .map(|&b| b as char)
            .collect();
        cmd.args(["-unlock", &drive, "-RecoveryPassword", &key])
            .stdin(Stdio::null());
    } else {
        cmd.args(["-unlock", &drive, "-Password"])
            .stdin(Stdio::piped());
    }
    let Ok(mut child) = cmd.spawn() else {
        return Outcome {
            code: 1,
            stdout: String::new(),
            stderr: "Could not start manage-bde.exe to unlock BitLocker volume.\n".into(),
        };
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(trimmed);
        let _ = stdin.write_all(b"\r\n");
    }
    match child.wait_with_output() {
        Ok(out) if out.status.success() => Outcome {
            code: 0,
            stdout: format!("Unlocked {drive} as /dev/bitlocker-{letter}.\n"),
            stderr: String::new(),
        },
        Ok(out) => {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let lower = combined.to_ascii_lowercase();
            let wrong = lower.contains("failed to unlock")
                || lower.contains("password")
                || lower.contains("0x80310027")
                || lower.contains("0x80310008");
            Outcome {
                code: out.status.code().unwrap_or(1),
                stdout: String::new(),
                stderr: if wrong {
                    "GDBus.Error:org.freedesktop.UDisks2.Error.Failed: Incorrect BitLocker passphrase.\n".into()
                } else {
                    combined
                },
            }
        }
        Err(err) => Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("BitLocker unlock failed: {err}\n"),
        },
    }
}

pub(super) fn lock(dev_arg: &str) -> Outcome {
    let Some(letter) = drive_letter(dev_arg) else {
        return Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("Invalid BitLocker drive identifier: {dev_arg}\n"),
        };
    };
    let drive = format!("{letter}:");
    match Command::new("manage-bde.exe")
        .args(["-lock", &drive, "-ForceDismount"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => Outcome {
            code: 0,
            stdout: format!("Locked {drive}.\n"),
            stderr: String::new(),
        },
        Ok(out) => Outcome {
            code: out.status.code().unwrap_or(1),
            stdout: String::new(),
            stderr: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        },
        Err(err) => Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("BitLocker lock failed: {err}\n"),
        },
    }
}
