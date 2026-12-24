//! Same-volume file replacement helpers for small state and managed files.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
const HASH_BUFFER_BYTES: usize = 1024 * 1024;

/// Reparse tag values used to distinguish forbidden links/junctions from
/// storage-only reparse points such as OneDrive Files On-Demand and WOF.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
#[cfg(test)]
const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;
#[cfg(test)]
const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
const IO_REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

/// True only for reparse tags that redirect name resolution: name-surrogate
/// tags, symlinks, and mount points/junctions. Storage reparse tags such as
/// OneDrive cloud placeholders and CompactOS WOF compression are allowed.
pub(crate) fn is_link_reparse_tag(tag: u32) -> bool {
    (tag & IO_REPARSE_TAG_NAME_SURROGATE) != 0
        || tag == IO_REPARSE_TAG_SYMLINK
        || tag == IO_REPARSE_TAG_MOUNT_POINT
}

#[cfg(windows)]
fn reparse_tag(path: &Path) -> io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        FindClose(handle);
    }
    Ok(data.dwReserved0)
}

/// Classify a path using an already-read `symlink_metadata` snapshot. On
/// Windows the reparse attribute is checked first and the reparse tag is read
/// only when it is set. A missing tag query is an error so callers fail closed.
pub(crate) fn is_link_reparse_point_from_metadata(
    path: &Path,
    metadata: &fs::Metadata,
) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(false);
        }
        let tag = reparse_tag(path)?;
        Ok(is_link_reparse_tag(tag))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(metadata.file_type().is_symlink())
    }
}

/// True when `path` is a symlink, junction, or other name-surrogate reparse
/// point. OneDrive/Cloud and CompactOS WOF storage reparse points return false.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_link_reparse_point(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    is_link_reparse_point_from_metadata(path, &metadata)
}

/// Fail-closed boolean form for validation paths. Unreadable tags are treated
/// as forbidden links rather than silently allowed.
pub(crate) fn is_forbidden_link_reparse(path: &Path, metadata: &fs::Metadata) -> bool {
    is_link_reparse_point_from_metadata(path, metadata).unwrap_or(true)
}

#[cfg(windows)]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }
    let source = wide(source.as_os_str());
    let destination = wide(destination.as_os_str());
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

/// Hash an open-read path with one reusable buffer, without a second buffered
/// reader layer. `after_read` runs under the same streaming loop for callers
/// that need cooperative cancellation or throttled progress reporting.
pub(crate) fn sha256_file_with_hook<F>(path: &Path, mut after_read: F) -> io::Result<String>
where
    F: FnMut(usize) -> io::Result<()>,
{
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        after_read(count)?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_file_with_hook(path, |_| Ok(()))
}

/// Hash exactly `length` leading bytes, failing if the file ends first.
pub(crate) fn sha256_file_prefix_hasher(path: &Path, length: u64) -> io::Result<Sha256> {
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut remaining = length;
    while remaining > 0 {
        let amount = remaining.min(buffer.len() as u64) as usize;
        let count = file.read(&mut buffer[..amount])?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file ended before its recorded length",
            ));
        }
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(hasher)
}

fn temporary_path(path: &Path) -> io::Result<std::path::PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file path has no name"))?;
    let mut temporary = name.to_os_string();
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    temporary.push(format!(
        ".{}.{}.openwf-writing",
        std::process::id(),
        sequence
    ));
    path.parent()
        .map(|parent| parent.join(temporary))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file path has no parent"))
}

/// Write a sibling temporary file, flush it, then replace the destination on
/// the same volume. The destination is only replaced after the write succeeds.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = temporary_path(path)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write_result {
        // Only this call created the unique temporary path.
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = replace_file(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
        IO_REPARSE_TAG_WOF, atomic_write, is_link_reparse_point, is_link_reparse_tag,
        temporary_path,
    };
    use tempfile::tempdir;

    #[test]
    fn atomic_write_replaces_existing_content_without_leaving_temp_files() {
        let root = tempdir().unwrap();
        let path = root.path().join("state.json");
        std::fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!root.path().join("state.json.openwf-writing").exists());
    }

    #[test]
    fn classifies_reparse_tags_and_allows_storage_reparse_points() {
        assert!(is_link_reparse_tag(IO_REPARSE_TAG_SYMLINK));
        assert!(is_link_reparse_tag(IO_REPARSE_TAG_MOUNT_POINT));
        assert!(is_link_reparse_tag(0x2000_0000));
        assert!(is_link_reparse_tag(0xB000_0001));
        assert!(is_link_reparse_tag(0xA000_0014));
        assert!(!is_link_reparse_tag(IO_REPARSE_TAG_WOF));
        assert!(!is_link_reparse_tag(IO_REPARSE_TAG_CLOUD));
        assert!(!is_link_reparse_tag(0x9000_0001));
        assert!(!is_link_reparse_tag(0));
    }

    #[test]
    fn ordinary_files_are_not_link_reparse_points() {
        let root = tempdir().unwrap();
        let path = root.path().join("regular.bin");
        std::fs::write(&path, b"data").unwrap();
        assert!(!is_link_reparse_point(&path).unwrap());
        assert!(is_link_reparse_point(&root.path().join("missing.bin")).is_err());
    }

    #[test]
    fn atomic_write_temporary_names_are_unique_per_operation() {
        let root = tempdir().unwrap();
        let path = root.path().join("state.json");
        let first = temporary_path(&path).unwrap();
        let second = temporary_path(&path).unwrap();
        assert_ne!(first, second);
        assert!(
            first
                .as_os_str()
                .to_string_lossy()
                .contains("openwf-writing")
        );
    }
}
