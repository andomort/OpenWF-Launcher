//! Catalog-derived inputs for generalized installer methods.
//!
//! This module never matches a game version. It turns typed catalog/recipe
//! requirements into a small runtime specification that format handlers consume.

use openwf_core::catalog::{CatalogEntry, CatalogKind};
use openwf_core::recipes::{RecipeStatus, RecipeStep, resolve_recipe};
use serde::Serialize;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::CREATE_NO_WINDOW;

/// Older Warframe public manifests were verified to be served by this depot.
/// This is a platform mapping, not a per-version pin.
pub const WARFRAME_CONTENT_DEPOT: &str = "230411";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PatchMethod {
    /// 7z archive whose top-level directories are named for target versions.
    Directory7z,
    /// Update-42-era archive containing WIM update payloads.
    Wim7z,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePatchSpec {
    /// Stable catalog row identity, used for plan and instance keys.
    pub catalog_id: String,
    pub version: String,
    /// Version-appropriate Bootstrapper filename derived by openwf-core.
    pub bootstrapper_dll: String,
    /// Whether this target requires the Sideloadify executable transform.
    pub sideload_required: bool,
    pub base_manifest_id: String,
    pub depot_id: String,
    pub archive_url: String,
    /// Optional public Mega mirror advertised by the catalog. The archive URL
    /// remains required as the guaranteed HTTPS fallback source.
    pub mega_url: Option<String>,
    pub archive_file_name: String,
    pub archive_size_bytes: Option<u64>,
    pub torrent_info_hash: String,
    pub method: PatchMethod,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSteamSpec {
    /// Stable catalog row identity, used for plan and instance keys.
    pub catalog_id: String,
    pub version: String,
    pub depot_id: String,
    pub manifest_id: String,
    /// Version-appropriate Bootstrapper filename derived by openwf-core and
    /// optional explicit legacy-registry override. `None` means the verified
    /// historical launch mode does not install a Bootstrapper DLL.
    pub bootstrapper_dll: Option<String>,
    /// Whether this target requires the Sideloadify executable transform.
    pub sideload_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSteamResolution {
    Planned(RuntimeSteamSpec),
    Unsupported { code: &'static str, detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedDirectoryPayload {
    /// Archive-relative directory selected for this target, without wildcard.
    pub root: String,
    /// Archive-relative executable inside the selected root.
    pub executable_member: String,
    /// Number of listed member entries below the selected root (directories
    /// included). Extraction remains constrained to this exact root.
    pub member_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionError {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedExecutablePins {
    pub original_sha256: String,
    pub transformed_sha256: String,
}

impl ExecutionError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn hidden_command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimePatchResolution {
    Planned(RuntimePatchSpec),
    Unsupported { code: &'static str, detail: String },
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let digit = |byte: u8| -> Option<u8> {
                match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                }
            };
            output.push(digit(high)? * 16 + digit(low)?);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

/// The archive row's BitTorrent web seed is an ordinary HTTPS artifact URL.
/// Only absolute HTTPS URLs are accepted; callers still verify the artifact.
fn archive_url_from_magnet(magnet: &str) -> Option<String> {
    magnet
        .split('?')
        .nth(1)?
        .split('&')
        .filter_map(|part| part.strip_prefix("ws="))
        .filter_map(percent_decode)
        .find(|url| url.starts_with("https://"))
}

pub fn resolve_runtime_patch(entry: &CatalogEntry) -> RuntimePatchResolution {
    if entry.kind != CatalogKind::UpdatePatch {
        return RuntimePatchResolution::Unsupported {
            code: "notAnUpdatePatch",
            detail: "Only update-patch rows use the patch acquisition method.".to_owned(),
        };
    }
    let resolution = resolve_recipe(entry);
    let recipe = match (resolution.status, resolution.recipe) {
        (RecipeStatus::CompatibleByRecipe, Some(recipe)) => recipe,
        _ => {
            return RuntimePatchResolution::Unsupported {
                code: "catalogRequirementsIncomplete",
                detail: resolution
                    .issues
                    .into_iter()
                    .map(|issue| issue.message)
                    .collect::<Vec<_>>()
                    .join(" "),
            };
        }
    };
    let capabilities = recipe.capabilities;
    let Some(bootstrapper_dll) = capabilities.bootstrapper_dll else {
        return RuntimePatchResolution::Unsupported {
            code: "capabilitiesUnavailable",
            detail: "The version label does not determine which Bootstrapper DLL this build needs."
                .to_owned(),
        };
    };
    let Some(sideload_required) = capabilities.sideload_required else {
        return RuntimePatchResolution::Unsupported {
            code: "capabilitiesUnavailable",
            detail: "The version label does not determine whether Sideloadify is required."
                .to_owned(),
        };
    };
    let mut base_manifest_id = None;
    let mut archive = None;
    for step in &recipe.steps {
        match step {
            RecipeStep::AcquireSteamDepot { manifest_id } => {
                base_manifest_id = Some(manifest_id.clone())
            }
            RecipeStep::AcquirePatchArchive { archive: value } => archive = Some(value.clone()),
            _ => {}
        }
    }
    let (Some(base_manifest_id), Some(archive)) = (base_manifest_id, archive) else {
        return RuntimePatchResolution::Unsupported {
            code: "catalogRequirementsIncomplete",
            detail: "The generic recipe did not name both a base and a patch archive.".to_owned(),
        };
    };
    let Some(archive_url) = archive_url_from_magnet(&archive.magnet_uri) else {
        return RuntimePatchResolution::Unsupported {
            code: "archiveDownloadMethodPending",
            detail: "This patch has no HTTPS archive web seed supported by an acquisition handler."
                .to_owned(),
        };
    };
    let lower_name = archive.file_name.to_ascii_lowercase();
    let method = if lower_name.ends_with(".wim.7z") {
        PatchMethod::Wim7z
    } else if lower_name.ends_with(".7z") {
        PatchMethod::Directory7z
    } else {
        return RuntimePatchResolution::Unsupported {
            code: "archiveFormatPending",
            detail: format!(
                "No archive handler is registered for {}.",
                archive.file_name
            ),
        };
    };
    RuntimePatchResolution::Planned(RuntimePatchSpec {
        catalog_id: recipe.catalog_id,
        version: entry.version_text.clone(),
        bootstrapper_dll: bootstrapper_dll.file_name().to_owned(),
        sideload_required,
        depot_id: WARFRAME_CONTENT_DEPOT.to_owned(),
        base_manifest_id,
        archive_url,
        mega_url: entry.mega_url.clone(),
        archive_file_name: archive.file_name,
        archive_size_bytes: archive.size_bytes,
        torrent_info_hash: archive.info_hash,
        method,
    })
}

/// Resolve any structurally complete Steam release row through the generic
/// Steam template. Version relation is display metadata only here: acquisition
/// uses the exact numeric Steam manifest ID from the row, not an archive
/// directory name, so `Approximate` and `Before` rows are valid targets.
pub fn resolve_runtime_steam(entry: &CatalogEntry) -> RuntimeSteamResolution {
    if entry.kind != CatalogKind::SteamRelease {
        return RuntimeSteamResolution::Unsupported {
            code: "notSteamRelease",
            detail: "Only Steam release rows use the direct Steam base method.".to_owned(),
        };
    }
    let resolution = resolve_recipe(entry);
    let recipe = match (resolution.status, resolution.recipe) {
        (RecipeStatus::CompatibleByRecipe, Some(recipe)) => recipe,
        _ => {
            return RuntimeSteamResolution::Unsupported {
                code: "catalogRequirementsIncomplete",
                detail: resolution
                    .issues
                    .into_iter()
                    .map(|issue| issue.message)
                    .collect::<Vec<_>>()
                    .join(" "),
            };
        }
    };
    let manifest_id = recipe.steps.iter().find_map(|step| match step {
        RecipeStep::AcquireSteamDepot { manifest_id } => Some(manifest_id.clone()),
        _ => None,
    });
    let Some(manifest_id) = manifest_id else {
        return RuntimeSteamResolution::Unsupported {
            code: "catalogRequirementsIncomplete",
            detail: "The generic recipe did not identify a Steam manifest.".to_owned(),
        };
    };
    let capabilities = recipe.capabilities;
    let Some(bootstrapper_dll) = capabilities.bootstrapper_dll else {
        return RuntimeSteamResolution::Unsupported {
            code: "capabilitiesUnavailable",
            detail: "The version label does not determine which Bootstrapper DLL this build needs."
                .to_owned(),
        };
    };
    let Some(sideload_required) = capabilities.sideload_required else {
        return RuntimeSteamResolution::Unsupported {
            code: "capabilitiesUnavailable",
            detail: "The version label does not determine whether Sideloadify is required."
                .to_owned(),
        };
    };
    let mut spec = RuntimeSteamSpec {
        catalog_id: recipe.catalog_id,
        version: recipe.version_text,
        depot_id: WARFRAME_CONTENT_DEPOT.to_owned(),
        manifest_id,
        bootstrapper_dll: Some(bootstrapper_dll.file_name().to_owned()),
        sideload_required,
    };
    match crate::legacy_fixes::required_bootstrapper_dll(&spec.catalog_id, &spec.version) {
        Ok(expected) => spec.bootstrapper_dll = expected,
        Err(detail) => {
            return RuntimeSteamResolution::Unsupported {
                code: "capabilitiesUnavailable",
                detail,
            };
        }
    }
    RuntimeSteamResolution::Planned(spec)
}

/// Read the output of `7z l -slt` and resolve the payload root from structure.
/// The target version is an exact member name supplied by the catalog row;
/// no version-specific layout knowledge or path guessing is involved.
pub fn inspect_directory_listing(
    spec: &RuntimePatchSpec,
    seven_zip_listing: &str,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    if spec.method != PatchMethod::Directory7z {
        return Err(ExecutionError::new(
            "archiveMethodPending",
            "This archive requires a format handler that is not implemented yet.",
        ));
    }
    if spec.version.is_empty()
        || spec.version == "."
        || spec.version == ".."
        || spec
            .version
            .chars()
            .any(|character| matches!(character, '/' | '\\' | ':' | '*' | '?' | '\0'))
    {
        return Err(ExecutionError::new(
            "archivePayloadUnsafe",
            "The target version cannot be used as a safe archive member name.",
        ));
    }
    let members = crate::archive_safety::validate_seven_zip_listing(seven_zip_listing)
        .map_err(|message| ExecutionError::new("archivePayloadUnsafe", message))?;
    let prefix = format!("{}/", spec.version);
    let executable_member = format!("{prefix}Warframe.x64.exe");
    let mut root_found = false;
    let mut executable_found = false;
    let mut member_count = 0_usize;
    for path in &members {
        if path == &spec.version {
            root_found = true;
            continue;
        }
        let Some(relative) = path.strip_prefix(&prefix) else {
            continue;
        };
        if relative.is_empty()
            || relative
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(ExecutionError::new(
                "archivePayloadUnsafe",
                format!("The archive contains an unsafe member below the target root: {path}"),
            ));
        }
        if relative == "Warframe.x64.exe" {
            executable_found = true;
        }
        member_count += 1;
    }
    if !root_found || !executable_found || member_count == 0 {
        return Err(ExecutionError::new(
            "archivePayloadMissing",
            format!(
                "The archive does not contain the expected {} payload root and game executable.",
                spec.version
            ),
        ));
    }
    Ok(InspectedDirectoryPayload {
        root: spec.version.clone(),
        executable_member,
        member_count,
    })
}

fn is_wim_entry_separator(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 10 && trimmed.chars().all(|character| character == '-')
}

fn parse_wim_detailed_entry(lines: &[&str]) -> Result<String, ExecutionError> {
    let mut path: Option<String> = None;
    let mut reparse = false;
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("FILE_ATTRIBUTE_REPARSE_POINT")
            || trimmed.starts_with("Reparse point stream")
            || trimmed.to_ascii_lowercase().contains("symbolic link")
        {
            reparse = true;
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Full Path" => {
                let value = value.trim();
                let unquoted = value
                    .strip_prefix('"')
                    .and_then(|inner| inner.strip_suffix('"'))
                    .unwrap_or(value);
                if path.replace(unquoted.to_owned()).is_some() {
                    return Err(ExecutionError::new(
                        "wimListingInvalid",
                        "The WIM detailed listing contains a duplicate Full Path field.",
                    ));
                }
            }
            "Reparse Tag" => {
                let value = value.trim();
                let parsed = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))
                    .and_then(|hex| u32::from_str_radix(hex.trim(), 16).ok())
                    .or_else(|| value.parse::<u32>().ok());
                if !matches!(parsed, Some(0)) {
                    reparse = true;
                }
            }
            "Attributes" => {
                let value = value.trim();
                if let Some(hex) = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))
                    && let Ok(bits) = u32::from_str_radix(hex.trim(), 16)
                    && bits & 0x400 != 0
                {
                    reparse = true;
                }
            }
            _ => {}
        }
    }
    if reparse {
        return Err(ExecutionError::new(
            "archivePayloadUnsafe",
            "The WIM contains a reparse point or symbolic link entry, which is not allowed.",
        ));
    }
    path.ok_or_else(|| {
        ExecutionError::new(
            "wimListingInvalid",
            "The WIM detailed listing contains an entry without a Full Path.",
        )
    })
}

fn parse_wim_detailed_listing(listing: &str) -> Result<Vec<String>, ExecutionError> {
    let mut entries = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut saw_separator = false;
    for raw in listing.lines() {
        let line = raw.trim_end_matches('\r');
        if is_wim_entry_separator(line) {
            if !current.is_empty() {
                entries.push(parse_wim_detailed_entry(&current)?);
                current.clear();
            }
            saw_separator = true;
        } else if !saw_separator {
            if !line.trim().is_empty() {
                return Err(ExecutionError::new(
                    "wimListingInvalid",
                    "The WIM detailed listing did not begin with an entry separator.",
                ));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        entries.push(parse_wim_detailed_entry(&current)?);
    }
    if !saw_separator || entries.is_empty() {
        return Err(ExecutionError::new(
            "wimListingInvalid",
            "The WIM detailed listing contained no entries.",
        ));
    }
    Ok(entries)
}

/// Parse `wimlib-imagex dir WIM 1 --detailed`, whose entries carry a quoted
/// `Full Path` and attribute/reparse fields. Any reparse marker is refused.
pub fn inspect_wim_listing(
    spec: &RuntimePatchSpec,
    wim_directory_listing: &str,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    if spec.method != PatchMethod::Wim7z {
        return Err(ExecutionError::new(
            "archiveMethodMismatch",
            "This listing handler accepts only WIM archive specifications.",
        ));
    }
    if spec.version.is_empty()
        || spec.version == "."
        || spec.version == ".."
        || spec
            .version
            .chars()
            .any(|character| matches!(character, '/' | '\\' | ':' | '*' | '?' | '\0'))
    {
        return Err(ExecutionError::new(
            "archivePayloadUnsafe",
            "The target version cannot be used as a safe WIM member root.",
        ));
    }
    let entries = parse_wim_detailed_listing(wim_directory_listing)?;
    let root_marker = format!("\\{}", spec.version);
    let prefix = format!("{root_marker}\\");
    let executable_member = format!("{prefix}Warframe.x64.exe");
    let mut root_found = false;
    let mut executable_found = false;
    let mut member_count = 0_usize;
    let mut seen = std::collections::HashSet::new();
    for path in &entries {
        if path.is_empty()
            || !path.starts_with('\\')
            || path.starts_with("\\\\")
            || path.contains(':')
            || path.contains('\0')
        {
            return Err(ExecutionError::new(
                "archivePayloadUnsafe",
                format!("The WIM contains an unsafe member path: {path:?}"),
            ));
        }
        let trimmed = path.trim_matches('\\');
        if trimmed.is_empty() {
            if path != "\\" {
                return Err(ExecutionError::new(
                    "archivePayloadUnsafe",
                    format!("The WIM contains an unsafe member path: {path:?}"),
                ));
            }
        } else {
            for part in trimmed.split(['\\', '/']) {
                if part.is_empty()
                    || part == "."
                    || part == ".."
                    || openwf_core::file_names::is_windows_reserved_device_name(part)
                {
                    return Err(ExecutionError::new(
                        "archivePayloadUnsafe",
                        format!("The WIM contains an unsafe member path: {path:?}"),
                    ));
                }
            }
        }
        if !seen.insert(path.to_ascii_lowercase()) {
            return Err(ExecutionError::new(
                "archivePayloadUnsafe",
                format!("The WIM contains a duplicate or case-colliding member: {path:?}"),
            ));
        }
        if path == &root_marker {
            root_found = true;
            continue;
        }
        let Some(relative) = path.strip_prefix(&prefix) else {
            continue;
        };
        if relative.is_empty()
            || relative.ends_with('\\')
            || relative.ends_with('/')
            || relative
                .split(['\\', '/'])
                .any(|part| part.is_empty() || part == "." || part == "..")
            || relative.contains(':')
            || relative.contains('\0')
        {
            return Err(ExecutionError::new(
                "archivePayloadUnsafe",
                format!("The WIM contains an unsafe member below the selected root: {path}"),
            ));
        }
        if relative == "Warframe.x64.exe" {
            executable_found = true;
        }
        member_count += 1;
    }
    if !root_found || !executable_found || member_count == 0 {
        return Err(ExecutionError::new(
            "archivePayloadMissing",
            format!(
                "The WIM does not contain the expected {} payload root and game executable.",
                spec.version
            ),
        ));
    }
    Ok(InspectedDirectoryPayload {
        root: spec.version.clone(),
        executable_member,
        member_count,
    })
}

/// Resolve the single WIM member from a 7z listing of the downloaded family
/// archive. Zero, multiple, or unsafe member names are refused.
pub fn inspect_wim_container_listing(seven_zip_listing: &str) -> Result<String, ExecutionError> {
    let members = crate::archive_safety::validate_seven_zip_listing(seven_zip_listing)
        .map_err(|message| ExecutionError::new("archivePayloadUnsafe", message))?;
    let mut candidates = Vec::new();
    for path in &members {
        if !path.to_ascii_lowercase().ends_with(".wim") {
            continue;
        }
        if path.contains(['/', '\\']) {
            return Err(ExecutionError::new(
                "archivePayloadUnsafe",
                "The outer archive contains an unsafe WIM member name.",
            ));
        }
        candidates.push(path.clone());
    }
    match candidates.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(ExecutionError::new(
            "wimContainerMissing",
            "The outer patch archive does not contain a WIM image.",
        )),
        _ => Err(ExecutionError::new(
            "wimContainerAmbiguous",
            "The outer patch archive contains more than one WIM image.",
        )),
    }
}

/// List the outer archive with `7z l -slt`. Callers pass the stdout listing to
/// `inspect_wim_container_listing` before extracting `*.wim`.
pub fn list_outer_wim_archive(seven_zip: &Path, archive: &Path) -> Result<String, ExecutionError> {
    if !seven_zip.is_file() {
        return Err(ExecutionError::new(
            "sevenZipMissing",
            "The maintained 7-Zip handler is not installed.",
        ));
    }
    if !archive.is_file() {
        return Err(ExecutionError::new(
            "archiveMissing",
            "The acquired patch archive is not present.",
        ));
    }
    let output = hidden_command(seven_zip)
        .args(["l", "-slt"])
        .arg(archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "wimContainerInspectionFailed",
                format!("Could not start the outer WIM inspector: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "wimContainerInspectionFailed",
            "7-Zip could not list the patch archive for WIM inspection.",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Extract the single WIM member previously named by
/// `inspect_wim_container_listing`. The caller must inspect first and owns the
/// provided fresh container directory for this operation.
pub fn extract_outer_wim_container(
    seven_zip: &Path,
    archive: &Path,
    expected_member: &str,
    container: &Path,
) -> Result<std::path::PathBuf, ExecutionError> {
    fs::create_dir_all(container).map_err(|error| {
        ExecutionError::new(
            "wimContainerFailed",
            format!("Could not create WIM container directory: {error}"),
        )
    })?;
    let output = hidden_command(seven_zip)
        .args(["x"])
        .arg(archive)
        .arg(format!("-o{}", container.display()))
        .args(["-y", "-bb0", "*.wim"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "wimContainerFailed",
                format!("Could not start outer WIM extraction: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "wimContainerFailed",
            format!(
                "Could not unpack the Update WIM: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let entries = fs::read_dir(container)
        .map_err(|error| {
            ExecutionError::new(
                "wimContainerFailed",
                format!("Could not inspect WIM container: {error}"),
            )
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| {
            ExecutionError::new(
                "wimContainerFailed",
                format!("Could not inspect WIM container entry: {error}"),
            )
        })?;
    let [entry] = entries.as_slice() else {
        return Err(ExecutionError::new(
            "wimContainerAmbiguous",
            "The outer archive did not yield exactly one WIM container.",
        ));
    };
    let wim = entry.path();
    let metadata = fs::symlink_metadata(&wim).map_err(|error| {
        ExecutionError::new(
            "wimContainerInvalid",
            format!("Could not inspect the extracted WIM: {error}"),
        )
    })?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(&wim, &metadata)
        || !wim
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("wim"))
        || entry.file_name() != std::ffi::OsStr::new(expected_member)
    {
        return Err(ExecutionError::new(
            "wimContainerInvalid",
            "The outer archive did not yield the inspected regular WIM file.",
        ));
    }
    Ok(wim)
}

/// Ask the maintained 7-Zip handler to list an acquired archive. Output is
/// parsed by the structure-only rules above; no shell is involved.
pub fn inspect_directory_archive(
    seven_zip: &Path,
    archive: &Path,
    spec: &RuntimePatchSpec,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    if !seven_zip.is_file() {
        return Err(ExecutionError::new(
            "sevenZipMissing",
            "The maintained 7-Zip handler is not installed.",
        ));
    }
    if !archive.is_file() {
        return Err(ExecutionError::new(
            "archiveMissing",
            "The acquired patch archive is not present.",
        ));
    }
    let output = hidden_command(seven_zip)
        .args(["l", "-slt"])
        .arg(archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "archiveListingFailed",
                format!("Could not start the archive inspector: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "archiveListingFailed",
            "7-Zip could not read the acquired patch archive.",
        ));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    inspect_directory_listing(spec, &listing)
}

/// Materialize only the inspected target directory. The caller owns the fresh
/// payload directory and must verify the extracted files before assembling.
pub fn extract_directory_payload(
    seven_zip: &Path,
    archive: &Path,
    spec: &RuntimePatchSpec,
    payload_directory: &Path,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    let inspected = inspect_directory_archive(seven_zip, archive, spec)?;
    std::fs::create_dir_all(payload_directory).map_err(|error| {
        ExecutionError::new(
            "payloadDirectoryFailed",
            format!("Could not create the payload extraction directory: {error}"),
        )
    })?;
    let selection = format!("{}\\*", inspected.root);
    let output = hidden_command(seven_zip)
        .args(["x"])
        .arg(archive)
        .arg(format!("-o{}", payload_directory.display()))
        .args(["-y", "-bb0"])
        .arg(selection)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "payloadExtractionFailed",
                format!("Could not start payload extraction: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "payloadExtractionFailed",
            format!(
                "7-Zip could not extract the {} payload: {}",
                spec.version,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(inspected)
}

pub fn inspect_wim_archive(
    wimlib: &Path,
    wim: &Path,
    spec: &RuntimePatchSpec,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    if !wimlib.is_file() {
        return Err(ExecutionError::new(
            "wimlibMissing",
            "The maintained WIM handler is not installed.",
        ));
    }
    if !wim.is_file() {
        return Err(ExecutionError::new(
            "wimMissing",
            "The WIM payload container is not present.",
        ));
    }
    let output = hidden_command(wimlib)
        .args(["dir"])
        .arg(wim)
        .arg("1")
        .arg("--detailed")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "wimListingFailed",
                format!("Could not start the WIM inspector: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "wimListingFailed",
            "wimlib could not list the WIM image.",
        ));
    }
    inspect_wim_listing(spec, &String::from_utf8_lossy(&output.stdout))
}

/// Extract only the selected root from image 1. ACL/attribute restoration is
/// disabled because this is game payload content, not a Windows OS deployment.
pub fn extract_wim_payload(
    wimlib: &Path,
    wim: &Path,
    spec: &RuntimePatchSpec,
    payload_directory: &Path,
) -> Result<InspectedDirectoryPayload, ExecutionError> {
    let inspected = inspect_wim_archive(wimlib, wim, spec)?;
    fs::create_dir_all(payload_directory).map_err(|error| {
        ExecutionError::new(
            "payloadDirectoryFailed",
            format!("Could not create WIM payload directory: {error}"),
        )
    })?;
    let selection = format!("\\{}\\*", spec.version);
    let output = hidden_command(wimlib)
        .args(["extract"])
        .arg(wim)
        .arg("1")
        .arg(selection)
        .arg(format!("--dest-dir={}", payload_directory.display()))
        .args(["--no-acls", "--no-attributes"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "wimExtractionFailed",
                format!("Could not start WIM extraction: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "wimExtractionFailed",
            format!(
                "wimlib could not extract {}: {}",
                spec.version,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(inspected)
}

/// Hash one extracted or base executable and, only when the target capability
/// requires it, apply Sideloadify to an isolated scratch copy. The source is
/// never changed. Without a required transform the expected post-install
/// digest is the original digest, so preparation needs no Sideloadify binary.
pub fn derive_executable_pins_from_file(
    source: &Path,
    sideloadify: Option<&Path>,
    scratch_executable: &Path,
) -> Result<DerivedExecutablePins, ExecutionError> {
    if !source.is_file() {
        return Err(ExecutionError::new(
            "payloadExecutableMissing",
            "The selected payload or Steam base does not contain Warframe.x64.exe.",
        ));
    }
    let original_sha256 = crate::install_service::sha256_file(source)
        .map_err(|error| ExecutionError::new("derivationHashFailed", error.to_string()))?;
    let Some(sideloadify) = sideloadify else {
        return Ok(DerivedExecutablePins {
            original_sha256: original_sha256.clone(),
            transformed_sha256: original_sha256,
        });
    };
    if !sideloadify.is_file() {
        return Err(ExecutionError::new(
            "sideloadifyMissing",
            "The maintained Sideloadify handler is not installed.",
        ));
    }
    if scratch_executable.exists() {
        return Err(ExecutionError::new(
            "derivationScratchOccupied",
            "The executable derivation scratch path must be fresh.",
        ));
    }
    if let Some(parent) = scratch_executable.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ExecutionError::new(
                "derivationScratchFailed",
                format!("Could not create executable derivation workspace: {error}"),
            )
        })?;
    }
    fs::copy(source, scratch_executable).map_err(|error| {
        ExecutionError::new(
            "derivationScratchFailed",
            format!("Could not isolate the executable for derivation: {error}"),
        )
    })?;
    let copied_sha256 = crate::install_service::sha256_file(scratch_executable)
        .map_err(|error| ExecutionError::new("derivationHashFailed", error.to_string()))?;
    if copied_sha256 != original_sha256 {
        return Err(ExecutionError::new(
            "derivationCopyMismatch",
            "The isolated executable copy did not match the source executable.",
        ));
    }
    let output = hidden_command(sideloadify)
        .arg(scratch_executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            ExecutionError::new(
                "executableTransformFailed",
                format!("Could not start the maintained Sideloadify handler: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExecutionError::new(
            "executableTransformFailed",
            format!(
                "Sideloadify could not transform the derived executable: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let transformed_sha256 = crate::install_service::sha256_file(scratch_executable)
        .map_err(|error| ExecutionError::new("derivationHashFailed", error.to_string()))?;
    // Older builds may already be compatible with the maintained
    // Bootstrapper; Sideloadify exits successfully without changing them.
    // Record the real post-tool digest so installation verifies that outcome.
    Ok(DerivedExecutablePins {
        original_sha256,
        transformed_sha256,
    })
}

/// Derive executable expectations from an already extracted payload for this
/// operation only. The payload source is read-only: when capabilities require
/// Sideloadify it runs on a copy under the caller's fresh scratch directory.
pub fn derive_directory_executable_pins(
    payload_directory: &Path,
    spec: &RuntimePatchSpec,
    sideloadify: Option<&Path>,
    scratch_executable: &Path,
) -> Result<DerivedExecutablePins, ExecutionError> {
    if let Some(sideloadify) = sideloadify
        && !sideloadify.is_file()
    {
        return Err(ExecutionError::new(
            "sideloadifyMissing",
            "The maintained Sideloadify handler is not installed.",
        ));
    }
    if sideloadify.is_some() && scratch_executable.exists() {
        return Err(ExecutionError::new(
            "derivationScratchOccupied",
            "The executable derivation scratch path must be fresh.",
        ));
    }
    // 7z extraction of `{version}\*` retains the version directory. wimlib
    // extraction of `\{version}\*` materializes that directory's contents
    // directly in the destination. Both are validated explicit layouts.
    let versioned = payload_directory
        .join(&spec.version)
        .join("Warframe.x64.exe");
    let flattened = payload_directory.join("Warframe.x64.exe");
    let source = if versioned.is_file() {
        versioned
    } else if flattened.is_file() {
        flattened
    } else {
        return Err(ExecutionError::new(
            "payloadExecutableMissing",
            "The selected archive payload does not contain Warframe.x64.exe.",
        ));
    };
    derive_executable_pins_from_file(&source, sideloadify, scratch_executable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openwf_core::catalog::VersionRelation;

    fn row(version: &str, archive: &str) -> CatalogEntry {
        CatalogEntry {
            stable_id: format!("patch:{version}"),
            archive_id: version.to_owned(),
            kind: CatalogKind::UpdatePatch,
            build_label: Some("2027.01.01.00.00/test".to_owned()),
            version_label: format!("= {version}"),
            version_text: version.to_owned(),
            version_relation: VersionRelation::Exact,
            title: "Synthetic future build".to_owned(),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: Some("987654321".to_owned()),
            steam_manifest_id: None,
            mega_url: None,
            magnet_uri: Some(format!(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn={archive}&xl=4096&ws=https%3A%2F%2Farchive.org%2Fdownload%2FFamily%2F{archive}"
            )),
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    fn steam_row(
        id: &str,
        version: &str,
        manifest: &str,
        relation: VersionRelation,
    ) -> CatalogEntry {
        CatalogEntry {
            stable_id: format!("steam:{id}"),
            archive_id: id.to_owned(),
            kind: CatalogKind::SteamRelease,
            build_label: None,
            version_label: format!("≈ {version}"),
            version_text: version.to_owned(),
            version_relation: relation,
            title: format!("Synthetic Steam {version}"),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: None,
            steam_manifest_id: Some(manifest.to_owned()),
            mega_url: None,
            magnet_uri: None,
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    #[test]
    fn arbitrary_future_directory_patch_resolves_without_version_table() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future directory patch must resolve");
        };
        assert_eq!(spec.version, "99.2.1");
        assert_eq!(spec.base_manifest_id, "987654321");
        assert_eq!(spec.depot_id, WARFRAME_CONTENT_DEPOT);
        assert_eq!(spec.archive_file_name, "99.2.x.7z");
        assert_eq!(spec.archive_size_bytes, Some(4096));
        assert_eq!(spec.method, PatchMethod::Directory7z);
        assert_eq!(spec.catalog_id, "patch:99.2.1");
        assert_eq!(spec.bootstrapper_dll, "dwmapi.dll");
        assert!(spec.sideload_required);
        assert_eq!(
            spec.archive_url,
            "https://archive.org/download/Family/99.2.x.7z"
        );
        assert_eq!(spec.mega_url, None);
    }

    #[test]
    fn catalog_mega_url_is_carried_while_the_archive_mirror_stays_required() {
        let mut entry = row("99.2.2", "99.2.x.7z");
        entry.mega_url = Some("https://mega.nz/file/synthetic#key".to_owned());
        let RuntimePatchResolution::Planned(spec) = resolve_runtime_patch(&entry) else {
            panic!("future directory patch with a Mega mirror must resolve");
        };
        assert_eq!(
            spec.mega_url.as_deref(),
            Some("https://mega.nz/file/synthetic#key")
        );
        assert_eq!(
            spec.archive_url,
            "https://archive.org/download/Family/99.2.x.7z"
        );

        entry.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=99.2.x.7z".to_owned(),
        );
        assert!(matches!(
            resolve_runtime_patch(&entry),
            RuntimePatchResolution::Unsupported {
                code: "archiveDownloadMethodPending",
                ..
            }
        ));
    }

    #[test]
    fn any_numeric_steam_row_resolves_regardless_of_version_relation() {
        for relation in [
            VersionRelation::Exact,
            VersionRelation::Approximate,
            VersionRelation::Before,
        ] {
            let entry = steam_row("8877665544", "28.9.9", "8877665544", relation);
            let RuntimeSteamResolution::Planned(spec) = resolve_runtime_steam(&entry) else {
                panic!("structurally valid Steam row must resolve: {relation:?}");
            };
            assert_eq!(spec.catalog_id, "steam:8877665544");
            assert_eq!(spec.version, "28.9.9");
            assert_eq!(spec.depot_id, WARFRAME_CONTENT_DEPOT);
            assert_eq!(spec.manifest_id, "8877665544");
            assert_eq!(spec.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
            assert!(!spec.sideload_required);
        }
        let malformed = steam_row("bad", "45.0.0", "not-numeric", VersionRelation::Before);
        assert!(matches!(
            resolve_runtime_steam(&malformed),
            RuntimeSteamResolution::Unsupported {
                code: "catalogRequirementsIncomplete",
                ..
            }
        ));
    }

    #[test]
    fn capability_boundaries_select_transform_and_dll_without_running_tools() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("Warframe.x64.exe");
        fs::write(&source, b"game bytes").unwrap();
        let pins = derive_executable_pins_from_file(
            &source,
            None,
            &root.path().join("unused-scratch.exe"),
        )
        .expect("no transform needed");
        assert_eq!(pins.original_sha256, pins.transformed_sha256);
        assert!(!root.path().join("unused-scratch.exe").exists());

        for (version, dll, sideload) in [
            ("28.9.9", "wtsapi32.dll", false),
            ("29.0.0", "dwmapi.dll", false),
            ("37.0.6", "dwmapi.dll", false),
            ("38.0.0", "dwmapi.dll", true),
            ("45.0.0", "dwmapi.dll", true),
        ] {
            let entry = row(version, &format!("{version}.x.7z"));
            let RuntimePatchResolution::Planned(spec) = resolve_runtime_patch(&entry) else {
                panic!("numeric version resolves: {version}");
            };
            assert_eq!(spec.bootstrapper_dll, dll, "{version}");
            assert_eq!(spec.sideload_required, sideload, "{version}");
        }
    }

    #[test]
    fn archive_structure_selects_wim_method_not_version() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("12.3.4", "12.3.x.wim.7z"))
        else {
            panic!("WIM structure must be recognized");
        };
        assert_eq!(spec.method, PatchMethod::Wim7z);
    }

    #[test]
    fn missing_or_unsafe_sources_never_become_planned() {
        let mut no_web_seed = row("99.2.2", "99.2.x.7z");
        no_web_seed.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=99.2.x.7z".to_owned(),
        );
        assert!(matches!(
            resolve_runtime_patch(&no_web_seed),
            RuntimePatchResolution::Unsupported {
                code: "archiveDownloadMethodPending",
                ..
            }
        ));
        let mut unsafe_name = row("99.2.3", "99.2.x.7z");
        unsafe_name.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=..%2Fescape.7z&ws=https%3A%2F%2Farchive.org%2Fa"
                .to_owned(),
        );
        assert!(matches!(
            resolve_runtime_patch(&unsafe_name),
            RuntimePatchResolution::Unsupported {
                code: "catalogRequirementsIncomplete",
                ..
            }
        ));
        assert!(percent_decode("%ZZ").is_none());
    }

    fn listing(paths: &[&str]) -> String {
        let blocks = paths
            .iter()
            .map(|path| format!("Path = {path}\nSize = 1\n"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("7-Zip listing header\nPath = archive.7z\n----------\n{blocks}")
    }

    fn wim_entry(path: &str, extra: &str) -> String {
        format!(
            "----------------------------------------------------------------------------\nFull Path           = \"{path}\"\nAttributes          = 0x00000020\n{extra}Link Group ID       = 0x0000000000000000\nLink Count          = 1\n"
        )
    }

    fn wim_detailed(paths: &[&str]) -> String {
        paths
            .iter()
            .map(|path| wim_entry(path, "    FILE_ATTRIBUTE_ARCHIVE is set\n"))
            .collect::<Vec<_>>()
            .join("")
    }

    #[test]
    fn future_target_payload_is_discovered_from_archive_members() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future row");
        };
        let inspected = inspect_directory_listing(
            &spec,
            &listing(&[
                "99.2.0",
                "99.2.0\\OpenWF\\old.bin",
                "99.2.1",
                "99.2.1\\OpenWF\\Content\\new.bin",
                "99.2.1\\Warframe.x64.exe",
                "99.2.10\\Warframe.x64.exe",
            ]),
        )
        .expect("target payload");
        assert_eq!(inspected.root, "99.2.1");
        assert_eq!(inspected.executable_member, "99.2.1/Warframe.x64.exe");
        assert_eq!(inspected.member_count, 2);
    }

    #[test]
    fn missing_target_and_unsafe_members_fail_closed() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future row");
        };
        let missing =
            inspect_directory_listing(&spec, &listing(&["99.2.0", "99.2.0\\Warframe.x64.exe"]))
                .expect_err("no exact target root");
        assert_eq!(missing.code, "archivePayloadMissing");
        let unsafe_member = inspect_directory_listing(
            &spec,
            &listing(&[
                "99.2.1",
                "99.2.1\\Warframe.x64.exe",
                "99.2.1\\..\\outside.bin",
            ]),
        )
        .expect_err("parent traversal");
        assert_eq!(unsafe_member.code, "archivePayloadUnsafe");
    }

    #[test]
    fn directory_listing_rejects_links_attributes_reserved_names_and_case_collisions() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future row");
        };
        let root_and_exe =
            "Path = 99.2.1\nSize = 0\n\nPath = 99.2.1\\Warframe.x64.exe\nSize = 1\n\n";
        for bad in [
            "Path = 99.2.1\\link.bin\nSymbolic Link = ..\\outside.bin\n",
            "Path = 99.2.1\\hard.bin\nHard Link = outside.bin\n",
            "Path = 99.2.1\\link.bin\nAttributes = A_L\n",
            "Path = 99.2.1\\link.bin\nAttributes = lrwxrwxrwx\n",
            "Path = 99.2.1\\CON\n",
            "Path = 99.2.1\\nul.txt\n",
            "Path = 99.2.1\\COM1 .log\n",
            "Path = 99.2.1\\LPT9\n",
            "Path = 99.2.1\\..\\outside.bin\n",
            "Path = 99.2.1\\file.txt:stream\n",
        ] {
            let listing =
                format!("7-Zip listing header\nPath = archive.7z\n----------\n{root_and_exe}{bad}");
            let error = inspect_directory_listing(&spec, &listing)
                .expect_err("malicious member listing must be refused");
            assert_eq!(error.code, "archivePayloadUnsafe", "{bad}");
        }
        let collision = listing(&[
            "99.2.1",
            "99.2.1\\Warframe.x64.exe",
            "99.2.1\\warframe.x64.exe",
        ]);
        assert_eq!(
            inspect_directory_listing(&spec, &collision)
                .expect_err("case collision")
                .code,
            "archivePayloadUnsafe"
        );
    }

    #[test]
    fn wim_archive_is_not_silently_treated_as_directory_patch() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("42.0.9", "42.0.x.wim.7z"))
        else {
            panic!("WIM row still has a planned requirement");
        };
        let pending = inspect_directory_listing(&spec, "").expect_err("pending method");
        assert_eq!(pending.code, "archiveMethodPending");
    }

    #[test]
    fn archive_execution_fails_before_spawning_when_inputs_are_missing() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future row");
        };
        let missing_tool = inspect_directory_archive(
            Path::new("definitely-not-present-7z.exe"),
            Path::new("not-present-archive.7z"),
            &spec,
        )
        .expect_err("missing tool");
        assert_eq!(missing_tool.code, "sevenZipMissing");
        let missing_archive = inspect_directory_archive(
            &std::env::current_exe().expect("test executable path"),
            Path::new("not-present-archive.7z"),
            &spec,
        )
        .expect_err("missing archive");
        assert_eq!(missing_archive.code, "archiveMissing");
    }

    #[test]
    fn executable_derivation_refuses_missing_tools_sources_and_occupied_scratch() {
        let root = std::env::temp_dir().join("openwf-generic-derivation-unit");
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("99.2.1", "99.2.x.7z"))
        else {
            panic!("future row");
        };
        let missing = derive_directory_executable_pins(
            &root,
            &spec,
            Some(Path::new("not-present-sideloadify.exe")),
            &root.join("copy.exe"),
        )
        .expect_err("missing tool");
        assert_eq!(missing.code, "sideloadifyMissing");
        let occupied = root.join("copy.exe");
        fs::create_dir_all(&root).expect("fixture directory");
        fs::write(&occupied, b"occupied").expect("fixture file");
        let no_scratch = derive_directory_executable_pins(
            &root,
            &spec,
            Some(&std::env::current_exe().expect("test tool stand-in")),
            &occupied,
        )
        .expect_err("occupied scratch");
        assert_eq!(no_scratch.code, "derivationScratchOccupied");
        let absent_source = derive_directory_executable_pins(
            &root,
            &spec,
            Some(&std::env::current_exe().expect("test tool stand-in")),
            &root.join("fresh-copy.exe"),
        )
        .expect_err("missing payload executable");
        assert_eq!(absent_source.code, "payloadExecutableMissing");
        let _ = fs::remove_file(&occupied);
        let _ = fs::remove_dir(&root);
    }

    #[test]
    fn wim_directory_selection_is_exact_and_rejects_traversal() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("42.0.9", "42.0.x.wim.7z"))
        else {
            panic!("WIM row has planned requirement");
        };
        let listing = wim_detailed(&[
            r"\",
            r"\42.0.9",
            r"\42.0.9\OpenWF\Content\file.bin",
            r"\42.0.9\Warframe.x64.exe",
            r"\42.0.90\Warframe.x64.exe",
        ]);
        let inspected = inspect_wim_listing(&spec, &listing).expect("selected WIM root");
        assert_eq!(inspected.root, "42.0.9");
        assert_eq!(inspected.member_count, 2);
        assert_eq!(inspected.executable_member, "\\42.0.9\\Warframe.x64.exe");
        let unsafe_listing = wim_detailed(&[
            r"\",
            r"\42.0.9",
            r"\42.0.9\Warframe.x64.exe",
            r"\42.0.9\..\outside.bin",
        ]);
        assert_eq!(
            inspect_wim_listing(&spec, &unsafe_listing)
                .expect_err("traversal")
                .code,
            "archivePayloadUnsafe"
        );
        let sibling = wim_detailed(&[r"\", r"\42.0.90", r"\42.0.90\Warframe.x64.exe"]);
        assert_eq!(
            inspect_wim_listing(&spec, &sibling)
                .expect_err("sibling version")
                .code,
            "archivePayloadMissing"
        );
    }

    #[test]
    fn wim_detailed_listing_rejects_reparse_tags_and_markers() {
        let RuntimePatchResolution::Planned(spec) =
            resolve_runtime_patch(&row("42.0.9", "42.0.x.wim.7z"))
        else {
            panic!("WIM row has planned requirement");
        };
        let base = wim_detailed(&[r"\", r"\42.0.9", r"\42.0.9\Warframe.x64.exe"]);
        let with_reparse = format!(
            "{base}{}",
            wim_entry(r"\42.0.9\link.bin", "Reparse Tag         = 0xa000000c\n")
        );
        assert_eq!(
            inspect_wim_listing(&spec, &with_reparse)
                .expect_err("reparse tag")
                .code,
            "archivePayloadUnsafe"
        );
        for zero_tag in [
            "Reparse Tag         = 0\n",
            "Reparse Tag         = 0x00000000\n",
        ] {
            let with_zero = format!("{base}{}", wim_entry(r"\42.0.9\ordinary.bin", zero_tag));
            inspect_wim_listing(&spec, &with_zero)
                .expect("explicit zero Reparse Tag means no reparse point");
        }
        for bad_tag in [
            "Reparse Tag         = 2684354572\n",
            "Reparse Tag         = 0xzz\n",
            "Reparse Tag         = \n",
        ] {
            let with_bad_tag = format!("{base}{}", wim_entry(r"\42.0.9\link.bin", bad_tag));
            assert_eq!(
                inspect_wim_listing(&spec, &with_bad_tag)
                    .expect_err("nonzero or unparseable reparse tag")
                    .code,
                "archivePayloadUnsafe",
                "{bad_tag:?}"
            );
        }
        let with_marker = format!(
            "{base}{}",
            wim_entry(
                r"\42.0.9\link.bin",
                "    FILE_ATTRIBUTE_REPARSE_POINT is set\n"
            )
        );
        assert_eq!(
            inspect_wim_listing(&spec, &with_marker)
                .expect_err("reparse attribute marker")
                .code,
            "archivePayloadUnsafe"
        );
        let with_stream = format!(
            "{base}{}",
            wim_entry(r"\42.0.9\link.bin", "\tReparse point stream:\n")
        );
        assert_eq!(
            inspect_wim_listing(&spec, &with_stream)
                .expect_err("reparse stream marker")
                .code,
            "archivePayloadUnsafe"
        );
        let with_attribute_bits = base.replace(
            "Attributes          = 0x00000020",
            "Attributes          = 0x00000400",
        );
        // Every entry changed; ensure reparse attribute bits alone are rejected too.
        assert_eq!(
            inspect_wim_listing(&spec, &with_attribute_bits)
                .expect_err("reparse attribute bits")
                .code,
            "archivePayloadUnsafe"
        );
    }

    #[test]
    fn wim_container_member_is_discovered_and_must_be_unambiguous_and_safe() {
        fn outer_listing(blocks: &str) -> String {
            format!("7-Zip listing header\nPath = archive.7z\n----------\n{blocks}")
        }
        assert_eq!(
            inspect_wim_container_listing(&outer_listing(
                "Path = 42.0.x.wim\nSize = 1\n\nPath = notes.txt\nSize = 1\n"
            ))
            .expect("single WIM"),
            "42.0.x.wim"
        );
        assert_eq!(
            inspect_wim_container_listing(&outer_listing("Path = notes.txt\nSize = 1\n"))
                .expect_err("missing WIM")
                .code,
            "wimContainerMissing"
        );
        assert_eq!(
            inspect_wim_container_listing(&outer_listing("Path = a.wim\n\nPath = b.wim\n"))
                .expect_err("ambiguous WIM")
                .code,
            "wimContainerAmbiguous"
        );
        assert_eq!(
            inspect_wim_container_listing(&outer_listing("Path = ..\\escape.wim\nSize = 1\n"))
                .expect_err("unsafe WIM")
                .code,
            "archivePayloadUnsafe"
        );
    }
}
