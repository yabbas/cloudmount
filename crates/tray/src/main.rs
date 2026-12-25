//! CloudMount tray app: lives in the notification area, mounts the drive,
//! and opens a settings window for complete setup.

// No console window for the GUI build.
#![cfg_attr(windows, windows_subsystem = "windows")]
// Most code is only reachable from the Windows entry point.
#![cfg_attr(not(windows), allow(dead_code))]

mod app;
mod icon;
#[cfg(windows)]
mod sys;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    if let Err(e) = win::run() {
        sys::error_box("CloudMount could not start", &format!("{e:#}"));
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "The CloudMount tray app is Windows-only. Use the `cloudmount` command-line tool here."
    );
}
