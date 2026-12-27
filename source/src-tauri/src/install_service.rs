//! Verified staging of update-patch and Steam-release plans from cached inputs.
//!
//! Update patches extract only the requested version root and overlay it on a
//! fresh Steam base. Direct Steam releases copy the base without a patch
//! archive. Both then apply Sideloadify only when the target capability
//! requires it, install the version-appropriate Bootstrapper filename, verify
//! the output, record its manifest, and only then commit the instance directory.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use openwf_core::operations::{
    OperationError, OperationJournal, OperationKind, OperationPhase, OperationRecord,
};
use openwf_core::recipes::{BootstrapperDll, capabilities_for_game_version};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::CREATE_NO_WINDOW;
use crate::catalog_identity::catalog_storage_id;
use crate::disk_space::{DiskSpaceShortfall, available_bytes};
use crate::generic_install::{
    PatchMethod, RuntimePatchSpec, extract_outer_wim_container, inspect_directory_archive,
    inspect_wim_archive, inspect_wim_container_listing, list_outer_wim_archive,
};
use crate::layout::LauncherLayout;
use crate::legacy_fixes::{CachedLegacyFix, PlannedLegacyFix};

const GAME_EXECUTABLE: &str = "Warframe.x64.exe";
pub const INSTALL_PLAN_SCHEMA_VERSION: u32 = 1;
pub(crate) const INSTALL_SAFETY_HEADROOM_BYTES: u64 = 5_000_000_000;
const COPY_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const COPY_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Cache descriptor written by the future acquisition stage. Paths are
/// relative to `<launcher root>/cache`; the web view never supplies paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PayloadExtractor {
    #[default]
    Directory7z,
    Wim7z,
    /// The clean Steam base, optionally transformed, with no patch archive.
    SteamBase,
}

fn default_bootstrapper_dll() -> Option<String> {
    Some(BootstrapperDll::Dwmapi.file_name().to_owned())
}

fn is_supported_bootstrapper_dll(value: &str) -> bool {
    value == BootstrapperDll::Dwmapi.file_name() || value == BootstrapperDll::Wtsapi32.file_name()
}

/// Serialized install descriptor. New fields are additive so M2 schema-1 plans
/// still deserialize. In M2 `bootstrapperDll` held the cached source path; the
/// legacy wire value is migrated to `bootstrapperSource` with the historical
/// `dwmapi.dll` installed filename.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstallPlan {
    pub schema_version: u32,
    /// Stable catalog row identity. Empty only in legacy plan files.
    #[serde(default)]
    pub catalog_id: String,
    pub target_version: String,
    /// Actual filename installed beside the game executable.
    #[serde(default = "default_bootstrapper_dll")]
    pub bootstrapper_dll: Option<String>,
    /// Cache-relative path to the pinned Bootstrapper binary.
    #[serde(default)]
    pub bootstrapper_source: Option<String>,
    pub base_directory: String,
    #[serde(default)]
    pub patch_archive: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
    #[serde(default)]
    pub seven_zip_executable: Option<String>,
    #[serde(default)]
    pub sideloadify_executable: Option<String>,
    #[serde(default)]
    pub sideloadify_sha256: Option<String>,
    #[serde(default)]
    pub bootstrapper_sha256: Option<String>,
    pub patched_executable_sha256: String,
    pub sideloadified_executable_sha256: String,
    /// Older schema-1 plans omit these fields and remain directory-7z plans.
    #[serde(default)]
    pub payload_extractor: PayloadExtractor,
    #[serde(default)]
    pub wimlib_executable: Option<String>,
    #[serde(default)]
    pub wimlib_sha256: Option<String>,
    /// Optional transferred outer WIM extracted and verified during prepare,
    /// relative to the launcher cache. Reused across plans and removed only
    /// after a successful commit when unshared and cache cleanup is enabled.
    #[serde(default)]
    pub cached_wim_container: Option<String>,
    #[serde(default)]
    pub cached_wim_sha256: Option<String>,
    /// File-affecting historical fixes to verify and overlay after base/patch
    /// assembly. Empty for ordinary dynamic rows and older plans.
    #[serde(default)]
    pub legacy_fixes: Vec<PlannedLegacyFix>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InstallPlanWire {
    schema_version: u32,
    #[serde(default)]
    catalog_id: String,
    target_version: String,
    base_directory: String,
    #[serde(default)]
    patch_archive: Option<String>,
    #[serde(default)]
    archive_sha256: Option<String>,
    #[serde(default)]
    seven_zip_executable: Option<String>,
    #[serde(default)]
    sideloadify_executable: Option<String>,
    #[serde(default)]
    sideloadify_sha256: Option<String>,
    #[serde(default)]
    bootstrapper_dll: Option<String>,
    #[serde(default)]
    bootstrapper_source: Option<String>,
    #[serde(default)]
    bootstrapper_sha256: Option<String>,
    patched_executable_sha256: String,
    sideloadified_executable_sha256: String,
    #[serde(default)]
    payload_extractor: PayloadExtractor,
    #[serde(default)]
    wimlib_executable: Option<String>,
    #[serde(default)]
    wimlib_sha256: Option<String>,
    #[serde(default)]
    cached_wim_container: Option<String>,
    #[serde(default)]
    cached_wim_sha256: Option<String>,
    #[serde(default)]
    legacy_fixes: Vec<PlannedLegacyFix>,
}

impl<'de> Deserialize<'de> for InstallPlan {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = InstallPlanWire::deserialize(deserializer)?;
        let (bootstrapper_dll, bootstrapper_source) =
            match (wire.bootstrapper_source, wire.bootstrapper_dll) {
                (Some(source), Some(dll)) if is_supported_bootstrapper_dll(&dll) => {
                    (Some(dll), Some(source))
                }
                (Some(source), None) => (default_bootstrapper_dll(), Some(source)),
                (None, Some(dll)) if is_supported_bootstrapper_dll(&dll) => (Some(dll), None),
                (None, Some(legacy_source))
                    if legacy_source.contains(['\\', '/'])
                        && crate::toolchain::is_safe_relative_path(&legacy_source) =>
                {
                    (default_bootstrapper_dll(), Some(legacy_source))
                }
                // A new no-Bootstrapper plan serializes both fields as null.
                // Older plans that omitted both were already incomplete and
                // rejected by validate() for the missing source.
                (None, None) => (None, None),
                (_, Some(value)) => {
                    return Err(serde::de::Error::custom(format!(
                        "unsupported bootstrapperDll value {value:?}"
                    )));
                }
            };
        Ok(Self {
            schema_version: wire.schema_version,
            catalog_id: wire.catalog_id,
            target_version: wire.target_version,
            bootstrapper_dll,
            bootstrapper_source,
            base_directory: wire.base_directory,
            patch_archive: wire.patch_archive,
            archive_sha256: wire.archive_sha256,
            seven_zip_executable: wire.seven_zip_executable,
            sideloadify_executable: wire.sideloadify_executable,
            sideloadify_sha256: wire.sideloadify_sha256,
            bootstrapper_sha256: wire.bootstrapper_sha256,
            patched_executable_sha256: wire.patched_executable_sha256,
            sideloadified_executable_sha256: wire.sideloadified_executable_sha256,
            payload_extractor: wire.payload_extractor,
            wimlib_executable: wire.wimlib_executable,
            wimlib_sha256: wire.wimlib_sha256,
            cached_wim_container: wire.cached_wim_container,
            cached_wim_sha256: wire.cached_wim_sha256,
            legacy_fixes: wire.legacy_fixes,
        })
    }
}

impl InstallPlan {
    /// Validate capability consistency and required inputs for a prepared plan.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.schema_version != INSTALL_PLAN_SCHEMA_VERSION {
            return Err(format!(
                "unsupported install plan schema {}",
                self.schema_version
            ));
        }
        if self.catalog_id.is_empty() {
            return Err("install plan has no stable catalog identifier".to_owned());
        }
        catalog_storage_id(&self.catalog_id)?;
        if self.target_version.is_empty() {
            return Err("install plan has no target game version".to_owned());
        }
        let expected_dll =
            crate::legacy_fixes::required_bootstrapper_dll(&self.catalog_id, &self.target_version)?;
        if self.bootstrapper_dll != expected_dll {
            return Err(format!(
                "plan Bootstrapper {:?} does not match target requirement {expected_dll:?}",
                self.bootstrapper_dll
            ));
        }
        let capabilities = capabilities_for_game_version(&self.target_version);
        let sideload_required = capabilities.sideload_required == Some(true);
        if sideload_required {
            if self.sideloadify_executable.is_none() || self.sideloadify_sha256.is_none() {
                return Err("plan requires Sideloadify but does not pin its executable".to_owned());
            }
        } else if self.sideloadify_executable.is_some() || self.sideloadify_sha256.is_some() {
            return Err(
                "plan pins Sideloadify for a target that does not require the transform".to_owned(),
            );
        }
        match (
            self.bootstrapper_dll.as_ref(),
            &self.bootstrapper_source,
            &self.bootstrapper_sha256,
        ) {
            (Some(_), Some(source), Some(digest)) => {
                if source.is_empty()
                    || digest.len() != 64
                    || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(
                        "install plan has invalid Bootstrapper source or digest metadata"
                            .to_owned(),
                    );
                }
            }
            (None, None, None) => {}
            (Some(_), _, _) => {
                return Err("install plan has no complete cached Bootstrapper input".to_owned());
            }
            _ => {
                return Err(
                    "plan pins a Bootstrapper source or digest for a launch mode that needs none"
                        .to_owned(),
                );
            }
        }
        if self.patched_executable_sha256.len() != 64
            || self.sideloadified_executable_sha256.len() != 64
        {
            return Err("install plan has an invalid executable digest".to_owned());
        }
        crate::legacy_fixes::validate_planned(
            &self.catalog_id,
            &self.target_version,
            &self.legacy_fixes,
        )?;
        match self.payload_extractor {
            PayloadExtractor::Directory7z | PayloadExtractor::Wim7z => {
                if self.patch_archive.is_none()
                    || self.archive_sha256.is_none()
                    || self.seven_zip_executable.is_none()
                {
                    return Err("patch plan is missing its archive or 7-Zip input".to_owned());
                }
                if self.payload_extractor == PayloadExtractor::Wim7z
                    && (self.wimlib_executable.is_none() || self.wimlib_sha256.is_none())
                {
                    return Err("WIM plan is missing its wimlib input".to_owned());
                }
                if self.payload_extractor != PayloadExtractor::Wim7z
                    && (self.wimlib_executable.is_some() || self.wimlib_sha256.is_some())
                {
                    return Err("non-WIM plan unexpectedly contains wimlib fields".to_owned());
                }
            }
            PayloadExtractor::SteamBase => {
                if self.patch_archive.is_some()
                    || self.archive_sha256.is_some()
                    || self.wimlib_executable.is_some()
                    || self.wimlib_sha256.is_some()
                    || self.cached_wim_container.is_some()
                    || self.cached_wim_sha256.is_some()
                {
                    return Err("Steam base plan unexpectedly contains patch inputs".to_owned());
                }
                let has_overlay_archive = self
                    .legacy_fixes
                    .iter()
                    .any(|fix| fix.archive_source.is_some());
                if has_overlay_archive != self.seven_zip_executable.is_some() {
                    return Err(
                        "Steam base plan must name 7-Zip exactly when a legacy overlay archive is required"
                            .to_owned(),
                    );
                }
            }
        }
        Ok(())
    }
}

/// Write one validated plan under `<cache>\plans\<stable-id-key>.json`.
pub fn write_install_plan(
    cache: &Path,
    plan: &InstallPlan,
) -> std::result::Result<PathBuf, String> {
    plan.validate()?;
    let key = catalog_storage_id(&plan.catalog_id)?;
    let directory = cache.join("plans");
    fs::create_dir_all(&directory)
        .map_err(|error| format!("create the plans directory: {error}"))?;
    let path = directory.join(format!("{key}.json"));
    let mut bytes =
        serde_json::to_vec_pretty(plan).map_err(|error| format!("serialize plan: {error}"))?;
    bytes.push(b'\n');
    fs::write(&path, bytes).map_err(|error| format!("write plan: {error}"))?;
    Ok(path)
}

/// Concrete cached inputs for one generalized build installation.
#[derive(Debug, Clone)]
pub struct CachedBuildInstall {
    pub app_root: PathBuf,
    pub operation_id: String,
    /// Stable catalog identity recorded in the operation and installed manifest.
    pub catalog_id: String,
    pub target_version: String,
    /// Clean, already verified Mango Steam base directory.
    pub base_directory: PathBuf,
    /// Acquired family patch archive. Absent for a direct Steam release.
    pub patch_archive: Option<PathBuf>,
    pub archive_sha256: Option<String>,
    pub seven_zip_executable: Option<PathBuf>,
    /// Official Sideloadify CLI, present only when capabilities require it.
    pub sideloadify_executable: Option<PathBuf>,
    pub sideloadify_sha256: Option<String>,
    /// Pinned Bootstrapper binary copied to `bootstrapper_dll`, when required.
    pub bootstrapper_source: Option<PathBuf>,
    /// Actual filename beside the game executable: dwmapi.dll, wtsapi32.dll,
    /// or none for a verified < U8 `-webserver` launch row.
    pub bootstrapper_dll: Option<String>,
    pub bootstrapper_sha256: Option<String>,
    /// SHA-256 of the executable prepared for staging and its final expected
    /// digest after the capability-selected transform (or unchanged).
    pub patched_executable_sha256: String,
    pub sideloadified_executable_sha256: String,
    pub payload_extractor: PayloadExtractor,
    pub wimlib_executable: Option<PathBuf>,
    pub wimlib_sha256: Option<String>,
    /// Verified WIM retained by prepare so installation does not unpack the
    /// same outer archive again. Missing cache falls back to archive extraction.
    pub cached_wim_container: Option<PathBuf>,
    pub cached_wim_sha256: Option<String>,
    /// Verified cached supplemental archives and/or normalized Tools tree.
    pub legacy_fixes: Vec<CachedLegacyFix>,
    /// Must not already exist. Work and final directories should share a volume.
    pub work_directory: PathBuf,
    pub final_directory: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReceipt {
    pub operation_id: String,
    pub catalog_id: String,
    pub target_version: String,
    pub instance_directory: PathBuf,
    pub executable_sha256: String,
    pub bootstrapper_sha256: Option<String>,
    pub archive_sha256: String,
    pub installed_files: usize,
    pub installed_bytes: u64,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone)]
pub struct InstallProgress {
    pub phase: &'static str,
    pub message: String,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
}

/// Receives synchronous progress from the blocking installer. Implementations
/// must be cheap and non-blocking; cancellation is cooperative between copy
/// chunks and at file/tool boundaries.
pub trait InstallObserver: Send + Sync {
    fn report(&self, progress: InstallProgress);
    fn is_cancelled(&self) -> bool {
        false
    }
}

pub struct NoopInstallObserver;

impl InstallObserver for NoopInstallObserver {
    fn report(&self, _progress: InstallProgress) {}
}

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("{0}")]
    Failed(String),
    #[error("operation journal: {0}")]
    Journal(#[from] openwf_core::operations::OperationJournalError),
    #[error("{0}")]
    InsufficientDiskSpace(#[from] DiskSpaceShortfall),
}

type Result<T> = std::result::Result<T, InstallError>;

fn failed(message: impl Into<String>) -> InstallError {
    InstallError::Failed(message.into())
}

fn inspection_spec(request: &CachedBuildInstall, method: PatchMethod) -> RuntimePatchSpec {
    RuntimePatchSpec {
        catalog_id: request.catalog_id.clone(),
        version: request.target_version.clone(),
        bootstrapper_dll: String::new(),
        sideload_required: false,
        base_manifest_id: String::new(),
        depot_id: String::new(),
        archive_url: String::new(),
        mega_url: None,
        archive_file_name: request
            .patch_archive
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned(),
        archive_size_bytes: None,
        torrent_info_hash: String::new(),
        method,
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    crate::file_ops::sha256_file(path)
        .map_err(|error| failed(format!("read {}: {error}", path.display())))
}

fn verify_digest(path: &Path, expected: &str, label: &str) -> Result<String> {
    if !path.is_file() {
        return Err(failed(format!("{label} is missing: {}", path.display())));
    }
    let actual = sha256_file(path)?;
    if actual != expected.trim().to_ascii_lowercase() {
        return Err(failed(format!(
            "{label} SHA-256 mismatch: expected {expected}, got {actual}"
        )));
    }
    Ok(actual)
}

fn require_directory(path: &Path, label: &str) -> Result<()> {
    if path.is_dir() {
        Ok(())
    } else {
        Err(failed(format!(
            "{label} directory is missing: {}",
            path.display()
        )))
    }
}

pub(crate) fn validate_target_version(version: &str) -> Result<()> {
    if version.is_empty()
        || version.len() > 32
        || version.starts_with('.')
        || version.ends_with('.')
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return Err(failed(format!("unsafe target payload root: {version:?}")));
    }
    Ok(())
}

fn advance(
    journal: &OperationJournal,
    record: &mut OperationRecord,
    next: OperationPhase,
    message: &str,
) -> Result<()> {
    record
        .transition(next, Some(message.to_owned()), Utc::now())
        .map_err(|error| failed(error.to_string()))?;
    journal.save(record)?;
    Ok(())
}

fn run_tool(executable: &Path, args: &[String], label: &str) -> Result<()> {
    let status = Command::new(executable)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| failed(format!("start {label}: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(failed(format!("{label} failed with {status}")))
    }
}

fn remove_install_scratch(work_directory: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(work_directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn required_install_bytes(base_bytes: u64) -> u64 {
    base_bytes.saturating_add(INSTALL_SAFETY_HEADROOM_BYTES)
}

fn required_install_bytes_with_overhead(base_bytes: u64, extraction_overhead: u64) -> u64 {
    required_install_bytes(base_bytes).saturating_add(extraction_overhead)
}

fn install_space_shortfall(
    root: &Path,
    required: u64,
    available: u64,
) -> Option<DiskSpaceShortfall> {
    if available >= required {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required to stage the game under Games (the unpacked base copy, temporary work/payload and work/wim-container extraction overhead, plus {} safety headroom), but only {} is available on that drive. Free space or change the launcher folder, then try again. Cached base files were not changed.",
        root.display(),
        crate::disk_space::format_gb(required),
        crate::disk_space::format_gb(INSTALL_SAFETY_HEADROOM_BYTES),
        crate::disk_space::format_gb(available),
    );
    let mut shortfall =
        DiskSpaceShortfall::new(root, Some(required), Some(available), None, message);
    shortfall.detail = Some(shortfall.requirement_summary());
    Some(shortfall)
}

fn ensure_install_disk_space(
    request: &CachedBuildInstall,
    observer: &dyn InstallObserver,
) -> Result<u64> {
    observer.report(InstallProgress {
        phase: "validating",
        message: "Checking free disk space for the staged game copy".to_owned(),
        bytes_done: None,
        bytes_total: None,
    });
    let base_bytes = tree_bytes(&request.base_directory)?;
    let extraction_overhead = install_extraction_overhead(request)?;
    let required = required_install_bytes_with_overhead(base_bytes, extraction_overhead);
    let available = available_bytes(&request.app_root)
        .map_err(|error| failed(format!("check free disk space: {error}")))?;
    match install_space_shortfall(&request.app_root, required, available) {
        Some(shortfall) => Err(shortfall.into()),
        None => Ok(base_bytes),
    }
}

/// Reserve room for transient extraction trees kept in `work` while the
/// unpacked base is staged. The compressed archive length is a bounded
/// estimate for extracted payload bytes; a WIM that is not already cached
/// also needs its container alongside that payload. Reusing a cached WIM
/// avoids container extraction but still requires room to extract its payload.
fn install_extraction_overhead(request: &CachedBuildInstall) -> Result<u64> {
    match request.payload_extractor {
        PayloadExtractor::SteamBase => Ok(0),
        PayloadExtractor::Directory7z | PayloadExtractor::Wim7z => {
            let archive = request
                .patch_archive
                .as_ref()
                .ok_or_else(|| failed("patch install request has no archive"))?;
            let archive_bytes = fs::metadata(archive)
                .map_err(|error| {
                    failed(format!(
                        "inspect patch archive {} for disk-space preflight: {error}",
                        archive.display()
                    ))
                })?
                .len();
            if request.payload_extractor == PayloadExtractor::Wim7z {
                let wim_cached = request
                    .cached_wim_container
                    .as_ref()
                    .is_some_and(|path| path.is_file());
                if wim_cached {
                    Ok(archive_bytes)
                } else {
                    Ok(archive_bytes.saturating_add(archive_bytes))
                }
            } else {
                Ok(archive_bytes)
            }
        }
    }
}

/// Copy a tree without following symlinks/junctions. Existing files are
/// replaced only when `overlay` is true; directories are merged.
fn tree_bytes(root: &Path) -> Result<u64> {
    let mut total = 0_u64;
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)
            .map_err(|error| failed(format!("read directory {}: {error}", directory.display())))?
        {
            let entry = entry.map_err(|error| failed(format!("directory entry: {error}")))?;
            let kind = entry.file_type().map_err(|error| {
                failed(format!("file type {}: {error}", entry.path().display()))
            })?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total = total.saturating_add(
                    entry
                        .metadata()
                        .map_err(|error| {
                            failed(format!("metadata {}: {error}", entry.path().display()))
                        })?
                        .len(),
                );
            }
        }
    }
    Ok(total)
}

pub(crate) fn copy_tree(
    source: &Path,
    destination: &Path,
    overlay: bool,
    observer: Option<&dyn InstallObserver>,
) -> Result<()> {
    copy_tree_with_total(source, destination, overlay, observer, None)
}

fn copy_tree_with_total(
    source: &Path,
    destination: &Path,
    overlay: bool,
    observer: Option<&dyn InstallObserver>,
    known_total: Option<u64>,
) -> Result<()> {
    require_directory(source, "copy source")?;
    let total = match known_total {
        Some(total) => total,
        None => tree_bytes(source)?,
    };
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
    let phase = "installing";
    let message = if overlay {
        "Overlaying the selected patch payload"
    } else {
        "Copying the clean Steam base"
    };
    fs::create_dir_all(destination)
        .map_err(|error| failed(format!("create {}: {error}", destination.display())))?;
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    let mut files = 0_u64;
    let mut bytes_done = 0_u64;
    let mut last_progress_report = Instant::now();
    if let Some(observer) = observer {
        observer.report(InstallProgress {
            phase,
            message: message.to_owned(),
            bytes_done: Some(0),
            bytes_total: Some(total),
        });
    }
    while let Some((from, to)) = pending.pop() {
        if observer.is_some_and(InstallObserver::is_cancelled) {
            return Err(failed(
                "install cancelled; verified partial work was not committed",
            ));
        }
        for entry in fs::read_dir(&from)
            .map_err(|error| failed(format!("read directory {}: {error}", from.display())))?
        {
            let entry = entry.map_err(|error| failed(format!("directory entry: {error}")))?;
            let kind = entry.file_type().map_err(|error| {
                failed(format!("file type {}: {error}", entry.path().display()))
            })?;
            let target = to.join(entry.file_name());
            if kind.is_symlink() {
                return Err(failed(format!(
                    "refusing symlink/reparse point in payload: {}",
                    entry.path().display()
                )));
            } else if kind.is_dir() {
                fs::create_dir_all(&target)
                    .map_err(|error| failed(format!("create {}: {error}", target.display())))?;
                pending.push((entry.path(), target));
            } else if kind.is_file() {
                if observer.is_some_and(InstallObserver::is_cancelled) {
                    return Err(failed(
                        "install cancelled; verified partial work was not committed",
                    ));
                }
                if !overlay && target.exists() {
                    return Err(failed(format!("base copy would overwrite {target:?}")));
                }
                let mut input = File::open(entry.path()).map_err(|error| {
                    failed(format!(
                        "open {} for copying: {error}",
                        entry.path().display(),
                    ))
                })?;
                let mut output = if overlay {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&target)
                } else {
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)
                }
                .map_err(|error| {
                    failed(format!(
                        "copy {} to {}: {error}",
                        entry.path().display(),
                        target.display()
                    ))
                })?;
                loop {
                    if observer.is_some_and(InstallObserver::is_cancelled) {
                        return Err(failed(
                            "install cancelled; verified partial work was not committed",
                        ));
                    }
                    let count = input.read(&mut buffer).map_err(|error| {
                        failed(format!("read {}: {error}", entry.path().display()))
                    })?;
                    if count == 0 {
                        break;
                    }
                    if observer.is_some_and(InstallObserver::is_cancelled) {
                        return Err(failed(
                            "install cancelled; verified partial work was not committed",
                        ));
                    }
                    output
                        .write_all(&buffer[..count])
                        .map_err(|error| failed(format!("write {}: {error}", target.display())))?;
                    bytes_done = bytes_done.saturating_add(count as u64);
                    if let Some(observer) = observer
                        && last_progress_report.elapsed() >= COPY_PROGRESS_INTERVAL
                    {
                        last_progress_report = Instant::now();
                        observer.report(InstallProgress {
                            phase,
                            message: message.to_owned(),
                            bytes_done: Some(bytes_done.min(total)),
                            bytes_total: Some(total),
                        });
                    }
                }
                files += 1;
            } else {
                return Err(failed(format!(
                    "unsupported filesystem entry in payload: {}",
                    entry.path().display()
                )));
            }
        }
    }
    if files == 0 {
        return Err(failed(format!(
            "source tree is empty: {}",
            source.display()
        )));
    }
    if let Some(observer) = observer {
        observer.report(InstallProgress {
            phase,
            message: message.to_owned(),
            bytes_done: Some(bytes_done.min(total)),
            bytes_total: Some(total),
        });
    }
    Ok(())
}

/// Stage and verify a catalog build from local cache. The final directory
/// appears only after all digests match. Failure is recorded in the operation
/// journal; work data is left for diagnostics rather than silently deleted.
pub fn install_cached_build(
    request: &CachedBuildInstall,
) -> std::result::Result<InstallReceipt, InstallError> {
    install_cached_build_with(request, &NoopInstallObserver)
}

/// Observable installer variant used by Tauri jobs. Cancellation is checked at
/// safe boundaries and never commits a partial tree.
pub fn install_cached_build_with(
    request: &CachedBuildInstall,
    observer: &dyn InstallObserver,
) -> std::result::Result<InstallReceipt, InstallError> {
    validate_target_version(&request.target_version)?;
    if request.catalog_id.is_empty() {
        return Err(failed("install request has no stable catalog identifier"));
    }
    let expected_dll = crate::legacy_fixes::required_bootstrapper_dll(
        &request.catalog_id,
        &request.target_version,
    )
    .map_err(failed)?;
    if request.bootstrapper_dll != expected_dll {
        return Err(failed(format!(
            "Bootstrapper filename {:?} does not match target requirement {expected_dll:?}",
            request.bootstrapper_dll
        )));
    }
    match (
        &request.bootstrapper_dll,
        &request.bootstrapper_source,
        &request.bootstrapper_sha256,
    ) {
        (Some(_), Some(_), Some(_)) | (None, None, None) => {}
        _ => {
            return Err(failed(
                "install request Bootstrapper filename, source, and digest must all be present or all be absent",
            ));
        }
    }
    if request.final_directory.exists() || request.work_directory.exists() {
        return Err(failed("work and final directories must not already exist"));
    }
    require_directory(&request.base_directory, "Steam base")?;
    let base_bytes = ensure_install_disk_space(request, observer)?;
    fs::create_dir_all(&request.app_root)
        .map_err(|error| failed(format!("create app root: {error}")))?;
    let journal = OperationJournal::new(&request.app_root);
    let now = Utc::now();
    let mut record = OperationRecord::new(
        request.operation_id.clone(),
        OperationKind::Install,
        Some(request.catalog_id.clone()),
        request.final_directory.to_string_lossy(),
        now,
    )
    .map_err(|error| failed(error.to_string()))?;
    journal.create(&record)?;

    let result = execute(&journal, &mut record, request, observer, base_bytes);
    match result {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            if observer.is_cancelled() {
                let cleanup = match fs::remove_dir_all(&request.work_directory) {
                    Ok(()) => None,
                    Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => {
                        None
                    }
                    Err(cleanup_error) => Some(cleanup_error),
                };
                let _ = LauncherLayout::new(&request.app_root).cleanup_empty_work();
                let status_message = cleanup.as_ref().map_or_else(
                    || "cancelled; partial work cleaned".to_owned(),
                    |cleanup_error| {
                        format!(
                            "cancelled; partial work cleanup failed for {}: {cleanup_error}",
                            request.work_directory.display()
                        )
                    },
                );
                let _ =
                    record.transition(OperationPhase::Cancelled, Some(status_message), Utc::now());
            } else {
                let _ = record.fail(
                    OperationError {
                        code: "cached_build_install_failed".to_owned(),
                        message: error.to_string(),
                        detail: Some(format!(
                            "work directory retained: {}",
                            request.work_directory.display()
                        )),
                    },
                    Utc::now(),
                );
            }
            let _ = journal.save(&record);
            Err(error)
        }
    }
}

fn execute(
    journal: &OperationJournal,
    record: &mut OperationRecord,
    request: &CachedBuildInstall,
    observer: &dyn InstallObserver,
    base_bytes: u64,
) -> Result<InstallReceipt> {
    let report = |phase: &'static str, message: &str, done: Option<u64>, total: Option<u64>| {
        observer.report(InstallProgress {
            phase,
            message: message.to_owned(),
            bytes_done: done,
            bytes_total: total,
        });
    };
    let check_cancelled = || -> Result<()> {
        if observer.is_cancelled() {
            Err(failed("install cancelled; partial work was not committed"))
        } else {
            Ok(())
        }
    };
    let sideload_required =
        capabilities_for_game_version(&request.target_version).sideload_required == Some(true);
    report(
        "validating",
        "Verifying cached inputs and setup tools",
        None,
        None,
    );
    advance(
        journal,
        record,
        OperationPhase::Acquiring,
        "verifying cached inputs",
    )?;
    let reuse_cached_wim = request.payload_extractor == PayloadExtractor::Wim7z
        && matches!(
            (&request.cached_wim_container, &request.cached_wim_sha256),
            (Some(cached), Some(_)) if cached.is_file()
        );
    let archive_sha256 = match request.payload_extractor {
        PayloadExtractor::SteamBase => None,
        PayloadExtractor::Directory7z | PayloadExtractor::Wim7z => {
            let archive = request
                .patch_archive
                .as_ref()
                .ok_or_else(|| failed("patch install request has no archive"))?;
            let expected = request
                .archive_sha256
                .as_deref()
                .ok_or_else(|| failed("patch install request has no archive digest"))?;
            if reuse_cached_wim {
                // The prepared WIM container is verified against its own pin
                // later. The huge outer archive is unused in that path, so do
                // not re-read it just to reproduce the plan's planned digest.
                Some(expected.trim().to_ascii_lowercase())
            } else {
                Some(verify_digest(archive, expected, "patch archive")?)
            }
        }
    };
    if sideload_required {
        let executable = request.sideloadify_executable.as_ref().ok_or_else(|| {
            failed("this target requires Sideloadify but no executable was supplied")
        })?;
        let expected = request
            .sideloadify_sha256
            .as_deref()
            .ok_or_else(|| failed("Sideloadify digest is missing from the install request"))?;
        verify_digest(executable, expected, "Sideloadify")?;
    }
    let (bootstrapper_source, bootstrapper_sha256) = match (
        &request.bootstrapper_source,
        &request.bootstrapper_dll,
        &request.bootstrapper_sha256,
    ) {
        (Some(planned_source), Some(_), Some(expected)) => {
            // A dynamic Bootstrapper update replaces the cached DLL without
            // rewriting previously written plans. Prefer the verified cached
            // DLL matching the active update state; fall back to the plan's
            // verified pin when no active cache is available.
            let resolved = crate::toolchain::load_toolchain_policy()
                .ok()
                .and_then(|policy| {
                    crate::bootstrapper_updates::resolve_cached_bootstrapper(
                        &request.app_root,
                        &policy,
                    )
                    .ok()
                });
            if let Some(resolved) = resolved {
                let digest =
                    verify_digest(&resolved.path, &resolved.sha256, "Bootstrapper source")?;
                (Some(resolved.path), Some(digest))
            } else {
                let digest = verify_digest(planned_source, expected, "Bootstrapper source")?;
                (Some(planned_source.clone()), Some(digest))
            }
        }
        (None, None, None) => (None, None),
        _ => {
            return Err(failed(
                "install request has an incomplete Bootstrapper requirement",
            ));
        }
    };
    crate::legacy_fixes::verify_cached_inputs(&request.legacy_fixes).map_err(failed)?;
    let needs_seven_zip = request.payload_extractor != PayloadExtractor::SteamBase
        || request.legacy_fixes.iter().any(|fix| fix.archive.is_some());
    if needs_seven_zip {
        let seven_zip = request
            .seven_zip_executable
            .as_ref()
            .ok_or_else(|| failed("install request has no 7-Zip executable"))?;
        if !seven_zip.is_file() {
            return Err(failed("7-Zip executable is missing"));
        }
        crate::toolchain::verify_seven_zip_tool(seven_zip).map_err(|message| {
            failed(format!(
                "7-Zip tool integrity verification failed: {message}"
            ))
        })?;
    }
    advance(
        journal,
        record,
        OperationPhase::Inspecting,
        "cached inputs verified",
    )?;
    report(
        "inspecting",
        if request.payload_extractor == PayloadExtractor::SteamBase {
            "Cached Steam base and setup tools verified"
        } else {
            "Cached archive and setup tools verified"
        },
        None,
        None,
    );
    check_cancelled()?;

    advance(
        journal,
        record,
        OperationPhase::Staging,
        "extracting target patch root",
    )?;
    fs::create_dir_all(&request.work_directory)
        .map_err(|error| failed(format!("create work directory: {error}")))?;
    let payload_directory = request.work_directory.join("payload");
    fs::create_dir_all(&payload_directory)
        .map_err(|error| failed(format!("create payload directory: {error}")))?;
    let payload_root = match request.payload_extractor {
        PayloadExtractor::SteamBase => None,
        PayloadExtractor::Directory7z => {
            let archive = request
                .patch_archive
                .as_ref()
                .ok_or_else(|| failed("patch install request has no archive"))?;
            let seven_zip = request
                .seven_zip_executable
                .as_ref()
                .ok_or_else(|| failed("patch install request has no 7-Zip executable"))?;
            report(
                "extracting",
                "Extracting only the selected target payload root with 7-Zip",
                None,
                None,
            );
            let spec = inspection_spec(request, PatchMethod::Directory7z);
            inspect_directory_archive(seven_zip, archive, &spec)
                .map_err(|error| failed(format!("archive inspection failed: {}", error.message)))?;
            let pattern = format!("{}\\*", request.target_version);
            run_tool(
                seven_zip,
                &[
                    "x".to_owned(),
                    archive.to_string_lossy().into_owned(),
                    format!("-o{}", payload_directory.display()),
                    "-y".to_owned(),
                    "-bb0".to_owned(),
                    pattern,
                ],
                "7-Zip extraction",
            )?;
            Some(payload_directory.join(&request.target_version))
        }
        PayloadExtractor::Wim7z => {
            let archive = request
                .patch_archive
                .as_ref()
                .ok_or_else(|| failed("patch install request has no archive"))?;
            let seven_zip = request
                .seven_zip_executable
                .as_ref()
                .ok_or_else(|| failed("patch install request has no 7-Zip executable"))?;
            let wimlib = request
                .wimlib_executable
                .as_ref()
                .ok_or_else(|| failed("WIM install plan has no wimlib executable"))?;
            let expected_wimlib = request
                .wimlib_sha256
                .as_deref()
                .ok_or_else(|| failed("WIM install plan has no wimlib digest"))?;
            verify_digest(wimlib, expected_wimlib, "wimlib executable")?;
            let wim = match (&request.cached_wim_container, &request.cached_wim_sha256) {
                (Some(cached), Some(expected_sha256)) if cached.is_file() => {
                    verify_digest(cached, expected_sha256, "prepared WIM container")?;
                    cached.clone()
                }
                (Some(_), None) | (None, Some(_)) => {
                    return Err(failed(
                        "WIM install plan has an incomplete prepared-container pin",
                    ));
                }
                _ => {
                    let container = request.work_directory.join("wim-container");
                    let listing = list_outer_wim_archive(seven_zip, archive)
                        .map_err(|error| failed(error.message))?;
                    let inspected_member = inspect_wim_container_listing(&listing)
                        .map_err(|error| failed(error.message))?;
                    report(
                        "extracting",
                        "Extracting the verified Update WIM container",
                        None,
                        None,
                    );
                    let wim = extract_outer_wim_container(
                        seven_zip,
                        archive,
                        &inspected_member,
                        &container,
                    )
                    .map_err(|error| failed(error.message))?;
                    check_cancelled()?;
                    wim
                }
            };
            report(
                "extracting",
                "Extracting only the selected version from the verified WIM",
                None,
                None,
            );
            let spec = inspection_spec(request, PatchMethod::Wim7z);
            inspect_wim_archive(wimlib, &wim, &spec)
                .map_err(|error| failed(format!("WIM inspection failed: {}", error.message)))?;
            run_tool(
                wimlib,
                &[
                    "extract".to_owned(),
                    wim.to_string_lossy().into_owned(),
                    "1".to_owned(),
                    format!("\\{}\\*", request.target_version),
                    format!("--dest-dir={}", payload_directory.display()),
                    "--no-acls".to_owned(),
                    "--no-attributes".to_owned(),
                ],
                "wimlib payload extraction",
            )?;
            Some(payload_directory)
        }
    };
    check_cancelled()?;
    let staged = request.work_directory.join("staging");
    copy_tree_with_total(
        &request.base_directory,
        &staged,
        false,
        Some(observer),
        Some(base_bytes),
    )?;
    check_cancelled()?;
    if let Some(payload_root) = payload_root.as_deref() {
        copy_tree(payload_root, &staged, true, Some(observer))?;
    }
    check_cancelled()?;
    let applied_legacy_fixes = if request.legacy_fixes.is_empty() {
        Vec::new()
    } else {
        report(
            "applying_fixes",
            "Applying verified built-in compatibility fixes",
            None,
            None,
        );
        let applied = crate::legacy_fixes::apply_legacy_fixes(
            &staged,
            &request.work_directory,
            request.seven_zip_executable.as_deref(),
            &request.legacy_fixes,
        )
        .map_err(failed)?;
        check_cancelled()?;
        applied
    };

    let executable = staged.join(GAME_EXECUTABLE);
    verify_digest(
        &executable,
        &request.patched_executable_sha256,
        "overlayed executable before Sideloadify",
    )?;
    if sideload_required {
        report(
            "sideloadifying",
            "Applying the official Sideloadify import transform",
            None,
            None,
        );
        check_cancelled()?;
        let sideloadify = request.sideloadify_executable.as_ref().ok_or_else(|| {
            failed("this target requires Sideloadify but no executable was supplied")
        })?;
        run_tool(
            sideloadify,
            &[executable.to_string_lossy().into_owned()],
            "Sideloadify",
        )?;
    }
    let installed_bootstrapper = match (
        bootstrapper_source.as_ref(),
        request.bootstrapper_dll.as_deref(),
    ) {
        (Some(source), Some(dll)) => {
            report(
                "installing_bootstrapper",
                &format!("Installing the pinned Bootstrapper as {dll}"),
                None,
                None,
            );
            let installed = staged.join(dll);
            fs::copy(source, &installed)
                .map_err(|error| failed(format!("install Bootstrapper DLL: {error}")))?;
            let verified_hotfix = crate::bootstrapper_updates::load_state(&request.app_root)
                .and_then(|state| {
                    crate::bootstrapper_updates::verified_cached_hotfix(&request.app_root, &state)
                })
                .ok()
                .flatten();
            if let Some((cached_hotfix, _)) = verified_hotfix {
                let openwf = staged.join("OpenWF");
                fs::create_dir_all(&openwf)
                    .map_err(|error| failed(format!("create staged OpenWF folder: {error}")))?;
                fs::copy(&cached_hotfix, openwf.join("Hotfix.owf"))
                    .map_err(|error| failed(format!("install cached Hotfix.owf: {error}")))?;
            }
            Some(installed)
        }
        (None, None) => None,
        _ => {
            return Err(failed(
                "install request Bootstrapper inputs are inconsistent",
            ));
        }
    };

    check_cancelled()?;
    report(
        "verifying",
        "Verifying the staged executable and optional Bootstrapper DLL",
        None,
        None,
    );
    advance(
        journal,
        record,
        OperationPhase::Verifying,
        "verifying staged output",
    )?;
    let executable_sha256 = verify_digest(
        &executable,
        &request.sideloadified_executable_sha256,
        "installed executable",
    )?;
    let installed_dll = match (&installed_bootstrapper, &bootstrapper_sha256) {
        (Some(path), Some(expected)) => {
            Some(verify_digest(path, expected, "installed Bootstrapper")?)
        }
        (None, None) => None,
        _ => {
            return Err(failed(
                "installed Bootstrapper verification inputs are inconsistent",
            ));
        }
    };
    report(
        "recording_integrity",
        "Recording file checksums for future integrity checks",
        None,
        None,
    );
    let manifest = crate::installed_manifest::write_staged_manifest_with_options(
        &staged,
        &request.catalog_id,
        &request.target_version,
        request.bootstrapper_dll.as_deref(),
        &record.id,
        archive_sha256.as_deref().unwrap_or_default(),
        &applied_legacy_fixes,
        Some(observer),
    )
    .map_err(failed)?;
    let installed_files = manifest.files.len();
    let installed_bytes = manifest.files.iter().map(|file| file.size).sum();
    let manifest_sha256 =
        sha256_file(&staged.join(crate::installed_manifest::INSTALLED_MANIFEST_FILE))?;
    check_cancelled()?;
    if request.final_directory.exists() {
        return Err(failed("final instance directory appeared during staging"));
    }
    if let Some(parent) = request.final_directory.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| failed(format!("create instance parent directory: {error}")))?;
    }
    fs::rename(&staged, &request.final_directory)
        .map_err(|error| failed(format!("commit staged instance: {error}")))?;
    if let Err(error) = remove_install_scratch(&request.work_directory) {
        report(
            "committing",
            &format!("Committed; temporary extraction files could not be removed: {error}"),
            None,
            None,
        );
    } else {
        report("committing", "Committed the verified instance", None, None);
    }
    let _ = LauncherLayout::new(&request.app_root).cleanup_empty_work();
    advance(
        journal,
        record,
        OperationPhase::Ready,
        "verified instance ready",
    )?;
    Ok(InstallReceipt {
        operation_id: record.id.clone(),
        catalog_id: request.catalog_id.clone(),
        target_version: request.target_version.clone(),
        instance_directory: request.final_directory.clone(),
        executable_sha256,
        bootstrapper_sha256: installed_dll,
        archive_sha256: archive_sha256.unwrap_or_default(),
        installed_files,
        installed_bytes,
        manifest_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_BUFFER_BYTES, CachedBuildInstall, INSTALL_SAFETY_HEADROOM_BYTES, InstallObserver,
        InstallProgress, PayloadExtractor, copy_tree, install_cached_build,
        install_extraction_overhead, install_space_shortfall, required_install_bytes,
        required_install_bytes_with_overhead, sha256_file, validate_target_version,
    };
    use crate::legacy_fixes::{CachedLegacyFix, test_seven_zip};
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tempfile::tempdir;

    /// Slows reporting enough for fast local test copies to cross the
    /// production 100 ms throttle and produce intermediate chunk samples.
    struct StreamingObserver {
        total: u64,
        samples: Mutex<Vec<u64>>,
        cancelled: AtomicBool,
        cancel_on_intermediate: bool,
    }

    impl StreamingObserver {
        fn new(total: u64, cancel_on_intermediate: bool) -> Self {
            Self {
                total,
                samples: Mutex::new(Vec::new()),
                cancelled: AtomicBool::new(false),
                cancel_on_intermediate,
            }
        }

        fn samples(&self) -> Vec<u64> {
            self.samples.lock().unwrap().clone()
        }
    }

    impl InstallObserver for StreamingObserver {
        fn report(&self, progress: InstallProgress) {
            let done = progress.bytes_done.expect("copy reports byte progress");
            assert_eq!(progress.phase, "installing");
            assert_eq!(progress.bytes_total, Some(self.total));
            self.samples.lock().unwrap().push(done);
            if done > 0 && done < self.total {
                if self.cancel_on_intermediate {
                    self.cancelled.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(120));
            } else if done == 0 {
                std::thread::sleep(Duration::from_millis(120));
            }
        }

        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn payload_root_validation_rejects_wildcards_and_parent_paths() {
        for bad in ["", "..", "../44", "44\\..\\x", "44*", "44.x", "44/1"] {
            assert!(validate_target_version(bad).is_err(), "{bad}");
        }
        assert!(validate_target_version("44.1.4.1").is_ok());
    }

    #[test]
    fn install_preflight_requires_the_game_copy_plus_safety_headroom() {
        let root = std::path::Path::new(r"E:\OpenWF");
        let required = required_install_bytes(52_620_000_000);
        assert_eq!(required, 52_620_000_000 + INSTALL_SAFETY_HEADROOM_BYTES);
        assert_eq!(
            required_install_bytes_with_overhead(52_620_000_000, 2_000_000_000),
            required + 2_000_000_000
        );
        assert!(install_space_shortfall(root, required, required).is_none());
        let shortfall =
            install_space_shortfall(root, required, required - 1).expect("short by one byte");
        assert_eq!(shortfall.root_path, root);
        assert_eq!(shortfall.required_bytes, Some(required));
        assert_eq!(shortfall.available_bytes, Some(required - 1));
        let message = shortfall.message();
        assert!(message.contains("Not enough free disk space in E:\\OpenWF"));
        assert!(message.contains("under Games"));
        assert!(message.contains("safety headroom"));
        assert!(message.contains("GB"));
        assert!(message.contains("Cached base files were not changed"));
        let detail = shortfall.detail.as_deref().expect("structured figures");
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
    }

    #[test]
    fn extraction_overhead_reserves_payload_room_even_when_cached_wim_is_reused() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let archive = root.join("patch.7z");
        let cached_wim = root.join("cached.wim");
        fs::write(&archive, vec![b'a'; 4096]).unwrap();
        fs::write(&cached_wim, vec![b'w'; 8192]).unwrap();
        let mut request = CachedBuildInstall {
            app_root: root.to_path_buf(),
            operation_id: "op".to_owned(),
            catalog_id: "patch:1".to_owned(),
            target_version: "1.0".to_owned(),
            base_directory: root.join("base"),
            patch_archive: Some(archive),
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: None,
            bootstrapper_dll: None,
            bootstrapper_sha256: None,
            patched_executable_sha256: "a".repeat(64),
            sideloadified_executable_sha256: "a".repeat(64),
            payload_extractor: PayloadExtractor::Wim7z,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: Some(cached_wim.clone()),
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
            work_directory: root.join("work"),
            final_directory: root.join("final"),
        };

        assert_eq!(install_extraction_overhead(&request).unwrap(), 4096);
        fs::remove_file(&cached_wim).unwrap();
        assert_eq!(install_extraction_overhead(&request).unwrap(), 8192);
        request.payload_extractor = PayloadExtractor::Directory7z;
        assert_eq!(install_extraction_overhead(&request).unwrap(), 4096);
    }

    #[test]
    fn base_copy_refuses_overwrite_but_overlay_replaces_target_file() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("dest");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(source.join("same.bin"), b"new").unwrap();
        std::fs::write(destination.join("same.bin"), b"old content to truncate").unwrap();
        let error = copy_tree(&source, &destination, false, None).expect_err("refuse overwrite");
        assert!(error.to_string().contains("would overwrite"), "{error}");
        assert_eq!(
            std::fs::read(destination.join("same.bin")).unwrap(),
            b"old content to truncate"
        );
        copy_tree(&source, &destination, true, None).expect("overlay");
        assert_eq!(std::fs::read(destination.join("same.bin")).unwrap(), b"new");
    }

    #[test]
    fn copy_tree_reports_incremental_progress_for_one_large_file() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("dest");
        fs::create_dir_all(&source).unwrap();
        let total = COPY_BUFFER_BYTES * 4 + 137;
        let bytes: Vec<u8> = (0..total).map(|index| (index % 251) as u8).collect();
        fs::write(source.join("F.TextureDx9.cache"), &bytes).unwrap();
        let observer = StreamingObserver::new(total as u64, false);

        copy_tree(&source, &destination, false, Some(&observer)).expect("copy single large file");

        let samples = observer.samples();
        assert_eq!(samples.first().copied(), Some(0));
        let intermediate: Vec<u64> = samples
            .iter()
            .copied()
            .filter(|&done| done > 0 && done < total as u64)
            .collect();
        assert!(
            intermediate.len() >= 2,
            "expected multiple intermediate samples, got {samples:?}"
        );
        assert!(
            intermediate.windows(2).all(|pair| pair[0] < pair[1]),
            "intermediate progress must advance: {intermediate:?}"
        );
        assert_eq!(samples.last().copied(), Some(total as u64));
        assert_eq!(
            fs::read(destination.join("F.TextureDx9.cache")).unwrap(),
            bytes
        );
    }

    #[test]
    fn copy_tree_cancels_mid_file_from_progress_callback() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("dest");
        fs::create_dir_all(&source).unwrap();
        let total = COPY_BUFFER_BYTES * 4 + 137;
        let bytes: Vec<u8> = (0..total).map(|index| (index % 239) as u8).collect();
        fs::write(source.join("F.TextureDx9.cache"), &bytes).unwrap();
        let observer = StreamingObserver::new(total as u64, true);

        let error = copy_tree(&source, &destination, false, Some(&observer))
            .expect_err("cancellation must stop the file copy");

        assert_eq!(
            error.to_string(),
            "install cancelled; verified partial work was not committed"
        );
        assert!(observer.is_cancelled());
        let samples = observer.samples();
        let first_intermediate = samples
            .iter()
            .copied()
            .find(|&done| done > 0 && done < total as u64)
            .unwrap_or_else(|| panic!("expected an intermediate sample, got {samples:?}"));
        assert_eq!(
            samples.last().copied(),
            Some(first_intermediate),
            "cancellation must prevent further progress reports: {samples:?}"
        );
        let copied = fs::metadata(destination.join("F.TextureDx9.cache"))
            .unwrap()
            .len();
        assert!(copied > 0 && copied < total as u64, "copied {copied} bytes");
        assert_eq!(copied, first_intermediate);
        assert_eq!(
            fs::read(destination.join("F.TextureDx9.cache")).unwrap(),
            &bytes[..copied as usize]
        );
    }

    #[test]
    fn older_steam_build_installs_verifies_and_launches_with_wtsapi_and_no_sideload() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("230411-123456789");
        std::fs::create_dir_all(base.join("Content")).unwrap();
        std::fs::write(base.join("Warframe.x64.exe"), b"older game executable").unwrap();
        std::fs::write(base.join("Content").join("data.bin"), b"older payload").unwrap();
        let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let layout = crate::layout::LauncherLayout::new(app_root);
        let bootstrapper_source = layout.bootstrapper_dir().join("dwmapi.dll");
        std::fs::create_dir_all(bootstrapper_source.parent().unwrap()).unwrap();
        std::fs::write(&bootstrapper_source, b"same pinned bootstrapper binary").unwrap();
        let bootstrapper_sha = sha256_file(&bootstrapper_source).unwrap();
        let hotfix_path = bootstrapper_source.parent().unwrap().join("Hotfix.owf");
        std::fs::write(&hotfix_path, b"active cached dynamic hotfix").unwrap();
        let hotfix_sha = sha256_file(&hotfix_path).unwrap();
        crate::bootstrapper_updates::save_state_for_test(
            app_root,
            &crate::bootstrapper_updates::BootstrapperState {
                schema_version: 1,
                version: "0.14.2".to_owned(),
                sha256: bootstrapper_sha.clone(),
                hotfix: "0.14.2".to_owned(),
                hotfix_sha256: hotfix_sha,
                updated_at: "2026-12-22T00:00:00Z".to_owned(),
                last_check: None,
            },
        )
        .unwrap();
        let final_directory = app_root.join("Games").join("steam-123456789");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-older-steam".to_owned(),
            catalog_id: "steam:123456789".to_owned(),
            target_version: "28.9.9".to_owned(),
            base_directory: base,
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            // Absence is intentional: a target below major 38 must never
            // require or invoke Sideloadify.
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: Some(bootstrapper_source),
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            bootstrapper_sha256: Some(bootstrapper_sha),
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-older-steam"),
            final_directory: final_directory.clone(),
        };
        let receipt = install_cached_build(&request).expect("older Steam release installs");
        assert_eq!(receipt.catalog_id, "steam:123456789");
        assert_eq!(receipt.target_version, "28.9.9");
        assert!(final_directory.join("wtsapi32.dll").is_file());
        assert!(!final_directory.join("dwmapi.dll").exists());
        assert_eq!(
            std::fs::read(final_directory.join("OpenWF/Hotfix.owf")).unwrap(),
            b"active cached dynamic hotfix"
        );
        assert!(!request.work_directory.exists());
        assert!(
            !layout.work_dir().exists(),
            "empty Launcher\\work tree must be removed after install"
        );

        let manifest =
            crate::installed_manifest::load_manifest(&final_directory).expect("manifest");
        assert_eq!(manifest.catalog_id, "steam:123456789");
        assert_eq!(manifest.target_version, "28.9.9");
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.path == "OpenWF/Hotfix.owf")
        );
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        let profile = app_root.join("profile");
        crate::launch_service::prepare_client_config(
            &final_directory,
            &profile,
            crate::server_data::DEFAULT_HTTP_PORT,
            crate::server_data::DEFAULT_HTTPS_PORT,
        )
        .expect("launch preflight accepts the recorded wtsapi32.dll for the older build");
    }

    #[test]
    fn synthetic_supplemental_7z_overlays_staged_tree_and_records_applied_fix() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("230411-174676543101364914");
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Warframe.x64.exe"),
            b"synthetic 24.2.0 executable",
        )
        .unwrap();
        fs::write(base.join("H.TextureDx9_en.cache"), b"old broken font cache").unwrap();
        let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let layout = crate::layout::LauncherLayout::new(app_root);
        let bootstrapper = layout.bootstrapper_dir().join("wtsapi32.dll");
        fs::create_dir_all(bootstrapper.parent().unwrap()).unwrap();
        fs::write(&bootstrapper, b"synthetic pinned bootstrapper").unwrap();
        let bootstrapper_sha = sha256_file(&bootstrapper).unwrap();

        let archive_source = tempdir().unwrap();
        fs::write(
            archive_source.path().join("H.TextureDx9_en.cache"),
            b"replacement font cache from supplemental",
        )
        .unwrap();
        let archive = app_root
            .join("Launcher/cache")
            .join("fixes")
            .join("synthetic-24.2.0.7z");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let seven_zip = test_seven_zip();
        assert!(
            Command::new(&seven_zip)
                .current_dir(archive_source.path())
                .args(["a", "-t7z", "-y"])
                .arg(&archive)
                .arg("*")
                .status()
                .unwrap()
                .success()
        );
        let archive_sha = sha256_file(&archive).unwrap();
        let archive_size = fs::metadata(&archive).unwrap().len();
        let final_directory = app_root.join("Games").join("steam-174676543101364914");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-synthetic-supplemental".to_owned(),
            catalog_id: "steam:174676543101364914".to_owned(),
            target_version: "24.2.0".to_owned(),
            base_directory: base,
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: Some(seven_zip),
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: Some(bootstrapper),
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            bootstrapper_sha256: Some(bootstrapper_sha),
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: vec![CachedLegacyFix {
                id: "font-patch-24.2.0".to_owned(),
                sha256: archive_sha.clone(),
                archive: Some(archive),
                directory: None,
                size_bytes: Some(archive_size),
                destination: ".".to_owned(),
            }],
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-synthetic-supplemental"),
            final_directory: final_directory.clone(),
        };
        install_cached_build(&request).expect("supplemental overlay installs");
        assert_eq!(
            fs::read(final_directory.join("H.TextureDx9_en.cache")).unwrap(),
            b"replacement font cache from supplemental"
        );
        let manifest =
            crate::installed_manifest::load_manifest(&final_directory).expect("manifest");
        assert_eq!(
            manifest.applied_legacy_fixes,
            vec![crate::legacy_fixes::AppliedLegacyFix {
                id: "font-patch-24.2.0".to_owned(),
                sha256: archive_sha.clone(),
            }]
        );
        let raw: serde_json::Value = serde_json::from_slice(
            &fs::read(final_directory.join(".openwf-launcher-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["appliedLegacyFixes"][0]["id"], "font-patch-24.2.0");
        assert_eq!(raw["appliedLegacyFixes"][0]["sha256"], archive_sha);
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        assert!(!request.work_directory.exists());
    }

    #[test]
    fn synthetic_install_rejects_archive_path_traversal_without_touching_outside() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("synthetic");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("Warframe.x64.exe"), b"synthetic executable").unwrap();
        let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let bootstrapper = app_root.join("Launcher/cache").join("dwmapi.dll");
        fs::create_dir_all(bootstrapper.parent().unwrap()).unwrap();
        fs::write(&bootstrapper, b"synthetic bootstrapper").unwrap();
        let bootstrapper_sha = sha256_file(&bootstrapper).unwrap();
        let archive = app_root
            .join("Launcher/cache")
            .join("fixes")
            .join("malicious.zip");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let bytes = stored_zip_with_entry("../escape.txt", b"must not be extracted");
        fs::write(&archive, &bytes).unwrap();
        let archive_sha = sha256_file(&archive).unwrap();
        let final_directory = app_root.join("Games").join("steam-174676543101364914");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-traversal-rejected".to_owned(),
            catalog_id: "steam:174676543101364914".to_owned(),
            target_version: "24.2.0".to_owned(),
            base_directory: base,
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: Some(test_seven_zip()),
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: Some(bootstrapper),
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            bootstrapper_sha256: Some(bootstrapper_sha),
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: vec![CachedLegacyFix {
                id: "font-patch-24.2.0".to_owned(),
                sha256: archive_sha,
                archive: Some(archive),
                directory: None,
                size_bytes: Some(bytes.len() as u64),
                destination: ".".to_owned(),
            }],
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-traversal-rejected"),
            final_directory: final_directory.clone(),
        };
        let error = install_cached_build(&request).expect_err("traversal must be refused");
        assert!(
            error.to_string().contains("escapes its extraction root"),
            "unexpected error: {error}"
        );
        assert!(!final_directory.exists());
        for outside in [
            app_root.join("escape.txt"),
            app_root
                .join("Launcher/work/installs")
                .join("install-traversal-rejected")
                .join("escape.txt"),
            app_root
                .join("Launcher/work/installs")
                .join("install-traversal-rejected")
                .join("legacy-fixes")
                .join("escape.txt"),
        ] {
            assert!(
                !outside.exists(),
                "unsafe outside path appeared: {}",
                outside.display()
            );
        }
    }

    #[test]
    fn synthetic_u8_installs_launches_with_webserver_and_quick_repairs_without_dll() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("synthetic-u8");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("Warframe.x64.exe"), b"synthetic 7.3.0 executable").unwrap();
        let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let final_directory = app_root.join("Games").join("steam-9176710083987114410");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-synthetic-u8".to_owned(),
            catalog_id: "steam:9176710083987114410".to_owned(),
            target_version: "7.3.0".to_owned(),
            base_directory: base,
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: None,
            bootstrapper_dll: None,
            bootstrapper_sha256: None,
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-synthetic-u8"),
            final_directory: final_directory.clone(),
        };
        let receipt = install_cached_build(&request).expect("U8-style no-DLL install");
        assert_eq!(receipt.bootstrapper_sha256, None);
        assert!(final_directory.join("Warframe.x64.exe").is_file());
        assert!(!final_directory.join("dwmapi.dll").exists());
        assert!(!final_directory.join("wtsapi32.dll").exists());
        let manifest =
            crate::installed_manifest::load_manifest(&final_directory).expect("manifest");
        assert_eq!(manifest.bootstrapper_dll, None);
        assert!(manifest.applied_legacy_fixes.is_empty());
        let raw: serde_json::Value = serde_json::from_slice(
            &fs::read(final_directory.join(".openwf-launcher-manifest.json")).unwrap(),
        )
        .unwrap();
        assert!(raw["bootstrapperDll"].is_null());
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        let profile = app_root.join("profile");
        let launch =
            crate::launch_service::prepare_game_launch(&final_directory, &profile, 18123, 18443)
                .expect("launch preflight accepts the registry-verified no-DLL mode");
        assert_eq!(
            launch.arguments,
            vec!["-webserver:http://127.0.0.1:18123/api/".to_owned()]
        );
        assert_eq!(launch.endpoints.http_port, 18123);
        assert!(profile.is_dir());
        assert!(
            final_directory
                .join("OpenWF")
                .join("Client Config.json")
                .is_file()
        );

        let repair =
            crate::quick_repair::quick_repair_in_root(app_root, "steam-9176710083987114410")
                .expect("Quick Repair handles a no-Bootstrapper manifest");
        assert!(!repair.actions.iter().any(|item| {
            matches!(
                item.component.as_str(),
                "bootstrapper" | "sideloadify" | "hotfix"
            )
        }));
        assert!(!repair.warnings.iter().any(|warning| {
            warning.contains("dwmapi.dll")
                || warning.contains("wtsapi32.dll")
                || warning.contains("Bootstrapper")
                || warning.contains("Hotfix.owf")
        }));
        assert!(
            !repair
                .quarantine_files
                .iter()
                .any(|file| { matches!(file.as_str(), "dwmapi.dll" | "wtsapi32.dll") })
        );
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, false).status,
            "ok"
        );
    }

    #[test]
    fn install_refuses_a_tampered_seven_zip_before_extraction() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("synthetic");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("Warframe.x64.exe"), b"synthetic executable").unwrap();
        let archive = app_root
            .join("Launcher/cache")
            .join("patches")
            .join("synthetic.7z");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, b"synthetic archive bytes").unwrap();
        let archive_sha = sha256_file(&archive).unwrap();
        let layout = crate::layout::LauncherLayout::new(app_root);
        let seven_zip = layout.tools_dir().join("7z").join("7z.exe");
        fs::create_dir_all(seven_zip.parent().unwrap()).unwrap();
        fs::write(&seven_zip, b"tampered 7-Zip executable").unwrap();
        let final_directory = app_root.join("Games").join("steam-9176710083987114410");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-tampered-7z".to_owned(),
            catalog_id: "steam:9176710083987114410".to_owned(),
            target_version: "7.3.0".to_owned(),
            base_directory: base,
            patch_archive: Some(archive),
            archive_sha256: Some(archive_sha),
            seven_zip_executable: Some(seven_zip),
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: None,
            bootstrapper_dll: None,
            bootstrapper_sha256: None,
            patched_executable_sha256: "a".repeat(64),
            sideloadified_executable_sha256: "b".repeat(64),
            payload_extractor: PayloadExtractor::Directory7z,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-tampered-7z"),
            final_directory: final_directory.clone(),
        };
        let error = install_cached_build(&request).expect_err("tampered 7-Zip is refused");
        assert!(
            error
                .to_string()
                .contains("7-Zip tool integrity verification failed"),
            "unexpected error: {error}"
        );
        assert!(!final_directory.exists());
    }

    #[test]
    fn install_skips_a_cached_hotfix_without_a_matching_state_pin() {
        let root = tempdir().unwrap();
        let app_root = root.path();
        let base = app_root
            .join("Launcher/cache")
            .join("bases")
            .join("synthetic-hotfix");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("Warframe.x64.exe"), b"synthetic executable").unwrap();
        let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let layout = crate::layout::LauncherLayout::new(app_root);
        let bootstrapper_source = layout.bootstrapper_dir().join("dwmapi.dll");
        fs::create_dir_all(bootstrapper_source.parent().unwrap()).unwrap();
        fs::write(&bootstrapper_source, b"synthetic bootstrapper").unwrap();
        let bootstrapper_sha = sha256_file(&bootstrapper_source).unwrap();
        fs::write(
            bootstrapper_source.parent().unwrap().join("Hotfix.owf"),
            b"unverified cached hotfix",
        )
        .unwrap();
        let final_directory = app_root.join("Games").join("steam-123456789");
        let request = CachedBuildInstall {
            app_root: app_root.to_owned(),
            operation_id: "install-unverified-hotfix".to_owned(),
            catalog_id: "steam:123456789".to_owned(),
            target_version: "28.9.9".to_owned(),
            base_directory: base,
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            bootstrapper_source: Some(bootstrapper_source),
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            bootstrapper_sha256: Some(bootstrapper_sha),
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
            work_directory: app_root
                .join("Launcher/work/installs")
                .join("install-unverified-hotfix"),
            final_directory: final_directory.clone(),
        };
        install_cached_build(&request).expect("install succeeds without the unverified hotfix");
        assert!(final_directory.join("wtsapi32.dll").is_file());
        assert!(!final_directory.join("OpenWF").join("Hotfix.owf").exists());
    }

    fn stored_zip_with_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut crc = 0xFFFF_FFFF_u32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        let crc = !crc;
        let name = name.as_bytes();
        let size = data.len() as u32;
        let mut zip = Vec::new();
        zip.extend(0x0403_4b50_u32.to_le_bytes());
        zip.extend(20_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(crc.to_le_bytes());
        zip.extend(size.to_le_bytes());
        zip.extend(size.to_le_bytes());
        zip.extend((name.len() as u16).to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(name);
        zip.extend(data);
        let central_offset = zip.len() as u32;
        zip.extend(0x0201_4b50_u32.to_le_bytes());
        zip.extend(20_u16.to_le_bytes());
        zip.extend(20_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(crc.to_le_bytes());
        zip.extend(size.to_le_bytes());
        zip.extend(size.to_le_bytes());
        zip.extend((name.len() as u16).to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u32.to_le_bytes());
        zip.extend(0_u32.to_le_bytes());
        zip.extend(name);
        let central_size = zip.len() as u32 - central_offset;
        zip.extend(0x0605_4b50_u32.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip.extend(1_u16.to_le_bytes());
        zip.extend(1_u16.to_le_bytes());
        zip.extend(central_size.to_le_bytes());
        zip.extend(central_offset.to_le_bytes());
        zip.extend(0_u16.to_le_bytes());
        zip
    }

    #[test]
    fn install_uses_the_dynamic_cached_bootstrapper_instead_of_a_stale_plan_pin() {
        let policy = crate::toolchain::load_toolchain_policy().unwrap();
        let pinned_size = policy.bootstrapper.size_bytes as usize;
        for (label, size) in [
            ("larger", pinned_size + 199),
            ("same", pinned_size),
            ("smaller", pinned_size.saturating_sub(199).max(1)),
        ] {
            let temp = tempdir().unwrap();
            let app_root = temp.path().join("launcher");
            let base = app_root.join("Launcher/cache/bases/synthetic");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("Warframe.x64.exe"), b"synthetic executable").unwrap();
            let executable_sha = sha256_file(&base.join("Warframe.x64.exe")).unwrap();
            let bootstrapper_source = app_root.join("OpenWF-Core/Bootstrapper/dwmapi.dll");
            fs::create_dir_all(bootstrapper_source.parent().unwrap()).unwrap();
            let bytes: Vec<u8> = (0..size)
                .map(|index| ((index * 43 + size) % 251) as u8)
                .collect();
            fs::write(&bootstrapper_source, &bytes).unwrap();
            let dynamic_sha = sha256_file(&bootstrapper_source).unwrap();
            crate::bootstrapper_updates::save_state_for_test(
                &app_root,
                &crate::bootstrapper_updates::BootstrapperState {
                    schema_version: 1,
                    version: "0.14.3".to_owned(),
                    sha256: dynamic_sha.clone(),
                    hotfix: String::new(),
                    hotfix_sha256: String::new(),
                    updated_at: "2026-12-23T00:00:00Z".to_owned(),
                    last_check: None,
                },
            )
            .unwrap();
            let final_directory = app_root.join("Games/steam-123456789");
            let request = CachedBuildInstall {
                app_root: app_root.clone(),
                operation_id: "install-dynamic-bootstrapper".to_owned(),
                catalog_id: "steam:123456789".to_owned(),
                target_version: "28.9.9".to_owned(),
                base_directory: base,
                patch_archive: None,
                archive_sha256: None,
                seven_zip_executable: None,
                sideloadify_executable: None,
                sideloadify_sha256: None,
                bootstrapper_source: Some(bootstrapper_source.clone()),
                bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
                bootstrapper_sha256: Some(policy.bootstrapper.sha256.to_ascii_lowercase()),
                patched_executable_sha256: executable_sha.clone(),
                sideloadified_executable_sha256: executable_sha,
                payload_extractor: PayloadExtractor::SteamBase,
                wimlib_executable: None,
                wimlib_sha256: None,
                cached_wim_container: None,
                cached_wim_sha256: None,
                legacy_fixes: Vec::new(),
                work_directory: app_root
                    .join("Launcher/work/installs/install-dynamic-bootstrapper"),
                final_directory: final_directory.clone(),
            };
            install_cached_build(&request).unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(
                fs::read(final_directory.join("wtsapi32.dll")).unwrap(),
                bytes,
                "{label}"
            );
            assert_eq!(
                fs::read(&bootstrapper_source).unwrap(),
                bytes,
                "{label}: cached dwmapi.dll must stay intact"
            );
        }
    }
}
