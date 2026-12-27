//! Per-file integrity record for a launcher-installed game tree.
//!
//! This is local integrity metadata, not a signature: a party who can rewrite
//! the instance can also rewrite the manifest. It detects corruption, missing
//! files, and modifications relative to the hashes recorded from the verified
//! staged output during installation. No per-version baseline is bundled.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use openwf_core::recipes::BootstrapperDll;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::install_service::{InstallObserver, InstallProgress};
use crate::legacy_fixes::AppliedLegacyFix;

pub const INSTALLED_MANIFEST_FILE: &str = ".openwf-launcher-manifest.json";
const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_EXECUTABLE_NAME: &str = openwf_core::recipes::GAME_EXECUTABLE;
pub const INSTALL_KIND_CATALOG: &str = "catalogInstall";
pub const INSTALL_KIND_USER_IMPORT: &str = "userInstallationImport";
pub const INSTALL_KIND_EXISTING_GAME: &str = "existingGameImport";
const MAX_REPORTED_ISSUES: usize = 100;
const MAX_RESTRICTED_VALUES: usize = 64;

fn default_bootstrapper_dll() -> Option<String> {
    Some(BootstrapperDll::Dwmapi.file_name().to_owned())
}

fn default_executable_name() -> String {
    DEFAULT_EXECUTABLE_NAME.to_owned()
}

fn default_install_kind() -> String {
    INSTALL_KIND_CATALOG.to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledFile {
    /// Forward-slash relative path beneath the instance folder.
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppliedOptionalPatch {
    pub id: String,
    /// SHA-256 of the pinned optional patch archive.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledManifest {
    pub schema_version: u32,
    /// Stable catalog row identity. Empty for manifests written before M3.
    #[serde(default)]
    pub catalog_id: String,
    pub target_version: String,
    /// Modern game executables are patched by Sideloadify during install.
    /// Legacy manifests omitted this field; loading infers it from the version.
    #[serde(default)]
    pub sideload_required: bool,
    /// Actual Bootstrapper filename in this instance. Legacy manifests used
    /// `dwmapi.dll`; their missing field defaults to that historical name.
    /// Explicit null records a verified historical launch that needs no DLL.
    #[serde(default = "default_bootstrapper_dll")]
    pub bootstrapper_dll: Option<String>,
    /// Game executable launched inside this instance. Older manifests used
    /// `Warframe.x64.exe`; an explicit legacy runtime may record `Warframe.exe`.
    #[serde(default = "default_executable_name")]
    pub executable_name: String,
    /// Languages actually included in an imported build. Empty means the
    /// unrestricted/default set used by Steam and update-patch installs.
    #[serde(default)]
    pub supported_languages: Vec<String>,
    /// Graphics APIs actually included in an imported build. Empty is unrestricted.
    #[serde(default)]
    pub supported_graphics_drivers: Vec<String>,
    /// Source provenance such as `catalogInstall` or `userInstallationImport`.
    #[serde(default = "default_install_kind")]
    pub install_kind: String,
    pub operation_id: String,
    pub archive_sha256: String,
    /// File-affecting historical fixes applied to this staged tree. Missing
    /// in older manifests and therefore defaults to an empty list.
    #[serde(default)]
    pub applied_legacy_fixes: Vec<AppliedLegacyFix>,
    /// Optional user-requested overlays applied after installation. Older
    /// manifests omitted this field and therefore default to an empty list.
    #[serde(default)]
    pub applied_optional_patches: Vec<AppliedOptionalPatch>,
    pub files: Vec<InstalledFile>,
}

impl InstalledManifest {
    pub fn has_applied_optional_patch(&self, id: &str, sha256: &str) -> bool {
        self.applied_optional_patches
            .iter()
            .any(|patch| patch.id == id && patch.sha256.eq_ignore_ascii_case(sha256))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledIssue {
    pub path: String,
    /// missing, reparse_point, not_file, size_mismatch, or digest_mismatch.
    pub kind: &'static str,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledVerification {
    /// ok, damaged, missing_manifest, or invalid_manifest.
    pub status: &'static str,
    pub target_version: Option<String>,
    pub deep: bool,
    pub files_expected: usize,
    pub files_checked: usize,
    pub bytes_expected: u64,
    pub bytes_hashed: u64,
    pub issues: Vec<InstalledIssue>,
    pub issues_omitted: usize,
}

#[derive(Debug, Error)]
pub enum InstalledManifestError {
    #[error("integrity record missing: {0}")]
    Missing(String),
    #[error("integrity record invalid: {0}")]
    Invalid(String),
    #[error("installed-tree inspection failed: {0}")]
    Io(String),
}

fn file_sha256(
    path: &Path,
    observer: Option<&dyn InstallObserver>,
    phase: &'static str,
    done: &AtomicU64,
    reported: Option<&Mutex<u64>>,
    total: u64,
) -> Result<String, String> {
    if observer.is_some_and(InstallObserver::is_cancelled) {
        return Err("install cancelled; partial work was not committed".to_owned());
    }
    let mut since_report = 0_usize;
    crate::file_ops::sha256_file_with_hook(path, |count| {
        done.fetch_add(count as u64, Ordering::Relaxed);
        if let Some(observer) = observer {
            if observer.is_cancelled() {
                return Err(std::io::Error::other(
                    "install cancelled; partial work was not committed",
                ));
            }
            since_report += count;
            if since_report >= 16 * 1024 * 1024 {
                since_report = 0;
                let current = done.load(Ordering::Relaxed).min(total);
                if let Some(reported) = reported {
                    let mut last = reported.lock().unwrap_or_else(|e| e.into_inner());
                    if current > *last {
                        *last = current;
                        observer.report(InstallProgress {
                            phase,
                            message: "Fingerprinting installed files for integrity verification"
                                .to_owned(),
                            bytes_done: Some(current),
                            bytes_total: Some(total),
                        });
                    }
                } else {
                    observer.report(InstallProgress {
                        phase,
                        message: "Fingerprinting installed files for integrity verification"
                            .to_owned(),
                        bytes_done: Some(current),
                        bytes_total: Some(total),
                    });
                }
            }
        }
        Ok(())
    })
    .map_err(|error| error.to_string())
}

fn collect_staged_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf, u64)>,
    total: &mut u64,
) -> Result<(), String> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| format!("read directory {}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("directory entry: {error}"))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let kind = entry
            .file_type()
            .map_err(|error| format!("inspect {}: {error}", entry.path().display()))?;
        if kind.is_symlink() {
            return Err(format!(
                "refusing to fingerprint reparse point: {}",
                entry.path().display()
            ));
        }
        if kind.is_dir() {
            // Warframe legitimately grows and rewrites its Launcher/cache/index files
            // during launch and gameplay. They are generated mutable state,
            // not immutable install payload, and must not poison verification.
            if entry.path().parent() == Some(root)
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("Cache.Windows"))
            {
                continue;
            }
            collect_staged_files(root, &entry.path(), files, total)?;
        } else if kind.is_file() {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|error| format!("relative path: {error}"))?;
            let parts = relative
                .components()
                .map(|part| match part {
                    Component::Normal(text) => text
                        .to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "file name is not valid UTF-8".to_owned()),
                    _ => Err("unexpected relative path component".to_owned()),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let key = parts.join("/");
            if key == INSTALLED_MANIFEST_FILE {
                continue;
            }
            let size = entry
                .metadata()
                .map_err(|error| format!("metadata {}: {error}", path.display()))?
                .len();
            *total = total.saturating_add(size);
            files.push((key, path, size));
        } else {
            return Err(format!(
                "refusing non-regular file in output: {}",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

/// Hash a completely staged output and write its manifest before the directory
/// is renamed into service. The manifest itself is not listed as a game file.
pub fn write_staged_manifest(
    staged_directory: &Path,
    catalog_id: &str,
    target_version: &str,
    bootstrapper_dll: &str,
    operation_id: &str,
    archive_sha256: &str,
    observer: Option<&dyn InstallObserver>,
) -> Result<InstalledManifest, String> {
    write_staged_manifest_with_options(
        staged_directory,
        catalog_id,
        target_version,
        Some(bootstrapper_dll),
        operation_id,
        archive_sha256,
        &[],
        observer,
    )
}

/// Additional metadata recorded for Stage 3 imported builds. Ordinary cached
/// installations use the defaults through the existing write wrappers.
#[derive(Debug, Clone, Copy)]
pub struct ManifestWriteMetadata<'a> {
    pub executable_name: &'a str,
    pub supported_languages: &'a [String],
    pub supported_graphics_drivers: &'a [String],
    pub install_kind: &'a str,
    /// Explicit override for imports whose target label is not a catalog version.
    /// `None` keeps the version-derived capability rule for normal installs.
    pub sideload_required: Option<bool>,
}

/// Installer entry point: permits a registry-verified no-Bootstrapper target
/// and records the historical overlays applied after base/patch assembly.
#[allow(clippy::too_many_arguments)]
pub fn write_staged_manifest_with_options(
    staged_directory: &Path,
    catalog_id: &str,
    target_version: &str,
    bootstrapper_dll: Option<&str>,
    operation_id: &str,
    archive_sha256: &str,
    applied_legacy_fixes: &[AppliedLegacyFix],
    observer: Option<&dyn InstallObserver>,
) -> Result<InstalledManifest, String> {
    let metadata = ManifestWriteMetadata {
        executable_name: DEFAULT_EXECUTABLE_NAME,
        supported_languages: &[],
        supported_graphics_drivers: &[],
        install_kind: INSTALL_KIND_CATALOG,
        sideload_required: None,
    };
    write_staged_manifest_with_metadata(
        staged_directory,
        catalog_id,
        target_version,
        bootstrapper_dll,
        operation_id,
        archive_sha256,
        applied_legacy_fixes,
        &metadata,
        observer,
    )
}

/// Write a manifest with explicit executable name, supported build options and
/// source provenance. Used by the Stage 3 completed-folder importer.
#[allow(clippy::too_many_arguments)]
pub fn write_staged_manifest_with_metadata(
    staged_directory: &Path,
    catalog_id: &str,
    target_version: &str,
    bootstrapper_dll: Option<&str>,
    operation_id: &str,
    archive_sha256: &str,
    applied_legacy_fixes: &[AppliedLegacyFix],
    metadata: &ManifestWriteMetadata<'_>,
    observer: Option<&dyn InstallObserver>,
) -> Result<InstalledManifest, String> {
    let mut paths = Vec::new();
    let mut total = 0_u64;
    collect_staged_files(staged_directory, staged_directory, &mut paths, &mut total)?;
    if paths.is_empty() {
        return Err("staged output contains no files to fingerprint".to_owned());
    }
    if let Some(observer) = observer {
        observer.report(InstallProgress {
            phase: "hashing_output",
            message: "Fingerprinting installed files for integrity verification".to_owned(),
            bytes_done: Some(0),
            bytes_total: Some(total),
        });
    }
    let done = AtomicU64::new(0);
    let reported = Mutex::new(0_u64);
    let files: Vec<InstalledFile> = paths
        .into_par_iter()
        .map(|(key, path, size)| {
            let digest = file_sha256(
                &path,
                observer,
                "hashing_output",
                &done,
                Some(&reported),
                total,
            )?;
            Ok(InstalledFile {
                path: key,
                size,
                sha256: digest,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let manifest = InstalledManifest {
        schema_version: SCHEMA_VERSION,
        catalog_id: catalog_id.to_owned(),
        target_version: target_version.to_owned(),
        sideload_required: metadata.sideload_required.unwrap_or(
            openwf_core::recipes::capabilities_for_game_version(target_version).sideload_required
                == Some(true),
        ),
        bootstrapper_dll: bootstrapper_dll.map(str::to_owned),
        executable_name: metadata.executable_name.to_owned(),
        supported_languages: metadata.supported_languages.to_vec(),
        supported_graphics_drivers: metadata.supported_graphics_drivers.to_vec(),
        install_kind: metadata.install_kind.to_owned(),
        operation_id: operation_id.to_owned(),
        archive_sha256: archive_sha256.trim().to_ascii_lowercase(),
        applied_legacy_fixes: applied_legacy_fixes.to_vec(),
        applied_optional_patches: Vec::new(),
        files,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("serialize integrity record: {error}"))?;
    fs::write(staged_directory.join(INSTALLED_MANIFEST_FILE), bytes)
        .map_err(|error| format!("write integrity record: {error}"))?;
    Ok(manifest)
}

fn validate_manifest(
    mut manifest: InstalledManifest,
) -> Result<InstalledManifest, InstalledManifestError> {
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(InstalledManifestError::Invalid(format!(
            "unsupported schema {}",
            manifest.schema_version
        )));
    }
    if manifest.files.is_empty() {
        return Err(InstalledManifestError::Invalid(
            "manifest contains no files".to_owned(),
        ));
    }
    if !manifest.catalog_id.is_empty()
        && crate::catalog_identity::catalog_storage_id(&manifest.catalog_id).is_err()
    {
        return Err(InstalledManifestError::Invalid(
            "invalid stable catalog identifier".to_owned(),
        ));
    }
    let special_runtime = crate::user_install_import::special_runtime_for(
        &manifest.catalog_id,
        &manifest.target_version,
    )
    .map_err(InstalledManifestError::Invalid)?;
    if let Some(runtime) = special_runtime {
        if manifest.executable_name != runtime.executable_name {
            return Err(InstalledManifestError::Invalid(format!(
                "{} requires executable {}, not {:?}",
                runtime.label, runtime.executable_name, manifest.executable_name
            )));
        }
        if manifest.bootstrapper_dll != runtime.bootstrapper_dll {
            return Err(InstalledManifestError::Invalid(format!(
                "{} requires Bootstrapper {:?}, not {:?}",
                runtime.label, runtime.bootstrapper_dll, manifest.bootstrapper_dll
            )));
        }
    } else if manifest.executable_name != DEFAULT_EXECUTABLE_NAME {
        return Err(InstalledManifestError::Invalid(format!(
            "unsupported executable filename {:?} for this build",
            manifest.executable_name
        )));
    }
    if manifest.install_kind != INSTALL_KIND_CATALOG
        && manifest.install_kind != INSTALL_KIND_USER_IMPORT
        && manifest.install_kind != INSTALL_KIND_EXISTING_GAME
    {
        return Err(InstalledManifestError::Invalid(format!(
            "unsupported installKind {:?}",
            manifest.install_kind
        )));
    }
    if manifest.install_kind == INSTALL_KIND_USER_IMPORT
        && !manifest.catalog_id.starts_with("user:")
    {
        return Err(InstalledManifestError::Invalid(
            "userInstallationImport provenance requires a user-installation catalog row".to_owned(),
        ));
    }
    if manifest.install_kind == INSTALL_KIND_EXISTING_GAME && manifest.catalog_id.is_empty() {
        return Err(InstalledManifestError::Invalid(
            "existingGameImport provenance requires a catalog or custom identifier".to_owned(),
        ));
    }
    validate_supported_values("supportedLanguages", &manifest.supported_languages)?;
    validate_supported_values(
        "supportedGraphicsDrivers",
        &manifest.supported_graphics_drivers,
    )?;
    let required_bootstrapper = match manifest.bootstrapper_dll.as_deref() {
        Some(dll) => {
            if special_runtime.is_none() && !is_supported_bootstrapper(dll) {
                return Err(InstalledManifestError::Invalid(format!(
                    "unsupported Bootstrapper filename {dll:?}"
                )));
            }
            Some(dll)
        }
        None => {
            let allowed = special_runtime.is_some_and(|runtime| runtime.bootstrapper_dll.is_none())
                || (!manifest.catalog_id.is_empty()
                    && crate::legacy_fixes::bootstrapper_not_required(
                        &manifest.catalog_id,
                        &manifest.target_version,
                    )
                    .unwrap_or(false));
            if !allowed {
                return Err(InstalledManifestError::Invalid(
                    "manifest omits the Bootstrapper for a target that does not declare a no-DLL launch mode"
                        .to_owned(),
                ));
            }
            None
        }
    };
    if !manifest.sideload_required
        && openwf_core::recipes::capabilities_for_game_version(&manifest.target_version)
            .sideload_required
            == Some(true)
    {
        // Manifests written before this flag existed still describe modern
        // installs that went through the mandatory Sideloadify stage.
        manifest.sideload_required = true;
    }
    let mut seen = HashSet::new();
    for file in &manifest.files {
        let path = Path::new(&file.path);
        if file.path.is_empty()
            || file.path.contains('\\')
            || file.path.contains(':')
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || !seen.insert(file.path.to_ascii_lowercase())
        {
            return Err(InstalledManifestError::Invalid(format!(
                "unsafe or duplicate file path {:?}",
                file.path
            )));
        }
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(InstalledManifestError::Invalid(format!(
                "invalid digest for {}",
                file.path
            )));
        }
    }
    let mut required_files = vec![manifest.executable_name.clone()];
    if let Some(dll) = required_bootstrapper {
        required_files.push(dll.to_owned());
    }
    if let Some(runtime) = special_runtime {
        required_files.extend(runtime.files.iter().map(|file| file.name.clone()));
        required_files.sort();
        required_files.dedup();
    }
    for required in required_files {
        if !manifest.files.iter().any(|file| file.path == required) {
            return Err(InstalledManifestError::Invalid(format!(
                "core file {required} is not recorded"
            )));
        }
    }
    let mut applied_ids = HashSet::new();
    for fix in &manifest.applied_legacy_fixes {
        if fix.id.is_empty()
            || fix.id.len() > 96
            || !fix
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            || !applied_ids.insert(fix.id.as_str())
        {
            return Err(InstalledManifestError::Invalid(format!(
                "invalid or duplicate applied legacy fix ID {:?}",
                fix.id
            )));
        }
        if fix.sha256.len() != 64 || !fix.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(InstalledManifestError::Invalid(format!(
                "invalid applied legacy fix digest for {}",
                fix.id
            )));
        }
    }
    let mut applied_optional_ids = HashSet::new();
    for patch in &manifest.applied_optional_patches {
        if patch.id.is_empty()
            || patch.id.len() > 96
            || !patch
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            || !applied_optional_ids.insert(patch.id.as_str())
        {
            return Err(InstalledManifestError::Invalid(format!(
                "invalid or duplicate applied optional patch ID {:?}",
                patch.id
            )));
        }
        if patch.sha256.len() != 64 || !patch.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(InstalledManifestError::Invalid(format!(
                "invalid applied optional patch digest for {}",
                patch.id
            )));
        }
    }
    Ok(manifest)
}

fn is_supported_bootstrapper(value: &str) -> bool {
    value == BootstrapperDll::Dwmapi.file_name() || value == BootstrapperDll::Wtsapi32.file_name()
}

fn validate_supported_values(label: &str, values: &[String]) -> Result<(), InstalledManifestError> {
    if values.len() > MAX_RESTRICTED_VALUES {
        return Err(InstalledManifestError::Invalid(format!(
            "{label} contains too many values"
        )));
    }
    let mut seen = HashSet::new();
    for value in values {
        if value.is_empty()
            || value.len() > 32
            || value.chars().any(char::is_control)
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || !seen.insert(value.to_ascii_lowercase())
        {
            return Err(InstalledManifestError::Invalid(format!(
                "{label} contains an invalid or duplicate value {value:?}"
            )));
        }
    }
    Ok(())
}

pub fn load_manifest(
    instance_directory: &Path,
) -> Result<InstalledManifest, InstalledManifestError> {
    let path = instance_directory.join(INSTALLED_MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            InstalledManifestError::Missing(path.display().to_string())
        } else {
            InstalledManifestError::Io(format!("read {}: {error}", path.display()))
        }
    })?;
    let manifest: InstalledManifest = serde_json::from_slice(&bytes)
        .map_err(|error| InstalledManifestError::Invalid(error.to_string()))?;
    validate_manifest(manifest)
}

fn save_manifest(instance_directory: &Path, manifest: &InstalledManifest) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| format!("serialize manifest: {error}"))?;
    bytes.push(b'\n');
    crate::file_ops::atomic_write(&instance_directory.join(INSTALLED_MANIFEST_FILE), &bytes)
        .map_err(|error| format!("write installed manifest: {error}"))
}

/// Keep the integrity record aligned with a launcher-managed Bootstrapper
/// replacement. No other installed file is changed or hashed.
pub fn update_bootstrapper_record(
    instance_directory: &Path,
    file_name: &str,
    size: u64,
    sha256: &str,
) -> Result<bool, String> {
    let mut manifest = load_manifest(instance_directory).map_err(|error| error.to_string())?;
    if manifest.bootstrapper_dll.as_deref() != Some(file_name) {
        return Err(format!(
            "manifest expects {:?} but the managed Bootstrapper file is {file_name}",
            manifest.bootstrapper_dll
        ));
    }
    write_recorded_file_update(instance_directory, &mut manifest, file_name, size, sha256)
}

/// Update one recorded top-level or nested managed file after a verified
/// restore/update. Used for stage-3 side-by-side runtime files as well.
pub(crate) fn update_recorded_file(
    instance_directory: &Path,
    file_name: &str,
    size: u64,
    sha256: &str,
) -> Result<bool, String> {
    let mut manifest = load_manifest(instance_directory).map_err(|error| error.to_string())?;
    write_recorded_file_update(instance_directory, &mut manifest, file_name, size, sha256)
}

fn write_recorded_file_update(
    instance_directory: &Path,
    manifest: &mut InstalledManifest,
    file_name: &str,
    size: u64,
    sha256: &str,
) -> Result<bool, String> {
    let Some(file) = manifest
        .files
        .iter_mut()
        .find(|file| file.path == file_name)
    else {
        return Err(format!("manifest does not record {file_name}"));
    };
    if file.size == size && file.sha256.eq_ignore_ascii_case(sha256) {
        return Ok(false);
    }
    file.size = size;
    file.sha256 = sha256.to_ascii_lowercase();
    save_manifest(instance_directory, manifest)?;
    Ok(true)
}

/// Refresh the game executable record only after Sideloadify reports that it
/// actually transformed the executable.
pub fn update_executable_record(
    instance_directory: &Path,
    size: u64,
    sha256: &str,
) -> Result<bool, String> {
    let mut manifest = load_manifest(instance_directory).map_err(|error| error.to_string())?;
    let executable_name = manifest.executable_name.clone();
    let Some(file) = manifest
        .files
        .iter_mut()
        .find(|file| file.path == executable_name)
    else {
        return Err(format!("manifest does not record {executable_name}"));
    };
    if file.size == size && file.sha256.eq_ignore_ascii_case(sha256) {
        return Ok(false);
    }
    file.size = size;
    file.sha256 = sha256.to_ascii_lowercase();
    save_manifest(instance_directory, &manifest)?;
    Ok(true)
}

/// Add, update, or remove the dynamic `OpenWF/Hotfix.owf` record. An empty
/// active state removes the record so a deliberately stale hotfix is not
/// reported as corruption.
pub fn update_hotfix_record(
    instance_directory: &Path,
    active: Option<(&str, u64)>,
) -> Result<bool, String> {
    const PATH: &str = "OpenWF/Hotfix.owf";
    let mut manifest = load_manifest(instance_directory).map_err(|error| error.to_string())?;
    let position = manifest.files.iter().position(|file| file.path == PATH);
    let changed = match (active, position) {
        (Some((sha256, size)), Some(index)) => {
            let file = &mut manifest.files[index];
            if file.size == size && file.sha256.eq_ignore_ascii_case(sha256) {
                false
            } else {
                file.size = size;
                file.sha256 = sha256.to_ascii_lowercase();
                true
            }
        }
        (Some((sha256, size)), None) => {
            manifest.files.push(InstalledFile {
                path: PATH.to_owned(),
                size,
                sha256: sha256.to_ascii_lowercase(),
            });
            manifest
                .files
                .sort_by(|left, right| left.path.cmp(&right.path));
            true
        }
        (None, Some(index)) => {
            manifest.files.remove(index);
            true
        }
        (None, None) => false,
    };
    if changed {
        save_manifest(instance_directory, &manifest)?;
    }
    Ok(changed)
}

/// Record an optional overlay only after every extracted member has been
/// deployed and hash-verified. Updated files stay in the integrity manifest and
/// newly introduced files (such as the patch README) are added to it.
pub(crate) fn record_optional_patch_applied(
    instance_directory: &Path,
    patch_id: &str,
    patch_sha256: &str,
    files: &[(String, u64, String)],
) -> Result<bool, String> {
    if patch_id.is_empty()
        || patch_id.len() > 96
        || !patch_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err("optional patch ID is invalid".to_owned());
    }
    if patch_sha256.len() != 64 || !patch_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("optional patch SHA-256 is invalid".to_owned());
    }
    if files.is_empty() {
        return Err("optional patch did not record any files".to_owned());
    }
    let mut manifest = load_manifest(instance_directory).map_err(|error| error.to_string())?;
    if manifest.has_applied_optional_patch(patch_id, patch_sha256) {
        return Ok(false);
    }
    let mut seen = HashSet::new();
    for (path, size, sha256) in files {
        let relative = Path::new(path);
        if path.is_empty()
            || path.contains('\\')
            || path.contains(':')
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || !seen.insert(path.to_ascii_lowercase())
        {
            return Err(format!(
                "optional patch recorded an unsafe file path {path:?}"
            ));
        }
        if *size == 0 || sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!("optional patch file {path} has invalid metadata"));
        }
    }
    let mut files_changed = false;
    for (path, size, sha256) in files {
        let digest = sha256.to_ascii_lowercase();
        if let Some(file) = manifest
            .files
            .iter_mut()
            .find(|file| file.path.eq_ignore_ascii_case(path))
        {
            if file.size != *size || !file.sha256.eq_ignore_ascii_case(&digest) {
                file.size = *size;
                file.sha256 = digest;
                files_changed = true;
            }
        } else {
            manifest.files.push(InstalledFile {
                path: path.clone(),
                size: *size,
                sha256: digest,
            });
            files_changed = true;
        }
    }
    if files_changed {
        manifest
            .files
            .sort_by(|left, right| left.path.cmp(&right.path));
    }
    if let Some(applied) = manifest
        .applied_optional_patches
        .iter_mut()
        .find(|applied| applied.id == patch_id)
    {
        applied.sha256 = patch_sha256.to_ascii_lowercase();
    } else {
        manifest
            .applied_optional_patches
            .push(AppliedOptionalPatch {
                id: patch_id.to_owned(),
                sha256: patch_sha256.to_ascii_lowercase(),
            });
    }
    save_manifest(instance_directory, &manifest)?;
    Ok(true)
}

fn invalid_result(deep: bool, status: &'static str) -> InstalledVerification {
    InstalledVerification {
        status,
        target_version: None,
        deep,
        files_expected: 0,
        files_checked: 0,
        bytes_expected: 0,
        bytes_hashed: 0,
        issues: Vec::new(),
        issues_omitted: 0,
    }
}

/// Quick verification checks every file in the local install manifest for
/// presence and size and hashes the executable and Bootstrapper. Deep
/// verification hashes every listed file.
pub fn verify_installed(instance_directory: &Path, deep: bool) -> InstalledVerification {
    verify_installed_uncached(instance_directory, deep)
}

/// Fully re-hash without consulting the quick-check cache. Launch preflight
/// and deep verification use this path.
fn verify_installed_uncached(instance_directory: &Path, deep: bool) -> InstalledVerification {
    let manifest = match load_manifest(instance_directory) {
        Ok(manifest) => manifest,
        Err(InstalledManifestError::Missing(_)) => {
            return invalid_result(deep, "missing_manifest");
        }
        Err(_) => return invalid_result(deep, "invalid_manifest"),
    };
    verify_with_expected(instance_directory, &manifest, deep)
}

/// Quick UI checks may reuse recently verified core-file hashes when the
/// manifest and each hashed file keep the same size and modified time. Deep
/// checks and launch preflight never read or update this cache.
pub fn verify_installed_cached(instance_directory: &Path, deep: bool) -> InstalledVerification {
    if deep {
        return verify_installed_uncached(instance_directory, true);
    }
    let manifest = match load_manifest(instance_directory) {
        Ok(manifest) => manifest,
        Err(InstalledManifestError::Missing(_)) => {
            return invalid_result(false, "missing_manifest");
        }
        Err(_) => return invalid_result(false, "invalid_manifest"),
    };
    verify_installed_with_manifest_cached(instance_directory, &manifest, false)
}

/// Reuse an already-loaded manifest during the installed-build scan instead of
/// reading the launcher manifest a second time.
pub(crate) fn verify_installed_with_manifest_cached(
    instance_directory: &Path,
    manifest: &InstalledManifest,
    deep: bool,
) -> InstalledVerification {
    if deep {
        return verify_with_expected(instance_directory, manifest, true);
    }
    let mut guard = INSTALLED_HASH_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(HashMap::new());
    }
    verify_with_expected_using_cache(instance_directory, manifest, false, &mut guard).0
}

/// Launch preflight must stay strict: it never reuses the quick UI cache.
pub fn verify_installed_for_launch(instance_directory: &Path) -> InstalledVerification {
    verify_installed_uncached(instance_directory, false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstalledFileStamp {
    size: u64,
    modified: SystemTime,
}

impl InstalledFileStamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

#[derive(Debug, Clone)]
struct CachedFileHash {
    stamp: InstalledFileStamp,
    expected_sha256: String,
}

#[derive(Debug)]
struct CachedInstanceHashes {
    manifest_stamp: InstalledFileStamp,
    files: HashMap<String, CachedFileHash>,
}

type InstalledHashCache = Option<HashMap<PathBuf, CachedInstanceHashes>>;

static INSTALLED_HASH_CACHE: Mutex<InstalledHashCache> = Mutex::new(None);

fn verify_with_expected(
    instance_directory: &Path,
    manifest: &InstalledManifest,
    deep: bool,
) -> InstalledVerification {
    verify_with_expected_using_cache(instance_directory, manifest, deep, &mut None).0
}

#[derive(Clone)]
enum CheckedParent {
    Regular,
    Issue(&'static str, String),
}

fn verify_with_expected_using_cache(
    instance_directory: &Path,
    manifest: &InstalledManifest,
    deep: bool,
    cache: &mut InstalledHashCache,
) -> (InstalledVerification, bool) {
    let special_runtime = crate::user_install_import::special_runtime_for(
        &manifest.catalog_id,
        &manifest.target_version,
    )
    .ok()
    .flatten();
    let bytes_expected = manifest.files.iter().map(|file| file.size).sum();
    let mut result = InstalledVerification {
        status: "ok",
        target_version: Some(manifest.target_version.clone()),
        deep,
        files_expected: manifest.files.len(),
        files_checked: 0,
        bytes_expected,
        bytes_hashed: 0,
        issues: Vec::new(),
        issues_omitted: 0,
    };
    let manifest_stamp = cache
        .as_ref()
        .and_then(|_| InstalledFileStamp::read(&instance_directory.join(INSTALLED_MANIFEST_FILE)));
    let mut previous_hashes = cache
        .as_ref()
        .zip(manifest_stamp.as_ref())
        .and_then(|(entries, stamp)| {
            entries
                .get(instance_directory)
                .filter(|entry| &entry.manifest_stamp == stamp)
                .map(|entry| entry.files.clone())
        })
        .unwrap_or_default();
    let cache_allowed = !deep && cache.is_some() && manifest_stamp.is_some();
    let mut verified_hashes = HashMap::new();
    let mut cache_hit = false;
    let mut parent_states: HashMap<PathBuf, CheckedParent> = HashMap::new();
    for file in &manifest.files {
        let mut relative = PathBuf::new();
        let mut parents_regular = true;
        let parts: Vec<_> = file.path.split('/').collect();
        for (index, part) in parts.iter().enumerate() {
            relative.push(part);
            let candidate = instance_directory.join(&relative);
            if index + 1 < parts.len() {
                // Nested build trees repeat the same parent folders for
                // hundreds of files. Inspect each unique parent once.
                let state = parent_states
                    .entry(relative.clone())
                    .or_insert_with(|| match fs::symlink_metadata(&candidate) {
                        Ok(metadata)
                            if crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata) =>
                        {
                            CheckedParent::Issue(
                                "reparse_point",
                                "A symlink, junction, or other reparse point replaces an installed path."
                                    .to_owned(),
                            )
                        }
                        Ok(metadata) if !metadata.is_dir() => CheckedParent::Issue(
                            "not_file",
                            "A parent path is no longer a regular directory.".to_owned(),
                        ),
                        Ok(_) => CheckedParent::Regular,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            CheckedParent::Issue(
                                "missing",
                                "The recorded file is missing from the installed build."
                                    .to_owned(),
                            )
                        }
                        Err(error) => CheckedParent::Issue(
                            "not_file",
                            format!("Could not inspect this recorded path: {error}"),
                        ),
                    })
                    .clone();
                if let CheckedParent::Issue(kind, detail) = state {
                    result.issues.push(InstalledIssue {
                        path: file.path.clone(),
                        kind,
                        detail,
                    });
                    parents_regular = false;
                    break;
                }
                continue;
            }
            match fs::symlink_metadata(&candidate) {
                Ok(metadata)
                    if crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata) =>
                {
                    result.issues.push(InstalledIssue {
                        path: file.path.clone(),
                        kind: "reparse_point",
                        detail: "A symlink, junction, or other reparse point replaces an installed path.".to_owned(),
                    });
                    parents_regular = false;
                    break;
                }
                Ok(metadata) if !metadata.is_file() => {
                    result.issues.push(InstalledIssue {
                        path: file.path.clone(),
                        kind: "not_file",
                        detail: "The recorded file is no longer a regular file.".to_owned(),
                    });
                    parents_regular = false;
                    break;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    result.issues.push(InstalledIssue {
                        path: file.path.clone(),
                        kind: "missing",
                        detail: "The recorded file is missing from the installed build.".to_owned(),
                    });
                    parents_regular = false;
                    break;
                }
                Err(error) => {
                    result.issues.push(InstalledIssue {
                        path: file.path.clone(),
                        kind: "not_file",
                        detail: format!("Could not inspect this recorded path: {error}"),
                    });
                    parents_regular = false;
                    break;
                }
            }
        }
        if !parents_regular {
            continue;
        }
        let candidate =
            instance_directory.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let metadata = match fs::metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) => {
                let (kind, detail) = if error.kind() == std::io::ErrorKind::NotFound {
                    (
                        "missing",
                        "The recorded file disappeared while integrity was being verified."
                            .to_owned(),
                    )
                } else {
                    (
                        "not_file",
                        format!("Could not inspect this recorded path: {error}"),
                    )
                };
                result.issues.push(InstalledIssue {
                    path: file.path.clone(),
                    kind,
                    detail,
                });
                continue;
            }
        };
        if metadata.len() != file.size {
            result.issues.push(InstalledIssue {
                path: file.path.clone(),
                kind: "size_mismatch",
                detail: format!("Expected {} bytes, found {}.", file.size, metadata.len()),
            });
            continue;
        }
        let critical_special_file = special_runtime.is_some_and(|runtime| {
            runtime
                .files
                .iter()
                .any(|candidate| candidate.name == file.path)
        });
        let should_hash = deep
            || file.path == manifest.executable_name
            || manifest.bootstrapper_dll.as_deref() == Some(file.path.as_str())
            || critical_special_file;
        if should_hash {
            let stamp = std::fs::symlink_metadata(&candidate)
                .ok()
                .and_then(|metadata| {
                    if !metadata.file_type().is_file() {
                        return None;
                    }
                    Some(InstalledFileStamp {
                        size: metadata.len(),
                        modified: metadata.modified().ok()?,
                    })
                });
            let cached_match = cache_allowed
                && stamp.as_ref().is_some_and(|current| {
                    previous_hashes.get(&file.path).is_some_and(|cached| {
                        &cached.stamp == current
                            && cached.expected_sha256.eq_ignore_ascii_case(&file.sha256)
                    })
                });
            if cached_match {
                cache_hit = true;
                result.bytes_hashed = result.bytes_hashed.saturating_add(file.size);
                if let Some(stamp) = stamp {
                    verified_hashes.insert(
                        file.path.clone(),
                        CachedFileHash {
                            stamp,
                            expected_sha256: file.sha256.clone(),
                        },
                    );
                }
                result.files_checked += 1;
                continue;
            }
            let ignored = AtomicU64::new(0);
            match file_sha256(&candidate, None, "verifying", &ignored, None, file.size) {
                Ok(actual) if actual.eq_ignore_ascii_case(&file.sha256) => {
                    result.bytes_hashed = result.bytes_hashed.saturating_add(file.size);
                    if cache_allowed && let Some(stamp) = stamp {
                        verified_hashes.insert(
                            file.path.clone(),
                            CachedFileHash {
                                stamp,
                                expected_sha256: file.sha256.clone(),
                            },
                        );
                    }
                }
                Ok(actual) => result.issues.push(InstalledIssue {
                    path: file.path.clone(),
                    kind: "digest_mismatch",
                    detail: format!("Expected SHA-256 {}, found {actual}.", file.sha256),
                }),
                Err(error) => result.issues.push(InstalledIssue {
                    path: file.path.clone(),
                    kind: "not_file",
                    detail: error,
                }),
            }
            previous_hashes.remove(&file.path);
        }
        result.files_checked += 1;
    }
    if result.issues.len() > MAX_REPORTED_ISSUES {
        result.issues_omitted = result.issues.len() - MAX_REPORTED_ISSUES;
        result.issues.truncate(MAX_REPORTED_ISSUES);
    }
    if !result.issues.is_empty() {
        result.status = "damaged";
    }
    if let Some(entries) = cache.as_mut() {
        if result.status == "ok"
            && cache_allowed
            && let Some(manifest_stamp) = manifest_stamp
        {
            entries.insert(
                instance_directory.to_path_buf(),
                CachedInstanceHashes {
                    manifest_stamp,
                    files: verified_hashes,
                },
            );
        } else if result.status != "ok" {
            entries.remove(instance_directory);
        }
    }
    (result, cache_hit)
}

#[cfg(test)]
mod tests {
    use super::{
        INSTALL_KIND_CATALOG, INSTALLED_MANIFEST_FILE, InstalledHashCache, load_manifest,
        verify_installed, verify_installed_for_launch, verify_with_expected,
        verify_with_expected_using_cache, write_staged_manifest,
    };
    use tempfile::tempdir;

    #[test]
    fn manifest_detects_missing_size_changed_and_same_size_content_damage() {
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(root.path().join("dwmapi.dll"), b"boot").unwrap();
        std::fs::create_dir(root.path().join("payload")).unwrap();
        std::fs::write(root.path().join("payload").join("data.bin"), b"data").unwrap();
        let manifest = write_staged_manifest(
            root.path(),
            "patch:test",
            "test",
            "dwmapi.dll",
            "op",
            &"a".repeat(64),
            None,
        )
        .unwrap();
        assert!(root.path().join(INSTALLED_MANIFEST_FILE).is_file());
        let quick = verify_with_expected(root.path(), &manifest, false);
        assert_eq!(quick.status, "ok");
        assert_eq!(quick.files_expected, 3);
        let deep = verify_with_expected(root.path(), &manifest, true);
        assert_eq!(deep.status, "ok");
        assert_eq!(deep.bytes_hashed, 12);

        std::fs::write(root.path().join("Warframe.x64.exe"), b"evil").unwrap();
        let changed_exe = verify_with_expected(root.path(), &manifest, false);
        assert_eq!(changed_exe.status, "damaged");
        assert_eq!(changed_exe.issues[0].kind, "digest_mismatch");
        std::fs::write(root.path().join("Warframe.x64.exe"), b"game").unwrap();

        std::fs::write(root.path().join("payload").join("data.bin"), b"DATA").unwrap();
        assert_eq!(
            verify_with_expected(root.path(), &manifest, false).status,
            "ok"
        );
        let deep_changed = verify_with_expected(root.path(), &manifest, true);
        assert_eq!(deep_changed.status, "damaged");
        assert_eq!(deep_changed.issues[0].kind, "digest_mismatch");

        std::fs::remove_file(root.path().join("payload").join("data.bin")).unwrap();
        let missing = verify_with_expected(root.path(), &manifest, false);
        assert_eq!(missing.status, "damaged");
        assert_eq!(missing.issues[0].kind, "missing");
        std::fs::write(root.path().join("payload").join("data.bin"), b"longer").unwrap();
        let resized = verify_with_expected(root.path(), &manifest, false);
        assert_eq!(resized.issues[0].kind, "size_mismatch");
    }

    #[test]
    fn missing_invalid_and_traversal_manifests_fail_closed() {
        let root = tempdir().unwrap();
        assert_eq!(
            verify_installed(root.path(), false).status,
            "missing_manifest"
        );
        let mut manifest = super::InstalledManifest {
            schema_version: 1,
            catalog_id: String::new(),
            target_version: "test".to_owned(),
            sideload_required: false,
            bootstrapper_dll: Some("dwmapi.dll".to_owned()),
            executable_name: "Warframe.x64.exe".to_owned(),
            supported_languages: Vec::new(),
            supported_graphics_drivers: Vec::new(),
            install_kind: "catalogInstall".to_owned(),
            operation_id: "op".to_owned(),
            archive_sha256: "a".repeat(64),
            applied_legacy_fixes: Vec::new(),
            applied_optional_patches: Vec::new(),
            files: vec![super::InstalledFile {
                path: "../outside".to_owned(),
                size: 1,
                sha256: "b".repeat(64),
            }],
        };
        std::fs::write(
            root.path().join(INSTALLED_MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(load_manifest(root.path()).is_err());
        assert_eq!(
            verify_installed(root.path(), true).status,
            "invalid_manifest"
        );
        manifest.files[0].path = "Warframe.x64.exe".to_owned();
        std::fs::write(root.path().join("Warframe.x64.exe"), b"x").unwrap();
        std::fs::write(
            root.path().join(INSTALLED_MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(
            load_manifest(root.path()).is_err(),
            "core DLL must be recorded"
        );
    }

    #[test]
    fn any_version_records_its_own_manifest_and_ignores_mutable_caches() {
        let root = tempdir().unwrap();
        let staged = root.path().join("staged");
        std::fs::create_dir_all(staged.join("Cache.Windows")).unwrap();
        std::fs::write(staged.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(staged.join("dwmapi.dll"), b"boot").unwrap();
        std::fs::create_dir_all(staged.join("payload")).unwrap();
        std::fs::write(staged.join("payload").join("data.bin"), b"data").unwrap();
        std::fs::write(staged.join("Cache.Windows").join("mutable.bin"), b"cache").unwrap();

        let recorded = write_staged_manifest(
            &staged,
            "patch:unshipped-future-version",
            "unshipped-future-version",
            "dwmapi.dll",
            "dynamic-op",
            &"a".repeat(64),
            None,
        )
        .expect("record manifest without any bundled policy");
        assert_eq!(recorded.catalog_id, "patch:unshipped-future-version");
        assert_eq!(recorded.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(recorded.target_version, "unshipped-future-version");
        assert_eq!(recorded.operation_id, "dynamic-op");
        assert_eq!(recorded.files.len(), 3);
        assert!(
            recorded
                .files
                .iter()
                .all(|file| !file.path.starts_with("Cache.Windows/"))
        );
        assert_eq!(load_manifest(&staged).unwrap(), recorded);
        assert_eq!(verify_installed(&staged, false).status, "ok");
        assert_eq!(verify_installed(&staged, true).status, "ok");

        // Warframe may rewrite its cache without damaging the install record.
        std::fs::write(
            staged.join("Cache.Windows").join("mutable.bin"),
            b"rewritten by game",
        )
        .unwrap();
        std::fs::write(staged.join("Cache.Windows").join("new-cache.bin"), b"new").unwrap();
        assert_eq!(verify_installed(&staged, true).status, "ok");

        // Immutable installed files are still checked against the recorded hashes.
        std::fs::write(staged.join("payload").join("data.bin"), b"DATA").unwrap();
        let damaged = verify_installed(&staged, true);
        assert_eq!(damaged.status, "damaged");
        assert_eq!(damaged.issues[0].kind, "digest_mismatch");
    }

    #[test]
    fn legacy_manifests_default_to_dwmapi_and_remain_verifiable() {
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(root.path().join("dwmapi.dll"), b"boot").unwrap();
        write_staged_manifest(
            root.path(),
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "legacy-op",
            &"a".repeat(64),
            None,
        )
        .unwrap();
        let path = root.path().join(INSTALLED_MANIFEST_FILE);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("catalogId");
        object.remove("bootstrapperDll");
        std::fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

        let loaded = load_manifest(root.path()).expect("legacy schema remains readable");
        assert!(loaded.catalog_id.is_empty());
        assert_eq!(loaded.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(loaded.target_version, "44.1.4.1");
        assert_eq!(verify_installed(root.path(), false).status, "ok");
        assert_eq!(verify_installed(root.path(), true).status, "ok");
    }

    #[test]
    fn quick_and_deep_verification_check_the_actual_recorded_bootstrapper() {
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(root.path().join("wtsapi32.dll"), b"legacy boot").unwrap();
        let manifest = write_staged_manifest(
            root.path(),
            "steam:123456789",
            "28.9.9",
            "wtsapi32.dll",
            "old-op",
            "",
            None,
        )
        .unwrap();
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(!root.path().join("dwmapi.dll").exists());
        assert_eq!(verify_installed(root.path(), false).status, "ok");
        assert_eq!(verify_installed(root.path(), true).status, "ok");

        std::fs::rename(
            root.path().join("wtsapi32.dll"),
            root.path().join("dwmapi.dll"),
        )
        .unwrap();
        let wrong_name = verify_installed(root.path(), false);
        assert_eq!(wrong_name.status, "damaged");
        assert!(
            wrong_name
                .issues
                .iter()
                .any(|issue| issue.path == "wtsapi32.dll")
        );
    }

    #[test]
    fn stage1_41_manifest_without_stage2_fields_loads_verifies_and_passes_launch_preflight() {
        let root = tempdir().unwrap();
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(instance.join("payload")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"modern game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"modern bootstrapper").unwrap();
        std::fs::write(instance.join("payload").join("asset.bin"), b"asset").unwrap();
        write_staged_manifest(
            &instance,
            "patch:41.0.7",
            "41.0.7",
            "dwmapi.dll",
            "stage1-op",
            &"a".repeat(64),
            None,
        )
        .unwrap();
        let path = instance.join(INSTALLED_MANIFEST_FILE);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["appliedLegacyFixes"], serde_json::json!([]));
        assert_eq!(json["executableName"], "Warframe.x64.exe");
        assert_eq!(json["supportedLanguages"], serde_json::json!([]));
        assert_eq!(json["supportedGraphicsDrivers"], serde_json::json!([]));
        assert_eq!(json["installKind"], "catalogInstall");
        assert_eq!(json["appliedOptionalPatches"], serde_json::json!([]));
        for field in [
            "appliedLegacyFixes",
            "appliedOptionalPatches",
            "executableName",
            "supportedLanguages",
            "supportedGraphicsDrivers",
            "installKind",
        ] {
            json.as_object_mut().unwrap().remove(field);
        }
        std::fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

        let loaded = load_manifest(&instance).expect("41.0.7 manifest without Stage 2 fields");
        assert_eq!(loaded.catalog_id, "patch:41.0.7");
        assert_eq!(loaded.target_version, "41.0.7");
        assert_eq!(loaded.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(loaded.executable_name, "Warframe.x64.exe");
        assert!(loaded.supported_languages.is_empty());
        assert!(loaded.supported_graphics_drivers.is_empty());
        assert_eq!(loaded.install_kind, INSTALL_KIND_CATALOG);
        assert!(loaded.sideload_required);
        assert!(loaded.applied_legacy_fixes.is_empty());
        assert!(loaded.applied_optional_patches.is_empty());
        assert_eq!(verify_installed(&instance, false).status, "ok");
        assert_eq!(verify_installed(&instance, true).status, "ok");
        crate::launch_service::prepare_client_config(&instance, &profile, 80, 443)
            .expect("unchanged Stage 1 build passes launch preflight");
        assert!(instance.join("OpenWF").join("Client Config.json").is_file());
    }

    #[test]
    fn quick_cache_hits_invalidates_and_never_weakens_launch_or_deep_verification() {
        use std::time::{Duration, SystemTime};

        let root = tempdir().unwrap();
        let instance = root.path();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"boot").unwrap();
        std::fs::create_dir(instance.join("payload")).unwrap();
        std::fs::write(instance.join("payload").join("data.bin"), b"data").unwrap();
        let manifest = write_staged_manifest(
            instance,
            "patch:test",
            "test",
            "dwmapi.dll",
            "op",
            &"a".repeat(64),
            None,
        )
        .unwrap();
        let mut cache: InstalledHashCache = Some(std::collections::HashMap::new());

        let (first, hit) = verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(first.status, "ok");
        assert!(!hit, "cold quick verification must hash");
        assert_eq!(first.bytes_hashed, 8, "only exe and DLL are hashed");

        let (second, hit) =
            verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(second.status, "ok");
        assert!(hit, "unchanged size and mtime must reuse verified hashes");
        assert_eq!(second.bytes_hashed, 8);

        let (deep, hit) = verify_with_expected_using_cache(instance, &manifest, true, &mut cache);
        assert_eq!(deep.status, "ok");
        assert!(!hit, "deep verification must always hash every file");
        assert_eq!(deep.bytes_hashed, 12);

        let exe = instance.join("Warframe.x64.exe");
        let original_mtime = std::fs::metadata(&exe).unwrap().modified().unwrap();
        std::fs::write(&exe, b"evil").unwrap();
        let moved_mtime = SystemTime::now() + Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&exe)
            .unwrap()
            .set_modified(moved_mtime)
            .unwrap();
        let (changed, _hit) =
            verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(changed.status, "damaged");
        assert_eq!(changed.issues[0].kind, "digest_mismatch");
        assert!(!cache.as_ref().unwrap().contains_key(instance));

        std::fs::write(&exe, b"game").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&exe)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        let (rehashed, hit) =
            verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(rehashed.status, "ok");
        assert!(!hit, "failed cache entry was discarded");
        let (_, hit) = verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert!(hit);

        // Same-size tampering with the original timestamp fooled the fast UI
        // cache, but launch preflight must still hash and reject it.
        std::fs::write(&exe, b"evil").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&exe)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        let (cached, hit) =
            verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(cached.status, "ok");
        assert!(hit);
        let launch = verify_installed_for_launch(instance);
        assert_eq!(launch.status, "damaged");
        assert_eq!(launch.issues[0].kind, "digest_mismatch");
        let (_, deep_hit) = verify_with_expected_using_cache(instance, &manifest, true, &mut cache);
        assert!(!deep_hit);

        std::fs::write(&exe, b"game").unwrap();
        let manifest_path = instance.join(INSTALLED_MANIFEST_FILE);
        let mut formatted = std::fs::read(&manifest_path).unwrap();
        formatted.extend_from_slice(b"\n");
        std::fs::write(&manifest_path, formatted).unwrap();
        let (after_manifest, hit) =
            verify_with_expected_using_cache(instance, &manifest, false, &mut cache);
        assert_eq!(after_manifest.status, "ok");
        assert!(
            !hit,
            "manifest timestamp changes must invalidate cached hashes"
        );
    }
}
