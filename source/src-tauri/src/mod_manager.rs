//! Built-in management for OpenWF metadata patches and scripts.
//!
//! The launcher owns only its central library, per-instance loadouts, and the
//! files it materialized into the official Bootstrapper folders. Manually
//! placed files are never adopted, overwritten, or removed. Base game files and
//! SpaceNinjaServer data are outside every path handled by this module.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use openwf_core::recipes::game_major_version;
use openwf_core::runtime::{
    merge_auto_start_scripts, read_auto_start_scripts, set_auto_start_script_entry,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::State;
use tokio::sync::Mutex as AsyncMutex;

use crate::file_ops::replace_file;
use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::session_service::{
    AppPaths, SessionCommandError, ensure_configured, validate_instance_id,
};
use crate::update_service::MAINTENANCE_LOCK;

pub const MOD_LIBRARY_SCHEMA_VERSION: u32 = 1;
pub const MOD_LOADOUT_SCHEMA_VERSION: u32 = 1;
pub const MANAGED_MODS_SCHEMA_VERSION: u32 = 1;
pub const MANAGED_MODS_FILE: &str = ".openwf-managed-mods.json";

const MAX_MOD_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CLIENT_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_MOD_NAME_CHARS: usize = 120;
const MAX_NOTES_CHARS: usize = 2000;
const MAX_MAJOR_VERSION: u32 = 9999;
const TEMP_FILE_PREFIX: &str = ".owf-";
const STOCK_METADATA_TEMPLATE_NAME: &str = "Untitled.txt";

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Serializes library and loadout mutations. Tauri commands share one managed
/// instance, while the blocking helpers remain directly testable.
#[derive(Debug, Default)]
pub struct ModManager {
    operation: AsyncMutex<()>,
}

impl ModManager {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModKind {
    MetadataPatch,
    Script,
}

impl ModKind {
    fn parse(value: &str) -> Result<Self, SessionCommandError> {
        match value {
            "metadataPatch" => Ok(Self::MetadataPatch),
            "script" => Ok(Self::Script),
            _ => Err(mod_error(
                "mod_kind_invalid",
                "Choose either a metadata patch or a script.",
                false,
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MetadataPatch => "metadataPatch",
            Self::Script => "script",
        }
    }

    pub fn folder_name(self) -> &'static str {
        match self {
            Self::MetadataPatch => "Metadata Patches",
            Self::Script => "Scripts",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::MetadataPatch => "Metadata patch",
            Self::Script => "Script",
        }
    }

    fn accepts_extension(self, extension: &str) -> bool {
        match self {
            Self::MetadataPatch => extension.eq_ignore_ascii_case("txt"),
            Self::Script => {
                extension.eq_ignore_ascii_case("pluto") || extension.eq_ignore_ascii_case("lua")
            }
        }
    }

    fn from_file_name(name: &str) -> Option<Self> {
        let (stem, extension) = name.rsplit_once('.')?;
        if stem.is_empty() {
            return None;
        }
        if Self::MetadataPatch.accepts_extension(extension) {
            Some(Self::MetadataPatch)
        } else if Self::Script.accepts_extension(extension) {
            Some(Self::Script)
        } else {
            None
        }
    }
}

/// One library record stored in `Mods\library.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModEntry {
    pub id: String,
    pub name: String,
    pub kind: ModKind,
    pub file_name: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub added_at: String,
    pub notes: Option<String>,
    pub min_major_version: Option<u32>,
    pub max_major_version: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModLibraryFile {
    schema_version: u32,
    mods: Vec<ModEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InstanceLoadoutFile {
    schema_version: u32,
    instance_id: String,
    enabled_mod_ids: Vec<String>,
    #[serde(default = "default_true")]
    metadata_patches_enabled: bool,
    #[serde(default = "default_true")]
    scripts_enabled: bool,
    #[serde(default)]
    auto_start_script_ids: Vec<String>,
}

/// A file the launcher copied into an instance's official OpenWF folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ManagedModFile {
    kind: ModKind,
    file_name: String,
    mod_id: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ManagedModsFile {
    schema_version: u32,
    instance_id: String,
    files: Vec<ManagedModFile>,
    #[serde(default)]
    auto_start_entries: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModAdvisorySeverity {
    Warning,
    Block,
}

/// A version or Bootstrapper compatibility message for the selected build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModAdvisory {
    pub code: &'static str,
    pub severity: ModAdvisorySeverity,
    pub message: String,
    pub mod_id: Option<String>,
    pub mod_name: Option<String>,
}

/// A condition that prevents materializing the selected loadout until fixed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModConflict {
    pub code: &'static str,
    pub message: String,
    pub kind: Option<ModKind>,
    pub file_name: Option<String>,
    pub mod_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceModsView {
    pub instance_id: String,
    pub build_version: String,
    pub build_major_version: Option<u32>,
    pub modern_bootstrapper: bool,
    pub enabled_mod_ids: Vec<String>,
    pub enabled_mods: Vec<ModEntry>,
    pub metadata_patches_enabled: bool,
    pub scripts_enabled: bool,
    pub auto_start_script_ids: Vec<String>,
    pub advisories: Vec<ModAdvisory>,
    pub conflicts: Vec<ModConflict>,
    pub unmanaged_file_count: usize,
    pub unmanaged_files: Vec<UnmanagedModFile>,
    pub built_in_scripts: Vec<BuiltInScriptEntry>,
}

/// One stock OpenWF sample script discovered in `OpenWF\Scripts\samples`.
///
/// The launcher reads these files only to describe them. Auto-start is changed
/// exclusively through `auto_start_scripts` in `OpenWF\Client Config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltInScriptEntry {
    pub file_name: String,
    pub display_name: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub auto_start: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmanagedModFile {
    pub file_name: String,
    pub kind: ModKind,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptModReceipt {
    pub entry: ModEntry,
    pub view: InstanceModsView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModTrashReceipt {
    pub mod_id: String,
    pub name: String,
    pub removed_from: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedModFile {
    pub kind: ModKind,
    pub source_path: String,
    pub file_name: String,
}

const fn default_true() -> bool {
    true
}

fn mod_error(code: &str, message: impl Into<String>, retryable: bool) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn task_error(action: &str, error: tokio::task::JoinError) -> SessionCommandError {
    mod_error(
        "mod_task_failed",
        format!("{action} stopped unexpectedly: {error}"),
        true,
    )
}

fn reparse_error(path: &Path) -> SessionCommandError {
    mod_error(
        "mod_reparse_point",
        format!(
            "Refusing to use the symbolic link or junction at {}. No mod files or game data were changed.",
            path.display()
        ),
        false,
    )
}

fn path_unsafe(path: &Path, expected: &str) -> SessionCommandError {
    mod_error(
        "mod_path_unsafe",
        format!(
            "{} at {} is not a normal {expected}.",
            if expected == "folder" {
                "The path"
            } else {
                "The file"
            },
            path.display()
        ),
        false,
    )
}

fn storage_error(action: &str, path: &Path, error: io::Error) -> SessionCommandError {
    mod_error(
        "mod_storage_failed",
        format!("Couldn’t {action} {}: {error}", path.display()),
        true,
    )
}

fn read_error(action: &str, path: &Path, error: io::Error) -> SessionCommandError {
    mod_error(
        "mod_read_failed",
        format!("Couldn’t {action} {}: {error}", path.display()),
        true,
    )
}

fn validate_mod_id(id: &str) -> Result<(), SessionCommandError> {
    if id.is_empty()
        || id.len() > 80
        || id.starts_with('.')
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(mod_error(
            "invalid_mod_id",
            "That mod library identifier is not valid.",
            false,
        ));
    }
    Ok(())
}

fn validate_mod_name(name: &str) -> Result<(), SessionCommandError> {
    if name.is_empty()
        || name.trim() != name
        || name.chars().count() > MAX_MOD_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(mod_error(
            "mod_name_invalid",
            format!("A mod name must be 1–{MAX_MOD_NAME_CHARS} printable characters."),
            false,
        ));
    }
    Ok(())
}

fn normalize_notes(notes: Option<String>) -> Result<Option<String>, SessionCommandError> {
    let Some(notes) = notes else {
        return Ok(None);
    };
    let normalized = notes
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned();
    if normalized.is_empty() {
        return Ok(None);
    }
    if normalized.chars().count() > MAX_NOTES_CHARS
        || normalized
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(mod_error(
            "mod_notes_invalid",
            format!(
                "Notes must be at most {MAX_NOTES_CHARS} characters and contain no control characters other than line breaks or tabs."
            ),
            false,
        ));
    }
    Ok(Some(normalized))
}

fn validate_major_range(
    min_major_version: Option<u32>,
    max_major_version: Option<u32>,
) -> Result<(), SessionCommandError> {
    for value in [min_major_version, max_major_version].into_iter().flatten() {
        if value == 0 || value > MAX_MAJOR_VERSION {
            return Err(mod_error(
                "mod_version_range_invalid",
                format!("Major-version limits must be between 1 and {MAX_MAJOR_VERSION}."),
                false,
            ));
        }
    }
    if let (Some(minimum), Some(maximum)) = (min_major_version, max_major_version)
        && minimum > maximum
    {
        return Err(mod_error(
            "mod_version_range_invalid",
            "The minimum major version cannot be greater than the maximum major version.",
            false,
        ));
    }
    Ok(())
}

/// Only plain file names with the official extension for their kind are
/// accepted. Shared names between metadata patches and scripts are harmless
/// because they live in different folders.
fn validate_mod_file_name(name: &str, kind: ModKind) -> Result<(), SessionCommandError> {
    let invalid = || {
        let expected = match kind {
            ModKind::MetadataPatch => "a .txt metadata patch",
            ModKind::Script => "a .pluto or .lua script",
        };
        mod_error(
            "mod_file_type_invalid",
            format!(
                "{} files must use {expected} with a safe plain file name.",
                kind.display_name()
            ),
            false,
        )
    };
    if name.is_empty()
        || name.len() > 200
        || name != name.trim()
        || name.starts_with('.')
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.chars().any(char::is_control)
        || name.chars().any(|character| {
            matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        })
    {
        return Err(invalid());
    }
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return Err(invalid());
    };
    if stem.is_empty() || !kind.accepts_extension(extension) {
        return Err(invalid());
    }
    if openwf_core::file_names::is_windows_reserved_device_name(name) {
        return Err(invalid());
    }
    Ok(())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        hasher.update(&buffer[..count]);
    }
    Ok((total, format!("{:x}", hasher.finalize())))
}

fn validate_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_library_entry(entry: &ModEntry) -> Result<(), SessionCommandError> {
    validate_mod_id(&entry.id)?;
    validate_mod_name(&entry.name)?;
    validate_mod_file_name(&entry.file_name, entry.kind)?;
    if !validate_sha256(&entry.sha256) || entry.size_bytes > MAX_MOD_BYTES {
        return Err(mod_error(
            "mod_library_invalid",
            "A mod library record has an invalid digest or byte size.",
            false,
        ));
    }
    if chrono::DateTime::parse_from_rfc3339(&entry.added_at).is_err() {
        return Err(mod_error(
            "mod_library_invalid",
            "A mod library record has an invalid addedAt timestamp.",
            false,
        ));
    }
    normalize_notes(entry.notes.clone()).map_err(|_| {
        mod_error(
            "mod_library_invalid",
            "A mod library record has invalid notes.",
            false,
        )
    })?;
    validate_major_range(entry.min_major_version, entry.max_major_version).map_err(|_| {
        mod_error(
            "mod_library_invalid",
            "A mod library record has an invalid compatibility range.",
            false,
        )
    })?;
    Ok(())
}

fn validate_library(library: &ModLibraryFile) -> Result<(), SessionCommandError> {
    if library.schema_version != MOD_LIBRARY_SCHEMA_VERSION {
        return Err(mod_error(
            "mod_library_invalid",
            format!(
                "Unsupported mod library schema {}; expected {MOD_LIBRARY_SCHEMA_VERSION}.",
                library.schema_version
            ),
            false,
        ));
    }
    let mut seen = HashSet::new();
    for entry in &library.mods {
        validate_library_entry(entry)?;
        if !seen.insert(entry.id.as_str()) {
            return Err(mod_error(
                "mod_library_invalid",
                format!("The mod library contains duplicate ID {:?}.", entry.id),
                false,
            ));
        }
    }
    Ok(())
}

fn validate_enabled_ids(ids: &[String]) -> Result<(), SessionCommandError> {
    let mut seen = HashSet::new();
    for id in ids {
        validate_mod_id(id)?;
        if !seen.insert(id.as_str()) {
            return Err(mod_error(
                "mod_loadout_invalid",
                format!("Mod {id:?} is listed more than once in the loadout."),
                false,
            ));
        }
    }
    Ok(())
}

fn validate_loadout(
    loadout: &InstanceLoadoutFile,
    instance_id: &str,
) -> Result<(), SessionCommandError> {
    if loadout.schema_version != MOD_LOADOUT_SCHEMA_VERSION || loadout.instance_id != instance_id {
        return Err(mod_error(
            "mod_loadout_invalid",
            "The instance mod loadout has an unsupported schema or belongs to another build.",
            false,
        ));
    }
    validate_enabled_ids(&loadout.enabled_mod_ids)
        .map_err(|error| mod_error("mod_loadout_invalid", error.message, false))?;
    validate_enabled_ids(&loadout.auto_start_script_ids)
        .map_err(|error| mod_error("mod_loadout_invalid", error.message, false))?;
    if loadout
        .auto_start_script_ids
        .iter()
        .any(|id| !loadout.enabled_mod_ids.contains(id))
    {
        return Err(mod_error(
            "mod_loadout_invalid",
            "Auto-start is only available for scripts selected in the loadout.",
            false,
        ));
    }
    Ok(())
}

fn validate_managed_file(record: &ManagedModFile) -> Result<(), SessionCommandError> {
    validate_mod_id(&record.mod_id)?;
    validate_mod_file_name(&record.file_name, record.kind)?;
    if !validate_sha256(&record.sha256) || record.size_bytes > MAX_MOD_BYTES {
        return Err(mod_error(
            "mod_managed_state_invalid",
            "The launcher-managed mod record has an invalid digest or byte size.",
            false,
        ));
    }
    Ok(())
}

fn validate_managed_state(
    state: &ManagedModsFile,
    instance_id: &str,
) -> Result<(), SessionCommandError> {
    if state.schema_version != MANAGED_MODS_SCHEMA_VERSION || state.instance_id != instance_id {
        return Err(mod_error(
            "mod_managed_state_invalid",
            "The launcher-managed mod record has an unsupported schema or belongs to another build.",
            false,
        ));
    }
    let mut seen = HashSet::new();
    for record in &state.files {
        validate_managed_file(record)
            .map_err(|error| mod_error("mod_managed_state_invalid", error.message, false))?;
        if !seen.insert(target_key(record.kind, &record.file_name)) {
            return Err(mod_error(
                "mod_managed_state_invalid",
                "The launcher-managed mod record lists the same target more than once.",
                false,
            ));
        }
    }
    let mut auto_start_seen = HashSet::new();
    for entry in &state.auto_start_entries {
        validate_mod_file_name(entry, ModKind::Script)
            .map_err(|error| mod_error("mod_managed_state_invalid", error.message, false))?;
        if !auto_start_seen.insert(entry.as_str()) {
            return Err(mod_error(
                "mod_managed_state_invalid",
                "The launcher-managed autostart record lists the same script more than once.",
                false,
            ));
        }
    }
    Ok(())
}

fn target_key(kind: ModKind, file_name: &str) -> (ModKind, String) {
    (kind, file_name.to_lowercase())
}

fn mods_directory(root: &Path) -> PathBuf {
    LauncherLayout::new(root).mods_dir()
}

fn items_directory(root: &Path) -> PathBuf {
    LauncherLayout::new(root).mods_items_dir()
}

fn loadouts_directory(root: &Path) -> PathBuf {
    LauncherLayout::new(root).mods_loadouts_dir()
}

fn library_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).mods_library_file()
}

fn loadout_path(root: &Path, instance_id: &str) -> PathBuf {
    loadouts_directory(root).join(format!("{instance_id}.json"))
}

fn library_item_directory(root: &Path, mod_id: &str) -> PathBuf {
    items_directory(root).join(mod_id)
}

fn library_item_path(root: &Path, mod_id: &str, file_name: &str) -> PathBuf {
    library_item_directory(root, mod_id).join(file_name)
}

fn instance_directory(root: &Path, instance_id: &str) -> Result<PathBuf, SessionCommandError> {
    validate_instance_id(instance_id)?;
    let games = LauncherLayout::new(root).games_dir();
    match fs::symlink_metadata(&games) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&games, &metadata) => {
            return Err(reparse_error(&games));
        }
        Ok(metadata) if !metadata.is_dir() => return Err(path_unsafe(&games, "folder")),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "instance_not_found",
                "That installed game build was not found in this launcher folder.",
                false,
            ));
        }
        Err(error) => return Err(read_error("inspect", &games, error)),
    }
    let candidate = games.join(instance_id);
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "instance_not_found",
                "That installed game build was not found in this launcher folder.",
                false,
            ));
        }
        Err(error) => return Err(read_error("inspect", &candidate, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata) {
        return Err(reparse_error(&candidate));
    }
    if !metadata.is_dir() || candidate.parent() != Some(games.as_path()) {
        return Err(path_unsafe(&candidate, "folder"));
    }
    Ok(candidate)
}

/// Check an existing directory if present. Missing directories are allowed.
fn inspect_optional_directory(path: &Path) -> Result<bool, SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(path, &metadata) => {
            Err(reparse_error(path))
        }
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(path_unsafe(path, "folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(read_error("inspect", path, error)),
    }
}

fn read_optional_regular_file(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<Vec<u8>>, SessionCommandError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(&format!("inspect {label}"), path, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(path, &metadata) {
        return Err(reparse_error(path));
    }
    if !metadata.is_file() {
        return Err(path_unsafe(path, "file"));
    }
    if metadata.len() > max_bytes {
        return Err(mod_error(
            "mod_file_too_large",
            format!("{label} is larger than the supported limit."),
            false,
        ));
    }
    let bytes =
        fs::read(path).map_err(|error| read_error(&format!("read {label}"), path, error))?;
    if bytes.len() as u64 > max_bytes {
        return Err(mod_error(
            "mod_file_too_large",
            format!("{label} is larger than the supported limit."),
            false,
        ));
    }
    Ok(Some(bytes))
}

fn invalid_client_config(error: impl std::fmt::Display) -> SessionCommandError {
    mod_error(
        "mod_client_config_invalid",
        format!(
            "Couldn’t read auto_start_scripts in OpenWF\\Client Config.json without risking manual settings: {error}"
        ),
        false,
    )
}

fn read_client_config_raw(instance: &Path) -> Result<Option<Vec<u8>>, SessionCommandError> {
    let openwf = instance.join("OpenWF");
    if !inspect_optional_directory(&openwf)? {
        return Ok(None);
    }
    read_optional_regular_file(
        &openwf.join("Client Config.json"),
        MAX_CLIENT_CONFIG_BYTES,
        "Bootstrapper Client Config.json",
    )
}

fn built_in_samples_directory(instance: &Path) -> Result<Option<PathBuf>, SessionCommandError> {
    let openwf = instance.join("OpenWF");
    if !inspect_optional_directory(&openwf)? {
        return Ok(None);
    }
    let scripts = openwf.join("Scripts");
    if !inspect_optional_directory(&scripts)? {
        return Ok(None);
    }
    let samples = scripts.join("samples");
    if !inspect_optional_directory(&samples)? {
        return Ok(None);
    }
    Ok(Some(samples))
}

/// Describe bootstrapper-extracted sample scripts without following links,
/// recursing into folders, or opening the script files for writing.
fn inspect_built_in_scripts(
    instance: &Path,
    effective_auto_start: &[String],
) -> Result<Vec<BuiltInScriptEntry>, SessionCommandError> {
    let Some(samples) = built_in_samples_directory(instance)? else {
        return Ok(Vec::new());
    };
    let entries = fs::read_dir(&samples)
        .map_err(|error| read_error("read built-in script folder", &samples, error))?;
    let mut scripts = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| read_error("read built-in script folder", &samples, error))?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_error("inspect built-in script", &path, error)),
        };
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) || !metadata.is_file() {
            continue;
        }
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_mod_file_name(&file_name, ModKind::Script).is_err() {
            continue;
        }
        let Some((display_name, _)) = file_name.rsplit_once('.') else {
            continue;
        };
        let display_name = display_name.to_owned();
        let relative_path = format!("samples/{file_name}");
        let relative_key = auto_start_script_key(&relative_path);
        scripts.push(BuiltInScriptEntry {
            auto_start: effective_auto_start
                .iter()
                .any(|entry| auto_start_script_key(entry) == relative_key),
            file_name,
            display_name,
            relative_path,
            size_bytes: metadata.len(),
        });
    }
    scripts.sort_by(|left, right| {
        left.display_name
            .to_lowercase()
            .cmp(&right.display_name.to_lowercase())
            .then_with(|| left.display_name.cmp(&right.display_name))
            .then_with(|| left.file_name.cmp(&right.file_name))
    });
    Ok(scripts)
}

fn auto_start_script_key(value: &str) -> String {
    value.replace('\\', "/").to_ascii_lowercase()
}

fn read_built_in_scripts(instance: &Path) -> Result<Vec<BuiltInScriptEntry>, SessionCommandError> {
    let raw = read_client_config_raw(instance)?;
    let effective = read_auto_start_scripts(raw.as_deref()).map_err(invalid_client_config)?;
    inspect_built_in_scripts(instance, &effective)
}

/// Validate one requested sample file and return the exact relative path used
/// by `auto_start_scripts`. Missing, non-regular, linked, and unsafe entries
/// are refused before any config bytes are written.
fn validate_built_in_script_file(
    instance: &Path,
    file_name: &str,
) -> Result<String, SessionCommandError> {
    validate_mod_file_name(file_name, ModKind::Script)?;
    let Some(samples) = built_in_samples_directory(instance)? else {
        return Err(mod_error(
            "mod_built_in_script_missing",
            format!(
                "The built-in OpenWF sample script {file_name} is not present in OpenWF\\Scripts\\samples."
            ),
            false,
        ));
    };
    let path = samples.join(file_name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "mod_built_in_script_missing",
                format!(
                    "The built-in OpenWF sample script {file_name} is no longer present in OpenWF\\Scripts\\samples."
                ),
                false,
            ));
        }
        Err(error) => return Err(read_error("inspect built-in script", &path, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
        return Err(reparse_error(&path));
    }
    if !metadata.is_file() {
        return Err(path_unsafe(&path, "file"));
    }
    Ok(format!("samples/{file_name}"))
}

fn ensure_client_config_is_plain(path: &Path) -> Result<(), SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(path, &metadata) => {
            Err(reparse_error(path))
        }
        Ok(metadata) if !metadata.is_file() => Err(path_unsafe(path, "file")),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(read_error(
            "inspect OpenWF\\Client Config.json",
            path,
            error,
        )),
    }
}

fn client_config_write_path(instance: &Path) -> Result<PathBuf, SessionCommandError> {
    let openwf = instance.join("OpenWF");
    if !inspect_optional_directory(&openwf)? {
        return Err(mod_error(
            "mod_storage_failed",
            "The OpenWF folder for this build is no longer available. No settings were changed.",
            true,
        ));
    }
    let path = openwf.join("Client Config.json");
    ensure_client_config_is_plain(&path)?;
    Ok(path)
}

fn restore_client_config(path: &Path, original: Option<&[u8]>) -> Result<(), SessionCommandError> {
    match original {
        Some(bytes) => {
            ensure_client_config_is_plain(path)?;
            write_atomic(path, bytes)
                .map_err(|error| storage_error("restore OpenWF\\Client Config.json", path, error))
        }
        None => match fs::symlink_metadata(path) {
            Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(path, &metadata) => {
                Err(reparse_error(path))
            }
            Ok(metadata) if !metadata.is_file() => Err(path_unsafe(path, "file")),
            Ok(_) => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(storage_error(
                    "remove the new OpenWF\\Client Config.json during rollback",
                    path,
                    error,
                )),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(read_error(
                "inspect OpenWF\\Client Config.json",
                path,
                error,
            )),
        },
    }
}

fn built_in_rollback_error(
    original: &SessionCommandError,
    rollback: &SessionCommandError,
) -> SessionCommandError {
    let mut error = mod_error(
        "mod_built_in_rollback_failed",
        "Updating the built-in script failed and OpenWF\\Client Config.json could not be restored automatically. Check the file for manual changes.",
        false,
    );
    error.detail = Some(format!(
        "Original error: {}\nRollback error: {}",
        original.message, rollback.message
    ));
    error
}

fn read_library(root: &Path) -> Result<ModLibraryFile, SessionCommandError> {
    let mods = mods_directory(root);
    if !inspect_optional_directory(&mods)? {
        return Ok(ModLibraryFile {
            schema_version: MOD_LIBRARY_SCHEMA_VERSION,
            mods: Vec::new(),
        });
    }
    let Some(bytes) =
        read_optional_regular_file(&library_path(root), MAX_STATE_BYTES, "mod library")?
    else {
        return Ok(ModLibraryFile {
            schema_version: MOD_LIBRARY_SCHEMA_VERSION,
            mods: Vec::new(),
        });
    };
    let library: ModLibraryFile = serde_json::from_slice(&bytes).map_err(|error| {
        mod_error(
            "mod_library_invalid",
            format!("The mod library could not be read: {error}"),
            false,
        )
    })?;
    validate_library(&library)?;
    Ok(library)
}

fn read_loadout_raw(
    root: &Path,
    instance_id: &str,
) -> Result<Option<Vec<u8>>, SessionCommandError> {
    let mods = mods_directory(root);
    if !inspect_optional_directory(&mods)? {
        return Ok(None);
    }
    let loadouts = loadouts_directory(root);
    if !inspect_optional_directory(&loadouts)? {
        return Ok(None);
    }
    read_optional_regular_file(
        &loadout_path(root, instance_id),
        MAX_STATE_BYTES,
        "instance mod loadout",
    )
}

fn read_managed_state_raw(instance: &Path) -> Result<Option<Vec<u8>>, SessionCommandError> {
    let openwf = instance.join("OpenWF");
    if !inspect_optional_directory(&openwf)? {
        return Ok(None);
    }
    read_optional_regular_file(
        &openwf.join(MANAGED_MODS_FILE),
        MAX_STATE_BYTES,
        "managed mod record",
    )
}

fn default_loadout(instance_id: &str) -> InstanceLoadoutFile {
    InstanceLoadoutFile {
        schema_version: MOD_LOADOUT_SCHEMA_VERSION,
        instance_id: instance_id.to_owned(),
        enabled_mod_ids: Vec::new(),
        metadata_patches_enabled: true,
        scripts_enabled: true,
        auto_start_script_ids: Vec::new(),
    }
}

fn parse_loadout(
    raw: Option<&[u8]>,
    instance_id: &str,
) -> Result<InstanceLoadoutFile, SessionCommandError> {
    let Some(raw) = raw else {
        return Ok(default_loadout(instance_id));
    };
    let loadout: InstanceLoadoutFile = serde_json::from_slice(raw).map_err(|error| {
        mod_error(
            "mod_loadout_invalid",
            format!("The saved mod loadout for this build could not be read: {error}"),
            false,
        )
    })?;
    validate_loadout(&loadout, instance_id)?;
    Ok(loadout)
}

fn parse_managed_state(
    raw: Option<&[u8]>,
    instance_id: &str,
) -> Result<Option<ManagedModsFile>, SessionCommandError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let state: ManagedModsFile = serde_json::from_slice(raw).map_err(|error| {
        mod_error(
            "mod_managed_state_invalid",
            format!("The launcher-managed mod record could not be read: {error}"),
            false,
        )
    })?;
    validate_managed_state(&state, instance_id)?;
    Ok(Some(state))
}

#[derive(Debug, Clone)]
struct BuildProbe {
    version: String,
    major: Option<u32>,
    bootstrapper_dll: Option<String>,
}

fn probe_build(instance: &Path) -> Result<BuildProbe, SessionCommandError> {
    let manifest_path = instance.join(crate::installed_manifest::INSTALLED_MANIFEST_FILE);
    let Some(bytes) =
        read_optional_regular_file(&manifest_path, 4 * 1024 * 1024, "installed build manifest")?
    else {
        return Err(mod_error(
            "mod_build_unverified",
            "This build has no readable launcher manifest, so its Bootstrapper compatibility cannot be checked.",
            false,
        ));
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        mod_error(
            "mod_build_unverified",
            format!(
                "The installed build manifest could not be read for mod compatibility: {error}"
            ),
            false,
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        mod_error(
            "mod_build_unverified",
            "The installed build manifest is not a JSON object.",
            false,
        )
    })?;
    let version = object
        .get("targetVersion")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            mod_error(
                "mod_build_unverified",
                "The installed build manifest does not record targetVersion.",
                false,
            )
        })?
        .to_owned();
    let bootstrapper_dll = match object.get("bootstrapperDll") {
        None => Some("dwmapi.dll".to_owned()),
        Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        Some(_) => {
            return Err(mod_error(
                "mod_build_unverified",
                "The installed build manifest has an invalid bootstrapperDll value.",
                false,
            ));
        }
    };
    let major = game_major_version(&version).and_then(|value| u32::try_from(value).ok());
    Ok(BuildProbe {
        version,
        major,
        bootstrapper_dll,
    })
}

fn is_modern_bootstrapper_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("dwmapi.dll") || name.eq_ignore_ascii_case("wtsapi32.dll")
}

fn is_legacy_32bit_version(version: &str) -> bool {
    version.trim() == "13.1.1"
}

fn build_advisories(build: &BuildProbe) -> Vec<ModAdvisory> {
    let mut advisories = Vec::new();
    if build.major.is_none() {
        advisories.push(ModAdvisory {
            code: "build_version_unknown",
            severity: ModAdvisorySeverity::Warning,
            message: format!(
                "The numeric game version for this build ({}) could not be determined. Version-specific mod guidance may be incomplete.",
                build.version
            ),
            mod_id: None,
            mod_name: None,
        });
    }
    if build.major.is_some_and(|major| major < 8) {
        let major = build.major.unwrap_or_default();
        advisories.push(ModAdvisory {
            code: "legacy_no_bootstrapper",
            severity: ModAdvisorySeverity::Block,
            message: format!(
                "Build {major} predates U8 and uses the legacy -webserver launch without a modern 64-bit OpenWF Bootstrapper. Metadata Patches and Scripts cannot be loaded, so mods are blocked for this build."
            ),
            mod_id: None,
            mod_name: None,
        });
    } else if is_legacy_32bit_version(&build.version) {
        advisories.push(ModAdvisory {
            code: "legacy_32bit_bootstrapper",
            severity: ModAdvisorySeverity::Block,
            message: "Build 13.1.1 is the legacy 32-bit build and cannot load OpenWF mods. Use a U8+ 64-bit build."
                .to_owned(),
            mod_id: None,
            mod_name: None,
        });
    } else {
        match build.bootstrapper_dll.as_deref() {
            None => advisories.push(ModAdvisory {
                code: "legacy_no_bootstrapper",
                severity: ModAdvisorySeverity::Block,
                message: "This build has no modern 64-bit OpenWF Bootstrapper (its manifest records no Bootstrapper DLL). Metadata Patches and Scripts cannot be loaded, so mods are blocked for this build."
                    .to_owned(),
                mod_id: None,
                mod_name: None,
            }),
            Some(name) if name.eq_ignore_ascii_case("version.dll") => {
                advisories.push(ModAdvisory {
                    code: "legacy_32bit_bootstrapper",
                    severity: ModAdvisorySeverity::Block,
                    message: "This build uses the 32-Bitstrapper compatibility shim (version.dll), not the modern 64-bit OpenWF Bootstrapper. Its Metadata Patches and Scripts are not loaded; mods are blocked for this build."
                        .to_owned(),
                    mod_id: None,
                    mod_name: None,
                });
            }
            Some(name) if !is_modern_bootstrapper_name(name) => {
                advisories.push(ModAdvisory {
                    code: "unsupported_bootstrapper",
                    severity: ModAdvisorySeverity::Block,
                    message: format!(
                        "This build uses {name}, not the modern 64-bit OpenWF Bootstrapper. Metadata Patches and Scripts are unavailable, so mods are blocked for this build."
                    ),
                    mod_id: None,
                    mod_name: None,
                });
            }
            Some(_) => {}
        }
    }
    advisories
}

fn is_modern_bootstrapper(build: &BuildProbe) -> bool {
    !is_legacy_32bit_version(&build.version)
        && build.major.is_none_or(|major| major >= 8)
        && build
            .bootstrapper_dll
            .as_deref()
            .is_some_and(is_modern_bootstrapper_name)
}

fn entry_advisories(build: &BuildProbe, entry: &ModEntry) -> Vec<ModAdvisory> {
    let mut advisories = Vec::new();
    let Some(major) = build.major else {
        return advisories;
    };
    let with_mod = |code: &'static str, message: String| ModAdvisory {
        code,
        severity: ModAdvisorySeverity::Warning,
        message,
        mod_id: Some(entry.id.clone()),
        mod_name: Some(entry.name.clone()),
    };
    match entry.kind {
        ModKind::Script if major < 14 => advisories.push(with_mod(
            "script_requires_u14",
            format!(
                "“{}” is a script, but OpenWF Bootstrapper scripting requires U14 or newer. This build is U{major}; the script will not run as intended.",
                entry.name
            ),
        )),
        ModKind::MetadataPatch if major < 22 => advisories.push(with_mod(
            "metadata_patch_requires_u22",
            format!(
                "“{}” is a metadata patch. OpenWF supports metadata patches for object-header metadata from U22 onward. This build is U{major}; the patch may have no effect or be incomplete.",
                entry.name
            ),
        )),
        _ => {}
    }
    if let Some(minimum) = entry.min_major_version
        && major < minimum
    {
        advisories.push(with_mod(
            "below_mod_min_major",
            format!(
                "“{}” declares support from U{minimum} onward; build U{major} is older than its declared range.",
                entry.name
            ),
        ));
    }
    if let Some(maximum) = entry.max_major_version
        && major > maximum
    {
        advisories.push(with_mod(
            "above_mod_max_major",
            format!(
                "“{}” declares support through U{maximum}; build U{major} is newer than its declared range.",
                entry.name
            ),
        ));
    }
    advisories
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedActual {
    Missing,
    Matches,
    Modified,
}

struct PreparedFile {
    record: ManagedModFile,
    target: PathBuf,
    bytes: Vec<u8>,
}

struct InstanceAssessment {
    view: InstanceModsView,
    old_state: Option<ManagedModsFile>,
    old_state_raw: Option<Vec<u8>>,
    old_loadout_raw: Option<Vec<u8>>,
    old_actual: HashMap<(ModKind, String), ManagedActual>,
    owned_records: HashMap<(ModKind, String), ManagedModFile>,
    prepared: Vec<PreparedFile>,
    has_blocker: bool,
    has_effective_mods: bool,
    desired_auto_start_entries: Vec<String>,
}

fn unmanaged_collision(entry: &ModEntry) -> ModConflict {
    ModConflict {
        code: "unmanaged_file",
        message: format!(
            "“{}” wants to write {} in OpenWF\\{}, but an unmanaged file or folder already exists there. Move or rename your file first; it was not changed.",
            entry.name,
            entry.file_name,
            entry.kind.folder_name()
        ),
        kind: Some(entry.kind),
        file_name: Some(entry.file_name.clone()),
        mod_ids: vec![entry.id.clone()],
    }
}

fn modified_managed_conflict(record: &ManagedModFile) -> ModConflict {
    ModConflict {
        code: "managed_file_modified",
        message: format!(
            "The launcher-managed file {} in OpenWF\\{} was changed outside the Mod Library. It was left untouched; restore or remove it before applying loadout changes.",
            record.file_name,
            record.kind.folder_name()
        ),
        kind: Some(record.kind),
        file_name: Some(record.file_name.clone()),
        mod_ids: vec![record.mod_id.clone()],
    }
}

fn read_library_item(
    root: &Path,
    entry: &ModEntry,
    retain_bytes: bool,
) -> Result<Result<Option<Vec<u8>>, ModConflict>, SessionCommandError> {
    let unavailable = |code: &'static str, message: String| ModConflict {
        code,
        message,
        kind: Some(entry.kind),
        file_name: Some(entry.file_name.clone()),
        mod_ids: vec![entry.id.clone()],
    };
    let items = items_directory(root);
    if !inspect_optional_directory(&items)? {
        return Ok(Err(unavailable(
            "library_item_missing",
            format!(
                "The copied library file for “{}” is missing from the Mod Library. Re-import the original file to repair it.",
                entry.name
            ),
        )));
    }
    let directory = library_item_directory(root, &entry.id);
    if !inspect_optional_directory(&directory)? {
        return Ok(Err(unavailable(
            "library_item_missing",
            format!(
                "The copied library file for “{}” is missing from the Mod Library. Re-import the original file to repair it.",
                entry.name
            ),
        )));
    }
    let path = library_item_path(root, &entry.id, &entry.file_name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Err(unavailable(
                "library_item_missing",
                format!(
                    "The copied file {} for “{}” is missing from the Mod Library. Re-import the original file to repair it.",
                    entry.file_name, entry.name
                ),
            )));
        }
        Err(error) => return Err(read_error("inspect library item", &path, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
        return Err(reparse_error(&path));
    }
    if !metadata.is_file() || metadata.len() != entry.size_bytes || metadata.len() > MAX_MOD_BYTES {
        return Ok(Err(unavailable(
            "library_item_changed",
            format!(
                "The copied library file for “{}” no longer matches its recorded size or digest. Re-import the original file; the changed copy was not used.",
                entry.name
            ),
        )));
    }
    if retain_bytes {
        let bytes =
            fs::read(&path).map_err(|error| read_error("read library item", &path, error))?;
        if bytes.len() as u64 != entry.size_bytes || sha256_bytes(&bytes) != entry.sha256 {
            return Ok(Err(unavailable(
                "library_item_changed",
                format!(
                    "The copied library file for “{}” no longer matches its recorded SHA-256 digest. Re-import the original file; the changed copy was not used.",
                    entry.name
                ),
            )));
        }
        Ok(Ok(Some(bytes)))
    } else {
        let digest = crate::file_ops::sha256_file(&path)
            .map_err(|error| read_error("hash library item", &path, error))?;
        if digest != entry.sha256 {
            return Ok(Err(unavailable(
                "library_item_changed",
                format!(
                    "The copied library file for “{}” no longer matches its recorded SHA-256 digest. Re-import the original file; the changed copy was not used.",
                    entry.name
                ),
            )));
        }
        Ok(Ok(None))
    }
}

fn is_comment_only_metadata_patch(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    text.lines().all(|line| {
        let trimmed = line.trim();
        trimmed.is_empty() || trimmed.starts_with('#')
    })
}

/// OpenWF extracts an all-comment example as `Metadata Patches\Untitled.txt`.
/// Ignore only that comment-only template; a same-named file with any active
/// rule line, non-UTF-8 bytes, or an unreadable/oversized body stays visible.
fn is_ignored_stock_metadata_template(path: &Path, kind: ModKind, file_name: &str) -> bool {
    if kind != ModKind::MetadataPatch
        || !file_name.eq_ignore_ascii_case(STOCK_METADATA_TEMPLATE_NAME)
    {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_MOD_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_MOD_BYTES
    {
        return false;
    }
    is_comment_only_metadata_patch(&bytes)
}

/// Inspect both mod folders once: count every regular file not listed in the
/// launcher-owned manifest, and collect supported directly placed files that
/// could be adopted. Reparse points are never followed or counted. OpenWF's
/// stock comment-only metadata template is ignored in both results.
fn inspect_unmanaged_files(
    instance: &Path,
    old_by_key: &HashMap<(ModKind, String), &ManagedModFile>,
) -> Result<(usize, Vec<UnmanagedModFile>), SessionCommandError> {
    let mut count = 0_usize;
    let mut unmanaged_files = Vec::new();
    for kind in [ModKind::MetadataPatch, ModKind::Script] {
        let folder = instance.join("OpenWF").join(kind.folder_name());
        if !inspect_optional_directory(&folder)? {
            continue;
        }
        let mut pending = vec![(folder, true)];
        while let Some((directory, is_root)) = pending.pop() {
            let entries = fs::read_dir(&directory)
                .map_err(|error| read_error("read mod folder", &directory, error))?;
            for entry in entries {
                let entry =
                    entry.map_err(|error| read_error("read mod folder", &directory, error))?;
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)
                    .map_err(|error| read_error("inspect mod folder entry", &path, error))?;
                if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                    // Read-only detection ignores links instead of traversing them.
                    continue;
                }
                if metadata.is_dir() {
                    pending.push((path, false));
                } else if metadata.is_file() {
                    let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                        return Err(mod_error(
                            "mod_path_unsafe",
                            "A file name inside the mod folder is not valid UTF-8.",
                            false,
                        ));
                    };
                    if is_root {
                        let managed = old_by_key.contains_key(&target_key(kind, &file_name));
                        if managed {
                            continue;
                        }
                        if is_ignored_stock_metadata_template(&path, kind, &file_name) {
                            continue;
                        }
                        count = count.saturating_add(1);
                        if validate_mod_file_name(&file_name, kind).is_ok() {
                            unmanaged_files.push(UnmanagedModFile {
                                file_name,
                                kind,
                                size_bytes: metadata.len(),
                            });
                        }
                    } else {
                        count = count.saturating_add(1);
                    }
                } else {
                    return Err(path_unsafe(&path, "file"));
                }
            }
        }
    }
    unmanaged_files.sort_by(|left, right| {
        (left.kind.as_str(), left.file_name.to_lowercase())
            .cmp(&(right.kind.as_str(), right.file_name.to_lowercase()))
    });
    Ok((count, unmanaged_files))
}

#[allow(clippy::too_many_arguments)]
fn assess_instance_mods(
    root: &Path,
    instance_id: &str,
    instance: &Path,
    build: &BuildProbe,
    library: &ModLibraryFile,
    desired: &InstanceLoadoutFile,
    old_state: Option<ManagedModsFile>,
    old_state_raw: Option<Vec<u8>>,
    old_loadout_raw: Option<Vec<u8>>,
    adopted: Option<&ManagedModFile>,
    retain_library_bytes: bool,
) -> Result<InstanceAssessment, SessionCommandError> {
    let mut conflicts: Vec<ModConflict> = Vec::new();
    let mut owned_records: HashMap<(ModKind, String), ManagedModFile> = old_state
        .as_ref()
        .map(|state| {
            state
                .files
                .iter()
                .map(|record| (target_key(record.kind, &record.file_name), record.clone()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(record) = adopted {
        let key = target_key(record.kind, &record.file_name);
        if owned_records.contains_key(&key) {
            return Err(mod_error(
                "mod_already_managed",
                format!(
                    "{} in OpenWF\\{} is already launcher-managed.",
                    record.file_name,
                    record.kind.folder_name()
                ),
                false,
            ));
        }
        owned_records.insert(key, record.clone());
    }
    let old_by_key: HashMap<(ModKind, String), &ManagedModFile> = owned_records
        .iter()
        .map(|(key, record)| (key.clone(), record))
        .collect();
    let mut old_actual: HashMap<(ModKind, String), ManagedActual> = HashMap::new();
    if let Some(state) = &old_state {
        for record in &state.files {
            let key = target_key(record.kind, &record.file_name);
            let target = instance
                .join("OpenWF")
                .join(record.kind.folder_name())
                .join(&record.file_name);
            let actual = match fs::symlink_metadata(&target) {
                Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&target, &metadata) => {
                    return Err(reparse_error(&target));
                }
                Ok(metadata) if !metadata.is_file() => ManagedActual::Modified,
                Ok(metadata) if metadata.len() != record.size_bytes => ManagedActual::Modified,
                Ok(_) => match sha256_file(&target) {
                    Ok((size, sha256)) if size == record.size_bytes && sha256 == record.sha256 => {
                        ManagedActual::Matches
                    }
                    Ok(_) => ManagedActual::Modified,
                    Err(error) => {
                        return Err(read_error("verify launcher-managed mod", &target, error));
                    }
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => ManagedActual::Missing,
                Err(error) => {
                    return Err(read_error("inspect launcher-managed mod", &target, error));
                }
            };
            if actual == ManagedActual::Modified {
                conflicts.push(modified_managed_conflict(record));
            }
            old_actual.insert(key, actual);
        }
    }
    if let Some(record) = adopted {
        let path = instance
            .join("OpenWF")
            .join(record.kind.folder_name())
            .join(&record.file_name);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| read_error("verify adopted mod", &path, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
            return Err(reparse_error(&path));
        }
        if !metadata.is_file() || metadata.len() != record.size_bytes {
            return Err(mod_error(
                "mod_adopt_source_changed",
                "The existing folder file changed while it was being adopted. Nothing was changed in the build.",
                true,
            ));
        }
        let (size, digest) =
            sha256_file(&path).map_err(|error| read_error("verify adopted mod", &path, error))?;
        if size != record.size_bytes || digest != record.sha256 {
            return Err(mod_error(
                "mod_adopt_source_changed",
                "The existing folder file no longer matches the library copy. Nothing was changed in the build.",
                true,
            ));
        }
        old_actual.insert(
            target_key(record.kind, &record.file_name),
            ManagedActual::Matches,
        );
    }

    let (unmanaged_file_count, unmanaged_files) = inspect_unmanaged_files(instance, &old_by_key)?;
    let built_in_scripts = read_built_in_scripts(instance)?;

    let is_effective = |kind: ModKind| match kind {
        ModKind::MetadataPatch => desired.metadata_patches_enabled,
        ModKind::Script => desired.scripts_enabled,
    };
    let mut advisories = build_advisories(build);
    let mut enabled_mods = Vec::new();
    let mut prepared = Vec::new();
    let mut by_target: HashMap<(ModKind, String), String> = HashMap::new();
    for id in &desired.enabled_mod_ids {
        let Some(entry) = library.mods.iter().find(|entry| entry.id == *id) else {
            conflicts.push(ModConflict {
                code: "missing_library_mod",
                message: format!(
                    "The loadout refers to mod {id:?}, but that entry is not in the Mod Library. Disable it or re-import the mod."
                ),
                kind: None,
                file_name: None,
                mod_ids: vec![id.clone()],
            });
            continue;
        };
        enabled_mods.push(entry.clone());
        advisories.extend(entry_advisories(build, entry));
        if !is_effective(entry.kind) {
            // Paused categories keep selection and order but materialize
            // nothing, so their files cannot collide or need copying.
            continue;
        }
        let key = target_key(entry.kind, &entry.file_name);
        if let Some(first_id) = by_target.get(&key) {
            let first_name = library
                .mods
                .iter()
                .find(|candidate| candidate.id == *first_id)
                .map(|candidate| candidate.name.as_str())
                .unwrap_or(first_id.as_str());
            conflicts.push(ModConflict {
                code: "duplicate_target_filename",
                message: format!(
                    "“{}” and “{}” both write {} into OpenWF\\{}. Disable one of them before applying this loadout.",
                    first_name,
                    entry.name,
                    entry.file_name,
                    entry.kind.folder_name()
                ),
                kind: Some(entry.kind),
                file_name: Some(entry.file_name.clone()),
                mod_ids: vec![first_id.clone(), entry.id.clone()],
            });
        } else {
            by_target.insert(key, entry.id.clone());
        }
        match read_library_item(root, entry, retain_library_bytes)? {
            Ok(bytes) => {
                let record = ManagedModFile {
                    kind: entry.kind,
                    file_name: entry.file_name.clone(),
                    mod_id: entry.id.clone(),
                    sha256: entry.sha256.clone(),
                    size_bytes: entry.size_bytes,
                };
                let target = instance
                    .join("OpenWF")
                    .join(entry.kind.folder_name())
                    .join(&entry.file_name);
                if let Some(bytes) = bytes {
                    prepared.push(PreparedFile {
                        record,
                        target,
                        bytes,
                    });
                }
            }
            Err(conflict) => conflicts.push(conflict),
        }
    }

    for id in &desired.auto_start_script_ids {
        let Some(entry) = library.mods.iter().find(|entry| entry.id == *id) else {
            continue;
        };
        if entry.kind != ModKind::Script {
            conflicts.push(ModConflict {
                code: "invalid_auto_start_script",
                message: format!(
                    "“{}” is not a script and cannot be added to auto_start_scripts.",
                    entry.name
                ),
                kind: Some(entry.kind),
                file_name: Some(entry.file_name.clone()),
                mod_ids: vec![entry.id.clone()],
            });
        }
    }
    let desired_auto_start_entries = if desired.scripts_enabled {
        desired
            .auto_start_script_ids
            .iter()
            .filter_map(|id| library.mods.iter().find(|entry| entry.id == *id))
            .filter(|entry| entry.kind == ModKind::Script)
            .map(|entry| entry.file_name.clone())
            .collect()
    } else {
        Vec::new()
    };

    // A desired file may replace a file this launcher already owns (including
    // a file explicitly adopted in this transaction), but must never collide
    // with an unmanaged file. All of this runs before any write.
    for entry in enabled_mods.iter().filter(|entry| is_effective(entry.kind)) {
        let key = target_key(entry.kind, &entry.file_name);
        let target = instance
            .join("OpenWF")
            .join(entry.kind.folder_name())
            .join(&entry.file_name);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if old_by_key.contains_key(&key) => {
                if crate::file_ops::is_forbidden_link_reparse(&target, &metadata) {
                    return Err(reparse_error(&target));
                }
            }
            Ok(_) => conflicts.push(unmanaged_collision(entry)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(read_error("inspect mod target", &target, error)),
        }
    }

    let has_blocker = advisories
        .iter()
        .any(|advisory| advisory.severity == ModAdvisorySeverity::Block);
    let has_effective_mods = enabled_mods.iter().any(|entry| is_effective(entry.kind));
    let view = InstanceModsView {
        instance_id: instance_id.to_owned(),
        build_version: build.version.clone(),
        build_major_version: build.major,
        modern_bootstrapper: is_modern_bootstrapper(build),
        enabled_mod_ids: desired.enabled_mod_ids.clone(),
        enabled_mods,
        metadata_patches_enabled: desired.metadata_patches_enabled,
        scripts_enabled: desired.scripts_enabled,
        auto_start_script_ids: desired.auto_start_script_ids.clone(),
        advisories,
        conflicts,
        unmanaged_file_count,
        unmanaged_files,
        built_in_scripts,
    };
    Ok(InstanceAssessment {
        view,
        old_state,
        old_state_raw,
        old_loadout_raw,
        old_actual,
        owned_records,
        prepared,
        has_blocker,
        has_effective_mods,
        desired_auto_start_entries,
    })
}

fn get_instance_mods_in_root(
    root: &Path,
    instance_id: &str,
) -> Result<InstanceModsView, SessionCommandError> {
    let instance = instance_directory(root, instance_id)?;
    let build = probe_build(&instance)?;
    let library = read_library(root)?;
    let loadout_raw = read_loadout_raw(root, instance_id)?;
    let loadout = parse_loadout(loadout_raw.as_deref(), instance_id)?;
    let managed_raw = read_managed_state_raw(&instance)?;
    let old_state = parse_managed_state(managed_raw.as_deref(), instance_id)?;
    let assessment = assess_instance_mods(
        root,
        instance_id,
        &instance,
        &build,
        &library,
        &loadout,
        old_state,
        managed_raw,
        loadout_raw,
        None,
        false,
    )?;
    Ok(assessment.view)
}

fn ensure_tracked_directory(
    path: &Path,
    created: &mut Vec<PathBuf>,
) -> Result<(), SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(path, &metadata) => {
            Err(reparse_error(path))
        }
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(path_unsafe(path, "folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|error| storage_error("create folder", path, error))?;
            let metadata = fs::symlink_metadata(path)
                .map_err(|error| read_error("inspect folder", path, error))?;
            if crate::file_ops::is_forbidden_link_reparse(path, &metadata) {
                return Err(reparse_error(path));
            }
            if !metadata.is_dir() {
                return Err(path_unsafe(path, "folder"));
            }
            created.push(path.to_path_buf());
            Ok(())
        }
        Err(error) => Err(read_error("inspect folder", path, error)),
    }
}

fn cleanup_created_directories(created: &[PathBuf]) {
    for path in created.iter().rev() {
        let _ = fs::remove_dir(path);
    }
}

/// Write a unique sibling temporary file, flush it to disk, and replace the
/// destination. Unique names avoid touching any user-created `.writing` file.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent folder",
        )
    })?;
    for _ in 0..64 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            "{TEMP_FILE_PREFIX}{:x}-{sequence:x}.tmp",
            std::process::id()
        ));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let written = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = replace_file(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary mod file",
    ))
}

fn serialize_pretty<T: Serialize>(value: &T, label: &str) -> Result<Vec<u8>, SessionCommandError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        mod_error(
            "mod_serialize_failed",
            format!("Couldn’t encode {label}: {error}"),
            false,
        )
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaterializeFault {
    AfterFirstFile,
    BeforeManagedState,
    BeforeLoadout,
    BeforeClientConfig,
    AfterClientConfig,
}

fn injected_write_failure() -> SessionCommandError {
    mod_error(
        "mod_materialize_failed",
        "A simulated mod materialization write failed.",
        true,
    )
}

struct BackupEntry {
    record: ManagedModFile,
    target: PathBuf,
    backup: PathBuf,
}

struct ClientConfigPlan {
    path: PathBuf,
    old_raw: Option<Vec<u8>>,
    new_bytes: Vec<u8>,
    changed: bool,
    managed_entries: Vec<String>,
}

fn cleanup_transaction(transaction: &Path) {
    let _ = fs::remove_dir_all(transaction);
    if let Some(parent) = transaction.parent() {
        let _ = fs::remove_dir(parent);
    }
}

fn materialize_transaction(
    root: &Path,
    instance_id: &str,
    instance: &Path,
    assessment: &InstanceAssessment,
    new_loadout: &InstanceLoadoutFile,
    client_config: &ClientConfigPlan,
    fault: Option<MaterializeFault>,
) -> Result<(), SessionCommandError> {
    let mods = mods_directory(root);
    let loadouts = loadouts_directory(root);
    let openwf = instance.join("OpenWF");
    let state_path = openwf.join(MANAGED_MODS_FILE);
    let new_loadout_path = loadout_path(root, instance_id);
    // Serialize before creating directories or backups so an encoding failure
    // cannot leave transaction artifacts behind.
    let new_state = ManagedModsFile {
        schema_version: MANAGED_MODS_SCHEMA_VERSION,
        instance_id: instance_id.to_owned(),
        files: assessment
            .prepared
            .iter()
            .map(|file| file.record.clone())
            .collect(),
        auto_start_entries: client_config.managed_entries.clone(),
    };
    let new_state_bytes = serialize_pretty(&new_state, "the managed mod record")?;
    let new_loadout_bytes = serialize_pretty(new_loadout, "the instance mod loadout")?;
    let mut created_dirs: Vec<PathBuf> = Vec::new();

    let setup: Result<Option<PathBuf>, SessionCommandError> = (|| {
        ensure_tracked_directory(&mods, &mut created_dirs)?;
        ensure_tracked_directory(&loadouts, &mut created_dirs)?;
        ensure_tracked_directory(&openwf, &mut created_dirs)?;
        for kind in [ModKind::MetadataPatch, ModKind::Script] {
            if assessment
                .prepared
                .iter()
                .any(|file| file.record.kind == kind)
            {
                ensure_tracked_directory(&openwf.join(kind.folder_name()), &mut created_dirs)?;
            }
        }

        let old_matches: Vec<&ManagedModFile> = assessment
            .old_state
            .as_ref()
            .map(|state| {
                state
                    .files
                    .iter()
                    .filter(|record| {
                        assessment
                            .old_actual
                            .get(&target_key(record.kind, &record.file_name))
                            == Some(&ManagedActual::Matches)
                    })
                    .collect()
            })
            .unwrap_or_default();

        if old_matches.is_empty() {
            return Ok(None);
        }
        let staging = mods.join("staging");
        ensure_tracked_directory(&staging, &mut created_dirs)?;
        let transaction = staging.join(format!(
            "materialize-{:x}-{:x}",
            Utc::now().timestamp_millis(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&transaction)
            .map_err(|error| storage_error("create rollback folder", &transaction, error))?;
        Ok(Some(transaction))
    })();
    let transaction = match setup {
        Ok(transaction) => transaction,
        Err(error) => {
            cleanup_created_directories(&created_dirs);
            return Err(error);
        }
    };

    let mut backups: Vec<BackupEntry> = Vec::new();
    let backup_result: Result<(), SessionCommandError> = (|| {
        let Some(transaction) = &transaction else {
            return Ok(());
        };
        let old_matches: Vec<&ManagedModFile> = assessment
            .old_state
            .as_ref()
            .map(|state| {
                state
                    .files
                    .iter()
                    .filter(|record| {
                        assessment
                            .old_actual
                            .get(&target_key(record.kind, &record.file_name))
                            == Some(&ManagedActual::Matches)
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (index, record) in old_matches.into_iter().enumerate() {
            let target = instance
                .join("OpenWF")
                .join(record.kind.folder_name())
                .join(&record.file_name);
            let backup = transaction.join(format!("backup-{index:04}.bin"));
            fs::copy(&target, &backup)
                .map_err(|error| storage_error("back up a launcher-managed mod", &target, error))?;
            backups.push(BackupEntry {
                record: record.clone(),
                target,
                backup,
            });
        }
        Ok(())
    })();
    if let Err(error) = backup_result {
        if let Some(transaction) = &transaction {
            cleanup_transaction(transaction);
        }
        cleanup_created_directories(&created_dirs);
        return Err(error);
    }

    let desired_keys: HashSet<(ModKind, String)> = assessment
        .prepared
        .iter()
        .map(|file| target_key(file.record.kind, &file.record.file_name))
        .collect();
    let old_records = &assessment.owned_records;

    let mut mutation_started = false;
    let mut injected = false;
    let mutation: Result<(), SessionCommandError> = (|| {
        // Remove launcher-owned files that are no longer selected. Their
        // actual bytes were verified against the manifest during preflight.
        if let Some(state) = &assessment.old_state {
            for record in &state.files {
                let key = target_key(record.kind, &record.file_name);
                if desired_keys.contains(&key)
                    || assessment.old_actual.get(&key) != Some(&ManagedActual::Matches)
                {
                    continue;
                }
                let target = instance
                    .join("OpenWF")
                    .join(record.kind.folder_name())
                    .join(&record.file_name);
                mutation_started = true;
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(storage_error(
                            "remove a disabled launcher-managed mod",
                            &target,
                            error,
                        ));
                    }
                }
            }
        }

        for file in &assessment.prepared {
            let key = target_key(file.record.kind, &file.record.file_name);
            let unchanged = assessment.old_actual.get(&key) == Some(&ManagedActual::Matches)
                && old_records.get(&key).is_some_and(|old| {
                    old.sha256 == file.record.sha256 && old.size_bytes == file.record.size_bytes
                });
            if unchanged {
                continue;
            }
            mutation_started = true;
            write_atomic(&file.target, &file.bytes).map_err(|error| {
                storage_error("write a mod into the build", &file.target, error)
            })?;
            if fault == Some(MaterializeFault::AfterFirstFile) && !injected {
                injected = true;
                return Err(injected_write_failure());
            }
        }

        if fault == Some(MaterializeFault::BeforeManagedState) {
            return Err(injected_write_failure());
        }
        mutation_started = true;
        write_atomic(&state_path, &new_state_bytes)
            .map_err(|error| storage_error("write the managed mod record", &state_path, error))?;
        if fault == Some(MaterializeFault::BeforeLoadout) {
            return Err(injected_write_failure());
        }
        write_atomic(&new_loadout_path, &new_loadout_bytes).map_err(|error| {
            storage_error("write the instance mod loadout", &new_loadout_path, error)
        })?;
        if fault == Some(MaterializeFault::BeforeClientConfig) {
            return Err(injected_write_failure());
        }
        if client_config.changed {
            mutation_started = true;
            write_atomic(&client_config.path, &client_config.new_bytes).map_err(|error| {
                storage_error(
                    "write auto_start_scripts into OpenWF\\Client Config.json",
                    &client_config.path,
                    error,
                )
            })?;
            if fault == Some(MaterializeFault::AfterClientConfig) {
                return Err(injected_write_failure());
            }
        }
        Ok(())
    })();

    let Ok(()) = mutation else {
        let original = mutation.expect_err("mutation error");
        if !mutation_started {
            if let Some(transaction) = &transaction {
                cleanup_transaction(transaction);
            }
            cleanup_created_directories(&created_dirs);
            return Err(original);
        }
        let mut rollback_errors: Vec<String> = Vec::new();
        for backup in &backups {
            let restore = (|| -> Result<(), SessionCommandError> {
                let bytes = fs::read(&backup.backup)
                    .map_err(|error| read_error("read rollback backup", &backup.backup, error))?;
                if sha256_bytes(&bytes) != backup.record.sha256 {
                    return Err(mod_error(
                        "mod_rollback_failed",
                        format!(
                            "The rollback backup for {} failed its SHA-256 check.",
                            backup.target.display()
                        ),
                        false,
                    ));
                }
                write_atomic(&backup.target, &bytes).map_err(|error| {
                    storage_error("restore a launcher-managed mod", &backup.target, error)
                })?;
                Ok(())
            })();
            if let Err(error) = restore {
                rollback_errors.push(error.message);
            }
        }
        // Desired files that did not exist as launcher-managed files before
        // this transaction are new and must be removed on rollback.
        for file in &assessment.prepared {
            let key = target_key(file.record.kind, &file.record.file_name);
            if assessment.old_actual.get(&key) == Some(&ManagedActual::Matches) {
                continue;
            }
            match fs::remove_file(&file.target) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => rollback_errors.push(
                    storage_error("remove a new mod during rollback", &file.target, error).message,
                ),
            }
        }
        let restore_state = match &assessment.old_state_raw {
            Some(bytes) => write_atomic(&state_path, bytes).map_err(|error| {
                storage_error("restore the managed mod record", &state_path, error)
            }),
            None => match fs::remove_file(&state_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(storage_error(
                    "remove the new managed mod record during rollback",
                    &state_path,
                    error,
                )),
            },
        };
        if let Err(error) = restore_state {
            rollback_errors.push(error.message);
        }
        let restore_loadout = match &assessment.old_loadout_raw {
            Some(bytes) => write_atomic(&new_loadout_path, bytes).map_err(|error| {
                storage_error("restore the instance mod loadout", &new_loadout_path, error)
            }),
            None => match fs::remove_file(&new_loadout_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(storage_error(
                    "remove the new mod loadout during rollback",
                    &new_loadout_path,
                    error,
                )),
            },
        };
        if let Err(error) = restore_loadout {
            rollback_errors.push(error.message);
        }
        if client_config.changed {
            let restore_config = match &client_config.old_raw {
                Some(bytes) => write_atomic(&client_config.path, bytes).map_err(|error| {
                    storage_error(
                        "restore OpenWF\\Client Config.json",
                        &client_config.path,
                        error,
                    )
                }),
                None => match fs::remove_file(&client_config.path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(storage_error(
                        "remove the new OpenWF\\Client Config.json during rollback",
                        &client_config.path,
                        error,
                    )),
                },
            };
            if let Err(error) = restore_config {
                rollback_errors.push(error.message);
            }
        }

        if rollback_errors.is_empty() {
            if let Some(transaction) = &transaction {
                cleanup_transaction(transaction);
            }
            cleanup_created_directories(&created_dirs);
            let mut error = original;
            let rollback_note = "The previous materialized mod files, loadout, and auto-start entries were restored automatically.";
            error.detail = Some(match error.detail {
                Some(detail) => format!("{detail}\n{rollback_note}"),
                None => rollback_note.to_owned(),
            });
            return Err(error);
        }
        let retained = transaction
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "the Mods\\staging folder".to_owned());
        return Err(SessionCommandError {
            code: "mod_materialize_rollback_failed".to_owned(),
            message: format!(
                "Mod changes failed and automatic rollback did not finish. Backups were kept at {retained} for recovery."
            ),
            detail: Some(format!(
                "Original error: {}\nRollback errors:\n{}",
                original.message,
                rollback_errors.join("\n")
            )),
            retryable: false,
            requires_elevation: false,
            port_conflict: None,
            missing_prerequisites: None,
        });
    };

    if let Some(transaction) = &transaction {
        cleanup_transaction(transaction);
    }
    Ok(())
}

fn conflict_error(conflicts: &[ModConflict]) -> SessionCommandError {
    let first = conflicts
        .first()
        .map(|conflict| conflict.message.as_str())
        .unwrap_or("Resolve the mod conflicts before applying this loadout.");
    let mut error = SessionCommandError::new("mod_conflicts", first, false);
    if conflicts.len() > 1 {
        error.detail = Some(
            conflicts
                .iter()
                .enumerate()
                .map(|(index, conflict)| format!("{}. {}", index + 1, conflict.message))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    error
}

fn incompatible_error(assessment: &InstanceAssessment) -> SessionCommandError {
    incompatible_advisories_error(&assessment.view.advisories)
}

fn incompatible_advisories_error(advisories: &[ModAdvisory]) -> SessionCommandError {
    let blocks: Vec<&ModAdvisory> = advisories
        .iter()
        .filter(|advisory| advisory.severity == ModAdvisorySeverity::Block)
        .collect();
    let first = blocks
        .first()
        .map(|advisory| advisory.message.clone())
        .unwrap_or_else(|| "This build cannot load OpenWF mods.".to_owned());
    let mut error = SessionCommandError::new("mods_incompatible", first, false);
    if blocks.len() > 1 {
        error.detail = Some(
            blocks
                .iter()
                .map(|advisory| advisory.message.clone())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    error
}

#[cfg(test)]
fn set_instance_mods_in_root_with_fault(
    root: &Path,
    instance_id: &str,
    enabled_mod_ids: &[String],
    fault: Option<MaterializeFault>,
) -> Result<InstanceModsView, SessionCommandError> {
    let old_raw = read_loadout_raw(root, instance_id)?;
    let mut desired = parse_loadout(old_raw.as_deref(), instance_id)?;
    desired.enabled_mod_ids = enabled_mod_ids.to_vec();
    desired
        .auto_start_script_ids
        .retain(|id| enabled_mod_ids.contains(id));
    set_instance_loadout_in_root_with_fault(root, instance_id, &desired, None, fault)
}

fn build_client_config_plan(
    instance: &Path,
    assessment: &InstanceAssessment,
) -> Result<ClientConfigPlan, SessionCommandError> {
    let path = instance.join("OpenWF").join("Client Config.json");
    let old_raw = read_optional_regular_file(
        &path,
        MAX_CLIENT_CONFIG_BYTES,
        "Bootstrapper Client Config.json",
    )?;
    let previous_entries = assessment
        .old_state
        .as_ref()
        .map(|state| state.auto_start_entries.clone())
        .unwrap_or_default();
    let merged = merge_auto_start_scripts(
        old_raw.as_deref(),
        &previous_entries,
        &assessment.desired_auto_start_entries,
    )
    .map_err(|error| {
        mod_error(
            "mod_client_config_invalid",
            format!(
                "Couldn’t update auto_start_scripts in OpenWF\\Client Config.json without risking manual settings: {error}"
            ),
            false,
        )
    })?;
    Ok(ClientConfigPlan {
        path,
        old_raw,
        new_bytes: merged.bytes,
        changed: merged.changed,
        managed_entries: merged.managed_entries,
    })
}

fn set_instance_loadout_in_root_with_fault(
    root: &Path,
    instance_id: &str,
    desired: &InstanceLoadoutFile,
    adopted: Option<&ManagedModFile>,
    fault: Option<MaterializeFault>,
) -> Result<InstanceModsView, SessionCommandError> {
    validate_loadout(desired, instance_id)?;
    let instance = instance_directory(root, instance_id)?;
    let build = probe_build(&instance)?;
    let library = read_library(root)?;
    let old_loadout_raw = read_loadout_raw(root, instance_id)?;
    let _old_loadout = parse_loadout(old_loadout_raw.as_deref(), instance_id)?;
    let old_state_raw = read_managed_state_raw(&instance)?;
    let old_state = parse_managed_state(old_state_raw.as_deref(), instance_id)?;
    let assessment = assess_instance_mods(
        root,
        instance_id,
        &instance,
        &build,
        &library,
        desired,
        old_state,
        old_state_raw,
        old_loadout_raw,
        adopted,
        true,
    )?;
    if !assessment.view.conflicts.is_empty() {
        return Err(conflict_error(&assessment.view.conflicts));
    }
    if assessment.has_effective_mods && assessment.has_blocker {
        return Err(incompatible_error(&assessment));
    }
    let client_config = build_client_config_plan(&instance, &assessment)?;
    materialize_transaction(
        root,
        instance_id,
        &instance,
        &assessment,
        desired,
        &client_config,
        fault,
    )?;
    Ok(assessment.view)
}

#[cfg(test)]
fn set_instance_mods_in_root(
    root: &Path,
    instance_id: &str,
    enabled_mod_ids: &[String],
) -> Result<InstanceModsView, SessionCommandError> {
    set_instance_mods_in_root_with_fault(root, instance_id, enabled_mod_ids, None)
}

/// Toggle one bootstrapper-owned sample in `auto_start_scripts` without
/// touching the sample file or any launcher-managed custom-script state.
fn set_built_in_script_auto_start_in_root(
    root: &Path,
    instance_id: &str,
    file_name: &str,
    auto_start: bool,
) -> Result<InstanceModsView, SessionCommandError> {
    set_built_in_script_auto_start_in_root_with_readback(
        root,
        instance_id,
        file_name,
        auto_start,
        get_instance_mods_in_root,
    )
}

fn set_built_in_script_auto_start_in_root_with_readback<F>(
    root: &Path,
    instance_id: &str,
    file_name: &str,
    auto_start: bool,
    read_back: F,
) -> Result<InstanceModsView, SessionCommandError>
where
    F: FnOnce(&Path, &str) -> Result<InstanceModsView, SessionCommandError>,
{
    let instance = instance_directory(root, instance_id)?;
    let build = probe_build(&instance)?;
    let build_advisories = build_advisories(&build);
    if build_advisories
        .iter()
        .any(|advisory| advisory.severity == ModAdvisorySeverity::Block)
    {
        return Err(incompatible_advisories_error(&build_advisories));
    }
    // Validate the library and loadout before touching the config so the
    // updated view can normally be read back without a second failure point.
    let _current_view = get_instance_mods_in_root(root, instance_id)?;
    let relative_path = validate_built_in_script_file(&instance, file_name)?;
    let config_path = client_config_write_path(&instance)?;
    let old_raw = read_optional_regular_file(
        &config_path,
        MAX_CLIENT_CONFIG_BYTES,
        "Bootstrapper Client Config.json",
    )?;
    let merged = set_auto_start_script_entry(old_raw.as_deref(), &relative_path, auto_start)
        .map_err(invalid_client_config)?;
    if merged.changed {
        // The single-file replacement is atomic. If the follow-up inspection
        // fails, restore the exact previous bytes (or remove a newly created
        // config) so a reported failure does not leave a half-applied toggle.
        write_atomic(&config_path, &merged.bytes).map_err(|error| {
            storage_error(
                "write auto_start_scripts into OpenWF\\Client Config.json",
                &config_path,
                error,
            )
        })?;
    }
    match read_back(root, instance_id) {
        Ok(view) => Ok(view),
        Err(original_error) => {
            if !merged.changed {
                return Err(original_error);
            }
            match restore_client_config(&config_path, old_raw.as_deref()) {
                Ok(()) => {
                    let mut error = original_error;
                    let rollback_note =
                        "The previous auto_start_scripts value was restored automatically.";
                    error.detail = Some(match error.detail {
                        Some(detail) => format!("{detail}\n{rollback_note}"),
                        None => rollback_note.to_owned(),
                    });
                    Err(error)
                }
                Err(rollback_error) => {
                    Err(built_in_rollback_error(&original_error, &rollback_error))
                }
            }
        }
    }
}

fn list_library_in_root(root: &Path) -> Result<Vec<ModEntry>, SessionCommandError> {
    Ok(read_library(root)?.mods)
}

fn validate_source_path(source_path: &str) -> Result<(PathBuf, String), SessionCommandError> {
    let path = Path::new(source_path);
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(mod_error(
            "mod_source_path_invalid",
            "Choose an absolute source file without parent-folder traversal.",
            false,
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            mod_error(
                "mod_source_path_invalid",
                "The selected source path has no usable file name.",
                false,
            )
        })?;
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(ancestor, &metadata) => {
                return Err(reparse_error(ancestor));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if ancestor == path {
                    return Err(mod_error(
                        "mod_source_not_found",
                        "The selected source file no longer exists.",
                        false,
                    ));
                }
            }
            Err(error) => return Err(read_error("inspect source path", ancestor, error)),
        }
    }
    Ok((path.to_path_buf(), file_name))
}

fn allocate_mod_id(root: &Path, existing: &HashSet<String>) -> Result<String, SessionCommandError> {
    for _ in 0..128 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let id = format!("mod-{:x}-{sequence:x}", Utc::now().timestamp_millis());
        if !existing.contains(&id) && !library_item_directory(root, &id).exists() {
            return Ok(id);
        }
    }
    Err(mod_error(
        "mod_id_exhausted",
        "Couldn’t allocate a unique identifier for this mod. Try importing it again.",
        true,
    ))
}

fn import_mod_in_root(
    root: &Path,
    name: String,
    kind: &str,
    source_path: &str,
    notes: Option<String>,
    min_major_version: Option<u32>,
    max_major_version: Option<u32>,
) -> Result<ModEntry, SessionCommandError> {
    let kind = ModKind::parse(kind)?;
    let name = name.trim().to_owned();
    validate_mod_name(&name)?;
    let notes = normalize_notes(notes)?;
    validate_major_range(min_major_version, max_major_version)?;
    let (source, file_name) = validate_source_path(source_path)?;
    validate_mod_file_name(&file_name, kind)?;
    let source_metadata = fs::symlink_metadata(&source)
        .map_err(|error| read_error("inspect source file", &source, error))?;
    if crate::file_ops::is_forbidden_link_reparse(&source, &source_metadata) {
        return Err(reparse_error(&source));
    }
    if !source_metadata.is_file() {
        return Err(path_unsafe(&source, "file"));
    }
    if source_metadata.len() > MAX_MOD_BYTES {
        return Err(mod_error(
            "mod_file_too_large",
            format!(
                "The selected file is larger than the {} MiB import limit for metadata patches and scripts.",
                MAX_MOD_BYTES / (1024 * 1024)
            ),
            false,
        ));
    }
    let mut library = read_library(root)?;
    commit_new_library_mod(
        root,
        &mut library,
        &source,
        &file_name,
        kind,
        name,
        notes,
        min_major_version,
        max_major_version,
    )
}

#[allow(clippy::too_many_arguments)]
fn commit_new_library_mod(
    root: &Path,
    library: &mut ModLibraryFile,
    source: &Path,
    file_name: &str,
    kind: ModKind,
    name: String,
    notes: Option<String>,
    min_major_version: Option<u32>,
    max_major_version: Option<u32>,
) -> Result<ModEntry, SessionCommandError> {
    let existing_ids: HashSet<String> = library.mods.iter().map(|entry| entry.id.clone()).collect();
    let id = allocate_mod_id(root, &existing_ids)?;
    let mods = mods_directory(root);
    let items = items_directory(root);
    let staging_root = mods.join("staging");
    let mut created_dirs = Vec::new();
    let setup: Result<(PathBuf, PathBuf), SessionCommandError> = (|| {
        ensure_tracked_directory(&mods, &mut created_dirs)?;
        ensure_tracked_directory(&items, &mut created_dirs)?;
        ensure_tracked_directory(&staging_root, &mut created_dirs)?;
        let staging = staging_root.join(format!("import-{id}"));
        fs::create_dir(&staging)
            .map_err(|error| storage_error("create import staging folder", &staging, error))?;
        let staged_file = staging.join(file_name);
        Ok((staging, staged_file))
    })();
    let (staging, staged_file) = match setup {
        Ok(paths) => paths,
        Err(error) => {
            cleanup_created_directories(&created_dirs);
            return Err(error);
        }
    };

    let copy_result: Result<(u64, String), SessionCommandError> = (|| {
        let mut source_file = File::open(source)
            .map_err(|error| read_error("open the source file", source, error))?;
        let mut destination = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_file)
            .map_err(|error| storage_error("create the copied mod file", &staged_file, error))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut total = 0_u64;
        loop {
            let count = source_file
                .read(&mut buffer)
                .map_err(|error| read_error("read the source file", source, error))?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > MAX_MOD_BYTES {
                return Err(mod_error(
                    "mod_file_too_large",
                    "The selected file grew beyond the import size limit while it was being copied.",
                    false,
                ));
            }
            destination
                .write_all(&buffer[..count])
                .map_err(|error| storage_error("write the copied mod file", &staged_file, error))?;
            hasher.update(&buffer[..count]);
        }
        destination
            .sync_all()
            .map_err(|error| storage_error("flush the copied mod file", &staged_file, error))?;
        Ok((total, format!("{:x}", hasher.finalize())))
    })();
    let (size_bytes, sha256) = match copy_result {
        Ok(copied) => copied,
        Err(error) => {
            cleanup_transaction(&staging);
            cleanup_created_directories(&created_dirs);
            return Err(error);
        }
    };

    let entry = ModEntry {
        id: id.clone(),
        name,
        kind,
        file_name: file_name.to_owned(),
        sha256,
        size_bytes,
        added_at: Utc::now().to_rfc3339(),
        notes,
        min_major_version,
        max_major_version,
    };
    library.mods.push(entry.clone());
    let library_bytes = match serialize_pretty(&library, "the mod library") {
        Ok(bytes) => bytes,
        Err(error) => {
            cleanup_transaction(&staging);
            cleanup_created_directories(&created_dirs);
            return Err(error);
        }
    };
    let final_directory = library_item_directory(root, &id);
    if let Err(error) = fs::rename(&staging, &final_directory) {
        cleanup_transaction(&staging);
        cleanup_created_directories(&created_dirs);
        return Err(storage_error(
            "commit the copied mod file",
            &final_directory,
            error,
        ));
    }
    if let Err(error) = write_atomic(&library_path(root), &library_bytes) {
        let _ = fs::rename(&final_directory, &staging);
        cleanup_transaction(&staging);
        cleanup_created_directories(&created_dirs);
        return Err(storage_error(
            "save the mod library",
            &library_path(root),
            error,
        ));
    }
    let _ = fs::remove_dir(&staging_root);
    Ok(entry)
}

fn adopted_display_name(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(file_name)
        .trim();
    let truncated: String = stem.chars().take(MAX_MOD_NAME_CHARS).collect();
    let candidate = truncated.trim_end();
    if candidate.is_empty() {
        "Adopted mod".to_owned()
    } else {
        candidate.to_owned()
    }
}

fn rollback_adopted_library_entry(
    root: &Path,
    entry: &ModEntry,
) -> Result<(), SessionCommandError> {
    let mut library = read_library(root)?;
    let Some(index) = library.mods.iter().position(|item| item.id == entry.id) else {
        return Ok(());
    };
    library.mods.remove(index);
    let bytes = serialize_pretty(&library, "the mod library")?;
    write_atomic(&library_path(root), &bytes)
        .map_err(|error| storage_error("restore the mod library", &library_path(root), error))?;

    let directory = library_item_directory(root, &entry.id);
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(read_error(
            "inspect the adopted library copy",
            &directory,
            error,
        )),
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&directory, &metadata) => {
            Err(reparse_error(&directory))
        }
        Ok(metadata) if !metadata.is_dir() => Err(path_unsafe(&directory, "folder")),
        Ok(_) => {
            let staging_root = mods_directory(root).join("staging");
            let mut created = Vec::new();
            ensure_tracked_directory(&staging_root, &mut created)?;
            let quarantine = staging_root.join(format!("adopt-rollback-{}", entry.id));
            if let Err(error) = fs::rename(&directory, &quarantine) {
                cleanup_created_directories(&created);
                return Err(storage_error(
                    "discard the rolled-back library copy",
                    &directory,
                    error,
                ));
            }
            cleanup_transaction(&quarantine);
            Ok(())
        }
    }
}

struct AdoptionCommitFailure {
    original: SessionCommandError,
    rollback_errors: Vec<String>,
}

impl AdoptionCommitFailure {
    fn new(original: SessionCommandError) -> Self {
        Self {
            original,
            rollback_errors: Vec::new(),
        }
    }

    fn boxed(original: SessionCommandError) -> Box<Self> {
        Box::new(Self::new(original))
    }
}

fn verify_adopted_build_file(
    target: &Path,
    record: &ManagedModFile,
) -> Result<(), SessionCommandError> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "mod_adopt_source_changed",
                "The existing folder file changed while it was being adopted. Nothing was changed in the build.",
                true,
            ));
        }
        Err(error) => return Err(read_error("verify adopted mod", target, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(target, &metadata) {
        return Err(reparse_error(target));
    }
    if !metadata.is_file() || metadata.len() != record.size_bytes {
        return Err(mod_error(
            "mod_adopt_source_changed",
            "The existing folder file changed while it was being adopted. Nothing was changed in the build.",
            true,
        ));
    }
    let (size, digest) =
        sha256_file(target).map_err(|error| read_error("verify adopted mod", target, error))?;
    if size != record.size_bytes || digest != record.sha256 {
        return Err(mod_error(
            "mod_adopt_source_changed",
            "The existing folder file no longer matches the library copy. Nothing was changed in the build.",
            true,
        ));
    }
    Ok(())
}

fn adopted_target_conflict(
    existing: &ModEntry,
    adopted_name: &str,
    kind: ModKind,
    file_name: &str,
) -> SessionCommandError {
    conflict_error(&[ModConflict {
        code: "duplicate_target_filename",
        message: format!(
            "“{}” and “{}” both write {} into OpenWF\\{}. Disable one of them before applying this loadout.",
            existing.name,
            adopted_name,
            file_name,
            kind.folder_name()
        ),
        kind: Some(kind),
        file_name: Some(file_name.to_owned()),
        mod_ids: vec![existing.id.clone()],
    }])
}

fn restore_adoption_file(
    path: &Path,
    original: Option<&[u8]>,
    action: &str,
) -> Result<(), SessionCommandError> {
    match original {
        Some(bytes) => {
            write_atomic(path, bytes).map_err(|error| storage_error(action, path, error))
        }
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error(action, path, error)),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn write_adoption_records_and_read_view(
    root: &Path,
    instance_id: &str,
    openwf: &Path,
    existing_state_raw: Option<&[u8]>,
    existing_loadout_raw: Option<&[u8]>,
    new_state: &ManagedModsFile,
    new_loadout: &InstanceLoadoutFile,
) -> Result<InstanceModsView, Box<AdoptionCommitFailure>> {
    let state_path = openwf.join(MANAGED_MODS_FILE);
    let new_loadout_path = loadout_path(root, instance_id);
    let new_state_bytes = serialize_pretty(new_state, "the managed mod record")
        .map_err(AdoptionCommitFailure::boxed)?;
    let new_loadout_bytes = serialize_pretty(new_loadout, "the instance mod loadout")
        .map_err(AdoptionCommitFailure::boxed)?;
    let mods = mods_directory(root);
    let loadouts = loadouts_directory(root);
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let dirs = ensure_tracked_directory(&mods, &mut created_dirs)
        .and_then(|_| ensure_tracked_directory(&loadouts, &mut created_dirs));
    if let Err(error) = dirs {
        cleanup_created_directories(&created_dirs);
        return Err(AdoptionCommitFailure::boxed(error));
    }

    if let Err(error) = write_atomic(&state_path, &new_state_bytes) {
        cleanup_created_directories(&created_dirs);
        return Err(AdoptionCommitFailure::boxed(storage_error(
            "write the managed mod record",
            &state_path,
            error,
        )));
    }
    if let Err(error) = write_atomic(&new_loadout_path, &new_loadout_bytes) {
        let original = storage_error("write the instance mod loadout", &new_loadout_path, error);
        let mut rollback_errors = Vec::new();
        if let Err(rollback) = restore_adoption_file(
            &state_path,
            existing_state_raw,
            "restore the managed mod record",
        ) {
            rollback_errors.push(format!("Managed mod record: {}", rollback.message));
        }
        cleanup_created_directories(&created_dirs);
        return Err(Box::new(AdoptionCommitFailure {
            original,
            rollback_errors,
        }));
    }

    match get_instance_mods_in_root(root, instance_id) {
        Ok(view) => Ok(view),
        Err(original) => {
            let mut rollback_errors = Vec::new();
            if let Err(rollback) = restore_adoption_file(
                &new_loadout_path,
                existing_loadout_raw,
                "restore the instance mod loadout",
            ) {
                rollback_errors.push(format!("Instance loadout: {}", rollback.message));
            }
            if let Err(rollback) = restore_adoption_file(
                &state_path,
                existing_state_raw,
                "restore the managed mod record",
            ) {
                rollback_errors.push(format!("Managed mod record: {}", rollback.message));
            }
            cleanup_created_directories(&created_dirs);
            Err(Box::new(AdoptionCommitFailure {
                original,
                rollback_errors,
            }))
        }
    }
}

fn adopt_rollback_failed_error(
    original: &SessionCommandError,
    rollback_errors: &[String],
) -> SessionCommandError {
    let mut error = mod_error(
        "mod_adopt_rollback_failed",
        "Adoption failed and automatic rollback did not finish. Check the Mod Library, the managed mod record, and the instance loadout for leftovers.",
        false,
    );
    let rollback_detail = rollback_errors.join("\n");
    let detail = match original
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty())
    {
        Some(existing_detail) => format!(
            "Original error ({}): {}\nOriginal details:\n{}\nRollback errors:\n{}",
            original.code, original.message, existing_detail, rollback_detail
        ),
        None => format!(
            "Original error ({}): {}\nRollback errors:\n{}",
            original.code, original.message, rollback_detail
        ),
    };
    error.detail = Some(detail);
    error
}

fn rollback_failed_adoption(
    root: &Path,
    entry: &ModEntry,
    failure: AdoptionCommitFailure,
) -> SessionCommandError {
    let mut rollback_errors = failure.rollback_errors;
    if let Err(rollback) = rollback_adopted_library_entry(root, entry) {
        rollback_errors.push(format!("Mod Library: {}", rollback.message));
    }
    if !rollback_errors.is_empty() {
        return adopt_rollback_failed_error(&failure.original, &rollback_errors);
    }
    let mut error = failure.original;
    let rollback_note = "The new library entry and any partially written adoption records were rolled back automatically.";
    error.detail = Some(match error.detail {
        Some(detail) => format!("{detail}\n{rollback_note}"),
        None => rollback_note.to_owned(),
    });
    error
}

fn adopt_instance_mod_in_root(
    root: &Path,
    instance_id: &str,
    kind: &str,
    file_name: &str,
) -> Result<AdoptModReceipt, SessionCommandError> {
    let kind = ModKind::parse(kind)?;
    validate_mod_file_name(file_name, kind)?;
    let instance = instance_directory(root, instance_id)?;
    let openwf = instance.join("OpenWF");
    let existing_loadout_raw = read_loadout_raw(root, instance_id)?;
    let mut desired = parse_loadout(existing_loadout_raw.as_deref(), instance_id)?;
    if (kind == ModKind::MetadataPatch && !desired.metadata_patches_enabled)
        || (kind == ModKind::Script && !desired.scripts_enabled)
    {
        return Err(mod_error(
            "mod_category_disabled",
            format!(
                "Turn {} on for this build before managing an existing folder file.",
                kind.display_name()
            ),
            false,
        ));
    }
    let build = probe_build(&instance)?;
    let build_advisories = build_advisories(&build);
    if build_advisories
        .iter()
        .any(|advisory| advisory.severity == ModAdvisorySeverity::Block)
    {
        return Err(incompatible_advisories_error(&build_advisories));
    }
    let existing_state_raw = read_managed_state_raw(&instance)?;
    let existing_state = parse_managed_state(existing_state_raw.as_deref(), instance_id)?;
    if existing_state.as_ref().is_some_and(|state| {
        state
            .files
            .iter()
            .any(|record| target_key(record.kind, &record.file_name) == target_key(kind, file_name))
    }) {
        return Err(mod_error(
            "mod_already_managed",
            format!(
                "{} in OpenWF\\{} is already launcher-managed.",
                file_name,
                kind.folder_name()
            ),
            false,
        ));
    }
    let folder = openwf.join(kind.folder_name());
    if !inspect_optional_directory(&folder)? {
        return Err(mod_error(
            "mod_unmanaged_not_found",
            format!(
                "{} no longer exists in OpenWF\\{}.",
                file_name,
                kind.folder_name()
            ),
            true,
        ));
    }
    let target = folder.join(file_name);
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "mod_unmanaged_not_found",
                format!(
                    "{} no longer exists in OpenWF\\{}. Refresh the detected folder files.",
                    file_name,
                    kind.folder_name()
                ),
                true,
            ));
        }
        Err(error) => return Err(read_error("inspect detected folder file", &target, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&target, &metadata) {
        return Err(reparse_error(&target));
    }
    if !metadata.is_file() {
        return Err(path_unsafe(&target, "file"));
    }
    if metadata.len() > MAX_MOD_BYTES {
        return Err(mod_error(
            "mod_file_too_large",
            format!(
                "{} is larger than the {} MiB limit for metadata patches and scripts.",
                file_name,
                MAX_MOD_BYTES / (1024 * 1024)
            ),
            false,
        ));
    }

    let mut library = read_library(root)?;
    let name = adopted_display_name(file_name);
    validate_mod_name(&name)?;
    let adopted_key = target_key(kind, file_name);
    if let Some(existing) = desired.enabled_mod_ids.iter().find_map(|id| {
        library.mods.iter().find(|entry| {
            entry.id == *id
                && entry.kind == kind
                && target_key(entry.kind, &entry.file_name) == adopted_key
        })
    }) {
        return Err(adopted_target_conflict(existing, &name, kind, file_name));
    }
    let entry = commit_new_library_mod(
        root,
        &mut library,
        &target,
        file_name,
        kind,
        name,
        None,
        None,
        None,
    )?;
    let record = ManagedModFile {
        kind: entry.kind,
        file_name: entry.file_name.clone(),
        mod_id: entry.id.clone(),
        sha256: entry.sha256.clone(),
        size_bytes: entry.size_bytes,
    };
    let committed: Result<InstanceModsView, Box<AdoptionCommitFailure>> = (|| {
        verify_adopted_build_file(&target, &record).map_err(AdoptionCommitFailure::boxed)?;
        let new_state = match existing_state {
            Some(mut state) => {
                state.files.push(record);
                state
            }
            None => ManagedModsFile {
                schema_version: MANAGED_MODS_SCHEMA_VERSION,
                instance_id: instance_id.to_owned(),
                files: vec![record],
                auto_start_entries: Vec::new(),
            },
        };
        validate_managed_state(&new_state, instance_id).map_err(AdoptionCommitFailure::boxed)?;
        desired.enabled_mod_ids.push(entry.id.clone());
        validate_loadout(&desired, instance_id).map_err(AdoptionCommitFailure::boxed)?;
        write_adoption_records_and_read_view(
            root,
            instance_id,
            &openwf,
            existing_state_raw.as_deref(),
            existing_loadout_raw.as_deref(),
            &new_state,
            &desired,
        )
    })();
    match committed {
        Ok(view) => Ok(AdoptModReceipt { entry, view }),
        Err(failure) => Err(rollback_failed_adoption(root, &entry, *failure)),
    }
}

fn enabled_builds_for(root: &Path, mod_id: &str) -> Result<Vec<String>, SessionCommandError> {
    let mods = mods_directory(root);
    if !inspect_optional_directory(&mods)? {
        return Ok(Vec::new());
    }
    let loadouts = loadouts_directory(root);
    if !inspect_optional_directory(&loadouts)? {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&loadouts)
        .map_err(|error| read_error("read saved mod loadouts", &loadouts, error))?;
    let mut using = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| read_error("read saved mod loadouts", &loadouts, error))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| read_error("inspect saved mod loadout", &path, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
            return Err(reparse_error(&path));
        }
        if !metadata.is_file() {
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Some(instance_id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if validate_instance_id(instance_id).is_err() {
            continue;
        }
        let bytes = read_optional_regular_file(&path, MAX_STATE_BYTES, "instance mod loadout")?
            .ok_or_else(|| {
                mod_error(
                    "mod_loadout_invalid",
                    "A saved instance mod loadout disappeared during the check.",
                    true,
                )
            })?;
        let loadout = parse_loadout(Some(&bytes), instance_id)?;
        if loadout.enabled_mod_ids.iter().any(|id| id == mod_id) {
            let label = instance_directory(root, instance_id)
                .ok()
                .and_then(|instance| probe_build(&instance).ok())
                .map(|build| {
                    if build.version == instance_id {
                        build.version
                    } else {
                        format!("{} ({instance_id})", build.version)
                    }
                })
                .unwrap_or_else(|| instance_id.to_owned());
            using.push(label);
        }
    }
    using.sort();
    Ok(using)
}

fn remove_mod_from_library_in_root(
    root: &Path,
    mod_id: &str,
) -> Result<ModTrashReceipt, SessionCommandError> {
    validate_mod_id(mod_id)?;
    let mut library = read_library(root)?;
    let Some(index) = library.mods.iter().position(|entry| entry.id == mod_id) else {
        return Err(mod_error(
            "mod_not_found",
            "That mod is no longer in the Mod Library.",
            false,
        ));
    };
    let using = enabled_builds_for(root, mod_id)?;
    if !using.is_empty() {
        return Err(mod_error(
            "mod_in_use",
            format!(
                "“{}” is enabled on {}. Disable it for that build before removing it from the library.",
                library.mods[index].name,
                using.join(", ")
            ),
            false,
        ));
    }
    let items = items_directory(root);
    if !inspect_optional_directory(&items)? {
        return Err(mod_error(
            "mod_library_item_missing",
            "The copied mod folder is missing, so it cannot be removed.",
            false,
        ));
    }
    let source = library_item_directory(root, mod_id);
    match fs::symlink_metadata(&source) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&source, &metadata) => {
            return Err(reparse_error(&source));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(path_unsafe(&source, "folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(mod_error(
                "mod_library_item_missing",
                "The copied mod folder is missing, so it cannot be removed.",
                false,
            ));
        }
        Err(error) => return Err(read_error("inspect the copied mod folder", &source, error)),
    }
    let library_file = library_path(root);
    let original_library = fs::read(&library_file).map_err(|error| {
        read_error("read the mod library before removing", &library_file, error)
    })?;
    let removed = library.mods.remove(index);
    let library_bytes = serialize_pretty(&library, "the mod library");
    let saved = library_bytes.and_then(|bytes| {
        write_atomic(&library_file, &bytes)
            .map_err(|error| storage_error("save the mod library", &library_file, error))
    });
    saved?;
    if let Err(error) = fs::remove_dir_all(&source) {
        let restore = write_atomic(&library_file, &original_library);
        if let Err(restore_error) = restore {
            return Err(mod_error(
                "mod_remove_rollback_failed",
                format!(
                    "The copied mod folder could not be permanently deleted ({}), and the Mod Library entry could not be restored ({}).",
                    storage_error("delete the copied mod folder", &source, error).message,
                    restore_error
                ),
                false,
            ));
        }
        return Err(storage_error(
            "permanently delete the copied mod folder",
            &source,
            error,
        ));
    }
    Ok(ModTrashReceipt {
        mod_id: removed.id,
        name: removed.name,
        removed_from: source.to_string_lossy().into_owned(),
    })
}

/// All mutating mod commands share this check. A running launcher job is
/// refused; active OpenWF sessions are intentionally allowed.
fn ensure_mod_mutation_gate(jobs_active: bool) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(mod_error(
            "mod_operation_jobs_active",
            "A launcher job is running. Finish or cancel it before importing, deleting, or changing mods.",
            true,
        ));
    }
    Ok(())
}

fn ensure_mod_mutation_allowed(jobs: &JobManager) -> Result<(), SessionCommandError> {
    ensure_mod_mutation_gate(jobs.has_active())
}

#[tauri::command]
pub async fn list_mod_library(
    paths: State<'_, Arc<AppPaths>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<Vec<ModEntry>, SessionCommandError> {
    let _guard = manager.operation.lock().await;
    let root = paths.root();
    tokio::task::spawn_blocking(move || list_library_in_root(&root))
        .await
        .map_err(|error| task_error("Reading the Mod Library", error))?
}

#[tauri::command]
pub async fn pick_mod_file(
    kind: String,
    window: tauri::Window,
) -> Result<Option<PickedModFile>, SessionCommandError> {
    let parsed = if kind == "any" {
        None
    } else {
        Some(ModKind::parse(&kind)?)
    };
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    let dialog = match parsed {
        Some(ModKind::MetadataPatch) => dialog
            .set_title("Choose an OpenWF metadata patch")
            .add_filter("OpenWF metadata patch (.txt)", &["txt"]),
        Some(ModKind::Script) => dialog
            .set_title("Choose an OpenWF script")
            .add_filter("OpenWF scripts (.pluto, .lua)", &["pluto", "lua"]),
        None => dialog.set_title("Choose an OpenWF mod").add_filter(
            "OpenWF Mods (*.txt; *.pluto; *.lua)",
            &["txt", "pluto", "lua"],
        ),
    };
    let Some(selected) = dialog.pick_file().await else {
        return Ok(None);
    };
    Ok(Some(picked_mod_from_path(selected.path(), parsed)?))
}

#[tauri::command]
pub async fn pick_mod_files(
    kind: String,
    window: tauri::Window,
) -> Result<Vec<PickedModFile>, SessionCommandError> {
    let parsed = if kind == "any" {
        None
    } else {
        Some(ModKind::parse(&kind)?)
    };
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    let dialog = match parsed {
        Some(ModKind::MetadataPatch) => dialog
            .set_title("Choose OpenWF metadata patches")
            .add_filter("OpenWF metadata patch (.txt)", &["txt"]),
        Some(ModKind::Script) => dialog
            .set_title("Choose OpenWF scripts")
            .add_filter("OpenWF scripts (.pluto, .lua)", &["pluto", "lua"]),
        None => dialog.set_title("Choose OpenWF mods").add_filter(
            "OpenWF Mods (*.txt; *.pluto; *.lua)",
            &["txt", "pluto", "lua"],
        ),
    };
    let Some(selected) = dialog.pick_files().await else {
        return Ok(Vec::new());
    };
    selected
        .iter()
        .map(|file| picked_mod_from_path(file.path(), parsed))
        .collect()
}

fn picked_mod_from_path(
    path: &Path,
    parsed: Option<ModKind>,
) -> Result<PickedModFile, SessionCommandError> {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            mod_error(
                "mod_source_path_invalid",
                "The selected file has no usable name.",
                false,
            )
        })?;
    let resolved = match parsed {
        Some(kind) => kind,
        None => ModKind::from_file_name(&file_name).ok_or_else(|| {
            mod_error(
                "mod_file_type_invalid",
                "Choose an OpenWF mod file with a .txt, .pluto, or .lua extension.",
                false,
            )
        })?,
    };
    validate_mod_file_name(&file_name, resolved)?;
    Ok(PickedModFile {
        kind: resolved,
        source_path: path.to_string_lossy().into_owned(),
        file_name,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn import_mod(
    name: String,
    kind: String,
    source_path: String,
    notes: Option<String>,
    min_major_version: Option<u32>,
    max_major_version: Option<u32>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<ModEntry, SessionCommandError> {
    ensure_configured(paths.as_ref(), "importing a mod")?;
    let _guard = manager.operation.lock().await;
    ensure_mod_mutation_allowed(&jobs)?;
    let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
        return Err(mod_error(
            "mod_operation_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = paths.root();
    tokio::task::spawn_blocking(move || {
        import_mod_in_root(
            &root,
            name,
            &kind,
            &source_path,
            notes,
            min_major_version,
            max_major_version,
        )
    })
    .await
    .map_err(|error| task_error("Importing the mod", error))?
}

#[tauri::command]
pub async fn trash_library_mod(
    mod_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<ModTrashReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "removing a mod from the library")?;
    let _guard = manager.operation.lock().await;
    ensure_mod_mutation_allowed(&jobs)?;
    let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
        return Err(mod_error(
            "mod_operation_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = paths.root();
    tokio::task::spawn_blocking(move || remove_mod_from_library_in_root(&root, &mod_id))
        .await
        .map_err(|error| task_error("Removing the mod from the library", error))?
}

#[tauri::command]
pub async fn get_instance_mods(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<InstanceModsView, SessionCommandError> {
    let _guard = manager.operation.lock().await;
    let root = paths.root();
    tokio::task::spawn_blocking(move || get_instance_mods_in_root(&root, &instance_id))
        .await
        .map_err(|error| task_error("Reading the instance mod loadout", error))?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn set_instance_mods(
    instance_id: String,
    enabled_mod_ids: Vec<String>,
    metadata_patches_enabled: bool,
    scripts_enabled: bool,
    auto_start_script_ids: Vec<String>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<InstanceModsView, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let result: Result<InstanceModsView, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "applying a mod loadout")?;
        let _guard = manager.operation.lock().await;
        ensure_mod_mutation_allowed(&jobs)?;
        let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
            return Err(mod_error(
                "mod_operation_busy",
                "Another update, repair, or maintenance operation is already running.",
                true,
            ));
        };
        let root = paths.root();
        let desired = InstanceLoadoutFile {
            schema_version: MOD_LOADOUT_SCHEMA_VERSION,
            instance_id: instance_id.clone(),
            enabled_mod_ids,
            metadata_patches_enabled,
            scripts_enabled,
            auto_start_script_ids,
        };
        tokio::task::spawn_blocking(move || {
            set_instance_loadout_in_root_with_fault(&root, &instance_id, &desired, None, None)
        })
        .await
        .map_err(|error| task_error("Applying the mod loadout", error))?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "set_instance_mods",
            error,
            &[("instance_id", log_instance_id.as_str())],
        );
    }
    result
}

#[tauri::command]
pub async fn set_built_in_script_auto_start(
    instance_id: String,
    file_name: String,
    auto_start: bool,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<InstanceModsView, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let log_file_name = file_name.clone();
    let auto_start_label = if auto_start { "true" } else { "false" };
    let result: Result<InstanceModsView, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "changing a script Auto-start setting")?;
        let _guard = manager.operation.lock().await;
        ensure_mod_mutation_allowed(&jobs)?;
        let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
            return Err(mod_error(
                "mod_operation_busy",
                "Another update, repair, or maintenance operation is already running.",
                true,
            ));
        };
        let root = paths.root();
        tokio::task::spawn_blocking(move || {
            set_built_in_script_auto_start_in_root(&root, &instance_id, &file_name, auto_start)
        })
        .await
        .map_err(|error| task_error("Updating the built-in script's Auto-start setting", error))?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "set_built_in_script_auto_start",
            error,
            &[
                ("instance_id", log_instance_id.as_str()),
                ("file_name", log_file_name.as_str()),
                ("auto_start", auto_start_label),
            ],
        );
    }
    result
}

#[tauri::command]
pub async fn adopt_instance_mod(
    instance_id: String,
    kind: String,
    file_name: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    manager: State<'_, Arc<ModManager>>,
) -> Result<AdoptModReceipt, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let log_kind = kind.clone();
    let log_file_name = file_name.clone();
    let result: Result<AdoptModReceipt, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "adopting a mod")?;
        let _guard = manager.operation.lock().await;
        ensure_mod_mutation_allowed(&jobs)?;
        let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
            return Err(mod_error(
                "mod_operation_busy",
                "Another update, repair, or maintenance operation is already running.",
                true,
            ));
        };
        let root = paths.root();
        tokio::task::spawn_blocking(move || {
            adopt_instance_mod_in_root(&root, &instance_id, &kind, &file_name)
        })
        .await
        .map_err(|error| task_error("Managing the detected folder file", error))?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "adopt_instance_mod",
            error,
            &[
                ("instance_id", log_instance_id.as_str()),
                ("kind", log_kind.as_str()),
                ("file_name", log_file_name.as_str()),
            ],
        );
    }
    result
}

fn single_line_summary(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// Read-only support summary built only from metadata files and directory
/// entries. It never opens library item files, installed mod files, or sample
/// script contents, and therefore cannot dump mod bodies into a support report.
pub(crate) fn support_mods_summary(root: &Path) -> String {
    let mut output = String::new();
    let library = match read_library(root) {
        Ok(library) => {
            output.push_str(&format!("Library mod count: {}\n", library.mods.len()));
            Some(library)
        }
        Err(error) => {
            output.push_str(&format!(
                "Library mod count: unavailable ({})\n",
                single_line_summary(&error.message)
            ));
            None
        }
    };
    let instances_root = LauncherLayout::new(root).games_dir();
    let metadata = match fs::symlink_metadata(&instances_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            output.push_str("No installed builds found.\n");
            return output;
        }
        Err(error) => {
            output.push_str(&format!(
                "Installed builds unavailable: {}\n",
                single_line_summary(&error.to_string())
            ));
            return output;
        }
    };
    if crate::file_ops::is_forbidden_link_reparse(&instances_root, &metadata) || !metadata.is_dir()
    {
        output.push_str("Installed builds unavailable: Games is not a normal folder.\n");
        return output;
    }
    let entries = match fs::read_dir(&instances_root) {
        Ok(entries) => entries,
        Err(error) => {
            output.push_str(&format!(
                "Installed builds unavailable: {}\n",
                single_line_summary(&error.to_string())
            ));
            return output;
        }
    };
    let mut builds = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
        {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if validate_instance_id(&id).is_err() {
            continue;
        }
        builds.push((id, path));
    }
    builds.sort_by(|left, right| left.0.cmp(&right.0));
    if builds.is_empty() {
        output.push_str("No installed builds found.\n");
        return output;
    }
    for (id, instance) in builds {
        output.push_str(&format!("\nBuild {id}:\n"));
        let loadout =
            read_loadout_raw(root, &id).and_then(|raw| parse_loadout(raw.as_deref(), &id));
        let loadout = match loadout {
            Ok(loadout) => loadout,
            Err(error) => {
                output.push_str(&format!(
                    "  Mod loadout unavailable: {}\n",
                    single_line_summary(&error.message)
                ));
                continue;
            }
        };
        output.push_str(&format!(
            "  Category switches: metadataPatchesEnabled={}, scriptsEnabled={}\n",
            loadout.metadata_patches_enabled, loadout.scripts_enabled
        ));
        let enabled_custom = match &library {
            Some(library) => {
                let mut entries = Vec::new();
                for id in &loadout.enabled_mod_ids {
                    match library.mods.iter().find(|entry| entry.id == *id) {
                        Some(entry) => {
                            entries.push(format!("{} ({})", entry.name, entry.kind.as_str()));
                        }
                        None => entries.push(format!("{id} (missing from library)")),
                    }
                }
                if entries.is_empty() {
                    "none".to_owned()
                } else {
                    entries.join(", ")
                }
            }
            None => "unavailable (mod library could not be read)".to_owned(),
        };
        output.push_str(&format!("  Enabled custom mods: {enabled_custom}\n"));
        match read_built_in_scripts(&instance) {
            Ok(scripts) => {
                let names: Vec<&str> = scripts
                    .iter()
                    .filter(|script| script.auto_start)
                    .map(|script| script.display_name.as_str())
                    .collect();
                output.push_str(&format!(
                    "  Enabled built-in auto-start scripts: {}\n",
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                ));
            }
            Err(error) => output.push_str(&format!(
                "  Enabled built-in auto-start scripts: unavailable ({})\n",
                single_line_summary(&error.message)
            )),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_service::SessionManager;
    use std::collections::BTreeMap;

    fn test_root() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        (temp, root)
    }

    fn write_source(directory: &Path, name: &str, bytes: &[u8]) -> String {
        fs::create_dir_all(directory).unwrap();
        let path = directory.join(name);
        fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn make_instance(
        root: &Path,
        instance_id: &str,
        version: &str,
        bootstrapper_dll: Option<&str>,
    ) -> PathBuf {
        let instance = root.join("Games").join(instance_id);
        fs::create_dir_all(instance.join("OpenWF")).unwrap();
        fs::write(
            instance.join("Warframe.x64.exe"),
            b"synthetic game executable",
        )
        .unwrap();
        if let Some(dll) = bootstrapper_dll {
            fs::write(instance.join(dll), b"synthetic bootstrapper").unwrap();
        }
        let manifest = serde_json::json!({
            "schemaVersion": 1,
            "catalogId": "",
            "targetVersion": version,
            "sideloadRequired": false,
            "bootstrapperDll": bootstrapper_dll,
            "executableName": "Warframe.x64.exe",
            "supportedLanguages": [],
            "supportedGraphicsDrivers": [],
            "installKind": "catalogInstall",
            "operationId": "mod-test",
            "archiveSha256": "a".repeat(64),
            "appliedLegacyFixes": [],
            "files": [{"path": "Warframe.x64.exe", "size": 26, "sha256": "b".repeat(64)}]
        });
        fs::write(
            instance.join(crate::installed_manifest::INSTALLED_MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        instance
    }

    fn built_in_samples_dir(instance: &Path) -> PathBuf {
        instance.join("OpenWF").join("Scripts").join("samples")
    }

    fn write_built_in_sample(instance: &Path, file_name: &str, bytes: &[u8]) -> PathBuf {
        let samples = built_in_samples_dir(instance);
        fs::create_dir_all(&samples).unwrap();
        let path = samples.join(file_name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn import_patch(
        temp: &Path,
        root: &Path,
        name: &str,
        file_name: &str,
        bytes: &[u8],
    ) -> ModEntry {
        let source = write_source(&temp.join("sources"), file_name, bytes);
        import_mod_in_root(
            root,
            name.to_owned(),
            "metadataPatch",
            &source,
            None,
            None,
            None,
        )
        .unwrap()
    }

    fn import_script(
        temp: &Path,
        root: &Path,
        name: &str,
        file_name: &str,
        bytes: &[u8],
    ) -> ModEntry {
        let source = write_source(&temp.join("sources"), file_name, bytes);
        import_mod_in_root(root, name.to_owned(), "script", &source, None, None, None).unwrap()
    }

    fn ids(entries: &[&ModEntry]) -> Vec<String> {
        entries.iter().map(|entry| entry.id.clone()).collect()
    }

    fn desired_loadout(
        instance_id: &str,
        enabled_mod_ids: Vec<String>,
        metadata_patches_enabled: bool,
        scripts_enabled: bool,
        auto_start_script_ids: Vec<String>,
    ) -> InstanceLoadoutFile {
        InstanceLoadoutFile {
            schema_version: MOD_LOADOUT_SCHEMA_VERSION,
            instance_id: instance_id.to_owned(),
            enabled_mod_ids,
            metadata_patches_enabled,
            scripts_enabled,
            auto_start_script_ids,
        }
    }

    fn save_loadout(root: &Path, instance_id: &str, loadout: &InstanceLoadoutFile) {
        fs::create_dir_all(loadouts_directory(root)).unwrap();
        write_atomic(
            &loadout_path(root, instance_id),
            &serialize_pretty(loadout, "test loadout").unwrap(),
        )
        .unwrap();
    }

    fn snapshot_tree(path: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, directory: &Path, result: &mut BTreeMap<String, Vec<u8>>) {
            if !directory.exists() {
                return;
            }
            let mut entries: Vec<_> = fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap())
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let child = entry.path();
                let metadata = fs::symlink_metadata(&child).unwrap();
                if metadata.is_dir() {
                    walk(root, &child, result);
                } else if metadata.is_file() {
                    let relative = child
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    result.insert(relative, fs::read(child).unwrap());
                }
            }
        }
        let mut result = BTreeMap::new();
        walk(path, path, &mut result);
        result
    }

    #[test]
    fn imports_patch_and_script_once_without_enabling_or_touching_sources() {
        let (temp, root) = test_root();
        let patch_bytes = b">/Lotus/Test\nValue=1\n";
        let script_bytes = b"print('synthetic test script')\n";
        let patch_source = write_source(&temp.path().join("outside"), "Patch.txt", patch_bytes);
        let script_source = write_source(&temp.path().join("outside"), "Script.LUA", script_bytes);

        let patch = import_mod_in_root(
            &root,
            "  Example Patch  ".to_owned(),
            "metadataPatch",
            &patch_source,
            Some("  Notes from the author\nSecond line  ".to_owned()),
            Some(22),
            Some(44),
        )
        .unwrap();
        let script = import_mod_in_root(
            &root,
            "Example Script".to_owned(),
            "script",
            &script_source,
            Some("   ".to_owned()),
            None,
            None,
        )
        .unwrap();

        assert_eq!(patch.name, "Example Patch");
        assert_eq!(patch.kind, ModKind::MetadataPatch);
        assert_eq!(patch.file_name, "Patch.txt");
        assert_eq!(patch.size_bytes, patch_bytes.len() as u64);
        assert_eq!(patch.sha256, sha256_bytes(patch_bytes));
        assert_eq!(
            patch.notes.as_deref(),
            Some("Notes from the author\nSecond line")
        );
        assert_eq!(
            (patch.min_major_version, patch.max_major_version),
            (Some(22), Some(44))
        );
        assert_ne!(patch.id, script.id);
        assert_eq!(script.kind, ModKind::Script);
        assert_eq!(script.file_name, "Script.LUA");
        assert_eq!(script.sha256, sha256_bytes(script_bytes));
        assert_eq!(script.notes, None);

        assert_eq!(fs::read(&patch_source).unwrap(), patch_bytes);
        assert_eq!(fs::read(&script_source).unwrap(), script_bytes);
        assert_eq!(
            fs::read(library_item_path(&root, &patch.id, "Patch.txt")).unwrap(),
            patch_bytes
        );
        assert_eq!(
            fs::read(library_item_path(&root, &script.id, "Script.LUA")).unwrap(),
            script_bytes
        );
        let library = list_library_in_root(&root).unwrap();
        assert_eq!(library, vec![patch.clone(), script.clone()]);
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(library_path(&root)).unwrap()).unwrap();
        assert_eq!(saved["schemaVersion"], 1);
        assert_eq!(saved["mods"][0]["kind"], "metadataPatch");
        assert_eq!(saved["mods"][1]["kind"], "script");
        // Import only creates the library copy. It never writes a loadout or
        // materializes anything into a game build.
        assert!(!loadouts_directory(&root).exists());
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(view.enabled_mod_ids.is_empty());
        assert!(view.enabled_mods.is_empty());
        assert!(!instance.join("OpenWF").join("Metadata Patches").exists());
        assert!(!instance.join("OpenWF").join("Scripts").exists());

        let exe_source = write_source(&temp.path().join("outside"), "tool.exe", b"not a mod");
        let wrong = import_mod_in_root(
            &root,
            "Wrong kind".to_owned(),
            "script",
            &exe_source,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(wrong.code, "mod_file_type_invalid");
        assert_eq!(list_library_in_root(&root).unwrap().len(), 2);
        assert_eq!(fs::read(exe_source).unwrap(), b"not a mod");
    }

    #[test]
    fn unified_picker_classifies_supported_extensions_and_returns_kind() {
        assert_eq!(
            ModKind::from_file_name("Patch.txt"),
            Some(ModKind::MetadataPatch)
        );
        assert_eq!(ModKind::from_file_name("script.LUA"), Some(ModKind::Script));
        assert_eq!(
            ModKind::from_file_name("automation.Pluto"),
            Some(ModKind::Script)
        );
        for unsupported in ["readme.md", "archive.tar.gz", "no-extension", ".txt"] {
            assert_eq!(
                ModKind::from_file_name(unsupported),
                None,
                "{unsupported:?} should not map to a mod kind"
            );
        }

        let picked = PickedModFile {
            kind: ModKind::Script,
            source_path: r"C:\Downloads\sample.lua".to_owned(),
            file_name: "sample.lua".to_owned(),
        };
        let serialized = serde_json::to_value(picked).unwrap();
        assert_eq!(serialized["kind"], "script");
        assert_eq!(serialized["sourcePath"], r"C:\Downloads\sample.lua");
        assert_eq!(serialized["fileName"], "sample.lua");
    }

    #[test]
    fn rejects_traversal_reserved_names_and_invalid_version_ranges() {
        let (temp, root) = test_root();
        let missing = temp.path().join("outside").join("..").join("Patch.txt");
        let relative = import_mod_in_root(
            &root,
            "Relative".to_owned(),
            "metadataPatch",
            "..\\outside\\Patch.txt",
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(relative.code, "mod_source_path_invalid");
        let parent = import_mod_in_root(
            &root,
            "Parent path".to_owned(),
            "metadataPatch",
            &missing.to_string_lossy(),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(parent.code, "mod_source_path_invalid");

        for invalid in [
            "CON.txt",
            "CON .txt",
            "COM1.foo.txt",
            "LPT9..txt",
            "nul.patch.txt",
            "../Escape.txt",
            "a/b.txt",
            ".txt",
            "x.txt ",
        ] {
            assert!(
                validate_mod_file_name(invalid, ModKind::MetadataPatch).is_err(),
                "{invalid:?} should be rejected"
            );
        }
        assert!(validate_mod_file_name("Readable Patch.txt", ModKind::MetadataPatch).is_ok());
        assert!(validate_mod_file_name("sample.lua", ModKind::Script).is_ok());
        assert!(validate_mod_file_name("sample.pluto", ModKind::Script).is_ok());
        assert!(validate_mod_file_name("sample.luau", ModKind::Script).is_err());
        assert_eq!(
            validate_major_range(Some(30), Some(20)).unwrap_err().code,
            "mod_version_range_invalid"
        );
        assert_eq!(
            validate_major_range(Some(0), None).unwrap_err().code,
            "mod_version_range_invalid"
        );
        let source = write_source(&temp.path().join("outside"), "Valid.txt", b"valid");
        assert_eq!(
            import_mod_in_root(
                &root,
                "Range".to_owned(),
                "metadataPatch",
                &source,
                None,
                Some(30),
                Some(20),
            )
            .unwrap_err()
            .code,
            "mod_version_range_invalid"
        );
        assert!(!library_path(&root).exists());
        assert_eq!(
            remove_mod_from_library_in_root(&root, "../outside")
                .unwrap_err()
                .code,
            "invalid_mod_id"
        );
        assert_eq!(
            get_instance_mods_in_root(&root, "../outside")
                .unwrap_err()
                .code,
            "invalid_instance_id"
        );
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
    }

    #[cfg(windows)]
    #[test]
    fn rejects_reparse_points_for_sources_library_and_instance_folders() {
        let (temp, root) = test_root();
        let outside = temp.path().join("outside");
        let source_bytes = b"outside source";
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("patch.txt"), source_bytes).unwrap();
        let linked_source = temp.path().join("linked-source");
        make_junction(&linked_source, &outside);
        let source_attempt = temp.path().join("linked-source").join("patch.txt");
        let error = import_mod_in_root(
            &root,
            "Junction source".to_owned(),
            "metadataPatch",
            &source_attempt.to_string_lossy(),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, "mod_reparse_point");
        assert_eq!(fs::read(outside.join("patch.txt")).unwrap(), source_bytes);
        assert!(!library_path(&root).exists());
        fs::remove_dir(&linked_source).unwrap();

        let root2 = temp.path().join("root2");
        fs::create_dir_all(&root2).unwrap();
        let outside2 = temp.path().join("outside2");
        fs::create_dir_all(&outside2).unwrap();
        fs::write(outside2.join("marker.txt"), b"keep").unwrap();
        make_junction(&root2.join("Mods"), &outside2);
        let library_error = list_library_in_root(&root2).unwrap_err();
        assert_eq!(library_error.code, "mod_reparse_point");
        let valid_source = write_source(&outside, "valid.txt", b"valid");
        let import_error = import_mod_in_root(
            &root2,
            "Linked library".to_owned(),
            "metadataPatch",
            &valid_source,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(import_error.code, "mod_reparse_point");
        assert!(!outside2.join("library.json").exists());
        assert!(!outside2.join("items").exists());
        assert_eq!(fs::read(outside2.join("marker.txt")).unwrap(), b"keep");
        fs::remove_dir(root2.join("Mods")).unwrap();

        let root3 = temp.path().join("root3");
        let instance = make_instance(&root3, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let outside3 = temp.path().join("outside3");
        fs::create_dir_all(&outside3).unwrap();
        fs::write(outside3.join("manual.txt"), b"manual").unwrap();
        fs::remove_dir(instance.join("OpenWF")).unwrap();
        make_junction(&instance.join("OpenWF"), &outside3);
        assert_eq!(
            get_instance_mods_in_root(&root3, "44.1.4.1")
                .unwrap_err()
                .code,
            "mod_reparse_point"
        );
        let entry = import_patch(temp.path(), &root3, "Patch", "Patch.txt", b"patch");
        // Use an external library in a separate normal root would still fail
        // here because read_managed_state_raw sees the instance OpenWF link.
        let set_error = set_instance_mods_in_root(&root3, "44.1.4.1", &ids(&[&entry])).unwrap_err();
        assert_eq!(set_error.code, "mod_reparse_point");
        assert_eq!(fs::read(outside3.join("manual.txt")).unwrap(), b"manual");
        assert!(!outside3.join("Scripts").exists());
        assert!(!outside3.join("Metadata Patches").exists());
        assert!(!outside3.join(MANAGED_MODS_FILE).exists());
        fs::remove_dir(instance.join("OpenWF")).unwrap();
    }

    #[test]
    fn loadout_enables_orders_reorders_disables_and_preserves_unmanaged_files() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let patches = openwf.join("Metadata Patches");
        let scripts = openwf.join("Scripts");
        fs::create_dir_all(&patches).unwrap();
        fs::create_dir_all(scripts.join("nested")).unwrap();
        fs::write(patches.join("manual.txt"), b"my own patch").unwrap();
        fs::write(scripts.join("manual.pluto"), b"my own script").unwrap();
        fs::write(
            scripts.join("nested").join("extra.lua"),
            b"my nested script",
        )
        .unwrap();

        let alpha = import_patch(
            temp.path(),
            &root,
            "Alpha Patch",
            "Alpha.txt",
            b">/Lotus/Alpha\nA=1\n",
        );
        let beta = import_patch(
            temp.path(),
            &root,
            "Beta Patch",
            "Beta.txt",
            b">/Lotus/Beta\nB=2\n",
        );
        let gamma = import_script(
            temp.path(),
            &root,
            "Gamma Script",
            "Gamma.pluto",
            b"print('gamma')\n",
        );

        let view =
            set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&beta, &gamma, &alpha])).unwrap();
        assert_eq!(
            view.enabled_mod_ids,
            vec![beta.id.clone(), gamma.id.clone(), alpha.id.clone()]
        );
        assert_eq!(
            view.enabled_mods
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Beta Patch", "Gamma Script", "Alpha Patch"]
        );
        assert!(view.conflicts.is_empty());
        assert_eq!(view.unmanaged_file_count, 3);
        assert_eq!(
            fs::read(patches.join("Alpha.txt")).unwrap(),
            b">/Lotus/Alpha\nA=1\n"
        );
        assert_eq!(
            fs::read(patches.join("Beta.txt")).unwrap(),
            b">/Lotus/Beta\nB=2\n"
        );
        assert_eq!(
            fs::read(scripts.join("Gamma.pluto")).unwrap(),
            b"print('gamma')\n"
        );
        assert_eq!(
            fs::read(patches.join("manual.txt")).unwrap(),
            b"my own patch"
        );
        assert_eq!(
            fs::read(scripts.join("manual.pluto")).unwrap(),
            b"my own script"
        );
        assert_eq!(
            fs::read(scripts.join("nested").join("extra.lua")).unwrap(),
            b"my nested script"
        );
        let loadout_raw = fs::read(loadout_path(&root, "44.1.4.1")).unwrap();
        let loadout_json: serde_json::Value = serde_json::from_slice(&loadout_raw).unwrap();
        assert_eq!(
            loadout_json["enabledModIds"],
            serde_json::json!([beta.id, gamma.id, alpha.id])
        );
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.files.len(), 3);
        assert_eq!(state.files[0].mod_id, beta.id);
        assert_eq!(state.files[1].kind, ModKind::Script);
        assert_eq!(state.files[2].mod_id, alpha.id);

        // Reordering is explicit and disabling removes only the launcher-owned
        // script. Manually placed files in both official folders stay put.
        let reordered =
            set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&alpha, &beta])).unwrap();
        assert_eq!(
            reordered.enabled_mod_ids,
            vec![alpha.id.clone(), beta.id.clone()]
        );
        assert!(!scripts.join("Gamma.pluto").exists());
        assert_eq!(
            fs::read(scripts.join("manual.pluto")).unwrap(),
            b"my own script"
        );
        assert_eq!(
            fs::read(scripts.join("nested").join("extra.lua")).unwrap(),
            b"my nested script"
        );
        assert_eq!(
            fs::read(patches.join("Alpha.txt")).unwrap(),
            b">/Lotus/Alpha\nA=1\n"
        );
        assert_eq!(
            fs::read(patches.join("Beta.txt")).unwrap(),
            b">/Lotus/Beta\nB=2\n"
        );
        let loadout_json: serde_json::Value =
            serde_json::from_slice(&fs::read(loadout_path(&root, "44.1.4.1")).unwrap()).unwrap();
        assert_eq!(
            loadout_json["enabledModIds"],
            serde_json::json!([alpha.id, beta.id])
        );

        let swapped = set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&beta, &alpha])).unwrap();
        assert_eq!(
            swapped.enabled_mod_ids,
            vec![beta.id.clone(), alpha.id.clone()]
        );
        assert_eq!(
            fs::read(patches.join("Alpha.txt")).unwrap(),
            b">/Lotus/Alpha\nA=1\n"
        );
        assert_eq!(
            fs::read(patches.join("Beta.txt")).unwrap(),
            b">/Lotus/Beta\nB=2\n"
        );

        let disabled = set_instance_mods_in_root(&root, "44.1.4.1", &[]).unwrap();
        assert!(disabled.enabled_mod_ids.is_empty());
        assert!(disabled.enabled_mods.is_empty());
        assert_eq!(disabled.unmanaged_file_count, 3);
        assert!(!patches.join("Alpha.txt").exists());
        assert!(!patches.join("Beta.txt").exists());
        assert!(!scripts.join("Gamma.pluto").exists());
        assert_eq!(
            fs::read(patches.join("manual.txt")).unwrap(),
            b"my own patch"
        );
        assert_eq!(
            fs::read(scripts.join("manual.pluto")).unwrap(),
            b"my own script"
        );
        assert_eq!(
            fs::read(scripts.join("nested").join("extra.lua")).unwrap(),
            b"my nested script"
        );
        let final_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert!(final_state.files.is_empty());
        assert!(
            get_instance_mods_in_root(&root, "44.1.4.1")
                .unwrap()
                .enabled_mods
                .is_empty()
        );
    }

    #[test]
    fn reports_duplicate_and_unmanaged_conflicts_without_modifying_any_file() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let patches = instance.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        let manual = patches.join("Shared.txt");
        fs::write(&manual, b"written by the user").unwrap();
        let first = import_patch(
            &temp.path().join("first"),
            &root,
            "First Shared",
            "Shared.txt",
            b"first mod",
        );
        let second = import_patch(
            &temp.path().join("second"),
            &root,
            "Second Shared",
            "Shared.txt",
            b"second mod",
        );
        fs::create_dir_all(loadouts_directory(&root)).unwrap();
        let attempted = InstanceLoadoutFile {
            schema_version: MOD_LOADOUT_SCHEMA_VERSION,
            instance_id: "44.1.4.1".to_owned(),
            enabled_mod_ids: vec![first.id.clone(), second.id.clone()],
            metadata_patches_enabled: true,
            scripts_enabled: true,
            auto_start_script_ids: Vec::new(),
        };
        let attempted_raw = serialize_pretty(&attempted, "test loadout").unwrap();
        write_atomic(&loadout_path(&root, "44.1.4.1"), &attempted_raw).unwrap();

        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(view.conflicts.iter().any(|conflict| {
            conflict.code == "duplicate_target_filename"
                && conflict.mod_ids == vec![first.id.clone(), second.id.clone()]
        }));
        assert!(view.conflicts.iter().any(|conflict| {
            conflict.code == "unmanaged_file" && conflict.file_name.as_deref() == Some("Shared.txt")
        }));
        assert_eq!(view.unmanaged_file_count, 1);
        assert!(!instance.join("OpenWF").join(MANAGED_MODS_FILE).exists());

        let duplicate_error =
            set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&first, &second])).unwrap_err();
        assert_eq!(duplicate_error.code, "mod_conflicts");
        assert_eq!(fs::read(&manual).unwrap(), b"written by the user");
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            attempted_raw
        );
        assert!(!instance.join("OpenWF").join(MANAGED_MODS_FILE).exists());
        assert!(!patches.join("Shared.txt.openwf-writing").exists());

        let unmanaged_error =
            set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&first])).unwrap_err();
        assert_eq!(unmanaged_error.code, "mod_conflicts");
        assert!(unmanaged_error.message.contains("unmanaged"));
        assert_eq!(fs::read(&manual).unwrap(), b"written by the user");
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            attempted_raw
        );
        assert!(!instance.join("OpenWF").join(MANAGED_MODS_FILE).exists());

        // Once the user moves their own colliding file away, the mod can be
        // materialized. If the user later edits that launcher-owned target,
        // the launcher reports the modification instead of deleting their edit.
        let saved_manual = temp.path().join("saved-manual.txt");
        fs::rename(&manual, &saved_manual).unwrap();
        let enabled = set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&first])).unwrap();
        assert!(enabled.conflicts.is_empty());
        assert_eq!(fs::read(&manual).unwrap(), b"first mod");
        fs::write(&manual, b"user edit after materialization").unwrap();
        let modified_view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(
            modified_view
                .conflicts
                .iter()
                .any(|conflict| conflict.code == "managed_file_modified")
        );
        let modified_error = set_instance_mods_in_root(&root, "44.1.4.1", &[]).unwrap_err();
        assert_eq!(modified_error.code, "mod_conflicts");
        assert_eq!(
            fs::read(&manual).unwrap(),
            b"user edit after materialization"
        );
        assert_eq!(fs::read(&saved_manual).unwrap(), b"written by the user");
    }

    #[test]
    fn rollback_restores_exact_previous_files_state_and_loadout_after_injected_failures() {
        let (temp, root) = test_root();
        make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let old_patch = import_patch(
            temp.path(),
            &root,
            "Old Patch",
            "Old.txt",
            b">/Lotus/Old\nOld=1\n",
        );
        let old_script = import_script(
            temp.path(),
            &root,
            "Old Script",
            "Old.pluto",
            b"print('old script bytes')\n",
        );
        let new_patch = import_patch(
            temp.path(),
            &root,
            "New Patch",
            "New.txt",
            b">/Lotus/New\nNew=2\n",
        );
        let new_script = import_script(
            temp.path(),
            &root,
            "New Script",
            "New.lua",
            b"print('new script bytes')\n",
        );
        set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&old_patch, &old_script])).unwrap();
        let openwf = root.join("Games/44.1.4.1/OpenWF");
        let old_materialized = snapshot_tree(&openwf);
        let old_loadout_raw = fs::read(loadout_path(&root, "44.1.4.1")).unwrap();
        let library_raw = fs::read(library_path(&root)).unwrap();
        let old_state_raw = fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap();
        assert!(old_materialized.contains_key("Metadata Patches/Old.txt"));
        assert!(old_materialized.contains_key("Scripts/Old.pluto"));
        assert_eq!(old_state_raw, old_materialized[MANAGED_MODS_FILE]);

        for fault in [
            MaterializeFault::AfterFirstFile,
            MaterializeFault::BeforeManagedState,
            MaterializeFault::BeforeLoadout,
        ] {
            let error = set_instance_mods_in_root_with_fault(
                &root,
                "44.1.4.1",
                &ids(&[&new_patch, &new_script]),
                Some(fault),
            )
            .unwrap_err();
            assert_eq!(error.code, "mod_materialize_failed");
            assert!(
                error
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("restored automatically"))
            );
            assert_eq!(
                snapshot_tree(&openwf),
                old_materialized,
                "rollback after {fault:?} must restore exact previous materialized bytes"
            );
            assert_eq!(
                fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
                old_loadout_raw,
                "rollback after {fault:?} must restore the exact old loadout"
            );
            assert_eq!(
                fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap(),
                old_state_raw
            );
            assert_eq!(fs::read(library_path(&root)).unwrap(), library_raw);
            assert!(!openwf.join("Metadata Patches/New.txt").exists());
            assert!(!openwf.join("Scripts/New.lua").exists());
            assert!(!mods_directory(&root).join("staging").exists());
            let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
            assert_eq!(
                view.enabled_mod_ids,
                vec![old_patch.id.clone(), old_script.id.clone()]
            );
        }

        // A normal retry after those failures succeeds and swaps the set.
        let view =
            set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&new_patch, &new_script])).unwrap();
        assert_eq!(view.enabled_mod_ids, vec![new_patch.id, new_script.id]);
        assert!(!openwf.join("Metadata Patches/Old.txt").exists());
        assert!(!openwf.join("Scripts/Old.pluto").exists());
        assert_eq!(
            fs::read(openwf.join("Metadata Patches/New.txt")).unwrap(),
            b">/Lotus/New\nNew=2\n"
        );
        assert_eq!(
            fs::read(openwf.join("Scripts/New.lua")).unwrap(),
            b"print('new script bytes')\n"
        );
        assert!(!mods_directory(&root).join("staging").exists());
    }

    #[test]
    fn compatibility_warns_old_feature_levels_and_blocks_legacy_bootstrappers() {
        let script = ModEntry {
            id: "mod-test-script".to_owned(),
            name: "Old Build Script".to_owned(),
            kind: ModKind::Script,
            file_name: "test.pluto".to_owned(),
            sha256: "a".repeat(64),
            size_bytes: 1,
            added_at: Utc::now().to_rfc3339(),
            notes: None,
            min_major_version: None,
            max_major_version: None,
        };
        let mut patch = script.clone();
        patch.id = "mod-test-patch".to_owned();
        patch.name = "Old Build Patch".to_owned();
        patch.kind = ModKind::MetadataPatch;
        patch.file_name = "test.txt".to_owned();
        let probe = |major, dll: Option<&str>| BuildProbe {
            version: format!("{major}.0.0"),
            major: Some(major),
            bootstrapper_dll: dll.map(str::to_owned),
        };

        let u13 = entry_advisories(&probe(13, Some("dwmapi.dll")), &script);
        assert_eq!(u13.len(), 1);
        assert_eq!(u13[0].code, "script_requires_u14");
        assert_eq!(u13[0].severity, ModAdvisorySeverity::Warning);
        assert_eq!(u13[0].mod_id.as_deref(), Some(script.id.as_str()));
        let u21 = entry_advisories(&probe(21, Some("dwmapi.dll")), &patch);
        assert_eq!(u21.len(), 1);
        assert_eq!(u21[0].code, "metadata_patch_requires_u22");
        assert_eq!(u21[0].severity, ModAdvisorySeverity::Warning);
        assert!(entry_advisories(&probe(22, Some("dwmapi.dll")), &patch).is_empty());
        assert!(entry_advisories(&probe(14, Some("wtsapi32.dll")), &script).is_empty());

        let mut ranged = patch.clone();
        ranged.min_major_version = Some(20);
        ranged.max_major_version = Some(30);
        let below = entry_advisories(&probe(18, Some("dwmapi.dll")), &ranged);
        assert!(
            below
                .iter()
                .any(|advisory| advisory.code == "below_mod_min_major")
        );
        let above = entry_advisories(&probe(32, Some("dwmapi.dll")), &ranged);
        assert!(
            above
                .iter()
                .any(|advisory| advisory.code == "above_mod_max_major")
        );
        assert!(
            below
                .iter()
                .all(|advisory| advisory.severity == ModAdvisorySeverity::Warning)
        );
        assert!(
            above
                .iter()
                .all(|advisory| advisory.severity == ModAdvisorySeverity::Warning)
        );

        let legacy_u7 = build_advisories(&probe(7, None));
        assert!(legacy_u7.iter().any(|advisory| {
            advisory.code == "legacy_no_bootstrapper"
                && advisory.severity == ModAdvisorySeverity::Block
        }));
        let legacy_32bit = build_advisories(&probe(13, Some("version.dll")));
        assert!(legacy_32bit.iter().any(|advisory| {
            advisory.code == "legacy_32bit_bootstrapper"
                && advisory.severity == ModAdvisorySeverity::Block
        }));
        assert!(!is_modern_bootstrapper(&probe(13, Some("version.dll"))));
        assert!(is_modern_bootstrapper(&probe(44, Some("dwmapi.dll"))));

        let (temp, root) = test_root();
        make_instance(&root, "legacy-7", "7.10.0", None);
        make_instance(&root, "user-13.1.1", "13.1.1", Some("version.dll"));
        make_instance(&root, "legacy-warning", "13.0.0", Some("wtsapi32.dll"));
        make_instance(&root, "modern", "44.1.4.1", Some("dwmapi.dll"));
        let patch = import_patch(temp.path(), &root, "Patch", "test.txt", b"patch");
        let script = import_script(temp.path(), &root, "Script", "test.pluto", b"print('x')");

        for (instance_id, mod_id) in [("legacy-7", &patch.id), ("user-13.1.1", &patch.id)] {
            let before = get_instance_mods_in_root(&root, instance_id).unwrap();
            assert!(!before.modern_bootstrapper);
            assert!(
                before
                    .advisories
                    .iter()
                    .any(|advisory| { advisory.severity == ModAdvisorySeverity::Block })
            );
            let error = set_instance_mods_in_root(&root, instance_id, std::slice::from_ref(mod_id))
                .unwrap_err();
            assert_eq!(error.code, "mods_incompatible");
            assert!(
                !root
                    .join("Games")
                    .join(instance_id)
                    .join("OpenWF")
                    .join("Metadata Patches")
                    .join("test.txt")
                    .exists()
            );
            assert!(!loadout_path(&root, instance_id).exists());
            // Disabling (or choosing no mods) is always allowed so a user can
            // repair an old loadout even when the build itself is blocked.
            let empty = set_instance_mods_in_root(&root, instance_id, &[]).unwrap();
            assert!(empty.enabled_mod_ids.is_empty());
        }

        let warned =
            set_instance_mods_in_root(&root, "legacy-warning", std::slice::from_ref(&script.id))
                .unwrap();
        assert!(warned.enabled_mod_ids.contains(&script.id));
        assert!(warned.advisories.iter().any(|advisory| {
            advisory.code == "script_requires_u14"
                && advisory.severity == ModAdvisorySeverity::Warning
        }));
        assert!(
            root.join("Games/legacy-warning/OpenWF/Scripts/test.pluto")
                .is_file()
        );
        let modern = set_instance_mods_in_root(&root, "modern", &[patch.id]).unwrap();
        assert!(modern.conflicts.is_empty());
        assert!(modern.advisories.is_empty());
    }

    #[test]
    fn removing_refuses_enabled_mod_then_permanently_deletes_it_once_disabled() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let entry = import_patch(
            temp.path(),
            &root,
            "Keep Safe",
            "keep.txt",
            b"keep-mod-bytes",
        );
        set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&entry])).unwrap();
        let refused = remove_mod_from_library_in_root(&root, &entry.id).unwrap_err();
        assert_eq!(refused.code, "mod_in_use");
        assert!(refused.message.contains("Keep Safe"));
        assert!(refused.message.contains("44.1.4.1"));
        assert_eq!(list_library_in_root(&root).unwrap(), vec![entry.clone()]);
        assert_eq!(
            fs::read(library_item_path(&root, &entry.id, "keep.txt")).unwrap(),
            b"keep-mod-bytes"
        );
        assert_eq!(
            fs::read(instance.join("OpenWF/Metadata Patches/keep.txt")).unwrap(),
            b"keep-mod-bytes"
        );

        set_instance_mods_in_root(&root, "44.1.4.1", &[]).unwrap();
        let receipt = remove_mod_from_library_in_root(&root, &entry.id).unwrap();
        assert_eq!(receipt.mod_id, entry.id);
        assert_eq!(receipt.name, "Keep Safe");
        assert_eq!(
            PathBuf::from(&receipt.removed_from),
            library_item_directory(&root, &entry.id)
        );
        assert!(!root.join("trash").exists());
        assert!(!library_item_directory(&root, &entry.id).exists());
        assert!(!library_item_path(&root, &entry.id, "keep.txt").exists());
        assert!(list_library_in_root(&root).unwrap().is_empty());
        assert!(!instance.join("OpenWF/Metadata Patches/keep.txt").exists());
        assert_eq!(
            remove_mod_from_library_in_root(&root, &entry.id)
                .unwrap_err()
                .code,
            "mod_not_found"
        );
    }

    #[tokio::test]
    async fn mutation_gate_refuses_running_jobs_but_allows_active_sessions() {
        let sessions = SessionManager::new();
        sessions.mark_starting_for_test("44.1.4.1");
        assert!(sessions.is_occupied().await, "test session must be active");
        ensure_mod_mutation_gate(false).unwrap();
        assert_eq!(
            ensure_mod_mutation_gate(true).unwrap_err().code,
            "mod_operation_jobs_active"
        );

        let jobs = JobManager::new();
        ensure_mod_mutation_allowed(&jobs).unwrap();
        let job = jobs.create("prepare", "44.1.4.1");
        assert!(jobs.has_active());
        assert_eq!(
            ensure_mod_mutation_allowed(&jobs).unwrap_err().code,
            "mod_operation_jobs_active"
        );
        job.succeed(serde_json::Value::Null, "done");
        assert!(!jobs.has_active());
        ensure_mod_mutation_allowed(&jobs).unwrap();
        assert!(sessions.is_occupied().await);
    }

    #[test]
    fn mod_operations_never_touch_server_data_or_base_game_files() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let server_data = root.join("OpenWF-Core/ServerData");
        fs::create_dir_all(server_data.join("database")).unwrap();
        fs::write(
            server_data.join("config.json"),
            b"{\"database\":{\"dbPath\":\"database\"},\"manual\":true}",
        )
        .unwrap();
        fs::write(
            server_data.join("database/player.db"),
            b"synthetic saved player data",
        )
        .unwrap();
        let base_executable_before = fs::read(instance.join("Warframe.x64.exe")).unwrap();
        let client_config = instance.join("OpenWF/Client Config.json");
        fs::write(&client_config, b"{\"manualBootstrapperSetting\":true}").unwrap();
        let server_before = snapshot_tree(&server_data);
        let client_before = fs::read(&client_config).unwrap();

        let patch = import_patch(
            temp.path(),
            &root,
            "Patch",
            "Safe.txt",
            b">/Lotus/Safe\nSafe=1\n",
        );
        let script = import_script(
            temp.path(),
            &root,
            "Script",
            "Safe.pluto",
            b"print('safe')\n",
        );
        set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&patch, &script])).unwrap();
        let _ = set_instance_mods_in_root_with_fault(
            &root,
            "44.1.4.1",
            &ids(&[&script, &patch]),
            Some(MaterializeFault::AfterFirstFile),
        );
        set_instance_mods_in_root(&root, "44.1.4.1", &[]).unwrap();
        remove_mod_from_library_in_root(&root, &patch.id).unwrap();

        assert_eq!(snapshot_tree(&server_data), server_before);
        assert_eq!(
            fs::read(instance.join("Warframe.x64.exe")).unwrap(),
            base_executable_before
        );
        assert_eq!(fs::read(&client_config).unwrap(), client_before);
    }

    #[test]
    fn master_toggles_pause_and_restore_both_categories_in_original_order() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let config_path = openwf.join("Client Config.json");
        let manual_config = serde_json::json!({
            "fallback_language": "fr",
            "autologin_password": "manual-whirlpool-hash",
            "nested_manual": {"keep": [1, true, "text"]},
            "auto_start_scripts": ["samples/Chat Commands.pluto", "My Manual.lua"]
        });
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&manual_config).unwrap(),
        )
        .unwrap();
        let alpha = import_patch(
            temp.path(),
            &root,
            "Alpha Patch",
            "Alpha.txt",
            b">/Lotus/Alpha\nA=1\n",
        );
        let beta = import_patch(
            temp.path(),
            &root,
            "Beta Patch",
            "Beta.txt",
            b">/Lotus/Beta\nB=2\n",
        );
        let first = import_script(
            temp.path(),
            &root,
            "First Script",
            "First.pluto",
            b"print('first')\n",
        );
        let second = import_script(
            temp.path(),
            &root,
            "Second Script",
            "Second.lua",
            b"print('second')\n",
        );
        let enabled = ids(&[&beta, &second, &alpha, &first]);
        let auto_start = vec![second.id.clone(), first.id.clone()];
        let all_on = desired_loadout("44.1.4.1", enabled.clone(), true, true, auto_start.clone());

        let initial =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &all_on, None, None)
                .unwrap();
        assert_eq!(initial.enabled_mod_ids, enabled);
        assert!(initial.metadata_patches_enabled);
        assert!(initial.scripts_enabled);
        assert_eq!(initial.auto_start_script_ids, auto_start);
        let config_initial = fs::read(&config_path).unwrap();
        let config_json: serde_json::Value = serde_json::from_slice(&config_initial).unwrap();
        assert_eq!(
            config_json["auto_start_scripts"],
            serde_json::json!([
                "samples/Chat Commands.pluto",
                "My Manual.lua",
                "Second.lua",
                "First.pluto"
            ])
        );
        assert_eq!(config_json["fallback_language"], "fr");
        assert_eq!(config_json["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(
            config_json["nested_manual"],
            serde_json::json!({"keep": [1, true, "text"]})
        );
        let initial_tree = snapshot_tree(&openwf);
        let initial_loadout = fs::read(loadout_path(&root, "44.1.4.1")).unwrap();
        let initial_state: ManagedModsFile =
            serde_json::from_slice(&initial_tree[MANAGED_MODS_FILE]).unwrap();
        assert_eq!(
            initial_state
                .files
                .iter()
                .map(|record| record.mod_id.clone())
                .collect::<Vec<_>>(),
            enabled
        );
        assert_eq!(
            initial_state.auto_start_entries,
            vec!["Second.lua".to_owned(), "First.pluto".to_owned()]
        );

        let patches_only =
            desired_loadout("44.1.4.1", enabled.clone(), false, true, auto_start.clone());
        let metadata_off =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &patches_only, None, None)
                .unwrap();
        assert_eq!(metadata_off.enabled_mod_ids, enabled);
        assert!(!metadata_off.metadata_patches_enabled);
        assert!(metadata_off.scripts_enabled);
        assert_eq!(metadata_off.auto_start_script_ids, auto_start);
        assert!(!openwf.join("Metadata Patches/Alpha.txt").exists());
        assert!(!openwf.join("Metadata Patches/Beta.txt").exists());
        assert_eq!(
            fs::read(openwf.join("Scripts/First.pluto")).unwrap(),
            b"print('first')\n"
        );
        assert_eq!(
            fs::read(openwf.join("Scripts/Second.lua")).unwrap(),
            b"print('second')\n"
        );
        assert_eq!(fs::read(&config_path).unwrap(), config_initial);
        let metadata_off_json: serde_json::Value =
            serde_json::from_slice(&fs::read(loadout_path(&root, "44.1.4.1")).unwrap()).unwrap();
        assert_eq!(
            metadata_off_json["enabledModIds"],
            serde_json::json!(enabled)
        );
        assert_eq!(metadata_off_json["metadataPatchesEnabled"], false);
        assert_eq!(metadata_off_json["scriptsEnabled"], true);
        assert_eq!(
            metadata_off_json["autoStartScriptIds"],
            serde_json::json!(auto_start)
        );
        let metadata_off_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(
            metadata_off_state
                .files
                .iter()
                .map(|record| record.mod_id.clone())
                .collect::<Vec<_>>(),
            vec![second.id.clone(), first.id.clone()]
        );
        assert_eq!(metadata_off_state.auto_start_entries.len(), 2);

        let metadata_back =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &all_on, None, None)
                .unwrap();
        assert!(metadata_back.metadata_patches_enabled);
        assert_eq!(snapshot_tree(&openwf), initial_tree);
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            initial_loadout
        );

        let scripts_only =
            desired_loadout("44.1.4.1", enabled.clone(), true, false, auto_start.clone());
        let scripts_off =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &scripts_only, None, None)
                .unwrap();
        assert_eq!(scripts_off.enabled_mod_ids, enabled);
        assert!(scripts_off.metadata_patches_enabled);
        assert!(!scripts_off.scripts_enabled);
        assert_eq!(scripts_off.auto_start_script_ids, auto_start);
        assert_eq!(
            fs::read(openwf.join("Metadata Patches/Alpha.txt")).unwrap(),
            b">/Lotus/Alpha\nA=1\n"
        );
        assert_eq!(
            fs::read(openwf.join("Metadata Patches/Beta.txt")).unwrap(),
            b">/Lotus/Beta\nB=2\n"
        );
        assert!(!openwf.join("Scripts/First.pluto").exists());
        assert!(!openwf.join("Scripts/Second.lua").exists());
        let scripts_off_config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            scripts_off_config["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "My Manual.lua"])
        );
        assert_eq!(
            scripts_off_config["autologin_password"],
            "manual-whirlpool-hash"
        );
        assert_eq!(
            scripts_off_config["nested_manual"],
            config_json["nested_manual"]
        );
        let scripts_off_json: serde_json::Value =
            serde_json::from_slice(&fs::read(loadout_path(&root, "44.1.4.1")).unwrap()).unwrap();
        assert_eq!(
            scripts_off_json["enabledModIds"],
            serde_json::json!(enabled)
        );
        assert_eq!(scripts_off_json["metadataPatchesEnabled"], true);
        assert_eq!(scripts_off_json["scriptsEnabled"], false);
        assert_eq!(
            scripts_off_json["autoStartScriptIds"],
            serde_json::json!(auto_start)
        );
        let scripts_off_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(
            scripts_off_state
                .files
                .iter()
                .map(|record| record.mod_id.clone())
                .collect::<Vec<_>>(),
            vec![beta.id.clone(), alpha.id.clone()]
        );
        assert!(scripts_off_state.auto_start_entries.is_empty());

        let scripts_back =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &all_on, None, None)
                .unwrap();
        assert!(scripts_back.scripts_enabled);
        assert_eq!(scripts_back.auto_start_script_ids, auto_start);
        assert_eq!(snapshot_tree(&openwf), initial_tree);
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            initial_loadout
        );
    }

    #[test]
    fn autostart_merges_only_owned_entries_preserves_manual_settings_and_rolls_back() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let config_path = openwf.join("Client Config.json");
        let manual_config = serde_json::json!({
            "fallback_language": "fr",
            "autologin_password": "manual-whirlpool-hash",
            "nested_manual": {"keep": [1, true, "text"]},
            "auto_start_scripts": ["samples/Chat Commands.pluto", "Manual.lua", "Beta.pluto"]
        });
        let mut manual_bytes = serde_json::to_vec_pretty(&manual_config).unwrap();
        manual_bytes.push(b'\n');
        fs::write(&config_path, &manual_bytes).unwrap();
        let manual_raw = fs::read(&config_path).unwrap();
        let alpha = import_script(
            temp.path(),
            &root,
            "Alpha",
            "Alpha.pluto",
            b"print('alpha')\n",
        );
        let beta = import_script(temp.path(), &root, "Beta", "Beta.pluto", b"print('beta')\n");
        let runtime = import_script(
            temp.path(),
            &root,
            "Runtime",
            "Runtime.lua",
            b"print('runtime')\n",
        );
        let enabled = ids(&[&alpha, &beta]);

        let alpha_on = desired_loadout(
            "44.1.4.1",
            enabled.clone(),
            true,
            true,
            vec![alpha.id.clone()],
        );
        let view =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &alpha_on, None, None)
                .unwrap();
        assert_eq!(view.auto_start_script_ids, vec![alpha.id.clone()]);
        let with_alpha_bytes = fs::read(&config_path).unwrap();
        let config: serde_json::Value = serde_json::from_slice(&with_alpha_bytes).unwrap();
        assert_eq!(
            config["auto_start_scripts"],
            serde_json::json!([
                "samples/Chat Commands.pluto",
                "Manual.lua",
                "Beta.pluto",
                "Alpha.pluto"
            ])
        );
        assert_eq!(config["fallback_language"], "fr");
        assert_eq!(config["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(config["nested_manual"], manual_config["nested_manual"]);
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.auto_start_entries, vec!["Alpha.pluto".to_owned()]);

        // Master-off removes the launcher-owned entry while retaining the
        // request and every manual entry, then restores it without adding it
        // to the manual list.
        let scripts_off = desired_loadout(
            "44.1.4.1",
            enabled.clone(),
            true,
            false,
            vec![alpha.id.clone()],
        );
        let paused =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &scripts_off, None, None)
                .unwrap();
        assert_eq!(paused.auto_start_script_ids, vec![alpha.id.clone()]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&config_path).unwrap()).unwrap()
                ["auto_start_scripts"],
            manual_config["auto_start_scripts"]
        );
        let paused_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert!(paused_state.auto_start_entries.is_empty());
        assert!(!openwf.join("Scripts/Alpha.pluto").exists());
        let paused_view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(paused_view.auto_start_script_ids, vec![alpha.id.clone()]);

        let resumed =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &alpha_on, None, None)
                .unwrap();
        assert_eq!(resumed.auto_start_script_ids, vec![alpha.id.clone()]);
        assert_eq!(fs::read(&config_path).unwrap(), with_alpha_bytes);
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.auto_start_entries, vec!["Alpha.pluto".to_owned()]);

        // Requesting auto-start for Beta does not claim or duplicate the
        // user's existing manual Beta.pluto entry.
        let both_requested = desired_loadout(
            "44.1.4.1",
            enabled.clone(),
            true,
            true,
            vec![alpha.id.clone(), beta.id.clone()],
        );
        let both =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &both_requested, None, None)
                .unwrap();
        assert_eq!(
            both.auto_start_script_ids,
            vec![alpha.id.clone(), beta.id.clone()]
        );
        assert_eq!(fs::read(&config_path).unwrap(), with_alpha_bytes);
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.auto_start_entries, vec!["Alpha.pluto".to_owned()]);

        let alpha_off = desired_loadout(
            "44.1.4.1",
            enabled.clone(),
            true,
            true,
            vec![beta.id.clone()],
        );
        let without_owned =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &alpha_off, None, None)
                .unwrap();
        assert_eq!(without_owned.auto_start_script_ids, vec![beta.id.clone()]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&config_path).unwrap()).unwrap()
                ["auto_start_scripts"],
            manual_config["auto_start_scripts"]
        );
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert!(state.auto_start_entries.is_empty());
        assert_eq!(fs::read(&config_path).unwrap(), manual_raw);

        // Replace one managed entry with another. Inject errors before and
        // after the config write: every previous byte must come back,
        // including the manually preserved settings and Alpha's entry.
        set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &alpha_on, None, None).unwrap();
        let old_tree = snapshot_tree(&openwf);
        let old_loadout = fs::read(loadout_path(&root, "44.1.4.1")).unwrap();
        let old_library = fs::read(library_path(&root)).unwrap();
        let replacement = desired_loadout(
            "44.1.4.1",
            ids(&[&alpha, &beta, &runtime]).to_vec(),
            true,
            true,
            vec![runtime.id.clone()],
        );
        for fault in [
            MaterializeFault::BeforeClientConfig,
            MaterializeFault::AfterClientConfig,
        ] {
            let error = set_instance_loadout_in_root_with_fault(
                &root,
                "44.1.4.1",
                &replacement,
                None,
                Some(fault),
            )
            .unwrap_err();
            assert_eq!(error.code, "mod_materialize_failed");
            assert!(
                error
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("restored automatically"))
            );
            assert_eq!(snapshot_tree(&openwf), old_tree, "rollback after {fault:?}");
            assert_eq!(
                fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
                old_loadout
            );
            assert_eq!(fs::read(library_path(&root)).unwrap(), old_library);
            assert!(!openwf.join("Scripts/Runtime.lua").exists());
            assert!(!mods_directory(&root).join("staging").exists());
        }

        let replaced =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &replacement, None, None)
                .unwrap();
        assert_eq!(replaced.auto_start_script_ids, vec![runtime.id.clone()]);
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            config["auto_start_scripts"],
            serde_json::json!([
                "samples/Chat Commands.pluto",
                "Manual.lua",
                "Beta.pluto",
                "Runtime.lua"
            ])
        );
        assert_eq!(config["fallback_language"], "fr");
        assert_eq!(config["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(config["nested_manual"], manual_config["nested_manual"]);
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.auto_start_entries, vec!["Runtime.lua".to_owned()]);
    }

    #[test]
    fn adopts_unmanaged_files_in_place_then_toggles_them_off_and_on_without_collision() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let patches = openwf.join("Metadata Patches");
        let scripts = openwf.join("Scripts");
        fs::create_dir_all(patches.join("sub")).unwrap();
        fs::create_dir_all(&scripts).unwrap();
        let patch_bytes = b">/Lotus/Legacy\nValue=7\n";
        let script_bytes = b"print('existing manual script')\n";
        let patch = patches.join("Legacy Patch.txt");
        let script = scripts.join("Old Script.lua");
        fs::write(&patch, patch_bytes).unwrap();
        fs::write(&script, script_bytes).unwrap();
        fs::write(patches.join("readme.md"), b"not a mod").unwrap();
        fs::write(patches.join("sub").join("Deep.txt"), b"nested manual patch").unwrap();
        let config_path = openwf.join("Client Config.json");

        let before = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(
            before.unmanaged_files,
            vec![
                UnmanagedModFile {
                    file_name: "Legacy Patch.txt".to_owned(),
                    kind: ModKind::MetadataPatch,
                    size_bytes: patch_bytes.len() as u64,
                },
                UnmanagedModFile {
                    file_name: "Old Script.lua".to_owned(),
                    kind: ModKind::Script,
                    size_bytes: script_bytes.len() as u64,
                },
            ]
        );
        assert_eq!(before.unmanaged_file_count, 4);
        assert!(before.enabled_mod_ids.is_empty());

        let adopted_patch =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Legacy Patch.txt")
                .unwrap();
        assert_eq!(adopted_patch.entry.name, "Legacy Patch");
        assert_eq!(adopted_patch.entry.kind, ModKind::MetadataPatch);
        assert_eq!(adopted_patch.entry.file_name, "Legacy Patch.txt");
        assert_eq!(adopted_patch.entry.sha256, sha256_bytes(patch_bytes));
        assert_eq!(adopted_patch.entry.notes, None);
        assert_eq!(
            adopted_patch.view.enabled_mod_ids,
            vec![adopted_patch.entry.id.clone()]
        );
        assert_eq!(adopted_patch.view.unmanaged_files.len(), 1);
        assert_eq!(adopted_patch.view.unmanaged_file_count, 3);
        assert_eq!(fs::read(&patch).unwrap(), patch_bytes);
        assert!(!config_path.exists());
        assert_eq!(
            fs::read(library_item_path(
                &root,
                &adopted_patch.entry.id,
                "Legacy Patch.txt"
            ))
            .unwrap(),
            patch_bytes
        );
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.files.len(), 1);
        assert_eq!(state.files[0].mod_id, adopted_patch.entry.id);
        assert_eq!(
            list_library_in_root(&root).unwrap(),
            vec![adopted_patch.entry.clone()]
        );
        let loadout: serde_json::Value =
            serde_json::from_slice(&fs::read(loadout_path(&root, "44.1.4.1")).unwrap()).unwrap();
        assert_eq!(
            loadout["enabledModIds"],
            serde_json::json!([adopted_patch.entry.id])
        );
        assert_eq!(loadout["metadataPatchesEnabled"], true);
        assert_eq!(loadout["scriptsEnabled"], true);

        let patch_off = desired_loadout("44.1.4.1", Vec::new(), true, true, Vec::new());
        let disabled =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &patch_off, None, None)
                .unwrap();
        assert!(disabled.enabled_mod_ids.is_empty());
        assert!(!patch.exists());
        assert_eq!(
            fs::read(library_item_path(
                &root,
                &adopted_patch.entry.id,
                "Legacy Patch.txt"
            ))
            .unwrap(),
            patch_bytes
        );
        assert_eq!(disabled.unmanaged_files.len(), 1);
        assert_eq!(disabled.unmanaged_files[0].file_name, "Old Script.lua");

        let patch_on = desired_loadout(
            "44.1.4.1",
            vec![adopted_patch.entry.id.clone()],
            true,
            true,
            Vec::new(),
        );
        let restored =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &patch_on, None, None)
                .unwrap();
        assert!(restored.conflicts.is_empty());
        assert_eq!(
            restored.enabled_mod_ids,
            vec![adopted_patch.entry.id.clone()]
        );
        assert_eq!(fs::read(&patch).unwrap(), patch_bytes);
        assert_eq!(restored.unmanaged_files.len(), 1);
        assert!(!config_path.exists());

        // A script can be adopted alongside the managed patch. Its original
        // location is preserved and no Auto-start entry is added implicitly.
        let adopted_script =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "script", "Old Script.lua").unwrap();
        assert_eq!(adopted_script.entry.name, "Old Script");
        assert_eq!(
            adopted_script.view.enabled_mod_ids,
            vec![
                adopted_patch.entry.id.clone(),
                adopted_script.entry.id.clone()
            ]
        );
        assert!(adopted_script.view.unmanaged_files.is_empty());
        assert_eq!(adopted_script.view.unmanaged_file_count, 2);
        assert_eq!(fs::read(&script).unwrap(), script_bytes);
        assert!(adopted_script.view.auto_start_script_ids.is_empty());
        assert!(!config_path.exists());
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(
            state
                .files
                .iter()
                .map(|record| record.mod_id.clone())
                .collect::<Vec<_>>(),
            vec![
                adopted_patch.entry.id.clone(),
                adopted_script.entry.id.clone()
            ]
        );
        assert_eq!(list_library_in_root(&root).unwrap().len(), 2);

        let script_auto = desired_loadout(
            "44.1.4.1",
            vec![
                adopted_patch.entry.id.clone(),
                adopted_script.entry.id.clone(),
            ],
            true,
            true,
            vec![adopted_script.entry.id.clone()],
        );
        let with_auto =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &script_auto, None, None)
                .unwrap();
        assert_eq!(
            with_auto.auto_start_script_ids,
            vec![adopted_script.entry.id.clone()]
        );
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            config["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "Old Script.lua"])
        );
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(state.auto_start_entries, vec!["Old Script.lua".to_owned()]);

        let script_off = desired_loadout(
            "44.1.4.1",
            vec![adopted_patch.entry.id.clone()],
            true,
            true,
            Vec::new(),
        );
        set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &script_off, None, None)
            .unwrap();
        assert!(!script.exists());
        assert_eq!(
            fs::read(library_item_path(
                &root,
                &adopted_script.entry.id,
                "Old Script.lua"
            ))
            .unwrap(),
            script_bytes
        );
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            config["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto"])
        );
        let state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert!(state.auto_start_entries.is_empty());
        assert_eq!(state.files.len(), 1);

        let script_back =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &script_auto, None, None)
                .unwrap();
        assert!(script_back.conflicts.is_empty());
        assert_eq!(fs::read(&script).unwrap(), script_bytes);
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            config["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "Old Script.lua"])
        );
        assert!(script_back.unmanaged_files.is_empty());

        // If enabling cannot succeed (here the legacy Bootstrapper is
        // incompatible), adoption rolls back its new library record and copy
        // while leaving the detected original exactly where it was.
        let legacy = make_instance(&root, "user-13.1.1", "13.1.1", Some("version.dll"));
        let legacy_patch = legacy.join("OpenWF/Metadata Patches/Kept Original.txt");
        fs::create_dir_all(legacy_patch.parent().unwrap()).unwrap();
        fs::write(&legacy_patch, b"manual patch on legacy build").unwrap();
        let library_before = snapshot_tree(&mods_directory(&root));
        let error =
            adopt_instance_mod_in_root(&root, "user-13.1.1", "metadataPatch", "Kept Original.txt")
                .unwrap_err();
        assert_eq!(error.code, "mods_incompatible");
        assert_eq!(snapshot_tree(&mods_directory(&root)), library_before);
        assert_eq!(
            fs::read(&legacy_patch).unwrap(),
            b"manual patch on legacy build"
        );
        assert!(!legacy.join("OpenWF").join(MANAGED_MODS_FILE).exists());
        assert!(!loadout_path(&root, "user-13.1.1").exists());
        assert!(!legacy.join("OpenWF/Client Config.json").exists());
    }

    #[test]
    fn adoption_succeeds_despite_unrelated_existing_build_conflicts() {
        for conflict_code in [
            "unmanaged_file",
            "duplicate_target_filename",
            "managed_file_modified",
            "missing_library_mod",
        ] {
            let (temp, root) = test_root();
            let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
            let openwf = instance.join("OpenWF");
            let patches = openwf.join("Metadata Patches");
            fs::create_dir_all(&patches).unwrap();
            let adopted_bytes = b"manual patch that should be adopted\n";
            let adopted_path = patches.join("Adopt Me.txt");
            fs::write(&adopted_path, adopted_bytes).unwrap();
            let collision_path = patches.join("Manual Collision.txt");
            let managed_path = patches.join("Managed Patch.txt");
            let modified_managed_bytes = b"user edit after materialization\n";
            let sources = temp.path().join("sources");

            match conflict_code {
                "unmanaged_file" => {
                    fs::write(&collision_path, b"manually placed collision").unwrap();
                    let existing = import_patch(
                        &sources,
                        &root,
                        "Existing Collision",
                        "Manual Collision.txt",
                        b"library collision",
                    );
                    save_loadout(
                        &root,
                        "44.1.4.1",
                        &desired_loadout("44.1.4.1", ids(&[&existing]), true, true, Vec::new()),
                    );
                }
                "duplicate_target_filename" => {
                    let first = import_patch(
                        &sources,
                        &root,
                        "First Duplicate",
                        "Duplicate.txt",
                        b"first duplicate",
                    );
                    let second = import_patch(
                        &sources,
                        &root,
                        "Second Duplicate",
                        "Duplicate.txt",
                        b"second duplicate",
                    );
                    save_loadout(
                        &root,
                        "44.1.4.1",
                        &desired_loadout(
                            "44.1.4.1",
                            ids(&[&first, &second]),
                            true,
                            true,
                            Vec::new(),
                        ),
                    );
                }
                "managed_file_modified" => {
                    let existing = import_patch(
                        &sources,
                        &root,
                        "Modified Managed",
                        "Managed Patch.txt",
                        b"library-managed patch",
                    );
                    set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&existing])).unwrap();
                    fs::write(&managed_path, modified_managed_bytes).unwrap();
                }
                "missing_library_mod" => {
                    save_loadout(
                        &root,
                        "44.1.4.1",
                        &desired_loadout(
                            "44.1.4.1",
                            vec!["mod-missing-upgrade".to_owned()],
                            true,
                            true,
                            Vec::new(),
                        ),
                    );
                }
                _ => unreachable!("unexpected conflict fixture"),
            }

            let before = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
            assert!(
                before
                    .conflicts
                    .iter()
                    .any(|conflict| conflict.code == conflict_code),
                "fixture should start with {conflict_code}: {:?}",
                before.conflicts
            );
            assert!(
                before
                    .unmanaged_files
                    .iter()
                    .any(|file| file.file_name == "Adopt Me.txt")
            );

            let receipt =
                adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Adopt Me.txt")
                    .unwrap_or_else(|error| {
                        panic!("adoption should ignore unrelated {conflict_code}: {error:?}")
                    });
            assert_eq!(receipt.entry.name, "Adopt Me");
            assert_eq!(receipt.entry.file_name, "Adopt Me.txt");
            assert_eq!(receipt.entry.sha256, sha256_bytes(adopted_bytes));
            assert!(
                receipt
                    .view
                    .conflicts
                    .iter()
                    .any(|conflict| conflict.code == conflict_code),
                "the unrelated {conflict_code} conflict should still be reported"
            );
            assert!(receipt.view.enabled_mod_ids.contains(&receipt.entry.id));
            assert_eq!(fs::read(&adopted_path).unwrap(), adopted_bytes);
            assert!(
                !receipt
                    .view
                    .unmanaged_files
                    .iter()
                    .any(|file| file.file_name == "Adopt Me.txt")
            );
            match conflict_code {
                "unmanaged_file" => {
                    assert_eq!(
                        fs::read(&collision_path).unwrap(),
                        b"manually placed collision"
                    );
                }
                "managed_file_modified" => {
                    assert_eq!(fs::read(&managed_path).unwrap(), modified_managed_bytes);
                }
                _ => {}
            }
            let state: ManagedModsFile =
                serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
            assert_eq!(
                state
                    .files
                    .iter()
                    .filter(|record| record.mod_id == receipt.entry.id)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn adoption_rejects_enabled_library_mod_targeting_same_file_without_changes() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let patches = openwf.join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        let manual_bytes = b"manually placed shared patch";
        let manual_path = patches.join("Shared.txt");
        fs::write(&manual_path, manual_bytes).unwrap();
        let existing = import_patch(
            &temp.path().join("sources"),
            &root,
            "Existing Shared",
            "Shared.txt",
            b"library version of the patch",
        );
        save_loadout(
            &root,
            "44.1.4.1",
            &desired_loadout("44.1.4.1", ids(&[&existing]), true, true, Vec::new()),
        );
        let mods_before = snapshot_tree(&mods_directory(&root));
        let openwf_before = snapshot_tree(&openwf);
        let saved_loadout_before = fs::read(loadout_path(&root, "44.1.4.1")).unwrap();

        let error = adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Shared.txt")
            .unwrap_err();
        assert_eq!(error.code, "mod_conflicts");
        assert!(error.message.contains("both write Shared.txt"));
        assert_eq!(snapshot_tree(&mods_directory(&root)), mods_before);
        assert_eq!(snapshot_tree(&openwf), openwf_before);
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            saved_loadout_before
        );
        assert_eq!(fs::read(&manual_path).unwrap(), manual_bytes);
        assert_eq!(list_library_in_root(&root).unwrap(), vec![existing]);
    }

    #[test]
    fn adoption_preserves_existing_managed_state_when_loadout_file_is_missing() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let openwf = instance.join("OpenWF");
        let patches = openwf.join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        let existing_bytes = b"existing launcher-managed patch\n";
        let existing = import_patch(
            &temp.path().join("sources"),
            &root,
            "Existing Managed",
            "Existing Managed.txt",
            existing_bytes,
        );
        set_instance_mods_in_root(&root, "44.1.4.1", &ids(&[&existing])).unwrap();
        let existing_target = patches.join("Existing Managed.txt");
        assert_eq!(fs::read(&existing_target).unwrap(), existing_bytes);
        let old_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(old_state.files.len(), 1);
        let old_record = old_state.files[0].clone();
        fs::remove_file(loadout_path(&root, "44.1.4.1")).unwrap();
        fs::remove_dir(loadouts_directory(&root)).unwrap();
        assert!(!loadout_path(&root, "44.1.4.1").exists());

        let adopted_bytes = b"new manual patch with missing loadout\n";
        let adopted_path = patches.join("Adopt Me.txt");
        fs::write(&adopted_path, adopted_bytes).unwrap();
        let receipt =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Adopt Me.txt").unwrap();

        assert_eq!(fs::read(&existing_target).unwrap(), existing_bytes);
        assert_eq!(fs::read(&adopted_path).unwrap(), adopted_bytes);
        let new_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(openwf.join(MANAGED_MODS_FILE)).unwrap()).unwrap();
        assert_eq!(new_state.files.len(), 2);
        assert_eq!(new_state.files[0], old_record);
        assert!(
            new_state
                .files
                .iter()
                .any(|record| record.mod_id == receipt.entry.id)
        );
        assert_eq!(new_state.auto_start_entries, old_state.auto_start_entries);
        let new_loadout: InstanceLoadoutFile =
            serde_json::from_slice(&fs::read(loadout_path(&root, "44.1.4.1")).unwrap()).unwrap();
        assert_eq!(new_loadout.enabled_mod_ids, vec![receipt.entry.id.clone()]);
        assert_eq!(receipt.view.conflicts, Vec::new());
        assert_eq!(receipt.view.unmanaged_files, Vec::new());
        assert_eq!(list_library_in_root(&root).unwrap().len(), 2);
    }

    #[test]
    fn metadata_patch_adoption_never_creates_or_modifies_client_config() {
        let (_temp, root) = test_root();

        let fresh = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let fresh_patches = fresh.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&fresh_patches).unwrap();
        let fresh_bytes = b"fresh build manual patch\n";
        let fresh_path = fresh_patches.join("Fresh Patch.txt");
        fs::write(&fresh_path, fresh_bytes).unwrap();
        let fresh_config = fresh.join("OpenWF").join("Client Config.json");
        assert!(!fresh_config.exists());
        let fresh_receipt =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Fresh Patch.txt")
                .unwrap();
        assert_eq!(fresh_receipt.entry.file_name, "Fresh Patch.txt");
        assert_eq!(fs::read(&fresh_path).unwrap(), fresh_bytes);
        assert!(!fresh_config.exists());

        let configured = make_instance(&root, "41.0.7", "41.0.7", Some("wtsapi32.dll"));
        let configured_patches = configured.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&configured_patches).unwrap();
        let configured_path = configured_patches.join("Configured Patch.txt");
        fs::write(&configured_path, b"configured build manual patch\n").unwrap();
        let configured_config = configured.join("OpenWF").join("Client Config.json");
        let original_config = br#"{"manual_key":"keep me","auto_start_scripts":["samples/Chat Commands.pluto","Manual.lua"]}"#;
        fs::write(&configured_config, original_config).unwrap();
        let configured_receipt =
            adopt_instance_mod_in_root(&root, "41.0.7", "metadataPatch", "Configured Patch.txt")
                .unwrap();
        assert_eq!(configured_receipt.entry.file_name, "Configured Patch.txt");
        assert_eq!(fs::read(&configured_config).unwrap(), original_config);
    }

    #[test]
    fn adoption_refuses_paused_category_and_blocked_build_without_changes() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let patches = instance.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        fs::write(patches.join("Paused Adopt.txt"), b"paused category patch").unwrap();
        save_loadout(
            &root,
            "44.1.4.1",
            &desired_loadout("44.1.4.1", Vec::new(), false, true, Vec::new()),
        );
        let paused_before = snapshot_tree(&root);
        let paused =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Paused Adopt.txt")
                .unwrap_err();
        assert_eq!(paused.code, "mod_category_disabled");
        assert_eq!(snapshot_tree(&root), paused_before);
        assert!(!library_path(&root).exists());
        assert!(!items_directory(&root).exists());

        let (_legacy_temp, legacy_root) = test_root();
        let legacy = make_instance(&legacy_root, "user-13.1.1", "13.1.1", Some("version.dll"));
        let legacy_patches = legacy.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&legacy_patches).unwrap();
        fs::write(
            legacy_patches.join("Blocked Adopt.txt"),
            b"blocked build patch",
        )
        .unwrap();
        let blocked_before = snapshot_tree(&legacy_root);
        let blocked = adopt_instance_mod_in_root(
            &legacy_root,
            "user-13.1.1",
            "metadataPatch",
            "Blocked Adopt.txt",
        )
        .unwrap_err();
        assert_eq!(blocked.code, "mods_incompatible");
        assert_eq!(snapshot_tree(&legacy_root), blocked_before);
        assert!(!mods_directory(&legacy_root).exists());
        assert!(!loadouts_directory(&legacy_root).exists());
    }

    #[test]
    fn stock_untitled_metadata_template_is_ignored_until_rules_are_added() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let patches = instance.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        let template_path = patches.join("Untitled.txt");
        let stock_template = concat!(
            r#"# Lines starting with # are a comment.
#
# An example patch that changes "Fever Strike" to be called "Saryn Strike" and replaces Toxin with Corrosive:
#
#>/Lotus/Upgrades/Mods/Melee/WeaponToxinDamageMod
#    LocalizeTag=Saryn Strike
#    r|DT_POISON|DT_CORROSIVE
#    q|Upgrades.0.LocTag|/Lotus/Language/Upgrades/WeaponCorrosiveDamage
#
# When this patch is applied and the type has been loaded by the game, you can get the effective metadata via the http interface:
# http://localhost:6155/get_effective_metadata?/Lotus/Upgrades/Mods/Melee/WeaponToxinDamageMod
# For logging only, you can supply an empty patch or enable "save_all_metadata" in the Client Config at the expense of slower loading.
#
# Modifications to metadata patches will only apply after a restart of the game.
"#,
            "   \n\t# Indented comments and whitespace-only lines are not active rules.\n",
        );
        fs::write(&template_path, stock_template).unwrap();
        assert!(is_ignored_stock_metadata_template(
            &template_path,
            ModKind::MetadataPatch,
            "untitled.TXT"
        ));
        assert!(!is_ignored_stock_metadata_template(
            &template_path,
            ModKind::Script,
            "Untitled.txt"
        ));

        let fresh = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(fresh.unmanaged_files.is_empty());
        assert_eq!(fresh.unmanaged_file_count, 0);

        let edited_rules = b">/Lotus/Upgrades/Mods/Melee/WeaponToxinDamageMod\n    LocalizeTag=Saryn Strike\n    r|DT_POISON|DT_CORROSIVE\n";
        fs::write(&template_path, edited_rules).unwrap();
        let edited = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(
            edited.unmanaged_files,
            vec![UnmanagedModFile {
                file_name: "Untitled.txt".to_owned(),
                kind: ModKind::MetadataPatch,
                size_bytes: edited_rules.len() as u64,
            }]
        );
        assert_eq!(edited.unmanaged_file_count, 1);

        let adopted =
            adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Untitled.txt").unwrap();
        assert_eq!(adopted.entry.name, "Untitled");
        assert_eq!(adopted.entry.kind, ModKind::MetadataPatch);
        assert_eq!(adopted.entry.file_name, "Untitled.txt");
        assert_eq!(adopted.entry.sha256, sha256_bytes(edited_rules));
        assert_eq!(adopted.view.enabled_mod_ids, vec![adopted.entry.id.clone()]);
        assert!(adopted.view.unmanaged_files.is_empty());
        assert_eq!(adopted.view.unmanaged_file_count, 0);
        assert_eq!(fs::read(&template_path).unwrap(), edited_rules);
    }

    #[cfg(windows)]
    #[test]
    fn detected_files_ignore_reparse_points_and_adoption_refuses_them() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let patches = instance.join("OpenWF").join("Metadata Patches");
        fs::create_dir_all(&patches).unwrap();
        fs::write(patches.join("Real.txt"), b"real manual patch").unwrap();
        let outside = temp.path().join("outside-linked-folder");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("Hidden.txt"), b"outside data").unwrap();
        let linked = patches.join("Linked.txt");
        make_junction(&linked, &outside);

        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(view.unmanaged_file_count, 1);
        assert_eq!(view.unmanaged_files.len(), 1);
        assert_eq!(view.unmanaged_files[0].file_name, "Real.txt");
        assert_eq!(view.unmanaged_files[0].size_bytes, 17);

        let error = adopt_instance_mod_in_root(&root, "44.1.4.1", "metadataPatch", "Linked.txt")
            .unwrap_err();
        assert_eq!(error.code, "mod_reparse_point");
        assert!(list_library_in_root(&root).unwrap().is_empty());
        assert_eq!(
            fs::read(patches.join("Real.txt")).unwrap(),
            b"real manual patch"
        );
        assert_eq!(
            fs::read(outside.join("Hidden.txt")).unwrap(),
            b"outside data"
        );
        assert!(!instance.join("OpenWF").join(MANAGED_MODS_FILE).exists());
    }

    #[test]
    fn legacy_loadout_and_managed_state_default_masters_on_and_autostart_off() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        fs::create_dir_all(loadouts_directory(&root)).unwrap();
        fs::write(
            loadout_path(&root, "44.1.4.1"),
            br#"{"schemaVersion":1,"instanceId":"44.1.4.1","enabledModIds":[]}"#,
        )
        .unwrap();
        fs::write(
            instance.join("OpenWF").join(MANAGED_MODS_FILE),
            br#"{"schemaVersion":1,"instanceId":"44.1.4.1","files":[]}"#,
        )
        .unwrap();

        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(view.metadata_patches_enabled);
        assert!(view.scripts_enabled);
        assert!(view.auto_start_script_ids.is_empty());
        assert!(view.unmanaged_files.is_empty());
        // The old loadout remains readable until an explicit user change.
        assert_eq!(
            fs::read(loadout_path(&root, "44.1.4.1")).unwrap(),
            br#"{"schemaVersion":1,"instanceId":"44.1.4.1","enabledModIds":[]}"#
        );
    }

    #[test]
    fn built_in_scripts_list_safe_pluto_and_lua_samples_with_the_default_auto_start() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let samples = built_in_samples_dir(&instance);
        let alpha = b"print('alpha')\n";
        let chat = b"print('chat commands sample')\n";
        let detailed = b"print('detailed enemy hp sample')\n";
        let settings = b"print('settings sample')\n";
        let upper = b"print('upper lua')\n";
        write_built_in_sample(&instance, "Settings.pluto", settings);
        write_built_in_sample(&instance, "Detailed Enemy HP.pluto", detailed);
        write_built_in_sample(&instance, "Chat Commands.pluto", chat);
        write_built_in_sample(&instance, "Alpha Helper.lua", alpha);
        write_built_in_sample(&instance, "upper.LUA", upper);
        fs::write(samples.join("notes.txt"), b"not a script").unwrap();
        fs::create_dir_all(samples.join("Nested.pluto")).unwrap();
        fs::write(samples.join("Nested.pluto/Hidden.pluto"), b"not recursive").unwrap();
        fs::write(samples.join(".hidden.pluto"), b"not safe").unwrap();
        let samples_before = snapshot_tree(&samples);

        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(
            view.built_in_scripts,
            vec![
                BuiltInScriptEntry {
                    file_name: "Alpha Helper.lua".to_owned(),
                    display_name: "Alpha Helper".to_owned(),
                    relative_path: "samples/Alpha Helper.lua".to_owned(),
                    size_bytes: alpha.len() as u64,
                    auto_start: false,
                },
                BuiltInScriptEntry {
                    file_name: "Chat Commands.pluto".to_owned(),
                    display_name: "Chat Commands".to_owned(),
                    relative_path: "samples/Chat Commands.pluto".to_owned(),
                    size_bytes: chat.len() as u64,
                    auto_start: true,
                },
                BuiltInScriptEntry {
                    file_name: "Detailed Enemy HP.pluto".to_owned(),
                    display_name: "Detailed Enemy HP".to_owned(),
                    relative_path: "samples/Detailed Enemy HP.pluto".to_owned(),
                    size_bytes: detailed.len() as u64,
                    auto_start: false,
                },
                BuiltInScriptEntry {
                    file_name: "Settings.pluto".to_owned(),
                    display_name: "Settings".to_owned(),
                    relative_path: "samples/Settings.pluto".to_owned(),
                    size_bytes: settings.len() as u64,
                    auto_start: false,
                },
                BuiltInScriptEntry {
                    file_name: "upper.LUA".to_owned(),
                    display_name: "upper".to_owned(),
                    relative_path: "samples/upper.LUA".to_owned(),
                    size_bytes: upper.len() as u64,
                    auto_start: false,
                },
            ]
        );
        // Read-only inspection must not create or rewrite Client Config.json.
        assert!(!instance.join("OpenWF").join("Client Config.json").exists());
        assert_eq!(snapshot_tree(&samples), samples_before);
    }

    #[test]
    fn built_in_auto_start_toggles_only_config_and_preserves_custom_managed_scripts() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let samples = built_in_samples_dir(&instance);
        write_built_in_sample(
            &instance,
            "Chat Commands.pluto",
            b"stock chat commands bytes",
        );
        write_built_in_sample(
            &instance,
            "Detailed Enemy HP.pluto",
            b"stock detailed enemy hp bytes",
        );
        write_built_in_sample(&instance, "Settings.pluto", b"stock settings bytes");
        let openwf = instance.join("OpenWF");
        let config_path = openwf.join("Client Config.json");
        let initial_config = serde_json::json!({
            "fallback_language": "fr",
            "autologin_password": "manual-whirlpool-hash",
            "nested_manual": {"keep": [1, true, "text"]},
            "auto_start_scripts": ["samples/Chat Commands.pluto", "My Manual.lua"]
        });
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&initial_config).unwrap(),
        )
        .unwrap();
        let custom = import_script(
            temp.path(),
            &root,
            "Launcher Custom",
            "Launcher Custom.pluto",
            b"print('launcher-managed custom script')\n",
        );
        let desired = desired_loadout(
            "44.1.4.1",
            vec![custom.id.clone()],
            true,
            true,
            vec![custom.id.clone()],
        );
        let custom_before =
            set_instance_loadout_in_root_with_fault(&root, "44.1.4.1", &desired, None, None)
                .unwrap();
        assert_eq!(custom_before.auto_start_script_ids, vec![custom.id.clone()]);
        let custom_file = openwf.join("Scripts").join("Launcher Custom.pluto");
        let custom_bytes = fs::read(&custom_file).unwrap();
        let state_path = openwf.join(MANAGED_MODS_FILE);
        let managed_before: ManagedModsFile =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(
            managed_before.auto_start_entries,
            vec!["Launcher Custom.pluto"]
        );
        let state_bytes_before = fs::read(&state_path).unwrap();
        let config_before_toggle = fs::read(&config_path).unwrap();
        let before_json: serde_json::Value = serde_json::from_slice(&config_before_toggle).unwrap();
        assert_eq!(
            before_json["auto_start_scripts"],
            serde_json::json!([
                "samples/Chat Commands.pluto",
                "My Manual.lua",
                "Launcher Custom.pluto"
            ])
        );
        let samples_before = snapshot_tree(&samples);
        let flag = |view: &InstanceModsView, name: &str| {
            view.built_in_scripts
                .iter()
                .find(|entry| entry.display_name == name)
                .unwrap()
                .auto_start
        };

        let chat_off =
            set_built_in_script_auto_start_in_root(&root, "44.1.4.1", "Chat Commands.pluto", false)
                .unwrap();
        assert!(!flag(&chat_off, "Chat Commands"));
        assert!(!flag(&chat_off, "Detailed Enemy HP"));
        assert_eq!(chat_off.auto_start_script_ids, vec![custom.id.clone()]);
        assert_eq!(chat_off.enabled_mod_ids, vec![custom.id.clone()]);
        let after_chat_off: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            after_chat_off["auto_start_scripts"],
            serde_json::json!(["My Manual.lua", "Launcher Custom.pluto"])
        );
        for key in ["fallback_language", "autologin_password", "nested_manual"] {
            assert_eq!(after_chat_off[key], initial_config[key]);
        }
        assert_eq!(fs::read(&state_path).unwrap(), state_bytes_before);
        assert_eq!(fs::read(&custom_file).unwrap(), custom_bytes);
        assert_eq!(snapshot_tree(&samples), samples_before);

        let detailed_on = set_built_in_script_auto_start_in_root(
            &root,
            "44.1.4.1",
            "Detailed Enemy HP.pluto",
            true,
        )
        .unwrap();
        assert!(!flag(&detailed_on, "Chat Commands"));
        assert!(flag(&detailed_on, "Detailed Enemy HP"));
        assert!(!flag(&detailed_on, "Settings"));
        assert_eq!(detailed_on.auto_start_script_ids, vec![custom.id.clone()]);
        let after_detailed_on = fs::read(&config_path).unwrap();
        let detailed_json: serde_json::Value = serde_json::from_slice(&after_detailed_on).unwrap();
        assert_eq!(
            detailed_json["auto_start_scripts"],
            serde_json::json!([
                "My Manual.lua",
                "Launcher Custom.pluto",
                "samples/Detailed Enemy HP.pluto"
            ])
        );
        for key in ["fallback_language", "autologin_password", "nested_manual"] {
            assert_eq!(detailed_json[key], initial_config[key]);
        }
        assert_eq!(fs::read(&state_path).unwrap(), state_bytes_before);
        assert_eq!(fs::read(&custom_file).unwrap(), custom_bytes);
        assert_eq!(snapshot_tree(&samples), samples_before);

        let no_op = set_built_in_script_auto_start_in_root(
            &root,
            "44.1.4.1",
            "Detailed Enemy HP.pluto",
            true,
        )
        .unwrap();
        assert!(flag(&no_op, "Detailed Enemy HP"));
        assert_eq!(fs::read(&config_path).unwrap(), after_detailed_on);
        assert_eq!(fs::read(&state_path).unwrap(), state_bytes_before);

        // The launcher still owns only its custom entry. Removing that
        // auto-start through normal loadout management must not disturb the
        // manual or built-in entries toggled directly above.
        let custom_without_auto =
            desired_loadout("44.1.4.1", vec![custom.id.clone()], true, true, Vec::new());
        let final_view = set_instance_loadout_in_root_with_fault(
            &root,
            "44.1.4.1",
            &custom_without_auto,
            None,
            None,
        )
        .unwrap();
        assert!(final_view.auto_start_script_ids.is_empty());
        assert!(!flag(&final_view, "Chat Commands"));
        assert!(flag(&final_view, "Detailed Enemy HP"));
        let final_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            final_json["auto_start_scripts"],
            serde_json::json!(["My Manual.lua", "samples/Detailed Enemy HP.pluto"])
        );
        let final_state: ManagedModsFile =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert!(final_state.auto_start_entries.is_empty());
        assert_eq!(snapshot_tree(&samples), samples_before);
    }

    #[test]
    fn built_in_auto_start_refuses_missing_traversal_and_wrong_type_names() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        write_built_in_sample(&instance, "Chat Commands.pluto", b"stock chat");
        let config_path = instance.join("OpenWF").join("Client Config.json");
        let original = br#"{"keep":true,"auto_start_scripts":["samples/Chat Commands.pluto"]}"#;
        fs::write(&config_path, original).unwrap();
        let samples_before = snapshot_tree(&built_in_samples_dir(&instance));

        let missing =
            set_built_in_script_auto_start_in_root(&root, "44.1.4.1", "Missing.pluto", true)
                .unwrap_err();
        assert_eq!(missing.code, "mod_built_in_script_missing");
        for invalid in [
            "",
            "../Outside.pluto",
            "nested/Settings.pluto",
            "C:\\Outside.pluto",
            "readme.txt",
            ".hidden.pluto",
            "bad.luau",
        ] {
            let error = set_built_in_script_auto_start_in_root(&root, "44.1.4.1", invalid, true)
                .unwrap_err();
            assert_eq!(error.code, "mod_file_type_invalid", "accepted {invalid:?}");
        }
        assert_eq!(fs::read(&config_path).unwrap(), original);
        assert_eq!(
            snapshot_tree(&built_in_samples_dir(&instance)),
            samples_before
        );
    }

    #[test]
    fn built_in_scripts_report_malformed_client_config_without_changing_it() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        write_built_in_sample(&instance, "Chat Commands.pluto", b"stock chat");
        let config_path = instance.join("OpenWF").join("Client Config.json");
        for malformed in [
            b"{not json".as_slice(),
            b"[]".as_slice(),
            br#"{"auto_start_scripts":"samples/Chat Commands.pluto"}"#.as_slice(),
            br#"{"auto_start_scripts":["samples/Chat Commands.pluto",7]}"#.as_slice(),
            br#"{"auto_start_scripts":["../escape.lua"]}"#.as_slice(),
        ] {
            fs::write(&config_path, malformed).unwrap();
            let read_error = get_instance_mods_in_root(&root, "44.1.4.1").unwrap_err();
            assert_eq!(read_error.code, "mod_client_config_invalid");
            let toggle_error = set_built_in_script_auto_start_in_root(
                &root,
                "44.1.4.1",
                "Chat Commands.pluto",
                false,
            )
            .unwrap_err();
            assert_eq!(toggle_error.code, "mod_client_config_invalid");
            assert_eq!(fs::read(&config_path).unwrap(), malformed);
        }
    }

    #[test]
    fn built_in_auto_start_rolls_back_client_config_when_readback_fails() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        write_built_in_sample(&instance, "Chat Commands.pluto", b"stock chat");
        let config_path = instance.join("OpenWF").join("Client Config.json");
        let original = b"{\n  \"keep\": true,\n  \"auto_start_scripts\": [\"samples/Chat Commands.pluto\", \"My Manual.lua\"]\n}\n";
        fs::write(&config_path, original).unwrap();
        let failure = |_: &Path, _: &str| -> Result<InstanceModsView, SessionCommandError> {
            Err(mod_error(
                "mod_test_readback_failed",
                "Simulated readback failure after the config write.",
                true,
            ))
        };
        let error = set_built_in_script_auto_start_in_root_with_readback(
            &root,
            "44.1.4.1",
            "Chat Commands.pluto",
            false,
            failure,
        )
        .unwrap_err();
        assert_eq!(error.code, "mod_test_readback_failed");
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("restored automatically"))
        );
        assert_eq!(fs::read(&config_path).unwrap(), original);
        let restored = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert!(restored.built_in_scripts[0].auto_start);

        // If no config file existed before the toggle, rollback removes the
        // newly created file instead of leaving an empty settings document.
        let fresh = make_instance(&root, "41.0.7", "41.0.7", Some("wtsapi32.dll"));
        write_built_in_sample(&fresh, "Chat Commands.pluto", b"stock chat");
        let fresh_config = fresh.join("OpenWF").join("Client Config.json");
        let error = set_built_in_script_auto_start_in_root_with_readback(
            &root,
            "41.0.7",
            "Chat Commands.pluto",
            false,
            |_: &Path, _: &str| {
                Err(mod_error(
                    "mod_test_readback_failed",
                    "Simulated readback failure after the config write.",
                    true,
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "mod_test_readback_failed");
        assert!(!fresh_config.exists());
        let restored = get_instance_mods_in_root(&root, "41.0.7").unwrap();
        assert!(restored.built_in_scripts[0].auto_start);
    }

    #[test]
    fn built_in_auto_start_refuses_legacy_and_32bit_13_1_1_builds() {
        let (_temp, root) = test_root();
        for (instance_id, version, dll) in [
            ("legacy-u7", "7.10.0", "dwmapi.dll"),
            ("user-13.1.1", "13.1.1", "dwmapi.dll"),
            ("legacy-13-shim", "13.1.1", "version.dll"),
        ] {
            let instance = make_instance(&root, instance_id, version, Some(dll));
            write_built_in_sample(&instance, "Chat Commands.pluto", b"stock chat");
            let config_path = instance.join("OpenWF").join("Client Config.json");
            let original = br#"{"keep":true,"auto_start_scripts":["samples/Chat Commands.pluto"]}"#;
            fs::write(&config_path, original).unwrap();
            let view = get_instance_mods_in_root(&root, instance_id).unwrap();
            assert!(!view.modern_bootstrapper, "{instance_id}");
            assert!(
                view.advisories
                    .iter()
                    .any(|advisory| advisory.severity == ModAdvisorySeverity::Block),
                "{instance_id}"
            );
            let error = set_built_in_script_auto_start_in_root(
                &root,
                instance_id,
                "Chat Commands.pluto",
                false,
            )
            .unwrap_err();
            assert_eq!(error.code, "mods_incompatible", "{instance_id}");
            if version == "13.1.1" {
                assert!(error.message.contains("13.1.1"));
            }
            assert_eq!(fs::read(&config_path).unwrap(), original, "{instance_id}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn built_in_scripts_skip_and_refuse_reparse_sample_entries_and_linked_folders() {
        let (temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        let samples = built_in_samples_dir(&instance);
        write_built_in_sample(&instance, "Chat Commands.pluto", b"real stock chat");
        let outside = temp.path().join("outside-built-in-samples");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("Outside.pluto"), b"outside sample bytes").unwrap();
        let linked_sample = samples.join("Linked.pluto");
        make_junction(&linked_sample, &outside);
        let config_path = instance.join("OpenWF").join("Client Config.json");
        let original = br#"{"keep":true,"auto_start_scripts":[]}"#;
        fs::write(&config_path, original).unwrap();

        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(view.built_in_scripts.len(), 1);
        assert_eq!(view.built_in_scripts[0].file_name, "Chat Commands.pluto");
        let error = set_built_in_script_auto_start_in_root(&root, "44.1.4.1", "Linked.pluto", true)
            .unwrap_err();
        assert_eq!(error.code, "mod_reparse_point");
        assert_eq!(fs::read(&config_path).unwrap(), original);
        assert_eq!(
            fs::read(outside.join("Outside.pluto")).unwrap(),
            b"outside sample bytes"
        );

        let linked_instance = make_instance(&root, "41.0.7", "41.0.7", Some("wtsapi32.dll"));
        let linked_samples = built_in_samples_dir(&linked_instance);
        fs::create_dir_all(linked_samples.parent().unwrap()).unwrap();
        make_junction(&linked_samples, &outside);
        let read_error = get_instance_mods_in_root(&root, "41.0.7").unwrap_err();
        assert_eq!(read_error.code, "mod_reparse_point");
        let toggle_error =
            set_built_in_script_auto_start_in_root(&root, "41.0.7", "Outside.pluto", true)
                .unwrap_err();
        assert_eq!(toggle_error.code, "mod_reparse_point");
        assert!(!linked_instance.join("OpenWF/Client Config.json").exists());
        fs::remove_dir(&linked_sample).unwrap();
        fs::remove_dir(&linked_samples).unwrap();
    }

    #[test]
    fn built_in_auto_start_matches_backslash_and_ascii_case_variants() {
        let (_temp, root) = test_root();
        let instance = make_instance(&root, "44.1.4.1", "44.1.4.1", Some("dwmapi.dll"));
        write_built_in_sample(&instance, "Chat Commands.pluto", b"stock chat");
        let config_path = instance.join("OpenWF").join("Client Config.json");
        fs::write(
            &config_path,
            br#"{"keep":true,"auto_start_scripts":["samples\\chat commands.pluto","Manual.lua"]}"#,
        )
        .unwrap();
        let view = get_instance_mods_in_root(&root, "44.1.4.1").unwrap();
        assert_eq!(view.built_in_scripts.len(), 1);
        assert!(
            view.built_in_scripts[0].auto_start,
            "backslash and ASCII-case variants must match the built-in sample"
        );

        set_built_in_script_auto_start_in_root(&root, "44.1.4.1", "Chat Commands.pluto", false)
            .expect("disabling the equivalent entry succeeds");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            saved["auto_start_scripts"],
            serde_json::json!(["Manual.lua"])
        );
        assert_eq!(saved["keep"], true);

        set_built_in_script_auto_start_in_root(&root, "44.1.4.1", "Chat Commands.pluto", true)
            .expect("enabling adds the canonical path");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(
            saved["auto_start_scripts"],
            serde_json::json!(["Manual.lua", "samples/Chat Commands.pluto"])
        );
    }
}
