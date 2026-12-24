//! Read-only volume free-space queries shared by diagnostics and preflights.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpaceInfo {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

#[cfg(windows)]
pub fn info(directory: &Path) -> io::Result<DiskSpaceInfo> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = directory
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0_u64;
    let mut total = 0_u64;
    let mut total_free = 0_u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_mut_ptr(),
            &mut available,
            &mut total,
            &mut total_free,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(DiskSpaceInfo {
            available_bytes: available,
            total_bytes: total,
        })
    }
}

#[cfg(not(windows))]
pub fn info(_directory: &Path) -> io::Result<DiskSpaceInfo> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "volume free-space queries are implemented only on Windows",
    ))
}

pub fn available_bytes(directory: &Path) -> io::Result<u64> {
    info(directory).map(|space| space.available_bytes)
}

pub fn format_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
}

/// Structured cause behind a user-facing `insufficient_disk_space` error.
///
/// The message is written once at the failure site so prepare/install jobs can
/// expose the same facts without rebuilding English text in each caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpaceShortfall {
    pub root_path: PathBuf,
    pub required_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub detail: Option<String>,
    message: String,
}

impl DiskSpaceShortfall {
    pub fn new(
        root_path: &Path,
        required_bytes: Option<u64>,
        available_bytes: Option<u64>,
        detail: Option<String>,
        message: String,
    ) -> Self {
        Self {
            root_path: root_path.to_owned(),
            required_bytes,
            available_bytes,
            detail,
            message,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn requirement_summary(&self) -> String {
        format!(
            "required={}; available={}; root={}",
            self.required_bytes
                .map(format_gb)
                .unwrap_or_else(|| "unknown".to_owned()),
            self.available_bytes
                .map(format_gb)
                .unwrap_or_else(|| "unknown".to_owned()),
            self.root_path.display()
        )
    }
}

impl fmt::Display for DiskSpaceShortfall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DiskSpaceShortfall {}
