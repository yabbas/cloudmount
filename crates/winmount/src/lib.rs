//! Windows mount layer (WinFsp). On other platforms this crate is empty.

#[cfg(windows)]
mod winfs;

#[cfg(windows)]
pub use winfs::{free_drive_letters, winfsp_status, Mounted};
