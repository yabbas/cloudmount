//! WinFsp adapter: maps Windows file-system callbacks onto `Vfs`.
//!
//! The volume is read-only. WinFsp calls us from its dispatcher threads
//! (`threads` in the config), each call may block on network I/O; reads of
//! different files proceed in parallel.

use anyhow::{anyhow, Result};
use cloudmount_core::source::Source;
use cloudmount_core::util::to_filetime;
use cloudmount_core::{Config, Error as CoreError, Node, Vfs};
use parking_like::Mutex;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;
use winfsp::filesystem::{
    DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo,
    WideNameInfo,
};
use winfsp::host::{DebugMode, FileSystemHost, FileSystemParams, FineGuard, VolumeParams};
use winfsp::{FspError, U16CStr};

/// std Mutex is fine here; aliased so the code reads like parking_lot.
mod parking_like {
    pub struct Mutex<T>(std::sync::Mutex<T>);
    impl<T> Mutex<T> {
        pub fn new(v: T) -> Self {
            Self(std::sync::Mutex::new(v))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(|p| p.into_inner())
        }
    }
}

// NTSTATUS codes
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
const STATUS_END_OF_FILE: u32 = 0xC000_0011;
const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
const STATUS_UNEXPECTED_NETWORK_ERROR: u32 = 0xC000_00C4;
const STATUS_IO_DEVICE_ERROR: u32 = 0xC000_0185;

// File attributes / create options
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;
const FILE_DIRECTORY_FILE: u32 = 0x1;

/// Owner/group Administrators; SYSTEM + Administrators full, Everyone read+execute.
const SDDL: &str = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;WD)";

fn nt(code: u32) -> FspError {
    FspError::NTSTATUS(code as i32)
}

fn map_err(e: CoreError) -> FspError {
    let code = match &e {
        CoreError::NotFound(_) => return nt(STATUS_OBJECT_NAME_NOT_FOUND),
        CoreError::NotADirectory(_) => STATUS_NOT_A_DIRECTORY,
        CoreError::IsADirectory(_) => STATUS_FILE_IS_A_DIRECTORY,
        CoreError::Unsupported(_) => STATUS_NOT_SUPPORTED,
        CoreError::Auth(_) => STATUS_ACCESS_DENIED,
        CoreError::Remote(_) => STATUS_UNEXPECTED_NETWORK_ERROR,
        _ => STATUS_IO_DEVICE_ERROR,
    };
    tracing::warn!("{e}");
    nt(code)
}

pub struct CloudFs {
    vfs: Arc<Vfs>,
    security: Vec<u8>,
    mark_offline: bool,
    label: String,
}

pub struct Handle {
    path: String,
    node: Node,
    source: Mutex<Option<Source>>,
    listing: Mutex<Option<Vec<(String, FileInfo)>>>,
}

impl CloudFs {
    fn attributes(&self, node: &Node) -> u32 {
        let m = node.meta();
        let mut a = if m.is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_ARCHIVE
        };
        if m.hidden {
            a |= FILE_ATTRIBUTE_HIDDEN;
        }
        if !m.is_dir && m.remote && self.mark_offline {
            a |= FILE_ATTRIBUTE_OFFLINE;
        }
        a | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
    }

    fn file_info(&self, node: &Node) -> FileInfo {
        let m = node.meta();
        let t = to_filetime(m.modified);
        let mut fi = FileInfo::default();
        fi.file_attributes = self.attributes(node);
        fi.file_size = m.size;
        fi.allocation_size = m.size.div_ceil(4096) * 4096;
        fi.creation_time = t;
        fi.last_access_time = t;
        fi.last_write_time = t;
        fi.change_time = t;
        fi
    }
}

impl FileSystemContext for CloudFs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = file_name.to_string_lossy();
        let (node, _) = self.vfs.lookup(&path).map_err(map_err)?;
        if let Some(buf) = security_descriptor {
            if buf.len() >= self.security.len() {
                // SAFETY: buf has at least security.len() bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.security.as_ptr(),
                        buf.as_mut_ptr() as *mut u8,
                        self.security.len(),
                    );
                }
            }
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.security.len() as u64,
            attributes: self.attributes(&node),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = file_name.to_string_lossy();
        let (node, _) = self.vfs.lookup(&path).map_err(map_err)?;
        if create_options & FILE_DIRECTORY_FILE != 0 && !node.is_dir() {
            return Err(nt(STATUS_NOT_A_DIRECTORY));
        }
        *file_info.as_mut() = self.file_info(&node);
        Ok(Handle {
            path,
            node,
            source: Mutex::new(None),
            listing: Mutex::new(None),
        })
    }

    fn close(&self, _context: Self::FileContext) {}

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        *file_info = self.file_info(&context.node);
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let size = context.node.meta().size;
        if offset >= size {
            return Err(nt(STATUS_END_OF_FILE));
        }
        let src = {
            let mut s = context.source.lock();
            if s.is_none() {
                *s = Some(self.vfs.open(&context.node).map_err(map_err)?);
            }
            s.as_ref().unwrap().clone()
        };
        let want = buffer.len().min((size - offset) as usize);
        let n = src.read_full_at(offset, &mut buffer[..want]).map_err(|e| {
            tracing::warn!("read {} @{offset}: {e}", context.path);
            nt(STATUS_IO_DEVICE_ERROR)
        })?;
        Ok(n as u32)
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let mut listing = context.listing.lock();
        if listing.is_none() || marker.is_none() {
            let mut entries: Vec<(String, FileInfo)> = self
                .vfs
                .list(&context.path)
                .map_err(map_err)?
                .iter()
                .map(|n| (n.meta().name, self.file_info(n)))
                .collect();
            entries.sort_by_key(|(name, _)| name.to_lowercase());
            *listing = Some(entries);
        }
        let entries = listing.as_ref().unwrap();

        let is_root = context.path.trim_matches(['\\', '/']).is_empty();
        let marker_name = marker.inner_as_cstr().map(|m| m.to_string_lossy());
        let mut cursor = 0u32;
        let mut di: DirInfo<255> = DirInfo::new();

        if !is_root {
            let dir_info = self.file_info(&context.node);
            let dots: &[&str] = match marker_name.as_deref() {
                None => &[".", ".."],
                Some(".") => &[".."],
                _ => &[],
            };
            for d in dots {
                di.reset();
                *di.file_info_mut() = dir_info.clone();
                di.set_name(d)?;
                if !di.append_to_buffer(buffer, &mut cursor) {
                    return Ok(cursor);
                }
            }
        }

        let after = marker_name
            .filter(|m| m != "." && m != "..")
            .map(|m| m.to_lowercase());
        for (name, fi) in entries {
            if let Some(a) = &after {
                if name.to_lowercase() <= *a {
                    continue;
                }
            }
            di.reset();
            *di.file_info_mut() = fi.clone();
            if di.set_name(name).is_err() {
                continue; // name longer than 255 UTF-16 units
            }
            if !di.append_to_buffer(buffer, &mut cursor) {
                return Ok(cursor);
            }
        }
        DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
        Ok(cursor)
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> winfsp::Result<()> {
        out.total_size = 1 << 40;
        out.free_size = 0;
        out.set_volume_label(&self.label);
        Ok(())
    }
}

fn security_descriptor(sddl: &str) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR};

    let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated wide string and out-pointer.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut psd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || psd.is_null() {
        return Err(anyhow!("invalid security descriptor"));
    }
    // SAFETY: psd points to a valid self-relative descriptor allocated by the OS.
    let bytes = unsafe {
        let len = GetSecurityDescriptorLength(psd) as usize;
        let v = std::slice::from_raw_parts(psd as *const u8, len).to_vec();
        LocalFree(psd as _);
        v
    };
    Ok(bytes)
}

fn now_filetime() -> u64 {
    to_filetime(Some(std::time::SystemTime::now()))
}

/// Wide, NUL-terminated string.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// WinFsp's install folder from the registry (`HKLM\SOFTWARE\[WOW6432Node\]WinFsp`).
fn winfsp_install_dir() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    for key in ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"] {
        let (k, v) = (wide(key), wide("InstallDir"));
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: buffers are valid for the sizes passed.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                k.as_ptr(),
                v.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status == 0 {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
    }
    None
}

/// Load `winfsp-x64.dll` from the WinFsp install folder. Once it is loaded,
/// the delay-loaded imports (and `winfsp_init`) resolve to it by name.
fn load_winfsp_dll() -> Result<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let dll = if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else if cfg!(target_arch = "x86") {
        "winfsp-x86.dll"
    } else {
        "winfsp-x64.dll"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = winfsp_install_dir() {
        candidates.push(dir.join("bin").join(dll));
    }
    for pf in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(p) = std::env::var_os(pf) {
            candidates.push(PathBuf::from(p).join("WinFsp").join("bin").join(dll));
        }
    }
    for path in &candidates {
        if !path.exists() {
            continue;
        }
        let w = wide(&path.to_string_lossy());
        // SAFETY: valid NUL-terminated path.
        let h = unsafe { LoadLibraryW(w.as_ptr()) };
        if !h.is_null() {
            return Ok(path.clone());
        }
    }
    Err(anyhow!(
        "could not load {dll}. Looked in:\n  {}\nInstall WinFsp from https://winfsp.dev/rel/ (the default options are enough), \
         or copy {dll} next to cloudmount.exe.",
        candidates.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n  ")
    ))
}

/// Make sure the WinFsp DLL is loaded. Returns where it was found.
fn ensure_winfsp() -> Result<String> {
    static LOADED: std::sync::OnceLock<std::result::Result<String, String>> =
        std::sync::OnceLock::new();
    LOADED
        .get_or_init(|| {
            // A copy next to the exe wins; otherwise use the installed WinFsp.
            let from = if winfsp::winfsp_init().is_ok() {
                "next to the program".to_string()
            } else {
                let p = load_winfsp_dll().map_err(|e| e.to_string())?;
                p.display().to_string()
            };
            winfsp::winfsp_init().map_err(|e| format!("WinFsp failed to initialise: {e:?}"))?;
            Ok(from)
        })
        .clone()
        .map_err(|e| anyhow!(e))
}

/// `Ok(location)` if WinFsp can be used, otherwise a user-facing explanation.
pub fn winfsp_status() -> std::result::Result<String, String> {
    ensure_winfsp().map_err(|e| e.to_string())
}

/// Drive letters not currently in use (`"D:"`, ...), excluding A: and B:.
pub fn free_drive_letters() -> Vec<String> {
    // SAFETY: plain Win32 call without arguments.
    let used = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (2..26u32)
        .filter(|i| used & (1 << i) == 0)
        .map(|i| format!("{}:", (b'A' + i as u8) as char))
        .collect()
}

/// A mounted drive. Dropping it unmounts.
pub struct Mounted {
    host: Option<FileSystemHost<CloudFs, FineGuard>>,
    vfs: Arc<Vfs>,
    pub mount_point: String,
}

impl Mounted {
    pub fn start(cfg: &Config) -> Result<Self> {
        ensure_winfsp()?;
        let mount_point = cfg.mount_point.trim().to_string();
        let root = if mount_point.len() == 2 && mount_point.ends_with(':') {
            PathBuf::from(format!("{mount_point}\\"))
        } else {
            PathBuf::from(&mount_point)
        };
        let vfs = Vfs::from_config(cfg, Some(root))?;

        let mut vp = VolumeParams::new();
        vp.sector_size(4096)
            .sectors_per_allocation_unit(1)
            .max_component_length(255)
            .volume_creation_time(now_filetime())
            .volume_serial_number((now_filetime() / 10_000_000) as u32)
            .file_info_timeout(1000)
            .irp_timeout(300_000)
            .case_sensitive_search(false)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(true)
            .read_only_volume(true)
            .post_cleanup_when_modified_only(true)
            .filesystem_name("CloudMount");
        if cfg.network_drive {
            vp.prefix(r"\cloudmount\share");
        }

        let ctx = CloudFs {
            vfs: vfs.clone(),
            security: security_descriptor(SDDL)?,
            mark_offline: cfg.mark_offline,
            label: cfg.volume_label.clone(),
        };
        let mut host = FileSystemHost::<CloudFs, FineGuard>::new_with_options(
            FileSystemParams {
                use_dir_info_by_name: false,
                volume_params: vp,
                debug_mode: DebugMode::none(),
            },
            ctx,
        )
        .map_err(|e| anyhow!("creating file system: {e:?}"))?;
        host.mount(mount_point.as_str()).map_err(|e| {
            anyhow!(
                "could not mount at {mount_point} ({e:?}). Is that drive letter already in use?"
            )
        })?;
        host.start_with_threads(cfg.threads.max(2))
            .map_err(|e| anyhow!("starting dispatcher: {e:?}"))?;
        tracing::info!("mounted at {mount_point}");
        Ok(Self {
            host: Some(host),
            vfs,
            mount_point,
        })
    }

    /// Forget cached directory listings (new magnets, uploads, ...).
    pub fn refresh(&self) {
        self.vfs.refresh();
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(mut host) = self.host.take() {
            host.stop();
            host.unmount();
            tracing::info!("unmounted {}", self.mount_point);
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.shutdown();
    }
}
