//! Small Windows helpers: start-with-Windows, single instance, opening things.

use std::path::Path;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::CreateMutexW;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "CloudMount";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// True if another CloudMount tray is already running in this session.
pub fn already_running() -> bool {
    let name = wide("Local\\CloudMountTray");
    // SAFETY: valid name; the handle is intentionally kept for the process lifetime.
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS
    }
}

pub fn autostart_enabled() -> bool {
    let (k, v) = (wide(RUN_KEY), wide(RUN_VALUE));
    let mut size = 0u32;
    // SAFETY: querying size only (null data pointer).
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) == 0
    }
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let (k, v) = (wide(RUN_KEY), wide(RUN_VALUE));
    let status = if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = wide(&format!("\"{}\"", exe.display()));
        // SAFETY: data points to a NUL-terminated UTF-16 string of the given byte size.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                v.as_ptr(),
                REG_SZ,
                cmd.as_ptr().cast(),
                (cmd.len() * 2) as u32,
            )
        }
    } else {
        // SAFETY: valid strings.
        let s = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), v.as_ptr()) };
        if s == 2 {
            0 // ERROR_FILE_NOT_FOUND: already off
        } else {
            s
        }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!(
            "could not update the Windows startup entry (error {status})"
        ))
    }
}

/// Open a folder, drive or URL with the shell.
pub fn shell_open(target: &str) {
    let _ = std::process::Command::new("explorer").arg(target).spawn();
}

pub fn open_in_notepad(path: &Path) {
    let _ = std::process::Command::new("notepad").arg(path).spawn();
}

/// Modal error box (blocks the calling thread only).
pub fn error_box(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

pub fn info_box(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title(title)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}
