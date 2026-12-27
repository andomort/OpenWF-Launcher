//! Read-only detection and non-destructive import of existing Warframe folders.
//!
//! Users may already have a standalone/live Warframe install or an older manual
//! OpenWF folder. Inspection only reads metadata. Import copies the chosen
//! folder into private staging, applies the cached Bootstrapper/Sideloadify
//! setup, records an integrity manifest, and atomically renames the verified
//! output into `Games\<version>`; the original folder is never written.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation};
use openwf_core::recipes::{BootstrapperDll, capabilities_for_game_version};
use serde::Serialize;
use tauri::State;

use crate::catalog_service::CatalogService;
use crate::install_service::{InstallObserver, InstallProgress};
use crate::installed_manifest::{
    INSTALL_KIND_EXISTING_GAME, INSTALLED_MANIFEST_FILE, ManifestWriteMetadata, verify_installed,
};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};
use crate::user_install_import::{
    CommandSideloadRunner, SideloadRunner, UserImportContext, UserImportTarget,
    build_import_context_for_target, cleanup_work_directory, download_special_runtime,
    ensure_special_runtime_cache, ensure_user_import_disk_space, path_for_compare, policy,
    regular_file, verify_import_file, verify_import_tool,
};

const X64_EXECUTABLE: &str = "Warframe.x64.exe";
const X86_EXECUTABLE: &str = "Warframe.exe";
const EXISTING_INSTALLED_MANIFEST_FILE: &str = "openwf-installed-manifest.json";
const MAX_GAME_SCAN_DEPTH: usize = 4;
const MAX_GAME_SCAN_ENTRIES: usize = 20_000;
const COPY_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PROTECTED_LAUNCHER_FOLDERS: [&str; 4] = ["Games", "Mods", "OpenWF-Core", "Launcher"];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExistingGameCandidate {
    pub source_dir: String,
    pub relative_label: String,
    pub executable_name: String,
    pub architecture: String,
    pub size_bytes: u64,
    pub detected_version: String,
    pub matched_catalog_id: Option<String>,
}

fn existing_game_error(
    code: &'static str,
    message: impl Into<String>,
    retryable: bool,
) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn validate_source_path(
    launcher_root: &Path,
    folder_path: &Path,
) -> Result<(), SessionCommandError> {
    let source_text = folder_path.to_string_lossy();
    if source_text.is_empty()
        || source_text.contains('\0')
        || source_text.chars().any(char::is_control)
        || !folder_path.is_absolute()
    {
        return Err(existing_game_error(
            "existing_game_source_invalid",
            "Choose an absolute Warframe folder.",
            false,
        ));
    }
    let metadata = fs::symlink_metadata(folder_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            existing_game_error(
                "existing_game_source_missing",
                "The selected Warframe folder no longer exists.",
                false,
            )
        } else {
            existing_game_error(
                "existing_game_source_unreadable",
                format!("The selected Warframe folder could not be inspected: {error}"),
                false,
            )
        }
    })?;
    if crate::file_ops::is_forbidden_link_reparse(folder_path, &metadata) {
        return Err(existing_game_error(
            "existing_game_source_reparse",
            "The selected folder is a shortcut, junction, symlink, or other reparse point. Choose the real Warframe folder.",
            false,
        ));
    }
    if !metadata.file_type().is_dir() {
        return Err(existing_game_error(
            "existing_game_source_not_directory",
            "Choose the existing Warframe game folder itself, not a file.",
            false,
        ));
    }
    let root_key = path_for_compare(launcher_root);
    let source_key = path_for_compare(folder_path);
    if source_key == root_key {
        return Err(existing_game_error(
            "existing_game_source_protected",
            "Choose a Warframe folder outside the OpenWF launcher root. The launcher root itself cannot be imported.",
            false,
        ));
    }
    let source_prefix = if source_key.ends_with('\\') {
        source_key.clone()
    } else {
        format!("{source_key}\\")
    };
    if root_key.starts_with(&source_prefix) {
        return Err(existing_game_error(
            "existing_game_source_protected",
            "Choose a Warframe folder that does not contain the OpenWF launcher root. The launcher root itself and its folders cannot be imported.",
            false,
        ));
    }
    for protected in PROTECTED_LAUNCHER_FOLDERS {
        let base = format!("{root_key}\\{}", protected.to_ascii_lowercase());
        if source_key == base || source_key.starts_with(&format!("{base}\\")) {
            return Err(existing_game_error(
                "existing_game_source_protected",
                format!(
                    "Choose an existing Warframe folder outside OpenWF's managed folders. A folder inside {protected} cannot be imported."
                ),
                false,
            ));
        }
    }
    Ok(())
}

fn executable_in_directory(directory: &Path) -> Option<(&'static str, &'static str)> {
    if regular_file(&directory.join(X64_EXECUTABLE)) {
        Some((X64_EXECUTABLE, "x64"))
    } else if regular_file(&directory.join(X86_EXECUTABLE)) {
        Some((X86_EXECUTABLE, "x86"))
    } else {
        None
    }
}

fn scan_nested_game_folders(
    launcher_root: &Path,
    picked_folder: &Path,
    found: &mut Vec<(PathBuf, &'static str, &'static str)>,
) -> Result<(), SessionCommandError> {
    let root_key = path_for_compare(launcher_root);
    let mut pending = VecDeque::from([(picked_folder.to_path_buf(), 0_usize)]);
    let mut visited_entries = 0_usize;
    while let Some((directory, depth)) = pending.pop_front() {
        if depth >= MAX_GAME_SCAN_DEPTH {
            continue;
        }
        let entries = fs::read_dir(&directory).map_err(|error| {
            existing_game_error(
                "existing_game_source_unreadable",
                format!("Could not scan {}: {error}", directory.display()),
                false,
            )
        })?;
        let mut child_directories = Vec::new();
        for entry in entries {
            visited_entries = visited_entries.saturating_add(1);
            if visited_entries > MAX_GAME_SCAN_ENTRIES {
                return Err(existing_game_error(
                    "existing_game_scan_limit",
                    "That folder contains too many entries to scan safely. Choose the specific Warframe folder instead.",
                    false,
                ));
            }
            let entry = entry.map_err(|error| {
                existing_game_error(
                    "existing_game_source_unreadable",
                    format!(
                        "Could not inspect a folder entry in {}: {error}",
                        directory.display()
                    ),
                    false,
                )
            })?;
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
                || !metadata.file_type().is_dir()
            {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case("node_modules") {
                continue;
            }
            let path_key = path_for_compare(&path);
            if PROTECTED_LAUNCHER_FOLDERS.iter().any(|protected| {
                let base = format!("{root_key}\\{}", protected.to_ascii_lowercase());
                path_key == base || path_key.starts_with(&format!("{base}\\"))
            }) {
                continue;
            }
            if let Some((executable, architecture)) = executable_in_directory(&path) {
                found.push((path, executable, architecture));
            } else {
                child_directories.push((path, depth + 1));
            }
        }
        child_directories.sort_by(|left, right| {
            left.0
                .to_string_lossy()
                .to_ascii_lowercase()
                .cmp(&right.0.to_string_lossy().to_ascii_lowercase())
        });
        pending.extend(child_directories);
    }
    Ok(())
}

fn measure_candidate_bytes(candidate_root: &Path) -> Result<u64, SessionCommandError> {
    let mut total = 0_u64;
    let mut pending = vec![candidate_root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            existing_game_error(
                "existing_game_source_unreadable",
                format!("Could not inspect {}: {error}", directory.display()),
                false,
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                existing_game_error(
                    "existing_game_source_unreadable",
                    format!(
                        "Could not inspect a folder entry in {}: {error}",
                        directory.display()
                    ),
                    false,
                )
            })?;
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                continue;
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Ok(total)
}

fn relative_display_label(picked_folder: &Path, candidate: &Path) -> String {
    let Ok(relative) = candidate.strip_prefix(picked_folder) else {
        return ".".to_owned();
    };
    if relative.as_os_str().is_empty() {
        return ".".to_owned();
    }
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\\")
}

fn read_manifest_hints(candidate_root: &Path) -> (Option<String>, Option<String>) {
    for name in [EXISTING_INSTALLED_MANIFEST_FILE, INSTALLED_MANIFEST_FILE] {
        let path = candidate_root.join(name);
        if !regular_file(&path) {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if bytes.len() > 4 * 1024 * 1024 {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let version = [
            "targetVersion",
            "target_version",
            "version",
            "gameVersion",
            "game_version",
        ]
        .iter()
        .find_map(|key| {
            let text = value.get(*key)?.as_str()?.trim();
            if text.is_empty() || text.len() > 64 || text.chars().any(char::is_control) {
                None
            } else {
                normalize_detected_label(text)
            }
        });
        let catalog_id = ["catalogId", "catalog_id", "stableId", "stable_id"]
            .iter()
            .find_map(|key| {
                let text = value.get(*key)?.as_str()?.trim();
                if text.is_empty() || text.len() > 128 || text.chars().any(char::is_control) {
                    None
                } else {
                    Some(text.to_owned())
                }
            });
        if version.is_some() || catalog_id.is_some() {
            return (version, catalog_id);
        }
    }
    (None, None)
}

fn extract_version_token_with_max_parts(text: &str, max_parts: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() && bytes[index] != b'.' {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        let token = text[start..index].trim_matches('.');
        let parts: Vec<&str> = token.split('.').collect();
        if (2..=max_parts).contains(&parts.len())
            && parts.iter().all(|part| {
                !part.is_empty() && part.len() <= 6 && part.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return Some(token.to_owned());
        }
    }
    None
}

fn extract_version_token(text: &str) -> Option<String> {
    extract_version_token_with_max_parts(text, 4)
}

fn normalize_detected_label(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= 64
        && !trimmed.starts_with('.')
        && !trimmed.ends_with('.')
        && !crate::layout::is_reserved_windows_device_name(trimmed)
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Some(trimmed.to_owned());
    }
    extract_version_token(trimmed)
}

fn version_from_folder_chain(candidate_root: &Path, picked_folder: &Path) -> Option<String> {
    let mut names = Vec::new();
    if let Some(name) = candidate_root.file_name() {
        names.push(name.to_string_lossy().into_owned());
    }
    let mut parent = candidate_root.parent();
    while let Some(directory) = parent {
        if !directory.starts_with(picked_folder) {
            break;
        }
        if let Some(name) = directory.file_name() {
            names.push(name.to_string_lossy().into_owned());
        }
        if directory == picked_folder {
            break;
        }
        parent = directory.parent();
    }
    names.iter().find_map(|name| extract_version_token(name))
}

fn normalize_pe_version_text(text: &str) -> Option<String> {
    if let Some(version) = extract_version_token_with_max_parts(text, 5) {
        return Some(version);
    }
    let trimmed = text.trim();
    if !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b',' | b' '))
    {
        let normalized = trimmed.replace(',', ".").replace(' ', "");
        return extract_version_token_with_max_parts(&normalized, 5);
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PeVersionInfo {
    /// Numeric 4-part file version from `VS_FIXEDFILEINFO` (for example
    /// `2026.10.28.9`).
    fixed_file_version: Option<String>,
    /// String `FileVersion` from `StringFileInfo`; may include a fifth minute
    /// component (for example `2026.10.28.09.54`).
    file_version: Option<String>,
    /// String `ProductVersion` from `StringFileInfo`.
    product_version: Option<String>,
}

impl PeVersionInfo {
    /// Prefer a timestamp carrying minute precision, then fall back to the
    /// numeric fixed version, which only carries the hour.
    fn timestamp(&self) -> Option<BuildTimestamp> {
        let mut hour_only = None;
        for candidate in [
            self.file_version.as_deref(),
            self.product_version.as_deref(),
            self.fixed_file_version.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let Some(timestamp) = parse_build_timestamp(candidate) else {
                continue;
            };
            if timestamp.minute.is_some() {
                return Some(timestamp);
            }
            if hour_only.is_none() {
                hour_only = Some(timestamp);
            }
        }
        hour_only
    }
}

#[cfg(windows)]
fn read_pe_version_info(path: &Path) -> PeVersionInfo {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query_string(block: &[u64], sub_block: &str) -> Option<String> {
        let wide_sub = wide(sub_block);
        let mut buffer = ptr::null_mut::<c_void>();
        let mut length = 0_u32;
        let ok = unsafe {
            VerQueryValueW(
                block.as_ptr() as *const c_void,
                wide_sub.as_ptr(),
                &mut buffer,
                &mut length,
            )
        };
        if ok == 0 || buffer.is_null() || length == 0 {
            return None;
        }
        let chars = unsafe { std::slice::from_raw_parts(buffer as *const u16, length as usize) };
        let end = chars
            .iter()
            .position(|&value| value == 0)
            .unwrap_or(chars.len());
        String::from_utf16(&chars[..end])
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }

    let mut info = PeVersionInfo::default();
    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut handle = 0_u32;
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) };
    if size == 0 {
        return info;
    }
    let words = (size as usize).div_ceil(8);
    let mut block = vec![0_u64; words];
    if unsafe {
        GetFileVersionInfoW(
            wide_path.as_ptr(),
            0,
            size,
            block.as_mut_ptr() as *mut c_void,
        )
    } == 0
    {
        return info;
    }

    // Always extract the numeric fixed file version so an exact-minute string
    // version still has an hour-level fallback.
    let root_key = wide("\\");
    let mut buffer = ptr::null_mut::<c_void>();
    let mut length = 0_u32;
    if unsafe {
        VerQueryValueW(
            block.as_ptr() as *const c_void,
            root_key.as_ptr(),
            &mut buffer,
            &mut length,
        )
    } != 0
        && !buffer.is_null()
        && length >= 16
    {
        let signature = unsafe { ptr::read_unaligned(buffer as *const u32) };
        if signature == 0xFEEF04BD {
            let file_ms = unsafe { ptr::read_unaligned((buffer as *const u32).add(2)) };
            let file_ls = unsafe { ptr::read_unaligned((buffer as *const u32).add(3)) };
            info.fixed_file_version = Some(format!(
                "{}.{}.{}.{}",
                file_ms >> 16,
                file_ms & 0xffff,
                file_ls >> 16,
                file_ls & 0xffff
            ));
        }
    }

    // StringFileInfo may carry the fifth (minute) component. Check every
    // available translation until both strings have been found.
    let translation_key = wide("\\VarFileInfo\\Translation");
    let mut buffer = ptr::null_mut::<c_void>();
    let mut length = 0_u32;
    if unsafe {
        VerQueryValueW(
            block.as_ptr() as *const c_void,
            translation_key.as_ptr(),
            &mut buffer,
            &mut length,
        )
    } != 0
        && !buffer.is_null()
        && length >= 4
    {
        let translation_count = (length as usize) / 4;
        for index in 0..translation_count {
            let language = unsafe { ptr::read_unaligned((buffer as *const u16).add(index * 2)) };
            let code_page =
                unsafe { ptr::read_unaligned((buffer as *const u16).add(index * 2 + 1)) };
            let prefix = format!("\\StringFileInfo\\{language:04x}{code_page:04x}\\");
            if info.file_version.is_none() {
                info.file_version = query_string(&block, &format!("{prefix}FileVersion"))
                    .and_then(|text| normalize_pe_version_text(&text));
            }
            if info.product_version.is_none() {
                info.product_version = query_string(&block, &format!("{prefix}ProductVersion"))
                    .and_then(|text| normalize_pe_version_text(&text));
            }
            if info.file_version.is_some() && info.product_version.is_some() {
                break;
            }
        }
    }
    info
}

#[cfg(not(windows))]
fn read_pe_version_info(_path: &Path) -> PeVersionInfo {
    PeVersionInfo::default()
}

fn parse_numeric_version(text: &str) -> Option<Vec<u64>> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse::<u64>().ok()?);
        if parts.len() > 8 {
            return None;
        }
    }
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// Warframe build timestamps. Numeric PE `VS_FIXEDFILEINFO` values are
/// `YYYY.MM.DD.HH`; modern catalog `build_label` values and PE string versions
/// can add a zero-padded minute component and an archive `/hash` suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BuildTimestamp {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: Option<u8>,
}

impl BuildTimestamp {
    fn new(year: u64, month: u64, day: u64, hour: u64, minute: Option<u64>) -> Option<Self> {
        if !(2012..=2100).contains(&year)
            || !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour > 23
            || minute.is_some_and(|minute| minute > 59)
        {
            return None;
        }
        Some(Self {
            year: year as u16,
            month: month as u8,
            day: day as u8,
            hour: hour as u8,
            minute: minute.map(|minute| minute as u8),
        })
    }

    fn matches_date(self, other: Self) -> bool {
        self.year == other.year && self.month == other.month && self.day == other.day
    }
}

fn parse_build_timestamp(text: &str) -> Option<BuildTimestamp> {
    let label = text.trim().split('/').next().unwrap_or("").trim();
    let normalized = label.replace(',', ".").replace(' ', "");
    let parts: Vec<&str> = normalized.split('.').collect();
    if !(4..=5).contains(&parts.len())
        || !parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 6 && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let year = parts[0].parse::<u64>().ok()?;
    let month = parts[1].parse::<u64>().ok()?;
    let day = parts[2].parse::<u64>().ok()?;
    let hour = parts[3].parse::<u64>().ok()?;
    let minute = if parts.len() == 5 {
        Some(parts[4].parse::<u64>().ok()?)
    } else {
        None
    };
    BuildTimestamp::new(year, month, day, hour, minute)
}

fn looks_like_build_date_label(text: &str) -> bool {
    build_date_label_year(text).is_some()
}

fn build_date_label_year(text: &str) -> Option<u16> {
    let label = text.trim().split('/').next().unwrap_or("").trim();
    let normalized = label.replace(',', ".").replace(' ', "");
    let parts: Vec<&str> = normalized.split('.').collect();
    if !(3..=5).contains(&parts.len())
        || !parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 6 && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let (Ok(year), Ok(month), Ok(day)) = (
        parts[0].parse::<u64>(),
        parts[1].parse::<u64>(),
        parts[2].parse::<u64>(),
    ) else {
        return None;
    };
    if (2012..=2100).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day) {
        Some(year as u16)
    } else {
        None
    }
}

fn game_version_parts(text: &str) -> Option<Vec<u64>> {
    let trimmed = text.trim();
    if looks_like_build_date_label(trimmed) {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if !(2..=4).contains(&parts.len())
        || !parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 6 && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let numeric = parts
        .iter()
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if (2012..=2100).contains(&numeric[0]) {
        return None;
    }
    Some(numeric)
}

fn versions_match(left: &str, right: &str) -> bool {
    if left.trim().eq_ignore_ascii_case(right.trim()) {
        return true;
    }
    match (parse_numeric_version(left), parse_numeric_version(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn find_catalog_match<'a>(
    version: &str,
    catalog_entries: &'a [CatalogEntry],
) -> Option<&'a CatalogEntry> {
    let mut matches: Vec<&CatalogEntry> = catalog_entries
        .iter()
        .filter(|entry| versions_match(version, &entry.version_text))
        .collect();
    matches.sort_by(|left, right| {
        let left_exact = left.version_relation == VersionRelation::Exact;
        let right_exact = right.version_relation == VersionRelation::Exact;
        right_exact
            .cmp(&left_exact)
            .then_with(|| catalog_kind_rank(left.kind).cmp(&catalog_kind_rank(right.kind)))
            .then_with(|| left.stable_id.cmp(&right.stable_id))
    });
    matches.into_iter().next()
}

fn build_label_timestamp(entry: &CatalogEntry) -> Option<BuildTimestamp> {
    entry.build_label.as_deref().and_then(parse_build_timestamp)
}

fn timestamp_kind_rank(kind: CatalogKind) -> u8 {
    match kind {
        CatalogKind::SteamRelease => 0,
        CatalogKind::UpdatePatch => 1,
        CatalogKind::UserInstallation => 2,
        CatalogKind::CafeRelease => 3,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimestampMatchPrecision {
    Minute,
    Hour,
    Date,
}

fn catalog_timestamp_matches(
    label: BuildTimestamp,
    target: BuildTimestamp,
    precision: TimestampMatchPrecision,
) -> bool {
    if !label.matches_date(target) {
        return false;
    }
    match precision {
        TimestampMatchPrecision::Date => true,
        TimestampMatchPrecision::Hour => label.hour == target.hour,
        TimestampMatchPrecision::Minute => {
            label.hour == target.hour && target.minute.is_some() && label.minute == target.minute
        }
    }
}

fn find_catalog_match_by_timestamp(
    timestamp: BuildTimestamp,
    catalog_entries: &[CatalogEntry],
) -> Option<&CatalogEntry> {
    let precisions: &[TimestampMatchPrecision] = if timestamp.minute.is_some() {
        &[
            TimestampMatchPrecision::Minute,
            TimestampMatchPrecision::Hour,
            TimestampMatchPrecision::Date,
        ]
    } else {
        &[TimestampMatchPrecision::Hour, TimestampMatchPrecision::Date]
    };
    for &precision in precisions {
        let mut matches: Vec<&CatalogEntry> = catalog_entries
            .iter()
            .filter(|entry| {
                let Some(label) = build_label_timestamp(entry) else {
                    return false;
                };
                catalog_timestamp_matches(label, timestamp, precision)
            })
            .collect();
        matches.sort_by(|left, right| {
            timestamp_kind_rank(left.kind)
                .cmp(&timestamp_kind_rank(right.kind))
                .then_with(|| left.stable_id.cmp(&right.stable_id))
        });
        if let Some(entry) = matches.into_iter().next() {
            return Some(entry);
        }
    }
    None
}

fn catalog_kind_rank(kind: CatalogKind) -> u8 {
    match kind {
        CatalogKind::UpdatePatch => 0,
        CatalogKind::SteamRelease => 1,
        CatalogKind::UserInstallation => 2,
        CatalogKind::CafeRelease => 3,
    }
}

fn detect_game_version(
    candidate_root: &Path,
    picked_folder: &Path,
    executable_name: &str,
    catalog_entries: &[CatalogEntry],
) -> (String, Option<String>) {
    let (manifest_version, manifest_catalog_id) = read_manifest_hints(candidate_root);
    let folder_version = version_from_folder_chain(candidate_root, picked_folder);
    let pe_versions = read_pe_version_info(&candidate_root.join(executable_name));
    detect_game_version_from_hints(
        manifest_version.as_deref(),
        manifest_catalog_id.as_deref(),
        folder_version.as_deref(),
        &pe_versions,
        catalog_entries,
    )
}

fn detect_game_version_from_hints(
    manifest_version: Option<&str>,
    manifest_catalog_id: Option<&str>,
    folder_version: Option<&str>,
    pe_versions: &PeVersionInfo,
    catalog_entries: &[CatalogEntry],
) -> (String, Option<String>) {
    if let Some(catalog_id) = manifest_catalog_id
        && let Some(entry) = catalog_entries
            .iter()
            .find(|entry| entry.stable_id == catalog_id)
        && manifest_version.is_none_or(|version| versions_match(version, &entry.version_text))
    {
        return (entry.version_text.clone(), Some(entry.stable_id.clone()));
    }
    // Explicit version labels (from an existing manifest, a folder name, or a
    // PE product/file version that carries a game version) stay authoritative.
    for version in [
        manifest_version,
        folder_version,
        pe_versions.file_version.as_deref(),
        pe_versions.product_version.as_deref(),
        pe_versions.fixed_file_version.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(entry) = find_catalog_match(version, catalog_entries) {
            return (entry.version_text.clone(), Some(entry.stable_id.clone()));
        }
    }
    if let Some(timestamp) = pe_versions.timestamp()
        && let Some(entry) = find_catalog_match_by_timestamp(timestamp, catalog_entries)
    {
        return (entry.version_text.clone(), Some(entry.stable_id.clone()));
    }
    let fallback = manifest_version
        .or(folder_version)
        .or(pe_versions.file_version.as_deref())
        .or(pe_versions.product_version.as_deref())
        .or(pe_versions.fixed_file_version.as_deref())
        .unwrap_or_default();
    (fallback.to_owned(), None)
}

pub(crate) fn inspect_existing_game_folder_in_root(
    launcher_root: &Path,
    folder_path: &Path,
    catalog_entries: &[CatalogEntry],
) -> Result<Vec<ExistingGameCandidate>, SessionCommandError> {
    validate_source_path(launcher_root, folder_path)?;
    let mut found: Vec<(PathBuf, &'static str, &'static str)> = Vec::new();
    if let Some((executable, architecture)) = executable_in_directory(folder_path) {
        found.push((folder_path.to_path_buf(), executable, architecture));
    } else {
        scan_nested_game_folders(launcher_root, folder_path, &mut found)?;
    }
    if found.is_empty() {
        return Err(existing_game_error(
            "existing_game_not_found",
            format!(
                "No Warframe.x64.exe or Warframe.exe was found in that folder or its subfolders up to {MAX_GAME_SCAN_DEPTH} levels deep. Choose the Warframe game folder itself."
            ),
            false,
        ));
    }
    let mut candidates = Vec::with_capacity(found.len());
    for (candidate_root, executable_name, architecture) in found {
        let (detected_version, matched_catalog_id) = detect_game_version(
            &candidate_root,
            folder_path,
            executable_name,
            catalog_entries,
        );
        candidates.push(ExistingGameCandidate {
            source_dir: candidate_root.to_string_lossy().into_owned(),
            relative_label: relative_display_label(folder_path, &candidate_root),
            executable_name: executable_name.to_owned(),
            architecture: architecture.to_owned(),
            size_bytes: measure_candidate_bytes(&candidate_root)?,
            detected_version,
            matched_catalog_id,
        });
    }
    candidates.sort_by(|left, right| {
        left.relative_label
            .to_ascii_lowercase()
            .cmp(&right.relative_label.to_ascii_lowercase())
            .then_with(|| left.source_dir.cmp(&right.source_dir))
    });
    Ok(candidates)
}

/// Read-only inspection of an existing Warframe folder. Never writes below the
/// picked path and reports every top-level or nested build it finds.
#[tauri::command]
pub async fn inspect_existing_game_folder(
    folder_path: String,
    catalog: State<'_, Arc<CatalogService>>,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<Vec<ExistingGameCandidate>, SessionCommandError> {
    let root = paths.root();
    let entries = catalog.current_view().entries;
    tokio::task::spawn_blocking(move || {
        inspect_existing_game_folder_in_root(&root, Path::new(&folder_path), &entries)
    })
    .await
    .map_err(|error| {
        existing_game_error(
            "existing_game_inspection_failed",
            format!("Inspecting the existing Warframe folder stopped unexpectedly: {error}"),
            true,
        )
    })?
}

fn validate_version_label(version_label: &str) -> Result<(), SessionCommandError> {
    if crate::layout::sanitize_build_folder_version(version_label).as_deref() != Some(version_label)
    {
        return Err(existing_game_error(
            "existing_game_version_invalid",
            "Enter a non-empty version label using letters, numbers, dots, dashes, or underscores, without leading or trailing dots.",
            false,
        ));
    }
    Ok(())
}

fn manifest_catalog_id() -> &'static str {
    "custom:"
}

fn validate_manifest_catalog_id(catalog_id: &str) -> Result<(), SessionCommandError> {
    crate::catalog_identity::catalog_storage_id(catalog_id).map_err(|error| {
        existing_game_error(
            "existing_game_version_invalid",
            format!("The version label cannot be stored as a build identifier: {error}"),
            false,
        )
    })?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExistingGameCapabilities {
    bootstrapper_dll: BootstrapperDll,
    sideload_required: bool,
}

/// Resolve Bootstrapper/Sideloadify capabilities for an existing folder with
/// no catalog match. A numeric Warframe label wins; otherwise the PE
/// `FileVersion` year is the safety boundary between the pre-2024 WTSAPI32
/// layout and the modern DWMAPI/Sideloadify layout.
fn resolve_version_capabilities(
    version_label: &str,
    pe_file_timestamp: Option<BuildTimestamp>,
) -> Option<ExistingGameCapabilities> {
    if game_version_parts(version_label).is_some() {
        let capabilities = capabilities_for_game_version(version_label);
        if let (Some(bootstrapper_dll), Some(sideload_required)) = (
            capabilities.bootstrapper_dll,
            capabilities.sideload_required,
        ) {
            return Some(ExistingGameCapabilities {
                bootstrapper_dll,
                sideload_required,
            });
        }
    }
    // Prefer the executable's FileVersion year, but if the PE has no usable
    // version resource and the user typed a date label, that date is still
    // safer than blindly guessing the modern layout.
    let year = pe_file_timestamp
        .map(|timestamp| timestamp.year)
        .or_else(|| build_date_label_year(version_label))?;
    let modern = year >= 2024;
    Some(ExistingGameCapabilities {
        bootstrapper_dll: if modern {
            BootstrapperDll::Dwmapi
        } else {
            BootstrapperDll::Wtsapi32
        },
        sideload_required: modern,
    })
}

fn pe_file_timestamp_for_executable(path: &Path) -> Option<BuildTimestamp> {
    read_pe_version_info(path).timestamp()
}

fn resolve_requested_catalog_entry(
    catalog_id: Option<&str>,
    requested_version: &str,
    catalog_entries: &[CatalogEntry],
) -> Result<Option<CatalogEntry>, SessionCommandError> {
    let Some(id) = catalog_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(find_catalog_match(requested_version, catalog_entries).cloned());
    };
    let entry = catalog_entries
        .iter()
        .find(|entry| entry.stable_id == id)
        .cloned()
        .ok_or_else(|| {
            existing_game_error(
                "existing_game_catalog_mismatch",
                "That catalog version is not present in the current local catalog. Enter a custom version or refresh the catalog and try again.",
                false,
            )
        })?;
    if !versions_match(requested_version, &entry.version_text) {
        return Err(existing_game_error(
            "existing_game_catalog_mismatch",
            format!(
                "The selected catalog build is version {}, but the version label is {requested_version}.",
                entry.version_text
            ),
            false,
        ));
    }
    Ok(Some(entry))
}

fn resolve_existing_game_target(
    version_label: &str,
    executable_name: &str,
    matched_entry: Option<&CatalogEntry>,
    pe_file_timestamp: Option<BuildTimestamp>,
) -> Result<UserImportTarget, SessionCommandError> {
    let embedded = policy().map_err(|error| {
        existing_game_error(
            "existing_game_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    if let Some(entry) = matched_entry
        && let Some(runtime) = embedded
            .special_runtime_for(&entry.stable_id, &entry.version_text)
            .map_err(|error| existing_game_error("existing_game_policy_invalid", error, false))?
    {
        if runtime.executable_name != executable_name {
            return Err(existing_game_error(
                "existing_game_executable_mismatch",
                format!(
                    "The matched catalog build requires {}, but the selected folder contains {executable_name}. Choose the matching folder or clear the catalog match by entering a custom version.",
                    runtime.executable_name
                ),
                false,
            ));
        }
        return Ok(UserImportTarget {
            executable_name: runtime.executable_name.clone(),
            bootstrapper_dll: runtime.bootstrapper_dll.clone(),
            sideload_required: false,
        });
    }
    if executable_name == X86_EXECUTABLE {
        return Err(existing_game_error(
            "existing_game_architecture_unsupported",
            "A 32-bit Warframe.exe folder can only be imported when the selected catalog version has a verified 32-bit runtime. Choose the matching detected version, or select a Warframe.x64.exe folder.",
            false,
        ));
    }
    if executable_name != X64_EXECUTABLE {
        return Err(existing_game_error(
            "existing_game_executable_missing",
            "The selected folder does not contain Warframe.x64.exe or Warframe.exe.",
            false,
        ));
    }
    let (bootstrapper_dll, sideload_required) =
        match resolve_version_capabilities(version_label, pe_file_timestamp) {
            Some(capabilities) => (
                capabilities.bootstrapper_dll.file_name().to_owned(),
                capabilities.sideload_required,
            ),
            // With neither a numeric Warframe version nor PE version information,
            // keep the previous modern default for custom builds.
            None => (BootstrapperDll::Dwmapi.file_name().to_owned(), true),
        };
    Ok(UserImportTarget {
        executable_name: X64_EXECUTABLE.to_owned(),
        bootstrapper_dll: Some(bootstrapper_dll),
        sideload_required,
    })
}

#[derive(Debug, Clone)]
struct ValidatedExistingSource {
    game_root: PathBuf,
    files: Vec<(PathBuf, u64)>,
    total_bytes: u64,
    executable_name: &'static str,
    pe_file_timestamp: Option<BuildTimestamp>,
}

fn source_reparse_error(relative: &Path) -> SessionCommandError {
    existing_game_error(
        "existing_game_source_reparse",
        format!(
            "The selected Warframe folder contains a shortcut, junction, symlink, or other reparse point at {}. OpenWF refuses links inside imported game trees; choose a clean game folder.",
            relative.display()
        ),
        false,
    )
}

fn detect_source_executable(source_dir: &Path) -> Result<&'static str, SessionCommandError> {
    if regular_file(&source_dir.join(X64_EXECUTABLE)) {
        Ok(X64_EXECUTABLE)
    } else if regular_file(&source_dir.join(X86_EXECUTABLE)) {
        Ok(X86_EXECUTABLE)
    } else {
        Err(existing_game_error(
            "existing_game_executable_missing",
            "The selected folder does not directly contain Warframe.x64.exe or Warframe.exe.",
            false,
        ))
    }
}

fn resolve_existing_game_source(
    launcher_root: &Path,
    source_dir: &Path,
) -> Result<ValidatedExistingSource, SessionCommandError> {
    validate_source_path(launcher_root, source_dir)?;
    let executable_name = detect_source_executable(source_dir)?;
    let pe_file_timestamp = pe_file_timestamp_for_executable(&source_dir.join(executable_name));
    let mut pending = vec![source_dir.to_path_buf()];
    let mut files = Vec::new();
    let mut total_bytes = 0_u64;
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            existing_game_error(
                "existing_game_source_unreadable",
                format!("Could not read {}: {error}", directory.display()),
                false,
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                existing_game_error(
                    "existing_game_source_unreadable",
                    format!(
                        "Could not read an entry in {}: {error}",
                        directory.display()
                    ),
                    false,
                )
            })?;
            let path = entry.path();
            let relative = path
                .strip_prefix(source_dir)
                .unwrap_or(path.as_path())
                .to_path_buf();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                existing_game_error(
                    "existing_game_source_unreadable",
                    format!("Could not inspect {}: {error}", relative.display()),
                    false,
                )
            })?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(source_reparse_error(&relative));
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                total_bytes = total_bytes.saturating_add(metadata.len());
                files.push((relative, metadata.len()));
            } else {
                return Err(existing_game_error(
                    "existing_game_source_invalid",
                    format!(
                        "The selected folder contains a non-regular entry at {}.",
                        relative.display()
                    ),
                    false,
                ));
            }
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(ValidatedExistingSource {
        game_root: source_dir.to_path_buf(),
        files,
        total_bytes,
        executable_name,
        pe_file_timestamp,
    })
}

fn cancelled_import() -> SessionCommandError {
    existing_game_error(
        "existing_game_cancelled",
        "Existing game folder import was cancelled. The original folder was not changed.",
        true,
    )
}

fn ensure_not_cancelled(observer: &dyn InstallObserver) -> Result<(), SessionCommandError> {
    if observer.is_cancelled() {
        Err(cancelled_import())
    } else {
        Ok(())
    }
}

fn validate_operation_id(operation_id: &str) -> Result<(), SessionCommandError> {
    if operation_id.is_empty()
        || operation_id.len() > 128
        || operation_id.starts_with('.')
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(existing_game_error(
            "existing_game_operation_id_invalid",
            "The import operation identifier is not a safe work folder name.",
            false,
        ));
    }
    Ok(())
}

fn copy_existing_game_tree(
    game_root: &Path,
    staging: &Path,
    files: &[(PathBuf, u64)],
    total: u64,
    observer: &dyn InstallObserver,
) -> Result<(), SessionCommandError> {
    ensure_not_cancelled(observer)?;
    if files.is_empty() {
        return Err(existing_game_error(
            "existing_game_executable_missing",
            "The selected folder contains no regular files to import.",
            false,
        ));
    }
    fs::create_dir_all(staging).map_err(|error| {
        existing_game_error(
            "existing_game_staging_failed",
            format!("Could not create staging for the imported game: {error}"),
            true,
        )
    })?;
    observer.report(InstallProgress {
        phase: "copying_user_install",
        message: "Copying the existing Warframe folder into OpenWF staging".to_owned(),
        bytes_done: Some(0),
        bytes_total: Some(total),
    });
    let mut bytes_done = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut last_progress_report = Instant::now();
    for (relative, recorded_size) in files {
        ensure_not_cancelled(observer)?;
        let source = game_root.join(relative);
        let destination = staging.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                existing_game_error(
                    "existing_game_staging_failed",
                    format!("Could not create staging directory: {error}"),
                    true,
                )
            })?;
        }
        let mut input = File::open(&source).map_err(|error| {
            existing_game_error(
                "existing_game_source_unreadable",
                format!("Could not open game file {}: {error}", relative.display()),
                false,
            )
        })?;
        let mut output = File::create(&destination).map_err(|error| {
            existing_game_error(
                "existing_game_staging_failed",
                format!("Could not create staged file: {error}"),
                true,
            )
        })?;
        let mut copied = 0_u64;
        loop {
            ensure_not_cancelled(observer)?;
            let count = input.read(&mut buffer).map_err(|error| {
                existing_game_error(
                    "existing_game_source_unreadable",
                    format!("Could not read game file {}: {error}", relative.display()),
                    false,
                )
            })?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count]).map_err(|error| {
                existing_game_error(
                    "existing_game_staging_failed",
                    format!("Could not write staged game file: {error}"),
                    true,
                )
            })?;
            copied = copied.saturating_add(count as u64);
            bytes_done = bytes_done.saturating_add(count as u64);
            if last_progress_report.elapsed() >= COPY_PROGRESS_INTERVAL {
                last_progress_report = Instant::now();
                observer.report(InstallProgress {
                    phase: "copying_user_install",
                    message: "Copying the existing Warframe folder into OpenWF staging".to_owned(),
                    bytes_done: Some(bytes_done.min(total)),
                    bytes_total: Some(total),
                });
            }
        }
        if copied != *recorded_size {
            return Err(existing_game_error(
                "existing_game_source_changed",
                format!(
                    "The game file {} changed while it was being copied. Close the running game or launcher using that folder, then try again.",
                    relative.display()
                ),
                true,
            ));
        }
        output.flush().map_err(|error| {
            existing_game_error(
                "existing_game_staging_failed",
                format!("Could not flush staged file: {error}"),
                true,
            )
        })?;
        drop(input);
        drop(output);
        if let Ok(metadata) = fs::symlink_metadata(&source)
            && crate::file_ops::is_forbidden_link_reparse(&source, &metadata)
        {
            return Err(source_reparse_error(relative));
        }
    }
    observer.report(InstallProgress {
        phase: "copying_user_install",
        message: "Copying the existing Warframe folder into OpenWF staging".to_owned(),
        bytes_done: Some(bytes_done.min(total)),
        bytes_total: Some(total),
    });
    ensure_not_cancelled(observer)?;
    Ok(())
}

/// Blocking import implementation used by the tracked job and unit tests.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_existing_game_import(
    root: &Path,
    matched_entry: Option<&CatalogEntry>,
    source_dir: &Path,
    version_label: &str,
    operation_id: &str,
    context: &UserImportContext<'_>,
    observer: &dyn InstallObserver,
    sideload_runner: &dyn SideloadRunner,
) -> Result<crate::user_install_import::UserInstallImportReceipt, SessionCommandError> {
    validate_operation_id(operation_id)?;
    validate_version_label(version_label)?;
    let stable_id = matched_entry
        .map(|entry| entry.stable_id.clone())
        .unwrap_or_else(|| format!("{}{version_label}", manifest_catalog_id()));
    validate_manifest_catalog_id(&stable_id)?;
    let validated_source = resolve_existing_game_source(root, source_dir)?;
    let target = resolve_existing_game_target(
        version_label,
        validated_source.executable_name,
        matched_entry,
        validated_source.pe_file_timestamp,
    )?;
    let special = if let Some(entry) = matched_entry {
        context
            .policy
            .special_runtime_for(&entry.stable_id, &entry.version_text)
            .map_err(|error| existing_game_error("existing_game_policy_invalid", error, false))?
    } else {
        None
    };
    if special.is_none() {
        if target.bootstrapper_dll.is_none() {
            return Err(existing_game_error(
                "existing_game_bootstrapper_missing",
                "This build needs a Bootstrapper DLL, but none is configured.",
                false,
            ));
        }
        let bootstrapper = context.bootstrapper.as_ref().ok_or_else(|| {
            existing_game_error(
                "existing_game_tool_invalid",
                "The cached Bootstrapper DLL input is missing for this import.",
                false,
            )
        })?;
        verify_import_tool(bootstrapper, "Bootstrapper DLL")?;
    }
    if target.sideload_required {
        let sideloadify = context.sideloadify.as_ref().ok_or_else(|| {
            existing_game_error(
                "existing_game_tool_invalid",
                "This build requires Sideloadify, but its verified executable input is missing.",
                false,
            )
        })?;
        verify_import_tool(sideloadify, "Sideloadify")?;
    }
    if let Some(hotfix) = &context.hotfix {
        verify_import_file(
            &hotfix.source,
            Some(hotfix.size_bytes),
            &hotfix.expected_sha256,
            "active cached Hotfix.owf",
            false,
        )?;
    }
    ensure_not_cancelled(observer)?;
    let layout = LauncherLayout::new(root);
    let instance_id = crate::layout::choose_build_folder_name(root, &stable_id, version_label)
        .map_err(|error| match error {
            crate::layout::BuildFolderNameError::AlreadyInstalled { .. } => existing_game_error(
                "build_already_installed",
                "That build is already present in this launcher folder.",
                false,
            ),
            other => existing_game_error("invalid_instance_id", other.to_string(), false),
        })?;
    let final_directory = layout.game_dir(&instance_id);
    if final_directory.exists() {
        return Err(existing_game_error(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ));
    }
    let work_directory = layout.work_install_dir(operation_id);
    if work_directory.exists() {
        return Err(existing_game_error(
            "existing_game_work_exists",
            "An import scratch folder with this operation ID already exists.",
            true,
        ));
    }
    ensure_user_import_disk_space(root, validated_source.total_bytes)?;
    ensure_not_cancelled(observer)?;
    fs::create_dir_all(&work_directory).map_err(|error| {
        existing_game_error(
            "existing_game_staging_failed",
            format!("Could not create the import work folder: {error}"),
            true,
        )
    })?;

    let result = (|| -> Result<
        crate::user_install_import::UserInstallImportReceipt,
        SessionCommandError,
    > {
        let staging = work_directory.join("staging");
        copy_existing_game_tree(
            &validated_source.game_root,
            &staging,
            &validated_source.files,
            validated_source.total_bytes,
            observer,
        )?;
        ensure_not_cancelled(observer)?;

        if target.sideload_required {
            observer.report(InstallProgress {
                phase: "sideloadifying",
                message: "Applying Sideloadify to the imported game executable".to_owned(),
                bytes_done: None,
                bytes_total: None,
            });
            let sideloadify = context.sideloadify.as_ref().ok_or_else(|| {
                existing_game_error(
                    "existing_game_tool_invalid",
                    "Sideloadify is unavailable for this build.",
                    false,
                )
            })?;
            let staged_executable = staging.join(&target.executable_name);
            if !regular_file(&staged_executable) {
                return Err(existing_game_error(
                    "existing_game_source_invalid",
                    format!(
                        "Staged {} is missing or is not a regular file.",
                        target.executable_name
                    ),
                    false,
                ));
            }
            sideload_runner
                .transform(&sideloadify.source, &staged_executable)
                .map_err(|message| {
                    existing_game_error(
                        "existing_game_sideloadify_failed",
                        format!(
                            "Sideloadify could not prepare {} for this build: {message}",
                            target.executable_name
                        ),
                        true,
                    )
                })?;
            ensure_not_cancelled(observer)?;
            if !regular_file(&staged_executable) {
                return Err(existing_game_error(
                    "existing_game_sideloadify_failed",
                    "Sideloadify did not leave a regular game executable in staging.",
                    false,
                ));
            }
        }

        if let Some(runtime) = special {
            if !runtime.files.is_empty() {
                observer.report(InstallProgress {
                    phase: "installing_runtime",
                    message: format!("Deploying the verified {}", runtime.label),
                    bytes_done: None,
                    bytes_total: None,
                });
                let cached_files = ensure_special_runtime_cache(
                    root,
                    runtime,
                    context,
                    &work_directory,
                    observer,
                )?;
                for (cached, _) in cached_files {
                    let name = cached
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or_else(|| {
                            existing_game_error(
                                "existing_game_runtime_cache_failed",
                                "The cached runtime file name is invalid.",
                                false,
                            )
                        })?;
                    let expected = runtime
                        .files
                        .iter()
                        .find(|file| file.name.eq_ignore_ascii_case(name))
                        .ok_or_else(|| {
                            existing_game_error(
                                "existing_game_runtime_cache_failed",
                                "The cached runtime file is not declared in the registry.",
                                false,
                            )
                        })?;
                    crate::bootstrapper_updates::deploy_verified_file(
                        &cached,
                        &staging.join(&expected.name),
                        &expected.sha256,
                    )
                    .map_err(|error| {
                        existing_game_error(
                            "existing_game_runtime_deploy_failed",
                            format!("Could not deploy {}: {error}", expected.name),
                            true,
                        )
                    })?;
                }
            }
        } else {
            let bootstrapper = context.bootstrapper.as_ref().ok_or_else(|| {
                existing_game_error(
                    "existing_game_tool_invalid",
                    "The cached Bootstrapper DLL input is missing for this import.",
                    false,
                )
            })?;
            let dll = target.bootstrapper_dll.as_deref().ok_or_else(|| {
                existing_game_error(
                    "existing_game_bootstrapper_missing",
                    "This build has no target Bootstrapper filename.",
                    false,
                )
            })?;
            observer.report(InstallProgress {
                phase: "installing_bootstrapper",
                message: format!("Installing the verified Bootstrapper as {dll}"),
                bytes_done: None,
                bytes_total: None,
            });
            crate::bootstrapper_updates::deploy_verified_file(
                &bootstrapper.source,
                &staging.join(dll),
                &bootstrapper.expected_sha256,
            )
            .map_err(|error| {
                existing_game_error(
                    "existing_game_bootstrapper_failed",
                    format!("Could not deploy the Bootstrapper DLL: {error}"),
                    true,
                )
            })?;
        }

        if let Some(hotfix) = &context.hotfix {
            ensure_not_cancelled(observer)?;
            let openwf = staging.join("OpenWF");
            fs::create_dir_all(&openwf).map_err(|error| {
                existing_game_error(
                    "existing_game_staging_failed",
                    format!("Could not create the staged OpenWF folder: {error}"),
                    true,
                )
            })?;
            crate::bootstrapper_updates::deploy_verified_file(
                &hotfix.source,
                &openwf.join("Hotfix.owf"),
                &hotfix.expected_sha256,
            )
            .map_err(|error| {
                existing_game_error(
                    "existing_game_hotfix_failed",
                    format!("Could not deploy the active cached Hotfix.owf: {error}"),
                    true,
                )
            })?;
        }
        ensure_not_cancelled(observer)?;

        let empty: [String; 0] = [];
        let (languages, graphics_drivers): (&[String], &[String]) = matched_entry
            .map(|entry| {
                (
                    entry.languages.as_slice(),
                    entry.graphics_drivers.as_slice(),
                )
            })
            .unwrap_or((&empty, &empty));
        let metadata = ManifestWriteMetadata {
            executable_name: &target.executable_name,
            supported_languages: languages,
            supported_graphics_drivers: graphics_drivers,
            install_kind: INSTALL_KIND_EXISTING_GAME,
            sideload_required: Some(target.sideload_required),
        };
        let manifest = crate::installed_manifest::write_staged_manifest_with_metadata(
            &staging,
            &stable_id,
            version_label,
            target.bootstrapper_dll.as_deref(),
            operation_id,
            "",
            &[],
            &metadata,
            Some(observer),
        )
        .map_err(|message| {
            existing_game_error(
                "existing_game_manifest_failed",
                format!("Could not write the imported build integrity record: {message}"),
                false,
            )
        })?;
        let installed_files = manifest.files.len();
        let installed_bytes = manifest.files.iter().map(|file| file.size).sum();
        if verify_installed(&staging, false).status != "ok" {
            return Err(existing_game_error(
                "existing_game_verification_failed",
                "The staged import did not pass integrity verification and was not committed.",
                true,
            ));
        }
        ensure_not_cancelled(observer)?;
        if final_directory.exists() {
            return Err(existing_game_error(
                "existing_game_destination_exists",
                "An installed folder for this build appeared during import; nothing was overwritten.",
                false,
            ));
        }
        let games = layout.games_dir();
        fs::create_dir_all(&games).map_err(|error| {
            existing_game_error(
                "existing_game_commit_failed",
                format!("Could not create the Games folder: {error}"),
                true,
            )
        })?;
        fs::rename(&staging, &final_directory).map_err(|error| {
            existing_game_error(
                "existing_game_commit_failed",
                format!("Could not commit the verified imported game: {error}"),
                true,
            )
        })?;
        observer.report(InstallProgress {
            phase: "committing",
            message: "Committed the verified imported game".to_owned(),
            bytes_done: None,
            bytes_total: None,
        });
        let manifest_sha256 = crate::runtime_provision::sha256_file(
            &final_directory.join(INSTALLED_MANIFEST_FILE),
        )
        .map_err(|error| {
            existing_game_error(
                "existing_game_commit_failed",
                format!("Imported game committed, but its manifest could not be hashed: {error}"),
                true,
            )
        })?;
        Ok(crate::user_install_import::UserInstallImportReceipt {
            operation_id: operation_id.to_owned(),
            catalog_id: stable_id,
            target_version: version_label.to_owned(),
            instance_directory: final_directory,
            executable_name: target.executable_name,
            bootstrapper_dll: target.bootstrapper_dll,
            install_kind: INSTALL_KIND_EXISTING_GAME,
            installed_files,
            installed_bytes,
            manifest_sha256,
        })
    })();
    cleanup_work_directory(root, &work_directory);
    result
}

struct ExistingGameJobObserver(Arc<JobHandle>);

impl InstallObserver for ExistingGameJobObserver {
    fn report(&self, progress: InstallProgress) {
        self.0.update(
            progress.phase,
            progress.message,
            progress.bytes_done,
            progress.bytes_total,
        );
    }

    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

async fn run_existing_game_import_job(
    root: PathBuf,
    matched_entry: Option<CatalogEntry>,
    source_dir: PathBuf,
    version_label: String,
    operation_id: String,
    handle: Arc<JobHandle>,
) -> Result<crate::user_install_import::UserInstallImportReceipt, SessionCommandError> {
    handle.update(
        "starting",
        "Checking the existing Warframe folder and cached setup tools",
        None,
        None,
    );
    let user_policy = policy().map_err(|error| {
        existing_game_error(
            "existing_game_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    let probe_source = source_dir.clone();
    let (executable_name, pe_file_timestamp) = tokio::task::spawn_blocking(move || {
        let executable_name = detect_source_executable(&probe_source)?;
        let timestamp = pe_file_timestamp_for_executable(&probe_source.join(executable_name));
        Ok::<_, SessionCommandError>((executable_name.to_owned(), timestamp))
    })
    .await
    .map_err(|error| {
        existing_game_error(
            "existing_game_worker_failed",
            format!("Checking the existing Warframe folder stopped unexpectedly: {error}"),
            true,
        )
    })??;
    let _target = resolve_existing_game_target(
        &version_label,
        &executable_name,
        matched_entry.as_ref(),
        pe_file_timestamp,
    )?;
    if let Some(entry) = matched_entry.as_ref()
        && let Some(runtime) = user_policy
            .special_runtime_for(&entry.stable_id, &entry.version_text)
            .map_err(|error| existing_game_error("existing_game_policy_invalid", error, false))?
        && runtime.archive.is_some()
    {
        download_special_runtime(&root, runtime, &handle).await?;
    }
    if handle.is_cancelled() {
        return Err(cancelled_import());
    }
    let worker_handle = handle.clone();
    tokio::task::spawn_blocking(move || {
        let policy = policy().map_err(|error| {
            existing_game_error(
                "existing_game_policy_invalid",
                format!("The user-installation policy is invalid: {error}"),
                false,
            )
        })?;
        let executable_name = detect_source_executable(&source_dir)?;
        let pe_file_timestamp = pe_file_timestamp_for_executable(&source_dir.join(executable_name));
        let target = resolve_existing_game_target(
            &version_label,
            executable_name,
            matched_entry.as_ref(),
            pe_file_timestamp,
        )?;
        let stable_id = matched_entry
            .as_ref()
            .map(|entry| entry.stable_id.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}{version_label}", manifest_catalog_id()));
        let context =
            build_import_context_for_target(&root, &stable_id, &version_label, policy, &target)?;
        let observer = ExistingGameJobObserver(worker_handle);
        execute_existing_game_import(
            &root,
            matched_entry.as_ref(),
            &source_dir,
            &version_label,
            &operation_id,
            &context,
            &observer,
            &CommandSideloadRunner,
        )
    })
    .await
    .map_err(|error| {
        existing_game_error(
            "existing_game_worker_failed",
            format!("The existing game import worker stopped unexpectedly: {error}"),
            true,
        )
    })?
}

/// Start a tracked, cancellable import of an existing Warframe folder. The
/// original folder is opened read-only; the verified copy becomes a managed
/// build under `Games\<version>`.
#[tauri::command]
pub async fn start_existing_game_import(
    source_dir: String,
    version_label: String,
    catalog_id: Option<String>,
    catalog: State<'_, Arc<CatalogService>>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "importing an existing game folder")?;
    let requested_version = version_label.trim().to_owned();
    validate_version_label(&requested_version)?;
    let catalog_view = catalog.current_view();
    let matched_entry = resolve_requested_catalog_entry(
        catalog_id.as_deref(),
        &requested_version,
        &catalog_view.entries,
    )?;
    let target_version = matched_entry
        .as_ref()
        .map(|entry| entry.version_text.clone())
        .unwrap_or(requested_version);
    validate_version_label(&target_version)?;
    let stable_id = matched_entry
        .as_ref()
        .map(|entry| entry.stable_id.clone())
        .unwrap_or_else(|| format!("{}{target_version}", manifest_catalog_id()));
    validate_manifest_catalog_id(&stable_id)?;
    let root = paths.root();
    let source_path = PathBuf::from(&source_dir);
    let instance_id = crate::layout::choose_build_folder_name(&root, &stable_id, &target_version)
        .map_err(|error| match error {
        crate::layout::BuildFolderNameError::AlreadyInstalled { .. } => existing_game_error(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ),
        other => existing_game_error("invalid_instance_id", other.to_string(), false),
    })?;
    if LauncherLayout::new(&root).game_dir(&instance_id).exists() {
        return Err(existing_game_error(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ));
    }
    let Some(job) =
        jobs.try_create_exclusive("userImport", &target_version, Some(&stable_id), false)
    else {
        return Err(existing_game_error(
            "jobs_busy",
            "Another preparation, installation, or maintenance operation is already running.",
            false,
        ));
    };
    job.configure_existing_game_import_messages();
    sessions.reap_exited_game().await;
    if sessions.is_occupied().await {
        jobs.rollback_create(&job);
        return Err(existing_game_error(
            "existing_game_session_active",
            "Stop the current OpenWF session before importing an existing Warframe folder.",
            false,
        ));
    }
    let runtime_check_root = root.clone();
    let runtime_ready = match tokio::task::spawn_blocking(move || {
        crate::runtime_manifest::verify_runtime(&runtime_check_root).is_ok()
    })
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(existing_game_error(
                "runtime_check_failed",
                format!("Checking the local runtime stopped unexpectedly: {error}"),
                true,
            ));
        }
    };
    if !runtime_ready {
        jobs.rollback_create(&job);
        return Err(existing_game_error(
            "runtime_not_ready",
            "Finish setting up OpenWF in Settings before importing an existing Warframe folder.",
            false,
        ));
    }
    let validation_root = root.clone();
    let validation_source = source_path.clone();
    let validation_version = target_version.clone();
    let validation_entry = matched_entry.clone();
    let validated = tokio::task::spawn_blocking(move || {
        let source = resolve_existing_game_source(&validation_root, &validation_source)?;
        resolve_existing_game_target(
            &validation_version,
            source.executable_name,
            validation_entry.as_ref(),
            source.pe_file_timestamp,
        )
        .map(|_| ())
    })
    .await;
    match validated {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            jobs.rollback_create(&job);
            return Err(error);
        }
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(existing_game_error(
                "existing_game_validation_failed",
                format!("Validating the existing Warframe folder stopped unexpectedly: {error}"),
                true,
            ));
        }
    }
    let operation_id = job.view().id;
    let worker = job.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = run_existing_game_import_job(
            root,
            matched_entry,
            source_path,
            target_version,
            operation_id,
            worker.clone(),
        )
        .await;
        match outcome {
            Ok(receipt) => {
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                worker.succeed(result, "Verified existing Warframe folder imported");
            }
            Err(error) if worker.is_cancelled() || error.code == "existing_game_cancelled" => {
                worker.finish_interrupted();
            }
            Err(error) => worker.fail(JobError {
                code: error.code,
                message: error.message,
                detail: error.detail,
                retryable: error.retryable,
            }),
        }
    });
    Ok(job.view())
}

#[cfg(test)]
mod tests {
    use super::{
        ExistingGameCandidate, execute_existing_game_import, inspect_existing_game_folder_in_root,
        resolve_existing_game_source,
    };
    use crate::installed_manifest::{INSTALL_KIND_EXISTING_GAME, load_manifest};
    use crate::user_install_import::{ImportToolInput, SideloadRunner, UserImportContext, policy};
    use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tempfile::tempdir;

    fn catalog_entry(stable_id: &str, version: &str, kind: CatalogKind) -> CatalogEntry {
        CatalogEntry {
            stable_id: stable_id.to_owned(),
            archive_id: stable_id
                .split_once(':')
                .map(|(_, id)| id)
                .unwrap_or(stable_id)
                .to_owned(),
            kind,
            build_label: None,
            version_label: version.to_owned(),
            version_text: version.to_owned(),
            version_relation: VersionRelation::Exact,
            title: format!("Synthetic {version}"),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: None,
            steam_manifest_id: None,
            mega_url: None,
            magnet_uri: None,
            languages: vec!["en".to_owned()],
            graphics_drivers: vec!["dx11".to_owned()],
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    fn catalog_entry_with_build_label(
        stable_id: &str,
        version: &str,
        kind: CatalogKind,
        build_label: &str,
    ) -> CatalogEntry {
        let mut entry = catalog_entry(stable_id, version, kind);
        entry.build_label = Some(build_label.to_owned());
        entry
    }

    fn pe_versions(
        fixed_file_version: Option<&str>,
        file_version: Option<&str>,
        product_version: Option<&str>,
    ) -> super::PeVersionInfo {
        super::PeVersionInfo {
            fixed_file_version: fixed_file_version.map(str::to_owned),
            file_version: file_version.map(str::to_owned),
            product_version: product_version.map(str::to_owned),
        }
    }

    fn write_game(root: &Path, executable: &str, marker: &[u8]) {
        fs::create_dir_all(root.join("Cache.Windows")).unwrap();
        fs::create_dir_all(root.join("payload")).unwrap();
        fs::write(root.join(executable), marker).unwrap();
        fs::write(root.join("Cache.Windows").join("cache.bin"), b"cache-bytes").unwrap();
        fs::write(root.join("payload").join("data.bin"), b"payload-bytes").unwrap();
    }

    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut pending = vec![root.to_path_buf()];
        let mut snapshot = BTreeMap::new();
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.file_type().is_dir() {
                    pending.push(path);
                } else if metadata.file_type().is_file() {
                    let relative = path.strip_prefix(root).unwrap().to_path_buf();
                    snapshot.insert(relative, fs::read(&path).unwrap());
                }
            }
        }
        snapshot
    }

    fn tool(path: &Path, bytes: &[u8]) -> ImportToolInput {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        ImportToolInput {
            source: path.to_path_buf(),
            expected_sha256: format!("{:x}", sha2::Sha256::digest(bytes)),
            expected_size: Some(bytes.len() as u64),
        }
    }

    use sha2::Digest as _;

    struct RecordingSideloadRunner {
        calls: RefCell<Vec<PathBuf>>,
    }

    impl SideloadRunner for RecordingSideloadRunner {
        fn transform(&self, _executable: &Path, target: &Path) -> Result<(), String> {
            self.calls.borrow_mut().push(target.to_path_buf());
            let mut bytes = fs::read(target).map_err(|error| error.to_string())?;
            bytes.extend_from_slice(b":sideloadified");
            fs::write(target, bytes).map_err(|error| error.to_string())
        }
    }

    fn context(root: &Path) -> UserImportContext<'static> {
        UserImportContext {
            policy: policy().unwrap(),
            bootstrapper: Some(tool(
                &root.join("OpenWF-Core/Bootstrapper/dwmapi.dll"),
                b"synthetic bootstrapper",
            )),
            sideloadify: Some(tool(
                &root.join("OpenWF-Core/Sideloadify.exe"),
                b"synthetic sideloadify",
            )),
            seven_zip: None,
            hotfix: None,
        }
    }

    fn create_junction(link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
    }

    #[test]
    fn inspection_detects_direct_folder_version_architecture_size_and_catalog_match() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let game = temp.path().join("Warframe 44.1.4.1");
        write_game(&game, "Warframe.x64.exe", b"x64-game");
        let entries = vec![catalog_entry(
            "patch:44.1.4.1",
            "44.1.4.1",
            CatalogKind::UpdatePatch,
        )];
        let candidates = inspect_existing_game_folder_in_root(&launcher, &game, &entries).unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.source_dir, game.to_string_lossy());
        assert_eq!(candidate.relative_label, ".");
        assert_eq!(candidate.executable_name, "Warframe.x64.exe");
        assert_eq!(candidate.architecture, "x64");
        assert_eq!(
            candidate.size_bytes,
            (b"x64-game".len() + b"cache-bytes".len() + b"payload-bytes".len()) as u64
        );
        assert_eq!(candidate.detected_version, "44.1.4.1");
        assert_eq!(
            candidate.matched_catalog_id.as_deref(),
            Some("patch:44.1.4.1")
        );

        let x86 = temp.path().join("old-manual");
        write_game(&x86, "Warframe.exe", b"x86-game");
        let candidates = inspect_existing_game_folder_in_root(&launcher, &x86, &entries).unwrap();
        assert_eq!(candidates[0].executable_name, "Warframe.exe");
        assert_eq!(candidates[0].architecture, "x86");
    }

    #[test]
    fn inspection_scans_nested_builds_skips_links_node_modules_and_excess_depth() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let picked = temp.path().join("picked");
        let old = picked.join("old 43.5.4");
        let nested = picked.join("nested").join("deeper").join("new 45.0.0");
        write_game(&old, "Warframe.x64.exe", b"old");
        write_game(&nested, "Warframe.exe", b"new");
        write_game(
            &picked.join("node_modules").join("fake"),
            "Warframe.x64.exe",
            b"ignored",
        );
        write_game(
            &picked.join("a").join("b").join("c").join("d").join("e"),
            "Warframe.x64.exe",
            b"too-deep",
        );
        let outside_target = temp.path().join("linked-target");
        write_game(&outside_target, "Warframe.x64.exe", b"linked");
        let junction = picked.join("linked");
        create_junction(&junction, &outside_target);
        let entries = vec![
            catalog_entry("patch:43.5.4", "43.5.4", CatalogKind::UpdatePatch),
            catalog_entry("user:45.0.0", "45.0.0", CatalogKind::UserInstallation),
        ];
        let candidates =
            inspect_existing_game_folder_in_root(&launcher, &picked, &entries).unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].relative_label, r"nested\deeper\new 45.0.0");
        assert_eq!(candidates[0].architecture, "x86");
        assert_eq!(candidates[0].detected_version, "45.0.0");
        assert_eq!(
            candidates[0].matched_catalog_id.as_deref(),
            Some("user:45.0.0")
        );
        assert_eq!(candidates[1].relative_label, r"old 43.5.4");
        assert_eq!(candidates[1].architecture, "x64");
        assert_eq!(candidates[1].detected_version, "43.5.4");
        assert_eq!(
            candidates[1].matched_catalog_id.as_deref(),
            Some("patch:43.5.4")
        );
        fs::remove_dir(&junction).unwrap();
    }

    #[test]
    fn inspection_uses_existing_manifest_and_reports_clear_zero_candidate_error() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let manual = temp.path().join("manual").join("custom-folder");
        fs::create_dir_all(&manual).unwrap();
        fs::write(manual.join("Warframe.x64.exe"), b"exe").unwrap();
        fs::write(
            manual.join("openwf-installed-manifest.json"),
            br#"{"targetVersion":"43.5.4","catalogId":"patch:43.5.4"}"#,
        )
        .unwrap();
        let entries = vec![
            catalog_entry("patch:43.5.4", "43.5.4", CatalogKind::UpdatePatch),
            catalog_entry("steam:99", "43.5.4", CatalogKind::SteamRelease),
        ];
        let candidates = inspect_existing_game_folder_in_root(
            &launcher,
            temp.path().join("manual").as_path(),
            &entries,
        )
        .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].detected_version, "43.5.4");
        assert_eq!(
            candidates[0].matched_catalog_id.as_deref(),
            Some("patch:43.5.4")
        );

        let empty = temp.path().join("empty");
        fs::create_dir_all(empty.join("docs")).unwrap();
        fs::write(empty.join("docs").join("readme.txt"), b"not a game").unwrap();
        let error = inspect_existing_game_folder_in_root(&launcher, &empty, &entries)
            .expect_err("no build must fail clearly");
        assert_eq!(error.code, "existing_game_not_found");
    }

    #[test]
    fn inspection_refuses_reparse_roots_and_launcher_internal_folders() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        for protected in ["Games", "OpenWF-Core", "Launcher"] {
            let folder = launcher.join(protected).join("game");
            write_game(&folder, "Warframe.x64.exe", b"exe");
            let error = inspect_existing_game_folder_in_root(&launcher, &folder, &[])
                .expect_err("managed launcher folder must be refused");
            assert_eq!(error.code, "existing_game_source_protected", "{protected}");
        }
        let real = temp.path().join("real-game");
        write_game(&real, "Warframe.x64.exe", b"exe");
        let link = temp.path().join("linked-game");
        create_junction(&link, &real);
        let error =
            inspect_existing_game_folder_in_root(&launcher, &link, &[]).expect_err("reparse root");
        assert_eq!(error.code, "existing_game_source_reparse");
        fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn inspection_and_import_refuse_sources_containing_the_launcher_root() {
        let temp = tempdir().unwrap();
        let wrapper = temp.path().join("wrapper");
        let launcher = wrapper.join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        fs::write(wrapper.join("Warframe.x64.exe"), b"exe").unwrap();

        let error = inspect_existing_game_folder_in_root(&launcher, &wrapper, &[])
            .expect_err("a source containing the launcher root must be refused");
        assert_eq!(error.code, "existing_game_source_protected");
        let error = resolve_existing_game_source(&launcher, &wrapper)
            .expect_err("source resolution must refuse an ancestor of the launcher root");
        assert_eq!(error.code, "existing_game_source_protected");

        let import_context = context(&launcher);
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
        };
        let error = execute_existing_game_import(
            &launcher,
            None,
            &wrapper,
            "44.1.4.1",
            "ancestor-op-1",
            &import_context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect_err("import must refuse an ancestor of the launcher root");
        assert_eq!(error.code, "existing_game_source_protected");
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn existing_game_import_copies_without_source_changes_links_catalog_and_writes_manifest() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let source = temp.path().join("standalone").join("Warframe 44.1.4.1");
        write_game(&source, "Warframe.x64.exe", b"existing-game");
        let before = snapshot_tree(&source);
        let entry = catalog_entry("patch:44.1.4.1", "44.1.4.1", CatalogKind::UpdatePatch);
        let context = context(&launcher);
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
        };
        let receipt = execute_existing_game_import(
            &launcher,
            Some(&entry),
            &source,
            "44.1.4.1",
            "existing-op-1",
            &context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect("existing folder imports");
        assert_eq!(receipt.catalog_id, "patch:44.1.4.1");
        assert_eq!(receipt.target_version, "44.1.4.1");
        assert_eq!(receipt.executable_name, "Warframe.x64.exe");
        assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(receipt.install_kind, INSTALL_KIND_EXISTING_GAME);
        assert_eq!(runner.calls.borrow().len(), 1);
        let instance = &receipt.instance_directory;
        assert_eq!(
            instance.file_name().and_then(|name| name.to_str()),
            Some("44.1.4.1")
        );
        assert_eq!(
            fs::read(instance.join("Warframe.x64.exe")).unwrap(),
            b"existing-game:sideloadified"
        );
        assert_eq!(
            fs::read(instance.join("dwmapi.dll")).unwrap(),
            b"synthetic bootstrapper"
        );
        assert_eq!(
            fs::read(instance.join("Cache.Windows").join("cache.bin")).unwrap(),
            b"cache-bytes"
        );
        let manifest = load_manifest(instance).expect("manifest is valid");
        assert_eq!(manifest.catalog_id, "patch:44.1.4.1");
        assert_eq!(manifest.target_version, "44.1.4.1");
        assert_eq!(manifest.executable_name, "Warframe.x64.exe");
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert!(manifest.sideload_required);
        assert_eq!(manifest.install_kind, INSTALL_KIND_EXISTING_GAME);
        assert_eq!(manifest.supported_languages, vec!["en".to_owned()]);
        assert!(
            manifest
                .files
                .iter()
                .all(|file| !file.path.starts_with("Cache.Windows/"))
        );
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.path == "payload/data.bin")
        );
        assert_eq!(snapshot_tree(&source), before, "source stays untouched");
        assert!(!launcher.join("Launcher/work/installs").exists());
        assert!(
            crate::layout::installed_build_folder_for_catalog(&launcher, "patch:44.1.4.1")
                .as_deref()
                == Some("44.1.4.1")
        );
    }

    #[test]
    fn unknown_version_import_defaults_to_dwmapi_sideload_and_custom_catalog_identifier() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let source = temp.path().join("standalone");
        write_game(&source, "Warframe.x64.exe", b"unknown-modern");
        let context = context(&launcher);
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
        };
        let receipt = execute_existing_game_import(
            &launcher,
            None,
            &source,
            "prototype-build",
            "existing-op-custom",
            &context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect("unknown modern build imports");
        assert_eq!(receipt.catalog_id, "custom:prototype-build");
        assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        let manifest = load_manifest(&receipt.instance_directory).expect("custom manifest valid");
        assert_eq!(manifest.catalog_id, "custom:prototype-build");
        assert_eq!(manifest.install_kind, INSTALL_KIND_EXISTING_GAME);
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert!(manifest.sideload_required);
        assert_eq!(
            receipt
                .instance_directory
                .file_name()
                .and_then(|name| name.to_str()),
            Some("prototype-build")
        );
        assert_eq!(runner.calls.borrow().len(), 1);
    }

    #[test]
    fn existing_game_import_rejects_junctions_without_creating_work_or_destination() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let source = temp.path().join("linked-source");
        write_game(&source, "Warframe.x64.exe", b"source");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"must stay").unwrap();
        let junction = source.join("payload").join("linked");
        create_junction(&junction, &outside);
        let context = context(&launcher);
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
        };
        let error = execute_existing_game_import(
            &launcher,
            None,
            &source,
            "44.1.4.1",
            "existing-op-reparse",
            &context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect_err("junction must be rejected");
        assert_eq!(error.code, "existing_game_source_reparse");
        assert!(!launcher.join("Games").exists());
        assert!(!launcher.join("Launcher/work").exists());
        assert!(runner.calls.borrow().is_empty());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"must stay");
        assert_eq!(
            fs::read(source.join("Warframe.x64.exe")).unwrap(),
            b"source"
        );
        fs::remove_dir(&junction).unwrap();
    }

    #[test]
    fn pe_file_version_timestamp_matches_catalog_build_label_and_uses_legacy_capabilities() {
        let entry = catalog_entry_with_build_label(
            "steam:6636116079410913663",
            "15.0.0",
            CatalogKind::SteamRelease,
            "2014.10.24.08.30",
        );
        let pe = pe_versions(None, Some("2014.10.24.8"), None);
        let (detected, matched) = super::detect_game_version_from_hints(
            None,
            None,
            None,
            &pe,
            std::slice::from_ref(&entry),
        );
        assert_eq!(detected, "15.0.0");
        assert_eq!(matched.as_deref(), Some("steam:6636116079410913663"));
        let timestamp = super::parse_build_timestamp("2014.10.24.8").unwrap();
        let target = super::resolve_existing_game_target(
            &detected,
            "Warframe.x64.exe",
            Some(&entry),
            Some(timestamp),
        )
        .expect("matched legacy build has a target");
        assert_eq!(target.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(!target.sideload_required);
    }

    #[test]
    fn pe_timestamp_matching_prefers_exact_hour_then_date_and_catalog_kind_order() {
        let exact = catalog_entry_with_build_label(
            "patch:exact",
            "15.0.1",
            CatalogKind::UpdatePatch,
            "2014.10.24.08.30",
        );
        let other_hour = catalog_entry_with_build_label(
            "patch:other",
            "15.0.2",
            CatalogKind::UpdatePatch,
            "2014.10.24.09.30",
        );
        let steam_date = catalog_entry_with_build_label(
            "steam:aaa",
            "15.0.3",
            CatalogKind::SteamRelease,
            "2014.10.24.17.15",
        );
        let steam_same_hour = catalog_entry_with_build_label(
            "steam:zzz",
            "15.0.4",
            CatalogKind::SteamRelease,
            "2014.10.24.08.45",
        );
        let entries = vec![exact, other_hour, steam_date, steam_same_hour];
        let hour_match = super::find_catalog_match_by_timestamp(
            super::parse_build_timestamp("2014.10.24.8").unwrap(),
            &entries,
        )
        .unwrap();
        assert_eq!(hour_match.stable_id, "steam:zzz");
        let date_only = super::find_catalog_match_by_timestamp(
            super::parse_build_timestamp("2014.10.24.23.00").unwrap(),
            &entries,
        )
        .unwrap();
        assert_eq!(date_only.stable_id, "steam:aaa");
    }

    #[test]
    fn unmatched_pre_2024_pe_timestamp_falls_back_to_wtsapi_without_sideload() {
        let timestamp = super::parse_build_timestamp("2015.03.19.12").unwrap();
        for label in ["2015.03.19.12", "2015.03.19", "prototype-build"] {
            let target = super::resolve_existing_game_target(
                label,
                "Warframe.x64.exe",
                None,
                Some(timestamp),
            )
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(
                target.bootstrapper_dll.as_deref(),
                Some("wtsapi32.dll"),
                "{label}"
            );
            assert!(!target.sideload_required, "{label}");
        }
        let pe = pe_versions(None, Some("2015.03.19.12"), None);
        let (detected, matched) = super::detect_game_version_from_hints(None, None, None, &pe, &[]);
        assert_eq!(detected, "2015.03.19.12");
        assert!(matched.is_none());
        let label_only =
            super::resolve_existing_game_target("2015.03.19.12", "Warframe.x64.exe", None, None)
                .unwrap();
        assert_eq!(label_only.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(!label_only.sideload_required);
    }

    #[test]
    fn unmatched_modern_pe_timestamp_or_numeric_version_uses_dwmapi_and_sideload() {
        let modern_timestamp = super::parse_build_timestamp("2025.03.19.12").unwrap();
        let modern = super::resolve_existing_game_target(
            "2025.03.19.12",
            "Warframe.x64.exe",
            None,
            Some(modern_timestamp),
        )
        .unwrap();
        assert_eq!(modern.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert!(modern.sideload_required);

        let legacy_timestamp = super::parse_build_timestamp("2015.03.19.12").unwrap();
        let numeric = super::resolve_existing_game_target(
            "43.5.4",
            "Warframe.x64.exe",
            None,
            Some(legacy_timestamp),
        )
        .unwrap();
        assert_eq!(numeric.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert!(numeric.sideload_required);

        let legacy =
            super::resolve_existing_game_target("15.0.0", "Warframe.x64.exe", None, None).unwrap();
        assert_eq!(legacy.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(!legacy.sideload_required);
    }

    #[test]
    fn omitted_catalog_id_resolves_user_entered_version_text_to_catalog_capabilities() {
        let entry = catalog_entry_with_build_label(
            "steam:6636116079410913663",
            "15.0.0",
            CatalogKind::SteamRelease,
            "2014.10.24.08.30",
        );
        let resolved =
            super::resolve_requested_catalog_entry(None, "15.0.0", std::slice::from_ref(&entry))
                .expect("catalog lookup succeeds")
                .expect("version text resolves a catalog entry");
        assert_eq!(resolved.stable_id, "steam:6636116079410913663");
        let target = super::resolve_existing_game_target(
            "15.0.0",
            "Warframe.x64.exe",
            Some(&resolved),
            Some(super::parse_build_timestamp("2014.10.24.8").unwrap()),
        )
        .unwrap();
        assert_eq!(target.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(!target.sideload_required);

        let error = super::resolve_requested_catalog_entry(
            Some("steam:6636116079410913663"),
            "44.1.4.1",
            std::slice::from_ref(&entry),
        )
        .expect_err("mismatched explicit catalog id must fail");
        assert_eq!(error.code, "existing_game_catalog_mismatch");
    }

    #[test]
    fn build_label_timestamp_parsing_handles_archive_suffixes_and_all_precision_forms() {
        let with_hash = super::parse_build_timestamp("2026.10.28.09.54/8e7").unwrap();
        assert_eq!(
            (
                with_hash.year,
                with_hash.month,
                with_hash.day,
                with_hash.hour,
                with_hash.minute,
            ),
            (2026, 10, 28, 9, Some(54))
        );
        let trailing_slash = super::parse_build_timestamp("2013.01.04.10.41/").unwrap();
        assert_eq!(
            (
                trailing_slash.year,
                trailing_slash.month,
                trailing_slash.day,
                trailing_slash.hour,
                trailing_slash.minute,
            ),
            (2013, 1, 4, 10, Some(41))
        );
        let unsuffixed = super::parse_build_timestamp("2014.10.24.08.24").unwrap();
        assert_eq!(
            (
                unsuffixed.year,
                unsuffixed.month,
                unsuffixed.day,
                unsuffixed.hour,
                unsuffixed.minute,
            ),
            (2014, 10, 24, 8, Some(24))
        );
        let four_part = super::parse_build_timestamp("2026.10.28.9").unwrap();
        assert_eq!(
            (
                four_part.year,
                four_part.month,
                four_part.day,
                four_part.hour,
                four_part.minute,
            ),
            (2026, 10, 28, 9, None)
        );
        let leading_zeros = super::parse_build_timestamp("2014.01.04.08.09/AbC").unwrap();
        assert_eq!(
            (
                leading_zeros.year,
                leading_zeros.month,
                leading_zeros.day,
                leading_zeros.hour,
                leading_zeros.minute,
            ),
            (2014, 1, 4, 8, Some(9))
        );
        let unpadded = super::parse_build_timestamp("2014.1.4.8/AbC").unwrap();
        assert_eq!(
            (
                unpadded.year,
                unpadded.month,
                unpadded.day,
                unpadded.hour,
                unpadded.minute,
            ),
            (2014, 1, 4, 8, None)
        );
        assert!(super::parse_build_timestamp("not-a-build").is_none());
        assert!(super::parse_build_timestamp("2026.10.28.09.60/8e7").is_none());
    }

    #[test]
    fn every_bundled_catalog_build_label_parses() {
        let snapshot: openwf_core::catalog::CatalogSnapshot =
            serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
                .expect("bundled seed catalog must deserialize");
        let mut parsed = 0_usize;
        for entry in &snapshot.entries {
            let Some(label) = entry.build_label.as_deref() else {
                continue;
            };
            let timestamp = super::parse_build_timestamp(label).unwrap_or_else(|| {
                panic!("build_label {label:?} for {} must parse", entry.stable_id)
            });
            let numeric = label.trim().split('/').next().unwrap_or("");
            assert_eq!(
                timestamp.minute.is_some(),
                numeric.split('.').count() == 5,
                "unexpected minute precision for build_label {label:?}"
            );
            parsed += 1;
        }
        assert!(
            parsed >= 200,
            "expected bundled archive build labels, parsed {parsed}"
        );
    }

    #[test]
    fn slash_suffixed_build_label_matches_fixed_and_exact_minute_string_versions() {
        let entry = catalog_entry_with_build_label(
            "patch:44.1.4.1",
            "44.1.4.1",
            CatalogKind::UpdatePatch,
            "2026.10.28.09.54/8e7",
        );
        let entries = std::slice::from_ref(&entry);
        let both = pe_versions(Some("2026.10.28.9"), Some("2026.10.28.09.54"), None);
        let (detected, matched) =
            super::detect_game_version_from_hints(None, None, None, &both, entries);
        assert_eq!(detected, "44.1.4.1");
        assert_eq!(matched.as_deref(), Some("patch:44.1.4.1"));

        let fixed_only = pe_versions(Some("2026.10.28.9"), None, None);
        let (detected, matched) =
            super::detect_game_version_from_hints(None, None, None, &fixed_only, entries);
        assert_eq!(detected, "44.1.4.1");
        assert_eq!(matched.as_deref(), Some("patch:44.1.4.1"));

        let string_only = pe_versions(None, Some("2026.10.28.09.54"), None);
        let (detected, matched) =
            super::detect_game_version_from_hints(None, None, None, &string_only, entries);
        assert_eq!(detected, "44.1.4.1");
        assert_eq!(matched.as_deref(), Some("patch:44.1.4.1"));
    }

    #[test]
    fn string_file_version_minute_distinguishes_same_hour_catalog_builds() {
        let earlier = catalog_entry_with_build_label(
            "patch:a-earlier",
            "44.1.3",
            CatalogKind::UpdatePatch,
            "2026.10.28.09.12/rZO",
        );
        let later = catalog_entry_with_build_label(
            "patch:z-later",
            "44.1.4.1",
            CatalogKind::UpdatePatch,
            "2026.10.28.09.54/8e7",
        );
        let entries = [earlier, later];
        let with_minute = pe_versions(Some("2026.10.28.9"), Some("2026.10.28.09.54"), None);
        let (detected, matched) =
            super::detect_game_version_from_hints(None, None, None, &with_minute, &entries);
        assert_eq!(detected, "44.1.4.1");
        assert_eq!(matched.as_deref(), Some("patch:z-later"));

        let fixed_only = pe_versions(Some("2026.10.28.9"), None, None);
        let (detected, matched) =
            super::detect_game_version_from_hints(None, None, None, &fixed_only, &entries);
        assert_eq!(detected, "44.1.3");
        assert_eq!(matched.as_deref(), Some("patch:a-earlier"));
    }

    #[test]
    fn legacy_trailing_slash_and_unsuffixed_build_labels_match_pe_versions() {
        let trailing = catalog_entry_with_build_label(
            "patch:13.0.0",
            "13.0.0",
            CatalogKind::UpdatePatch,
            "2013.01.04.10.41/",
        );
        let pe = pe_versions(Some("2013.01.04.10"), None, None);
        let (detected, matched) = super::detect_game_version_from_hints(
            None,
            None,
            None,
            &pe,
            std::slice::from_ref(&trailing),
        );
        assert_eq!(detected, "13.0.0");
        assert_eq!(matched.as_deref(), Some("patch:13.0.0"));

        let unsuffixed = catalog_entry_with_build_label(
            "steam:6636116079410913663",
            "15.0.0",
            CatalogKind::SteamRelease,
            "2014.10.24.08.24",
        );
        let pe = pe_versions(Some("2014.10.24.8"), Some("2014.10.24.08.24"), None);
        let (detected, matched) = super::detect_game_version_from_hints(
            None,
            None,
            None,
            &pe,
            std::slice::from_ref(&unsuffixed),
        );
        assert_eq!(detected, "15.0.0");
        assert_eq!(matched.as_deref(), Some("steam:6636116079410913663"));
    }

    #[test]
    fn exact_minute_matches_prefer_steam_then_update_patch_then_user_then_cafe() {
        let entries = vec![
            catalog_entry_with_build_label(
                "cafe:1",
                "44.1.0",
                CatalogKind::CafeRelease,
                "2026.10.28.09.54/x",
            ),
            catalog_entry_with_build_label(
                "user:1",
                "44.1.1",
                CatalogKind::UserInstallation,
                "2026.10.28.09.54/x",
            ),
            catalog_entry_with_build_label(
                "patch:1",
                "44.1.2",
                CatalogKind::UpdatePatch,
                "2026.10.28.09.54/x",
            ),
            catalog_entry_with_build_label(
                "steam:1",
                "44.1.3",
                CatalogKind::SteamRelease,
                "2026.10.28.09.54/x",
            ),
        ];
        let timestamp = super::parse_build_timestamp("2026.10.28.09.54/8e7").unwrap();
        assert_eq!(
            super::find_catalog_match_by_timestamp(timestamp, &entries)
                .unwrap()
                .stable_id,
            "steam:1"
        );
        assert_eq!(
            super::find_catalog_match_by_timestamp(timestamp, &entries[..3])
                .unwrap()
                .stable_id,
            "patch:1"
        );
        assert_eq!(
            super::find_catalog_match_by_timestamp(timestamp, &entries[..2])
                .unwrap()
                .stable_id,
            "user:1"
        );
        assert_eq!(
            super::find_catalog_match_by_timestamp(timestamp, &entries[..1])
                .unwrap()
                .stable_id,
            "cafe:1"
        );
    }

    #[test]
    fn version_token_extraction_handles_folder_names_and_pe_style_strings() {
        assert_eq!(
            super::extract_version_token("Warframe 44.1.4.1 (live)"),
            Some("44.1.4.1".to_owned())
        );
        assert_eq!(super::extract_version_token("Warframe.x64.exe"), None);
        assert_eq!(
            super::normalize_pe_version_text("43, 5, 4, 0"),
            Some("43.5.4.0".to_owned())
        );
        assert_eq!(
            super::normalize_pe_version_text("2026.10.28.09.54"),
            Some("2026.10.28.09.54".to_owned())
        );
        assert_eq!(
            super::normalize_pe_version_text("2026, 10, 28, 9, 54"),
            Some("2026.10.28.9.54".to_owned())
        );
        assert_eq!(
            super::normalize_pe_version_text("2026.10.28.09.54/8e7"),
            Some("2026.10.28.09.54".to_owned())
        );
        assert!(super::versions_match("44.1.4", "44.1.4.0"));
        assert!(super::versions_match("0043.5.4", "43.5.4"));
        assert!(!super::versions_match("43.5.4", "44.1.4.1"));
    }

    #[allow(dead_code)]
    fn _candidate_type_is_serializable(candidate: ExistingGameCandidate) -> String {
        serde_json::to_string(&candidate).unwrap()
    }
}
