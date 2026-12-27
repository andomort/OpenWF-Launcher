//! Player-data version guard and restorable SNS snapshots.
//!
//! SNS owns one active database for every game version. This module records
//! the newest version that started against the active database and manages
//! independent saved copies with their own version history. Restoring a saved
//! copy creates a new active working tree; the saved copy itself is unchanged.
//! No snapshot is created automatically on an ordinary version switch.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::server_data::server_data_root;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};

const SCHEMA_VERSION: u32 = 1;
const SNAPSHOT_SCHEMA_VERSION: u32 = 1;
pub const BACKUP_AND_CONTINUE: &str = "backupAndContinue";
pub const CONTINUE_WITHOUT_BACKUP: &str = "continueWithoutBackup";
const MAX_NAME_CHARS: usize = 96;
const PLAYER_DATA_COPY_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DATABASE_SCAN_DEPTH: usize = 4;
const MAX_DATABASE_SCAN_ENTRIES: usize = 20_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerDataError {
    pub code: &'static str,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

impl PlayerDataError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
            retryable,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PlayerDataUsage {
    schema_version: u32,
    newest_version: String,
    last_version: String,
    updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlayerDataUsageView {
    pub newest_version: String,
    pub last_version: String,
    pub last_used_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedPlayerData {
    pub id: String,
    pub name: String,
    pub newest_version: Option<String>,
    pub last_version: Option<String>,
    pub last_used_at_ms: Option<u64>,
    pub created_at_ms: u64,
    pub kind: String,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SnapshotMetadata {
    schema_version: u32,
    #[serde(flatten)]
    info: SavedPlayerData,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerDataStatus {
    pub active: Option<PlayerDataUsageView>,
    pub saved: Vec<SavedPlayerData>,
    /// Non-fatal problems in individual saved snapshot folders. Other valid
    /// backups remain available even when one entry is malformed.
    pub warnings: Vec<String>,
}

pub type BackupReceipt = SavedPlayerData;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReceipt {
    pub restored: SavedPlayerData,
    pub preserved: Option<SavedPlayerData>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreshReceipt {
    pub preserved: Option<SavedPlayerData>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashPlayerDataReceipt {
    pub trashed: SavedPlayerData,
    /// Directory that was permanently deleted.
    pub removed_from: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VersionRelation {
    FirstUse,
    Same,
    Upgrade,
    Downgrade,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchCompatibility {
    pub version: String,
    pub newest_version: Option<String>,
    pub last_version: Option<String>,
    pub relation: VersionRelation,
}

fn state_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).player_data_usage_file()
}

fn snapshots_root(root: &Path) -> PathBuf {
    LauncherLayout::new(root)
        .server_backups_dir()
        .join("player-data")
}

fn metadata_path(root: &Path, id: &str) -> PathBuf {
    snapshots_root(root).join(id).join("backup.json")
}

fn snapshot_data_path(root: &Path, id: &str) -> PathBuf {
    snapshots_root(root).join(id).join("data")
}

fn parse_version(version: &str) -> Option<Vec<u64>> {
    if version.is_empty() || version.len() > 64 {
        return None;
    }
    let parts = version
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                None
            } else {
                part.parse::<u64>().ok()
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then_some(parts)
}

fn compare_parsed(left: &[u64], right: &[u64]) -> Ordering {
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

pub fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    Some(compare_parsed(
        &parse_version(left)?,
        &parse_version(right)?,
    ))
}

fn invalid_version(version: &str) -> PlayerDataError {
    PlayerDataError::new(
        "player_data_version_invalid",
        format!("Player-data protection could not compare version identifier {version}."),
        false,
    )
}

fn invalid_state(path: &Path, reason: impl Into<String>) -> PlayerDataError {
    PlayerDataError::new(
        "player_data_state_invalid",
        "The player-data version record is invalid. It was not reset automatically because that could hide a downgrade.",
        false,
    )
    .with_detail(format!("{}: {}", path.display(), reason.into()))
}

fn load_usage(root: &Path) -> Result<Option<PlayerDataUsage>, PlayerDataError> {
    let path = state_path(root);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PlayerDataError::new(
                "player_data_state_read_failed",
                format!("The player-data version record could not be read: {error}"),
                true,
            )
            .with_detail(path.display().to_string()));
        }
    };
    let usage: PlayerDataUsage =
        serde_json::from_str(&text).map_err(|error| invalid_state(&path, error.to_string()))?;
    if usage.schema_version != SCHEMA_VERSION {
        return Err(invalid_state(
            &path,
            format!("unsupported schema {}", usage.schema_version),
        ));
    }
    if parse_version(&usage.newest_version).is_none()
        || parse_version(&usage.last_version).is_none()
    {
        return Err(invalid_state(&path, "version identifier is not numeric"));
    }
    if compare_versions(&usage.last_version, &usage.newest_version) == Some(Ordering::Greater) {
        return Err(invalid_state(
            &path,
            "last version is newer than the recorded newest version",
        ));
    }
    Ok(Some(usage))
}

fn save_usage(root: &Path, usage: &PlayerDataUsage) -> Result<(), PlayerDataError> {
    let path = state_path(root);
    let parent = path.parent().ok_or_else(|| {
        PlayerDataError::new(
            "player_data_state_write_failed",
            "The player-data version record has no parent folder.",
            false,
        )
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        PlayerDataError::new(
            "player_data_state_write_failed",
            format!("Could not create the launcher state folder: {error}"),
            true,
        )
        .with_detail(parent.display().to_string())
    })?;
    let mut json = serde_json::to_vec_pretty(usage).map_err(|error| {
        PlayerDataError::new(
            "player_data_state_write_failed",
            format!("Could not serialize the player-data version record: {error}"),
            false,
        )
    })?;
    json.push(b'\n');
    crate::file_ops::atomic_write(&path, &json).map_err(|error| {
        PlayerDataError::new(
            "player_data_state_write_failed",
            format!("Could not save the player-data version record: {error}"),
            true,
        )
        .with_detail(path.display().to_string())
    })
}

fn reset_usage(root: &Path) -> Result<(), PlayerDataError> {
    let path = state_path(root);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlayerDataError::new(
            "player_data_state_write_failed",
            format!("Could not reset the player-data version record: {error}"),
            true,
        )
        .with_detail(path.display().to_string())),
    }
}

fn compatibility_from(
    version: &str,
    usage: Option<&PlayerDataUsage>,
) -> Result<LaunchCompatibility, PlayerDataError> {
    let target = parse_version(version).ok_or_else(|| invalid_version(version))?;
    let relation = match usage {
        None => VersionRelation::FirstUse,
        Some(saved) => {
            let newest = parse_version(&saved.newest_version)
                .ok_or_else(|| invalid_version(&saved.newest_version))?;
            match compare_parsed(&target, &newest) {
                Ordering::Less => VersionRelation::Downgrade,
                Ordering::Equal => VersionRelation::Same,
                Ordering::Greater => VersionRelation::Upgrade,
            }
        }
    };
    Ok(LaunchCompatibility {
        version: version.to_owned(),
        newest_version: usage.map(|saved| saved.newest_version.clone()),
        last_version: usage.map(|saved| saved.last_version.clone()),
        relation,
    })
}

pub fn get_compatibility(
    root: &Path,
    version: &str,
) -> Result<LaunchCompatibility, PlayerDataError> {
    let usage = load_usage(root)?;
    compatibility_from(version, usage.as_ref())
}

#[tauri::command]
pub fn get_player_data_compatibility(
    version: String,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LaunchCompatibility, PlayerDataError> {
    get_compatibility(&paths.root(), &version)
}

/// Record a version only after its launcher session successfully started.
/// The newest marker is monotonic; switching back changes only `last_version`.
pub(crate) fn record_successful_launch(
    root: &Path,
    version: &str,
) -> Result<PlayerDataUsage, PlayerDataError> {
    if parse_version(version).is_none() {
        return Err(invalid_version(version));
    }
    let previous = load_usage(root)?;
    let (newest_version, last_version) = match previous.as_ref() {
        None => (version.to_owned(), version.to_owned()),
        Some(saved) => {
            let newest =
                if compare_versions(version, &saved.newest_version) == Some(Ordering::Greater) {
                    version.to_owned()
                } else {
                    saved.newest_version.clone()
                };
            (newest, version.to_owned())
        }
    };
    let timestamp = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let usage = PlayerDataUsage {
        schema_version: SCHEMA_VERSION,
        newest_version,
        last_version,
        updated_at_ms: timestamp,
    };
    save_usage(root, &usage)?;
    Ok(usage)
}

#[tauri::command]
pub async fn get_player_data_status(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<PlayerDataStatus, PlayerDataError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || player_data_status_for_root(&root))
        .await
        .map_err(|error| {
            PlayerDataError::new(
                "player_data_status_failed",
                format!("The saved player-data scan stopped unexpectedly: {error}"),
                true,
            )
        })?
}

fn player_data_status_for_root(root: &Path) -> Result<PlayerDataStatus, PlayerDataError> {
    let active = load_usage(root)?.map(|usage| PlayerDataUsageView {
        newest_version: usage.newest_version,
        last_version: usage.last_version,
        last_used_at_ms: usage.updated_at_ms,
    });
    let listing = list_saved_reporting(root)?;
    Ok(PlayerDataStatus {
        active,
        saved: listing.saved,
        warnings: listing.warnings,
    })
}

fn copy_snapshot_tree(source: &Path, staging: &Path) -> Result<(u64, u64), String> {
    copy_snapshot_tree_skipping(source, staging, None)
}

fn copy_snapshot_tree_skipping(
    source: &Path,
    staging: &Path,
    skip_root_file: Option<&str>,
) -> Result<(u64, u64), String> {
    let mut pending = vec![(source.to_owned(), staging.to_owned(), true)];
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    while let Some((from, to, at_root)) = pending.pop() {
        let entries =
            fs::read_dir(&from).map_err(|error| format!("read {}: {error}", from.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("read entry in {}: {error}", from.display()))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(format!("refusing to copy reparse point {}", path.display()));
            }
            let target = to.join(entry.file_name());
            let kind = entry
                .file_type()
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if at_root
                && kind.is_dir()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("backups")
            {
                continue;
            }
            if at_root
                && kind.is_file()
                && skip_root_file.is_some_and(|name| entry.file_name() == name)
            {
                continue;
            }
            if kind.is_dir() {
                fs::create_dir_all(&target)
                    .map_err(|error| format!("create {}: {error}", target.display()))?;
                pending.push((path, target, false));
            } else if kind.is_file() {
                let length = metadata.len();
                let copied = fs::copy(&path, &target)
                    .map_err(|error| format!("copy {}: {error}", path.display()))?;
                if copied != length || fs::metadata(&target).map(|m| m.len()).ok() != Some(length) {
                    return Err(format!("size mismatch while copying {}", path.display()));
                }
                files += 1;
                bytes = bytes.saturating_add(length);
            } else {
                return Err(format!("unsupported entry type at {}", path.display()));
            }
        }
    }
    Ok((files, bytes))
}

fn measure_snapshot_tree(source: &Path) -> Result<(u64, u64), String> {
    let mut pending = vec![(source.to_owned(), true)];
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    while let Some((from, at_root)) = pending.pop() {
        for entry in
            fs::read_dir(&from).map_err(|error| format!("read {}: {error}", from.display()))?
        {
            let entry =
                entry.map_err(|error| format!("read entry in {}: {error}", from.display()))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(format!(
                    "refusing to measure reparse point {}",
                    path.display()
                ));
            }
            let kind = entry
                .file_type()
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if at_root
                && kind.is_dir()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("backups")
            {
                continue;
            }
            if kind.is_dir() {
                pending.push((path, false));
            } else if kind.is_file() {
                files += 1;
                bytes = bytes.saturating_add(metadata.len());
            } else {
                return Err(format!("unsupported entry type at {}", path.display()));
            }
        }
    }
    Ok((files, bytes))
}

/// Move every child entry from one directory into another. On failure the
/// already moved entries are put back. With `skip_backups_at_root` the
/// reserved `ServerData\backups` snapshot store stays in place.
fn move_directory_entries(
    from: &Path,
    to: &Path,
    skip_backups_at_root: bool,
) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|error| format!("create {}: {error}", to.display()))?;
    let entries =
        fs::read_dir(from).map_err(|error| format!("read {}: {error}", from.display()))?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("read entry in {}: {error}", from.display()))?;
        let name = entry.file_name();
        if skip_backups_at_root && name.to_string_lossy().eq_ignore_ascii_case("backups") {
            continue;
        }
        let source = entry.path();
        let target = to.join(&name);
        if let Err(error) = fs::rename(&source, &target) {
            for (original, moved_to) in moved.iter().rev() {
                let _ = fs::rename(moved_to, original);
            }
            return Err(format!(
                "move {} -> {}: {error}",
                source.display(),
                target.display()
            ));
        }
        moved.push((source, target));
    }
    Ok(())
}

fn valid_snapshot_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= 140
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.ends_with(' ')
        && !id
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
}

fn validate_snapshot_fields(info: &SavedPlayerData) -> Result<(), PlayerDataError> {
    let invalid = |reason: &str| {
        PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry is invalid and was left unchanged.",
            false,
        )
        .with_detail(format!("{}: {reason}", info.id))
    };
    if !valid_snapshot_id(&info.id) {
        return Err(invalid("invalid snapshot identifier"));
    }
    if info.name.trim().is_empty() || info.name.chars().count() > MAX_NAME_CHARS {
        return Err(invalid("invalid display name"));
    }
    match (&info.newest_version, &info.last_version) {
        (None, None) => {}
        (Some(newest), Some(last)) => {
            if parse_version(newest).is_none()
                || parse_version(last).is_none()
                || compare_versions(last, newest) == Some(Ordering::Greater)
            {
                return Err(invalid("invalid version history"));
            }
        }
        _ => return Err(invalid("incomplete version history")),
    }
    Ok(())
}

fn validate_snapshot_info(root: &Path, info: &SavedPlayerData) -> Result<(), PlayerDataError> {
    validate_snapshot_fields(info)?;
    let invalid = |reason: &str| {
        PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry is invalid and was left unchanged.",
            false,
        )
        .with_detail(format!("{}: {reason}", info.id))
    };
    let data = snapshot_data_path(root, &info.id);
    let metadata =
        fs::symlink_metadata(&data).map_err(|_| invalid("snapshot data directory is missing"))?;
    if !metadata.is_dir() || crate::file_ops::is_forbidden_link_reparse(&data, &metadata) {
        return Err(invalid("snapshot data is not a regular directory"));
    }
    Ok(())
}

fn read_metadata(root: &Path, id: &str) -> Result<Option<SavedPlayerData>, PlayerDataError> {
    let path = metadata_path(root, id);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PlayerDataError::new(
                "player_data_snapshot_invalid",
                format!("Saved player-data metadata could not be read: {error}"),
                true,
            )
            .with_detail(path.display().to_string()));
        }
    };
    let metadata: SnapshotMetadata = serde_json::from_str(&text).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry has invalid metadata and was left unchanged.",
            false,
        )
        .with_detail(format!("{}: {error}", path.display()))
    })?;
    if metadata.schema_version != SNAPSHOT_SCHEMA_VERSION {
        return Err(PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry uses an unsupported schema.",
            false,
        )
        .with_detail(path.display().to_string()));
    }
    if metadata.info.id != id {
        return Err(PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry does not match its folder.",
            false,
        )
        .with_detail(path.display().to_string()));
    }
    validate_snapshot_info(root, &metadata.info)?;
    Ok(Some(metadata.info))
}

fn write_metadata_to(folder: &Path, info: &SavedPlayerData) -> Result<(), PlayerDataError> {
    fs::create_dir_all(folder).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_failed",
            format!("The saved player-data folder could not be created: {error}"),
            true,
        )
        .with_detail(folder.display().to_string())
    })?;
    let path = folder.join("backup.json");
    let metadata = SnapshotMetadata {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        info: info.clone(),
    };
    let mut json = serde_json::to_vec_pretty(&metadata).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_failed",
            format!("Saved player-data metadata could not be serialized: {error}"),
            false,
        )
    })?;
    json.push(b'\n');
    crate::file_ops::atomic_write(&path, &json).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_failed",
            format!("Saved player-data metadata could not be finalized: {error}"),
            true,
        )
        .with_detail(path.display().to_string())
    })
}

fn legacy_id_parts(id: &str) -> Option<(&str, &str)> {
    if id.len() <= 20 {
        return None;
    }
    let (stamp, rest) = id.split_at(19);
    let label = rest.strip_prefix("-before-")?;
    if label.is_empty()
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some((stamp, label))
}

fn sanitize_folder_piece(value: &str, limit: usize) -> String {
    let mut cleaned = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        let replacement = if ch == '·' {
            '-'
        } else if ch.is_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            ' '
        } else {
            ch
        };
        if replacement.is_whitespace() {
            if !previous_space && !cleaned.is_empty() {
                cleaned.push(' ');
            }
            previous_space = true;
        } else {
            cleaned.push(replacement);
            previous_space = false;
        }
    }
    let mut shortened: String = cleaned.trim().chars().take(limit).collect();
    while shortened.starts_with('.') || shortened.starts_with(' ') {
        shortened.remove(0);
    }
    while shortened.ends_with('.') || shortened.ends_with(' ') {
        shortened.pop();
    }
    if shortened.is_empty() {
        "Backup".to_owned()
    } else {
        shortened
    }
}

fn human_snapshot_id(root: &Path, name: &str, version: Option<&str>, created_at_ms: u64) -> String {
    use chrono::TimeZone;
    let local_time = chrono::Local
        .timestamp_millis_opt(created_at_ms as i64)
        .single()
        .map(|time| time.format("%Y-%m-%d %H-%M-%S").to_string())
        .unwrap_or_else(|| created_at_ms.to_string());
    let name_part = sanitize_folder_piece(name, 72);
    let version_part = sanitize_folder_piece(version.unwrap_or("Unused player data"), 28);
    let base = format!("{name_part} - {version_part} - {local_time}");
    let parent = snapshots_root(root);
    let mut counter = 0_u32;
    loop {
        let candidate = if counter == 0 {
            base.clone()
        } else {
            format!("{base} ({})", counter + 1)
        };
        if !parent.join(&candidate).exists() {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

fn hidden_staging_folder(parent: &Path, prefix: &str) -> PathBuf {
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let mut counter = 0_u32;
    loop {
        let candidate = if counter == 0 {
            parent.join(format!(".{prefix}-{timestamp}"))
        } else {
            parent.join(format!(".{prefix}-{timestamp}-{counter}"))
        };
        if !candidate.exists() {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

/// Remove only a hidden staging directory created by this module after a
/// failed partial copy. Never called on a user-visible snapshot folder.
fn discard_staging(staging: &Path) {
    if staging.exists() {
        let _ = fs::remove_dir_all(staging);
    }
}

struct RestoreStagingGuard {
    staging: PathBuf,
    armed: bool,
}

impl RestoreStagingGuard {
    fn new(staging: &Path) -> Self {
        Self {
            staging: staging.to_path_buf(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreStagingGuard {
    fn drop(&mut self) {
        if self.armed {
            discard_staging(&self.staging);
        }
    }
}

fn read_legacy_info_file(
    path: &Path,
    id: &str,
) -> Result<Option<SavedPlayerData>, PlayerDataError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PlayerDataError::new(
                "player_data_snapshot_invalid",
                format!("Legacy backup metadata could not be read: {error}"),
                true,
            )
            .with_detail(path.display().to_string()));
        }
    };
    let metadata: SnapshotMetadata = serde_json::from_str(&text).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A legacy backup has invalid metadata and was left unchanged.",
            false,
        )
        .with_detail(format!("{}: {error}", path.display()))
    })?;
    if metadata.schema_version != SNAPSHOT_SCHEMA_VERSION || metadata.info.id != id {
        return Err(PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A legacy backup metadata file does not match its folder.",
            false,
        )
        .with_detail(path.display().to_string()));
    }
    Ok(Some(metadata.info))
}

fn read_legacy_sidecar(root: &Path, id: &str) -> Result<Option<SavedPlayerData>, PlayerDataError> {
    let path = snapshots_root(root).join(format!("{id}.json"));
    read_legacy_info_file(&path, id)
}

/// Read-only view of a pre-3ec4d48 timestamp-named backup. Listing no longer
/// renames or migrates these entries; restore copies them while leaving the
/// original legacy folder and sidecar untouched.
fn read_legacy_snapshot(
    root: &Path,
    id: &str,
    label: &str,
    usage: Option<&PlayerDataUsage>,
) -> Result<SavedPlayerData, PlayerDataError> {
    let old_path = snapshots_root(root).join(id);
    let metadata = fs::symlink_metadata(&old_path).map_err(|error| {
        PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry could not be inspected.",
            true,
        )
        .with_detail(format!("{}: {error}", old_path.display()))
    })?;
    if !metadata.is_dir() || crate::file_ops::is_forbidden_link_reparse(&old_path, &metadata) {
        return Err(PlayerDataError::new(
            "player_data_snapshot_invalid",
            "A saved player-data entry is not a regular directory.",
            false,
        )
        .with_detail(old_path.display().to_string()));
    }
    let prior = match read_legacy_sidecar(root, id)? {
        Some(info) => Some(info),
        None => read_legacy_info_file(&old_path.join("backup.json"), id)?,
    };
    let mut info = match prior {
        Some(info) => {
            validate_snapshot_fields(&info)?;
            info
        }
        None => {
            let created_at_ms = legacy_id_parts(id)
                .and_then(|(stamp, _)| {
                    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S-%3f").ok()
                })
                .map(|stamp| stamp.and_utc().timestamp_millis().max(0) as u64)
                .ok_or_else(|| {
                    PlayerDataError::new(
                        "player_data_snapshot_invalid",
                        "A legacy backup has no readable creation date.",
                        false,
                    )
                    .with_detail(id.to_owned())
                })?;
            let (files, bytes) = measure_snapshot_tree(&old_path).map_err(|error| {
                PlayerDataError::new(
                    "player_data_snapshot_invalid",
                    "A legacy backup could not be inspected.",
                    true,
                )
                .with_detail(format!("{id}: {error}"))
            })?;
            snapshot_info_from_usage(
                id.to_owned(),
                if label == "manual" {
                    "Manual backup".to_owned()
                } else {
                    format!("Before opening {label}")
                },
                "legacy",
                usage,
                files,
                bytes,
                created_at_ms,
            )
        }
    };
    info.id = id.to_owned();
    Ok(info)
}

struct SavedListing {
    saved: Vec<SavedPlayerData>,
    warnings: Vec<String>,
}

fn snapshot_warning(id: &str, error: &PlayerDataError) -> String {
    let reason = error.detail.as_deref().unwrap_or(&error.message);
    format!("Skipped backup “{id}”: {reason}")
}

fn list_saved_reporting(root: &Path) -> Result<SavedListing, PlayerDataError> {
    let parent = snapshots_root(root);
    let entries = match fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SavedListing {
                saved: Vec::new(),
                warnings: Vec::new(),
            });
        }
        Err(error) => {
            return Err(PlayerDataError::new(
                "player_data_snapshot_invalid",
                format!("Saved player data could not be listed: {error}"),
                true,
            )
            .with_detail(parent.display().to_string()));
        }
    };
    let usage = load_usage(root)?;
    let mut saved = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("Skipped an unreadable backup entry: {error}"));
                continue;
            }
        };
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                warnings.push(format!(
                    "Skipped backup “{}”: could not inspect entry: {error}",
                    entry.file_name().to_string_lossy()
                ));
                continue;
            }
        };
        if !kind.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if !valid_snapshot_id(&id) {
            if !id.starts_with('.') {
                warnings.push(format!(
                    "Skipped folder “{id}”: its name is not a valid backup identifier."
                ));
            }
            continue;
        }
        if snapshot_data_path(root, &id).is_dir() {
            match read_metadata(root, &id) {
                Ok(Some(info)) => saved.push(info),
                Ok(None) => {
                    warnings.push(format!("Skipped backup “{id}”: backup.json is missing."))
                }
                Err(error) => warnings.push(snapshot_warning(&id, &error)),
            }
        } else if let Some((_, label)) = legacy_id_parts(&id) {
            match read_legacy_snapshot(root, &id, label, usage.as_ref()) {
                Ok(info) => saved.push(info),
                Err(error) => warnings.push(snapshot_warning(&id, &error)),
            }
        } else {
            warnings.push(format!(
                "Skipped backup “{id}”: its data folder is missing."
            ));
        }
    }
    saved.sort_by(|left, right| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| right.id.cmp(&left.id))
    });
    Ok(SavedListing { saved, warnings })
}

pub fn list_saved(root: &Path) -> Result<Vec<SavedPlayerData>, PlayerDataError> {
    Ok(list_saved_reporting(root)?.saved)
}

fn validate_custom_name(name: Option<String>) -> Result<Option<String>, PlayerDataError> {
    let Some(name) = name else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_NAME_CHARS || trimmed.chars().any(char::is_control) {
        return Err(PlayerDataError::new(
            "player_data_name_invalid",
            format!("Backup names must be one line and at most {MAX_NAME_CHARS} characters."),
            false,
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn snapshot_info_from_usage(
    id: String,
    name: String,
    kind: &str,
    usage: Option<&PlayerDataUsage>,
    files: u64,
    bytes: u64,
    created_at_ms: u64,
) -> SavedPlayerData {
    SavedPlayerData {
        id,
        name,
        newest_version: usage.map(|saved| saved.newest_version.clone()),
        last_version: usage.map(|saved| saved.last_version.clone()),
        last_used_at_ms: usage.map(|saved| saved.updated_at_ms),
        created_at_ms,
        kind: kind.to_owned(),
        files,
        bytes,
    }
}

fn regular_source(path: &Path) -> Result<fs::Metadata, PlayerDataError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        PlayerDataError::new(
            "player_data_backup_failed",
            format!("SpaceNinjaServer player data could not be inspected: {error}"),
            true,
        )
        .with_detail(path.display().to_string())
    })?;
    if !metadata.is_dir() || crate::file_ops::is_forbidden_link_reparse(path, &metadata) {
        return Err(PlayerDataError::new(
            "player_data_backup_failed",
            "Player-data backup refused because OpenWF-Core\\ServerData is not a regular folder.",
            false,
        )
        .with_detail(path.display().to_string()));
    }
    Ok(metadata)
}

fn player_data_space_error(
    root: &Path,
    required_bytes: u64,
    available_bytes: u64,
    action: &str,
) -> Option<PlayerDataError> {
    if available_bytes >= required_bytes {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required to {} (the player-data copy plus {} safety headroom), but only {} is available. Free space or choose another launcher folder, then try again.",
        root.display(),
        crate::disk_space::format_gb(required_bytes),
        action,
        crate::disk_space::format_gb(PLAYER_DATA_COPY_HEADROOM_BYTES),
        crate::disk_space::format_gb(available_bytes),
    );
    let shortfall = crate::disk_space::DiskSpaceShortfall::new(
        root,
        Some(required_bytes),
        Some(available_bytes),
        None,
        message,
    );
    Some(
        PlayerDataError::new("insufficient_disk_space", shortfall.message(), true)
            .with_detail(shortfall.requirement_summary()),
    )
}

fn ensure_player_data_copy_space(
    root: &Path,
    copy_bytes: u64,
    action: &str,
) -> Result<(), PlayerDataError> {
    let required = copy_bytes.saturating_add(PLAYER_DATA_COPY_HEADROOM_BYTES);
    let available = crate::disk_space::available_bytes(root).map_err(|error| {
        PlayerDataError::new(
            "player_data_space_check_failed",
            format!(
                "OpenWF could not check free disk space in {}: {error}. Nothing was changed.",
                root.display()
            ),
            true,
        )
    })?;
    if let Some(error) = player_data_space_error(root, required, available, action) {
        return Err(error);
    }
    Ok(())
}

/// Whether ServerData holds anything besides the reserved backups directory.
fn has_active_entries(source: &Path) -> std::io::Result<bool> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case("backups")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn create_snapshot_copy(
    root: &Path,
    kind: &str,
    default_name: String,
    custom_name: Option<String>,
    usage: Option<&PlayerDataUsage>,
) -> Result<SavedPlayerData, PlayerDataError> {
    let source = server_data_root(root);
    regular_source(&source)?;
    let active_entries = has_active_entries(&source).map_err(|error| {
        PlayerDataError::new(
            "player_data_backup_failed",
            "Player data could not be inspected before backing up.",
            true,
        )
        .with_detail(format!("read {}: {error}", source.display()))
    })?;
    if !active_entries {
        return Err(PlayerDataError::new(
            "player_data_backup_failed",
            "No active player data is present to back up yet.",
            false,
        ));
    }
    let (_, source_bytes) = measure_snapshot_tree(&source).map_err(|error| {
        PlayerDataError::new(
            "player_data_backup_failed",
            "Player data could not be measured before checking free disk space.",
            true,
        )
        .with_detail(error)
    })?;
    ensure_player_data_copy_space(root, source_bytes, "back up player data")?;
    let name = validate_custom_name(custom_name)?.unwrap_or(default_name);
    let created_at_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let id = human_snapshot_id(
        root,
        &name,
        usage.map(|saved| saved.newest_version.as_str()),
        created_at_ms,
    );
    let parent = snapshots_root(root);
    fs::create_dir_all(&parent).map_err(|error| {
        PlayerDataError::new(
            "player_data_backup_failed",
            format!("The player-data backup folder could not be created: {error}"),
            true,
        )
        .with_detail(parent.display().to_string())
    })?;
    let destination = parent.join(&id);
    let staging = hidden_staging_folder(&parent, "creating");
    fs::create_dir(&staging).map_err(|error| {
        PlayerDataError::new(
            "player_data_backup_failed",
            format!("The player-data backup could not be started: {error}"),
            true,
        )
        .with_detail(staging.display().to_string())
    })?;
    let staging_data = staging.join("data");
    if let Err(error) = fs::create_dir(&staging_data) {
        discard_staging(&staging);
        return Err(PlayerDataError::new(
            "player_data_backup_failed",
            format!("The player-data backup data folder could not be started: {error}"),
            true,
        )
        .with_detail(staging_data.display().to_string()));
    }
    let (files, bytes) = match copy_snapshot_tree(&source, &staging_data) {
        Ok(totals) => totals,
        Err(error) => {
            discard_staging(&staging);
            return Err(PlayerDataError::new(
                "player_data_backup_failed",
                "The backup could not be completed. OpenWF was not started.",
                true,
            )
            .with_detail(format!("{}: {error}", staging_data.display())));
        }
    };
    let info = snapshot_info_from_usage(id, name, kind, usage, files, bytes, created_at_ms);
    if let Err(error) = write_metadata_to(&staging, &info) {
        discard_staging(&staging);
        return Err(error);
    }
    if let Err(error) = fs::rename(&staging, &destination) {
        discard_staging(&staging);
        return Err(PlayerDataError::new(
            "player_data_backup_failed",
            "The completed backup could not be finalized. OpenWF was not started.",
            true,
        )
        .with_detail(format!(
            "{} -> {}: {error}",
            staging.display(),
            destination.display()
        )));
    }
    Ok(info)
}

/// Move the active OpenWF-Core\ServerData tree into the saved area without copying it.
/// Used only immediately before an explicit restore or fresh-data operation.
fn preserve_active_by_move(
    root: &Path,
    kind: &str,
    default_name: &str,
    usage: Option<&PlayerDataUsage>,
) -> Result<Option<SavedPlayerData>, PlayerDataError> {
    let source = server_data_root(root);
    if !source.exists() {
        return Ok(None);
    }
    regular_source(&source)?;
    let active_entries = has_active_entries(&source).map_err(|error| {
        PlayerDataError::new(
            "player_data_preserve_failed",
            "Current player data could not be inspected before replacement.",
            true,
        )
        .with_detail(format!("read {}: {error}", source.display()))
    })?;
    if !active_entries {
        return Ok(None);
    }
    let parent = snapshots_root(root);
    fs::create_dir_all(&parent).map_err(|error| {
        PlayerDataError::new(
            "player_data_preserve_failed",
            format!("The saved player-data folder could not be created: {error}"),
            true,
        )
        .with_detail(parent.display().to_string())
    })?;
    let created_at_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let id = human_snapshot_id(
        root,
        default_name,
        usage.map(|saved| saved.newest_version.as_str()),
        created_at_ms,
    );
    let destination = parent.join(&id);
    let (files, bytes) = measure_snapshot_tree(&source).map_err(|error| {
        PlayerDataError::new(
            "player_data_preserve_failed",
            "Current player data could not be preserved before replacement.",
            true,
        )
        .with_detail(error)
    })?;
    let staging = hidden_staging_folder(&parent, "preserving");
    fs::create_dir(&staging).map_err(|error| {
        PlayerDataError::new(
            "player_data_preserve_failed",
            format!("The saved player-data folder could not be prepared: {error}"),
            true,
        )
        .with_detail(staging.display().to_string())
    })?;
    let info = snapshot_info_from_usage(
        id,
        default_name.to_owned(),
        kind,
        usage,
        files,
        bytes,
        created_at_ms,
    );
    if let Err(error) = write_metadata_to(&staging, &info) {
        discard_staging(&staging);
        return Err(error);
    }
    let moved_data = staging.join("data");
    if let Err(error) = move_directory_entries(&source, &moved_data, true) {
        discard_staging(&staging);
        return Err(PlayerDataError::new(
            "player_data_preserve_failed",
            "Current player data could not be preserved before replacement. Nothing was replaced.",
            true,
        )
        .with_detail(format!(
            "{} -> {}: {error}",
            source.display(),
            moved_data.display()
        )));
    }
    if let Err(error) = fs::rename(&staging, &destination) {
        let rollback = move_directory_entries(&moved_data, &source, false);
        if rollback.is_ok() {
            discard_staging(&staging);
        }
        return Err(PlayerDataError::new(
            "player_data_preserve_failed",
            "Current player data could not be moved into its readable backup folder.",
            true,
        )
        .with_detail(format!(
            "{} -> {}: {error}; rollback: {rollback:?}",
            staging.display(),
            destination.display()
        )));
    }
    Ok(Some(info))
}

fn rollback_preserved(root: &Path, preserved: &SavedPlayerData) -> Result<(), String> {
    let saved = snapshots_root(root).join(&preserved.id);
    let saved_data = saved.join("data");
    let active = server_data_root(root);
    move_directory_entries(&saved_data, &active, false)?;
    let _ = fs::remove_dir(&saved_data);
    fs::remove_file(saved.join("backup.json"))
        .map_err(|error| format!("remove preserved metadata: {error}"))?;
    match fs::remove_dir(&saved) {
        Ok(()) => Ok(()),
        Err(error) => Err(format!("remove empty preserved folder: {error}")),
    }
}

fn write_usage_for_snapshot(
    root: &Path,
    snapshot: &SavedPlayerData,
) -> Result<(), PlayerDataError> {
    match (&snapshot.newest_version, &snapshot.last_version) {
        (Some(newest), Some(last)) => save_usage(
            root,
            &PlayerDataUsage {
                schema_version: SCHEMA_VERSION,
                newest_version: newest.clone(),
                last_version: last.clone(),
                updated_at_ms: snapshot.last_used_at_ms.unwrap_or(snapshot.created_at_ms),
            },
        ),
        _ => reset_usage(root),
    }
}

fn restore_previous_usage(
    root: &Path,
    previous: Option<&PlayerDataUsage>,
) -> Result<(), PlayerDataError> {
    match previous {
        Some(usage) => save_usage(root, usage),
        None => reset_usage(root),
    }
}

/// Copy an immutable saved snapshot into a new active working tree, while
/// moving the previously active tree into saved player data.
pub fn restore_snapshot(root: &Path, snapshot_id: &str) -> Result<RestoreReceipt, PlayerDataError> {
    if !valid_snapshot_id(snapshot_id) {
        return Err(PlayerDataError::new(
            "player_data_snapshot_not_found",
            "That saved player-data backup was not found.",
            false,
        ));
    }
    let saved = list_saved_reporting(root)?.saved;
    let snapshot = saved
        .into_iter()
        .find(|item| item.id == snapshot_id)
        .ok_or_else(|| {
            PlayerDataError::new(
                "player_data_snapshot_not_found",
                "That saved player-data backup was not found.",
                false,
            )
        })?;
    let structured_source = snapshot_data_path(root, &snapshot.id);
    let (source, skip_root_backup) = if structured_source.is_dir() {
        (structured_source, None)
    } else {
        (snapshots_root(root).join(&snapshot.id), Some("backup.json"))
    };
    ensure_player_data_copy_space(root, snapshot.bytes, "restore player data")?;
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let staging = LauncherLayout::new(root)
        .core_dir()
        .join(format!(".ServerData.restore-{timestamp}.partial"));
    if staging.exists() {
        return Err(PlayerDataError::new(
            "player_data_restore_failed",
            "A previous player-data restore staging folder is in the way.",
            true,
        )
        .with_detail(staging.display().to_string()));
    }
    fs::create_dir(&staging).map_err(|error| {
        PlayerDataError::new(
            "player_data_restore_failed",
            format!("The restored player-data copy could not be prepared: {error}"),
            true,
        )
        .with_detail(staging.display().to_string())
    })?;
    let mut staging_guard = RestoreStagingGuard::new(&staging);
    let copy_result = copy_snapshot_tree_skipping(&source, &staging, skip_root_backup);
    let (files, bytes) = match copy_result {
        Ok(totals) => totals,
        Err(error) => {
            discard_staging(&staging);
            return Err(PlayerDataError::new(
                "player_data_restore_failed",
                "The saved player data could not be copied. The active data was not changed.",
                true,
            )
            .with_detail(format!("{}: {error}", staging.display())));
        }
    };
    if files != snapshot.files || bytes != snapshot.bytes {
        discard_staging(&staging);
        return Err(PlayerDataError::new(
            "player_data_restore_failed",
            "The saved player data does not match its recorded contents. The active data was not changed.",
            false,
        )
        .with_detail(format!(
            "{}: expected {} files / {} bytes, copied {} files / {} bytes",
            snapshot.id, snapshot.files, snapshot.bytes, files, bytes
        )));
    }

    let previous_usage = load_usage(root)?;
    let preserved = preserve_active_by_move(
        root,
        "before_restore",
        "Before restore",
        previous_usage.as_ref(),
    )?;
    let active = server_data_root(root);
    if let Err(error) = move_directory_entries(&staging, &active, false) {
        let rollback = preserved
            .as_ref()
            .map(|item| rollback_preserved(root, item))
            .unwrap_or(Ok(()));
        if rollback.is_ok() {
            discard_staging(&staging);
        } else {
            staging_guard.disarm();
        }
        return Err(PlayerDataError::new(
            "player_data_restore_failed",
            "The restored player-data folder could not be activated.",
            true,
        )
        .with_detail(format!(
            "{} -> {}: {error}; rollback: {rollback:?}",
            staging.display(),
            active.display()
        )));
    }
    let _ = fs::remove_dir(&staging);
    if let Err(error) = write_usage_for_snapshot(root, &snapshot) {
        let rollback_active = move_directory_entries(&active, &staging, true);
        let rollback_saved = preserved
            .as_ref()
            .map(|item| rollback_preserved(root, item))
            .unwrap_or(Ok(()));
        let rollback_state = restore_previous_usage(root, previous_usage.as_ref());
        let rollback_complete =
            rollback_active.is_ok() && rollback_saved.is_ok() && rollback_state.is_ok();
        if rollback_complete {
            discard_staging(&staging);
        } else {
            staging_guard.disarm();
        }
        return Err(PlayerDataError::new(
            "player_data_restore_failed",
            "The restored player data was copied but its version history could not be activated. The previous active data was put back.",
            true,
        )
        .with_detail(format!(
            "{error:?}; directory rollback: {rollback_active:?}; saved rollback: {rollback_saved:?}; state rollback: {rollback_state:?}"
        )));
    }
    staging_guard.disarm();
    Ok(RestoreReceipt {
        restored: snapshot,
        preserved,
    })
}

/// Permanently delete one validated saved snapshot folder directly from
/// `<launcher-root>\OpenWF-Core\ServerData\backups\player-data\<id>`. The active working tree and
/// other backups are never touched.
pub fn delete_snapshot(
    root: &Path,
    snapshot_id: &str,
) -> Result<TrashPlayerDataReceipt, PlayerDataError> {
    if !valid_snapshot_id(snapshot_id) {
        return Err(PlayerDataError::new(
            "player_data_snapshot_not_found",
            "That saved player-data backup was not found.",
            false,
        ));
    }
    let snapshot = list_saved_reporting(root)?
        .saved
        .into_iter()
        .find(|item| item.id == snapshot_id)
        .ok_or_else(|| {
            PlayerDataError::new(
                "player_data_snapshot_not_found",
                "That saved player-data backup was not found.",
                false,
            )
        })?;
    let parent = snapshots_root(root);
    let candidate = parent.join(&snapshot.id);
    let metadata = fs::symlink_metadata(&candidate).map_err(|error| {
        PlayerDataError::new(
            "player_data_delete_failed",
            "The saved backup folder could not be inspected before deleting it.",
            true,
        )
        .with_detail(format!("{}: {error}", candidate.display()))
    })?;
    if !metadata.is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata)
        || candidate.parent() != Some(parent.as_path())
    {
        return Err(PlayerDataError::new(
            "player_data_delete_failed",
            "The saved backup is not a regular snapshot folder and was left unchanged.",
            false,
        )
        .with_detail(candidate.display().to_string()));
    }
    fs::remove_dir_all(&candidate).map_err(|error| {
        PlayerDataError::new(
            "player_data_delete_failed",
            format!("The saved backup could not be permanently deleted: {error}"),
            true,
        )
        .with_detail(candidate.display().to_string())
    })?;
    let sidecar = parent.join(format!("{}.json", snapshot.id));
    if let Ok(metadata) = fs::symlink_metadata(&sidecar)
        && metadata.file_type().is_file()
        && !crate::file_ops::is_forbidden_link_reparse(&sidecar, &metadata)
        && let Err(error) = fs::remove_file(&sidecar)
    {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "player_data.legacy_sidecar_cleanup_failed",
            &[
                ("path", sidecar.to_string_lossy().as_ref()),
                ("error", detail.as_str()),
            ],
        );
    }
    Ok(TrashPlayerDataReceipt {
        trashed: snapshot,
        removed_from: candidate.to_string_lossy().into_owned(),
    })
}

/// Preserve the active data by move, then clear active version history so the
/// next SNS launch creates a genuinely fresh database.
pub fn start_fresh(root: &Path) -> Result<FreshReceipt, PlayerDataError> {
    let previous_usage = load_usage(root)?;
    let active = server_data_root(root);
    if active.exists() {
        regular_source(&active)?;
        let (_, active_bytes) = measure_snapshot_tree(&active).map_err(|error| {
            PlayerDataError::new(
                "player_data_fresh_failed",
                "Active player data could not be measured before checking free disk space.",
                true,
            )
            .with_detail(error)
        })?;
        ensure_player_data_copy_space(root, active_bytes, "start fresh player data")?;
    }
    let preserved = preserve_active_by_move(
        root,
        "before_fresh",
        "Before starting fresh",
        previous_usage.as_ref(),
    )?;
    if let Err(error) = reset_usage(root) {
        let rollback = preserved
            .as_ref()
            .map(|item| rollback_preserved(root, item))
            .unwrap_or(Ok(()));
        return Err(PlayerDataError::new(
            "player_data_fresh_failed",
            "Fresh player data could not be prepared. The previous active data was put back.",
            true,
        )
        .with_detail(format!("{error:?}; rollback: {rollback:?}")));
    }
    Ok(FreshReceipt { preserved })
}

/// Explicit manual snapshot. The display name is optional; no backup runs
/// automatically from this command.
pub fn backup_snapshot(
    root: &Path,
    requested_name: Option<String>,
) -> Result<SavedPlayerData, PlayerDataError> {
    let usage = load_usage(root)?;
    let default_name = match usage.as_ref() {
        Some(saved) => format!("Player data · {}", saved.newest_version),
        None => "Unused player data".to_owned(),
    };
    create_snapshot_copy(root, "manual", default_name, requested_name, usage.as_ref())
}

/// Decide whether a launch may proceed and perform a backup only when the
/// caller explicitly chose that option for a downgrade.
pub fn authorize_launch(
    root: &Path,
    version: &str,
    choice: Option<&str>,
) -> Result<Option<BackupReceipt>, PlayerDataError> {
    let compatibility = get_compatibility(root, version)?;
    if compatibility.relation != VersionRelation::Downgrade {
        return Ok(None);
    }
    let newest = compatibility.newest_version.as_deref().unwrap_or("newer");
    match choice {
        None => Err(PlayerDataError::new(
            "player_data_downgrade_required",
            format!(
                "Player data has been used with version {newest}. Confirm how to open the older version {version}."
            ),
            false,
        )),
        Some(BACKUP_AND_CONTINUE) => {
            let usage = load_usage(root)?;
            create_snapshot_copy(
                root,
                "downgrade",
                format!("Before opening {version}"),
                None,
                usage.as_ref(),
            )
            .map(Some)
        }
        Some(CONTINUE_WITHOUT_BACKUP) => Ok(None),
        Some(_) => Err(PlayerDataError::new(
            "player_data_choice_invalid",
            "The player-data choice was not recognized. OpenWF was not started.",
            false,
        )),
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExistingDatabaseCandidate {
    pub source_dir: String,
    pub relative_label: String,
    pub size_bytes: u64,
    pub modified_at_ms: u64,
}

fn database_import_error(
    code: &'static str,
    message: impl Into<String>,
    retryable: bool,
) -> PlayerDataError {
    PlayerDataError::new(code, message, retryable)
}

fn active_database_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).server_database_dir()
}

fn is_mongodb_database_directory(path: &Path) -> Result<bool, String> {
    let entries =
        fs::read_dir(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read entry in {}: {error}", path.display()))?;
        let entry_path = entry.path();
        let metadata = fs::symlink_metadata(&entry_path)
            .map_err(|error| format!("inspect {}: {error}", entry_path.display()))?;
        if crate::file_ops::is_forbidden_link_reparse(&entry_path, &metadata) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name == "wiredtiger"
            || name == "storage.bson"
            || (metadata.file_type().is_file() && name.ends_with(".wt"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn system_time_to_unix_ms(value: SystemTime) -> u64 {
    value
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn measure_database_directory(
    folder: &Path,
    relative_label: &str,
) -> Result<ExistingDatabaseCandidate, PlayerDataError> {
    let root_metadata = fs::symlink_metadata(folder).map_err(|error| {
        database_import_error(
            "player_data_import_source_invalid",
            format!("The selected database folder could not be inspected: {error}"),
            false,
        )
        .with_detail(folder.display().to_string())
    })?;
    let mut modified_at_ms = root_metadata
        .modified()
        .map(system_time_to_unix_ms)
        .unwrap_or(0);
    let mut size_bytes = 0_u64;
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            database_import_error(
                "player_data_import_source_unreadable",
                format!("Could not read the database folder: {error}"),
                false,
            )
            .with_detail(directory.display().to_string())
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                database_import_error(
                    "player_data_import_source_unreadable",
                    format!("Could not read a database folder entry: {error}"),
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
            if let Ok(modified) = metadata.modified() {
                modified_at_ms = modified_at_ms.max(system_time_to_unix_ms(modified));
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                size_bytes = size_bytes.saturating_add(metadata.len());
            }
        }
    }
    Ok(ExistingDatabaseCandidate {
        source_dir: folder.to_string_lossy().into_owned(),
        relative_label: relative_label.to_owned(),
        size_bytes,
        modified_at_ms,
    })
}

fn path_key_is_same_or_descendant(candidate: &str, ancestor: &str) -> bool {
    if candidate == ancestor {
        return true;
    }
    let prefix = if ancestor.ends_with('\\') {
        ancestor.to_owned()
    } else {
        format!("{ancestor}\\")
    };
    candidate.starts_with(&prefix)
}

fn database_path_conflict(launcher_root: &Path, folder_path: &Path) -> Option<&'static str> {
    let source_key = crate::user_install_import::path_for_compare(folder_path);
    let active_key =
        crate::user_install_import::path_for_compare(&active_database_path(launcher_root));
    let server_data_key =
        crate::user_install_import::path_for_compare(&server_data_root(launcher_root));
    for (protected_key, label) in [
        (&active_key, "OpenWF-Core\\ServerData\\database"),
        (&server_data_key, "OpenWF-Core\\ServerData"),
    ] {
        if path_key_is_same_or_descendant(&source_key, protected_key)
            || path_key_is_same_or_descendant(protected_key, &source_key)
        {
            return Some(label);
        }
    }
    None
}

fn database_import_protected_error(label: &str, folder_path: &Path) -> PlayerDataError {
    database_import_error(
        "player_data_import_protected",
        format!(
            "Choose the existing database outside OpenWF's active {label} folder. A folder that contains or sits inside OpenWF's active player data cannot be imported."
        ),
        false,
    )
    .with_detail(folder_path.display().to_string())
}

fn validate_database_source_root(
    launcher_root: &Path,
    folder_path: &Path,
) -> Result<(), PlayerDataError> {
    let source_text = folder_path.to_string_lossy();
    if source_text.is_empty()
        || source_text.contains('\0')
        || source_text.chars().any(char::is_control)
        || !folder_path.is_absolute()
    {
        return Err(database_import_error(
            "player_data_import_source_invalid",
            "Choose an absolute existing SpaceNinjaServer database folder.",
            false,
        ));
    }
    let metadata = fs::symlink_metadata(folder_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            database_import_error(
                "player_data_import_source_missing",
                "The selected database folder no longer exists.",
                false,
            )
        } else {
            database_import_error(
                "player_data_import_source_invalid",
                format!("The selected database folder could not be inspected: {error}"),
                false,
            )
        }
    })?;
    if crate::file_ops::is_forbidden_link_reparse(folder_path, &metadata) {
        return Err(database_import_error(
            "player_data_import_reparse",
            "The selected database folder is a shortcut, junction, symlink, or other reparse point. Choose the real folder.",
            false,
        )
        .with_detail(folder_path.display().to_string()));
    }
    if !metadata.file_type().is_dir() {
        return Err(database_import_error(
            "player_data_import_source_invalid",
            "Choose an existing SpaceNinjaServer database folder, not a file.",
            false,
        ));
    }
    if let Some(label) = database_path_conflict(launcher_root, folder_path) {
        return Err(database_import_protected_error(label, folder_path));
    }
    Ok(())
}

fn find_existing_database_candidates(
    launcher_root: &Path,
    picked_folder: &Path,
) -> Result<Vec<(PathBuf, String)>, PlayerDataError> {
    if let Some(label) = database_path_conflict(launcher_root, picked_folder) {
        return Err(database_import_protected_error(label, picked_folder));
    }
    let direct_marker = is_mongodb_database_directory(picked_folder).map_err(|error| {
        database_import_error(
            "player_data_import_source_invalid",
            "The selected folder could not be read.",
            false,
        )
        .with_detail(error)
    })?;
    if direct_marker {
        return Ok(vec![(picked_folder.to_path_buf(), ".".to_owned())]);
    }
    let mut found = Vec::new();
    let mut pending = VecDeque::from([(picked_folder.to_path_buf(), 0_usize)]);
    let mut visited_entries = 0_usize;
    while let Some((directory, depth)) = pending.pop_front() {
        if depth >= MAX_DATABASE_SCAN_DEPTH {
            continue;
        }
        let entries = fs::read_dir(&directory).map_err(|error| {
            database_import_error(
                "player_data_import_source_unreadable",
                format!("Could not scan {}: {error}", directory.display()),
                false,
            )
        })?;
        let mut child_directories = Vec::new();
        for entry in entries {
            visited_entries = visited_entries.saturating_add(1);
            if visited_entries > MAX_DATABASE_SCAN_ENTRIES {
                return Err(database_import_error(
                    "player_data_import_scan_limit",
                    "That folder contains too many entries to scan safely. Choose the specific database folder instead.",
                    false,
                ));
            }
            let entry = entry.map_err(|error| {
                database_import_error(
                    "player_data_import_source_unreadable",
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
            if database_path_conflict(launcher_root, &path).is_some() {
                continue;
            }
            let marker = is_mongodb_database_directory(&path).map_err(|error| {
                database_import_error(
                    "player_data_import_source_unreadable",
                    "A nested database candidate could not be inspected.",
                    false,
                )
                .with_detail(error)
            })?;
            if marker {
                let relative = path.strip_prefix(picked_folder).unwrap_or(&path);
                let label = relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\\");
                found.push((path, label));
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
    found.sort_by(|left, right| {
        left.1
            .to_ascii_lowercase()
            .cmp(&right.1.to_ascii_lowercase())
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(found)
}

pub(crate) fn inspect_existing_database_folder_in_root(
    launcher_root: &Path,
    folder_path: &Path,
) -> Result<Vec<ExistingDatabaseCandidate>, PlayerDataError> {
    validate_database_source_root(launcher_root, folder_path)?;
    let found = find_existing_database_candidates(launcher_root, folder_path)?;
    if found.is_empty() {
        return Err(database_import_error(
            "player_data_database_not_found",
            format!(
                "No SpaceNinjaServer MongoDB database was found in that folder or its subfolders up to {MAX_DATABASE_SCAN_DEPTH} levels deep. Look for a folder containing WiredTiger, storage.bson, or .wt files."
            ),
            false,
        ));
    }
    found
        .into_iter()
        .map(|(path, relative_label)| measure_database_directory(&path, &relative_label))
        .collect()
}

fn validate_database_import_source(
    launcher_root: &Path,
    source_dir: &Path,
) -> Result<(u64, u64), PlayerDataError> {
    validate_database_source_root(launcher_root, source_dir)?;
    let marker = is_mongodb_database_directory(source_dir).map_err(|error| {
        database_import_error(
            "player_data_import_source_invalid",
            "The selected folder could not be inspected as a MongoDB database.",
            false,
        )
        .with_detail(error)
    })?;
    if !marker {
        return Err(database_import_error(
            "player_data_import_source_not_database",
            "The selected folder does not look like a SpaceNinjaServer MongoDB database. Choose a folder containing WiredTiger, storage.bson, or .wt files.",
            false,
        )
        .with_detail(source_dir.display().to_string()));
    }
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut pending = vec![source_dir.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            database_import_error(
                "player_data_import_source_unreadable",
                format!("Could not read {}: {error}", directory.display()),
                false,
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                database_import_error(
                    "player_data_import_source_unreadable",
                    format!(
                        "Could not read an entry in {}: {error}",
                        directory.display()
                    ),
                    false,
                )
            })?;
            let path = entry.path();
            let relative = path.strip_prefix(source_dir).unwrap_or(&path);
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                database_import_error(
                    "player_data_import_source_unreadable",
                    format!("Could not inspect {}: {error}", relative.display()),
                    false,
                )
            })?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(database_import_error(
                    "player_data_import_reparse",
                    format!(
                        "The selected database contains a shortcut, junction, symlink, or other reparse point at {}. OpenWF refuses links inside imported player data.",
                        relative.display()
                    ),
                    false,
                )
                .with_detail(path.display().to_string()));
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(metadata.len());
            } else {
                return Err(database_import_error(
                    "player_data_import_source_invalid",
                    format!(
                        "The selected database contains a non-regular entry at {}.",
                        relative.display()
                    ),
                    false,
                ));
            }
        }
    }
    if files == 0 {
        return Err(database_import_error(
            "player_data_import_source_empty",
            "The selected database folder contains no files to import.",
            false,
        ));
    }
    Ok((files, bytes))
}

fn copy_database_import_tree(source: &Path, staging: &Path) -> Result<(u64, u64), String> {
    let mut pending = vec![(source.to_path_buf(), staging.to_path_buf())];
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    while let Some((from, to)) = pending.pop() {
        let entries =
            fs::read_dir(&from).map_err(|error| format!("read {}: {error}", from.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("read entry in {}: {error}", from.display()))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(format!("refusing to copy reparse point {}", path.display()));
            }
            let target = to.join(entry.file_name());
            if metadata.file_type().is_dir() {
                fs::create_dir_all(&target)
                    .map_err(|error| format!("create {}: {error}", target.display()))?;
                pending.push((path, target));
            } else if metadata.file_type().is_file() {
                let length = metadata.len();
                let copied = fs::copy(&path, &target)
                    .map_err(|error| format!("copy {}: {error}", path.display()))?;
                if copied != length || fs::metadata(&target).map(|m| m.len()).ok() != Some(length) {
                    return Err(format!("size mismatch while copying {}", path.display()));
                }
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(length);
            } else {
                return Err(format!("unsupported entry type at {}", path.display()));
            }
        }
    }
    Ok((files, bytes))
}

fn regular_or_missing_directory(path: &Path, label: &str) -> Result<bool, PlayerDataError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir()
                || crate::file_ops::is_forbidden_link_reparse(path, &metadata)
            {
                return Err(database_import_error(
                    "player_data_import_failed",
                    format!("{label} is not a regular folder. Nothing was changed."),
                    false,
                )
                .with_detail(path.display().to_string()));
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(database_import_error(
            "player_data_import_failed",
            format!("{label} could not be inspected: {error}. Nothing was changed."),
            true,
        )
        .with_detail(path.display().to_string())),
    }
}

pub(crate) fn import_player_data_database_in_root(
    root: &Path,
    source_dir: &Path,
) -> Result<PlayerDataStatus, PlayerDataError> {
    let layout = LauncherLayout::new(root);
    let core = layout.core_dir();
    regular_or_missing_directory(&core, "OpenWF-Core")?;
    let (source_files, source_bytes) = validate_database_import_source(root, source_dir)?;
    let server_data = server_data_root(root);
    let active_database = layout.server_database_dir();
    let server_data_exists = regular_or_missing_directory(&server_data, "OpenWF-Core\\ServerData")?;
    let active_database_exists =
        regular_or_missing_directory(&active_database, "OpenWF-Core\\ServerData\\database")?;
    let active_entries = if server_data_exists {
        has_active_entries(&server_data).map_err(|error| {
            database_import_error(
                "player_data_import_failed",
                "Current player data could not be inspected before importing. Nothing was changed.",
                true,
            )
            .with_detail(format!("read {}: {error}", server_data.display()))
        })?
    } else {
        false
    };
    let active_bytes = if active_entries {
        measure_snapshot_tree(&server_data)
            .map_err(|error| {
                database_import_error(
                    "player_data_import_failed",
                    "Current player data could not be measured before importing. Nothing was changed.",
                    true,
                )
                .with_detail(error)
            })?
            .1
    } else {
        0
    };
    ensure_player_data_copy_space(
        root,
        source_bytes.saturating_add(active_bytes),
        "import a player database",
    )?;
    if !regular_or_missing_directory(&core, "OpenWF-Core")? {
        fs::create_dir_all(&core).map_err(|error| {
            database_import_error(
                "player_data_import_failed",
                format!("The OpenWF-Core folder could not be created: {error}"),
                true,
            )
        })?;
    }
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let staging = core.join(format!(".ServerData.database-import-{timestamp}.partial"));
    if staging.exists() {
        return Err(database_import_error(
            "player_data_import_failed",
            "A previous database import staging folder is in the way.",
            true,
        )
        .with_detail(staging.display().to_string()));
    }
    fs::create_dir(&staging).map_err(|error| {
        database_import_error(
            "player_data_import_failed",
            format!("The imported database copy could not be prepared: {error}"),
            true,
        )
        .with_detail(staging.display().to_string())
    })?;
    let mut staging_guard = RestoreStagingGuard::new(&staging);
    let (files, bytes) = copy_database_import_tree(source_dir, &staging).map_err(|error| {
        database_import_error(
            "player_data_import_failed",
            "The selected database could not be copied. The active database was not changed.",
            true,
        )
        .with_detail(format!("{}: {error}", staging.display()))
    })?;
    if files != source_files || bytes != source_bytes {
        return Err(database_import_error(
            "player_data_import_source_changed",
            "The selected database changed while it was being copied. Close any program using it, then try again. The active database was not changed.",
            true,
        )
        .with_detail(format!(
            "expected source {} files / {} bytes, copied {} files / {} bytes",
            source_files, source_bytes, files, bytes
        )));
    }
    let copied_marker = is_mongodb_database_directory(&staging).map_err(|error| {
        database_import_error(
            "player_data_import_failed",
            "The staged database copy could not be inspected.",
            true,
        )
        .with_detail(error)
    })?;
    if !copied_marker {
        return Err(database_import_error(
            "player_data_import_source_changed",
            "The selected folder no longer looks like a MongoDB database. The active database was not changed.",
            false,
        ));
    }
    let previous_usage = load_usage(root)?;
    let backup = if active_entries {
        Some(create_snapshot_copy(
            root,
            "before_database_import",
            "Before database import".to_owned(),
            None,
            previous_usage.as_ref(),
        )?)
    } else {
        None
    };
    if !server_data_exists {
        fs::create_dir_all(&server_data).map_err(|error| {
            database_import_error(
                "player_data_import_failed",
                format!("The ServerData folder could not be created: {error}"),
                true,
            )
        })?;
    }
    regular_or_missing_directory(&active_database, "OpenWF-Core\\ServerData\\database")?;
    let rollback_directory = if active_database_exists {
        let hidden = hidden_staging_folder(&server_data, "database-before-import");
        fs::rename(&active_database, &hidden).map_err(|error| {
            database_import_error(
                "player_data_import_failed",
                "The previous active database could not be moved aside. Nothing was replaced.",
                true,
            )
            .with_detail(format!(
                "{} -> {}: {error}",
                active_database.display(),
                hidden.display()
            ))
        })?;
        Some(hidden)
    } else {
        None
    };
    if let Err(error) = fs::rename(&staging, &active_database) {
        let rollback = match &rollback_directory {
            Some(hidden) => fs::rename(hidden, &active_database).map_err(|error| error.to_string()),
            None => Ok(()),
        };
        let restored = rollback.is_ok();
        if rollback.is_ok() {
            // The armed guard removes the imported staging copy on return.
        } else {
            staging_guard.disarm();
        }
        return Err(database_import_error(
            "player_data_import_failed",
            if restored {
                "The imported database could not be activated. The previous active database was restored."
            } else {
                "The imported database could not be activated and the previous active database could not be restored automatically. Recovery folders were preserved."
            },
            true,
        )
        .with_detail(format!(
            "{} -> {}: {error}; rollback: {rollback:?}; staging: {}; previous: {:?}",
            staging.display(),
            active_database.display(),
            staging.display(),
            rollback_directory
        )));
    }
    staging_guard.disarm();
    if let Some(hidden) = rollback_directory
        && backup.is_some()
    {
        discard_staging(&hidden);
    }
    player_data_status_for_root(root)
}

#[tauri::command]
pub async fn pick_existing_database_folder(
    window: tauri::Window,
) -> Result<Option<String>, SessionCommandError> {
    let Some(selected) = rfd::AsyncFileDialog::new()
        .set_title("Choose existing SpaceNinjaServer database folder")
        .set_parent(&window)
        .pick_folder()
        .await
    else {
        return Ok(None);
    };
    Ok(Some(selected.path().to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn inspect_existing_database_folder(
    folder_path: String,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<Vec<ExistingDatabaseCandidate>, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || {
        inspect_existing_database_folder_in_root(&root, Path::new(&folder_path))
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "player_data_import_failed",
            format!("Inspecting the existing database folder stopped unexpectedly: {error}"),
            true,
        )
    })?
    .map_err(Into::into)
}

pub(crate) async fn import_player_data_database_with(
    paths: &AppPaths,
    jobs: &JobManager,
    sessions: &SessionManager,
    source_dir: PathBuf,
) -> Result<PlayerDataStatus, SessionCommandError> {
    ensure_configured(paths, "importing a player database")?;
    sessions.reap_exited_game().await;
    let _maintenance = crate::session_service::acquire_session_idle_maintenance(
        jobs,
        sessions,
        "player_data_jobs_active",
        "Wait for the active job to finish before importing a player database.",
        "player_data_in_use",
        "Stop OpenWF before importing a player database.",
        "player_data_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || import_player_data_database_in_root(&root, &source_dir))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_import_failed",
                format!("The player database import stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn import_player_data_database(
    source_dir: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<PlayerDataStatus, SessionCommandError> {
    import_player_data_database_with(
        paths.as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        PathBuf::from(source_dir),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;
    use tempfile::tempdir;

    fn seed_active(root: &Path, version: &str) {
        let data = server_data_root(root);
        fs::create_dir_all(data.join("database").join("nested")).expect("database dirs");
        fs::write(data.join("config.json"), b"{\"test\":true}\n").expect("config");
        fs::write(
            data.join("database").join("collection.wt"),
            version.as_bytes(),
        )
        .expect("database file");
        fs::write(
            data.join("database").join("nested").join("journal"),
            b"journal",
        )
        .expect("nested file");
    }

    #[test]
    fn numeric_versions_compare_without_lexicographic_mistakes() {
        assert_eq!(
            compare_versions("44.1.4.1", "44.1.4"),
            Some(Ordering::Greater)
        );
        assert_eq!(compare_versions("43.5.4", "44.1.0"), Some(Ordering::Less));
        assert_eq!(
            compare_versions("44.1.4", "44.1.4.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_versions("44.x", "44.1"), None);
    }

    #[test]
    fn first_use_is_quiet_and_registers_newest_version() {
        let root = tempdir().expect("tempdir");
        let first = get_compatibility(root.path(), "44.1.4.1").expect("compatibility");
        assert_eq!(first.relation, VersionRelation::FirstUse);
        assert!(first.newest_version.is_none());
        assert!(
            authorize_launch(root.path(), "44.1.4.1", None)
                .expect("first launch")
                .is_none()
        );
        let saved = record_successful_launch(root.path(), "44.1.4.1").expect("record");
        assert_eq!(saved.newest_version, "44.1.4.1");
        assert_eq!(saved.last_version, "44.1.4.1");
        assert_eq!(
            get_compatibility(root.path(), "44.1.4.1")
                .expect("same")
                .relation,
            VersionRelation::Same
        );
        assert!(!root.path().join("backups").exists());
    }

    #[test]
    fn upgrades_are_quiet_and_newest_never_decreases() {
        let root = tempdir().expect("tempdir");
        record_successful_launch(root.path(), "44.1.4").expect("first");
        let upgrade = get_compatibility(root.path(), "44.1.4.1").expect("upgrade");
        assert_eq!(upgrade.relation, VersionRelation::Upgrade);
        assert!(
            authorize_launch(root.path(), "44.1.4.1", None)
                .expect("upgrade authorized")
                .is_none()
        );
        record_successful_launch(root.path(), "44.1.4.1").expect("upgrade record");
        let downgraded = record_successful_launch(root.path(), "44.1.4").expect("downgrade record");
        assert_eq!(downgraded.newest_version, "44.1.4.1");
        assert_eq!(downgraded.last_version, "44.1.4");
        assert!(!root.path().join("backups").exists());
    }

    #[test]
    fn downgrade_requires_a_choice_and_skip_creates_no_backup() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let compatibility = get_compatibility(root.path(), "44.1.4").expect("downgrade");
        assert_eq!(compatibility.relation, VersionRelation::Downgrade);
        let missing = authorize_launch(root.path(), "44.1.4", None).expect_err("must confirm");
        assert_eq!(missing.code, "player_data_downgrade_required");
        let invalid = authorize_launch(root.path(), "44.1.4", Some("somethingElse"))
            .expect_err("must reject choice");
        assert_eq!(invalid.code, "player_data_choice_invalid");
        assert!(
            authorize_launch(root.path(), "44.1.4", Some(CONTINUE_WITHOUT_BACKUP))
                .expect("explicit skip")
                .is_none()
        );
        assert!(!root.path().join("backups").exists());
    }

    #[test]
    fn explicit_backup_copies_complete_tree_with_metadata_and_history() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let receipt = authorize_launch(root.path(), "44.1.4", Some(BACKUP_AND_CONTINUE))
            .expect("backup choice")
            .expect("receipt");
        let copied = snapshot_data_path(root.path(), &receipt.id);
        assert!(
            receipt
                .id
                .starts_with("Before opening 44.1.4 - 44.1.4.1 - ")
        );
        assert_eq!(receipt.name, "Before opening 44.1.4");
        assert_eq!(receipt.newest_version.as_deref(), Some("44.1.4.1"));
        assert_eq!(receipt.kind, "downgrade");
        assert_eq!(receipt.files, 3);
        assert_eq!(receipt.bytes, 14 + 8 + 7);
        assert_eq!(
            fs::read(copied.join("database").join("collection.wt")).expect("copied db"),
            b"44.1.4.1"
        );
        assert_eq!(
            fs::read(copied.join("config.json")).expect("config"),
            b"{\"test\":true}\n"
        );
        assert!(metadata_path(root.path(), &receipt.id).is_file());
        assert_eq!(list_saved(root.path()).expect("list"), vec![receipt]);
    }

    #[test]
    fn failed_backup_does_not_authorize_launch() {
        let root = tempdir().expect("tempdir");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let failed = authorize_launch(root.path(), "44.1.4", Some(BACKUP_AND_CONTINUE))
            .expect_err("missing server-data must fail");
        assert_eq!(failed.code, "player_data_backup_failed");
        assert!(!snapshots_root(root.path()).exists());
    }

    #[test]
    fn invalid_state_is_not_silently_reset() {
        let root = tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join("Launcher/state")).expect("state dir");
        let path = state_path(root.path());
        fs::write(&path, b"{not json").expect("bad state");
        let error = get_compatibility(root.path(), "44.1.4").expect_err("must fail closed");
        assert_eq!(error.code, "player_data_state_invalid");
        assert_eq!(fs::read(&path).expect("state retained"), b"{not json");
    }

    #[test]
    fn manual_name_is_optional_and_snapshot_records_version() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let named =
            backup_snapshot(root.path(), Some("  My main save  ".to_owned())).expect("named");
        assert_eq!(named.name, "My main save");
        assert!(named.id.starts_with("My main save - 44.1.4.1 - "));
        assert_eq!(named.newest_version.as_deref(), Some("44.1.4.1"));
        assert!(named.created_at_ms > 0);
        assert!(named.last_used_at_ms.is_some());
        let default = backup_snapshot(root.path(), None).expect("default name");
        assert_eq!(default.name, "Player data · 44.1.4.1");
        assert!(default.id.starts_with("Player data - 44.1.4.1 - "));
        assert_ne!(named.id, default.id);
        assert_eq!(list_saved(root.path()).expect("list").len(), 2);
    }

    #[test]
    fn leading_dot_backup_name_stays_visible_restorable_and_deletable() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let backup =
            backup_snapshot(root.path(), Some(".old".to_owned())).expect("dot name backup");
        assert_eq!(backup.name, ".old");
        assert!(
            !backup.id.starts_with('.'),
            "snapshot folder id must not become hidden: {}",
            backup.id
        );
        assert!(backup.id.starts_with("old - 44.1.4.1 - "));
        let listed = list_saved(root.path()).expect("list");
        assert!(
            listed.iter().any(|item| item.id == backup.id),
            "leading-dot backup must remain visible in the saved list"
        );
        restore_snapshot(root.path(), &backup.id).expect("restore dot-named backup");
        delete_snapshot(root.path(), &backup.id).expect("delete dot-named backup");
        assert!(!snapshots_root(root.path()).join(&backup.id).exists());
    }

    #[test]
    fn restore_copies_saved_data_preserves_active_and_restores_version_history() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44-data");
        record_successful_launch(root.path(), "44.1.4.1").expect("44 record");
        let saved44 =
            backup_snapshot(root.path(), Some("My 44 main".to_owned())).expect("backup44");
        let reset = start_fresh(root.path()).expect("fresh");
        let preserved44 = reset.preserved.expect("active44 preserved");
        assert_eq!(preserved44.newest_version.as_deref(), Some("44.1.4.1"));
        assert!(!server_data_root(root.path()).join("database").exists());
        assert!(
            get_compatibility(root.path(), "20.0.0")
                .expect("fresh")
                .newest_version
                .is_none()
        );

        seed_active(root.path(), "20-data");
        record_successful_launch(root.path(), "20.0.0").expect("20 record");
        let saved20 =
            backup_snapshot(root.path(), Some("My 20 save".to_owned())).expect("backup20");
        let restored = restore_snapshot(root.path(), &saved44.id).expect("restore44 over active20");
        assert_eq!(restored.restored.name, "My 44 main");
        assert_eq!(
            restored.restored.newest_version.as_deref(),
            Some("44.1.4.1")
        );
        let preserved20 = restored.preserved.expect("active20 preserved");
        assert_eq!(preserved20.name, "Before restore");
        assert_eq!(preserved20.newest_version.as_deref(), Some("20.0.0"));
        assert_eq!(
            fs::read(
                server_data_root(root.path())
                    .join("database")
                    .join("collection.wt")
            )
            .expect("active restored data"),
            b"44-data"
        );
        let active = get_compatibility(root.path(), "44.1.4.1").expect("history restored");
        assert_eq!(active.relation, VersionRelation::Same);
        assert_eq!(active.newest_version.as_deref(), Some("44.1.4.1"));
        assert_eq!(
            get_compatibility(root.path(), "20.0.0")
                .expect("20 is older now")
                .relation,
            VersionRelation::Downgrade
        );
        // The saved copies remain immutable and the replaced active data is listed.
        let saved = list_saved(root.path()).expect("list");
        assert!(saved.iter().any(|item| item.id == saved44.id));
        assert!(saved.iter().any(|item| item.id == saved20.id));
        assert!(saved.iter().any(|item| item.id == preserved20.id));
        assert!(saved.iter().any(|item| item.id == preserved44.id));
        assert_eq!(
            fs::read(
                snapshot_data_path(root.path(), &saved44.id)
                    .join("database")
                    .join("collection.wt")
            )
            .expect("saved44 unchanged"),
            b"44-data"
        );
        // Restoring the automatically preserved 20 data gives its original history back.
        let restored20 = restore_snapshot(root.path(), &preserved20.id).expect("restore20");
        assert_eq!(
            restored20.restored.newest_version.as_deref(),
            Some("20.0.0")
        );
        assert_eq!(
            fs::read(
                server_data_root(root.path())
                    .join("database")
                    .join("collection.wt")
            )
            .expect("active20 restored"),
            b"20-data"
        );
        assert_eq!(
            get_compatibility(root.path(), "20.0.0")
                .expect("history20")
                .relation,
            VersionRelation::Same
        );
    }

    #[test]
    fn fresh_reset_and_restore_reject_invalid_ids_without_touching_active_data() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44-data");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let invalid = restore_snapshot(root.path(), "../escape").expect_err("invalid id");
        assert_eq!(invalid.code, "player_data_snapshot_not_found");
        assert!(server_data_root(root.path()).exists());
        let reset = start_fresh(root.path()).expect("fresh");
        assert!(reset.preserved.is_some());
        assert!(!server_data_root(root.path()).join("database").exists());
        assert!(
            get_compatibility(root.path(), "20.0.0")
                .expect("reset")
                .newest_version
                .is_none()
        );
        // Starting fresh again without active data is harmless and makes no empty backup.
        let again = start_fresh(root.path()).expect("fresh again");
        assert!(again.preserved.is_none());
    }

    #[test]
    fn manual_backup_after_start_fresh_rejects_empty_active_data_without_touching_backups() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44-data");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let existing = backup_snapshot(root.path(), Some("Existing backup".to_owned()))
            .expect("existing manual backup");
        let existing_file =
            snapshot_data_path(root.path(), &existing.id).join("database/collection.wt");
        let existing_bytes = fs::read(&existing_file).expect("existing backup data");

        let reset = start_fresh(root.path()).expect("fresh");
        let preserved = reset.preserved.expect("active data preserved before fresh");
        let preserved_file =
            snapshot_data_path(root.path(), &preserved.id).join("database/collection.wt");
        let preserved_bytes = fs::read(&preserved_file).expect("preserved backup data");
        assert!(!has_active_entries(&server_data_root(root.path())).expect("inspect ServerData"));

        let saved_before = list_saved(root.path()).expect("saved backups before manual backup");
        assert!(saved_before.iter().any(|item| item.id == existing.id));
        assert!(saved_before.iter().any(|item| item.id == preserved.id));
        let mut folders_before: Vec<String> = fs::read_dir(snapshots_root(root.path()))
            .expect("snapshot folder")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        folders_before.sort();

        let error = backup_snapshot(root.path(), Some("Should not exist".to_owned()))
            .expect_err("empty active data must be rejected");
        assert_eq!(error.code, "player_data_backup_failed");
        assert!(!error.retryable);
        assert_eq!(
            error.message,
            "No active player data is present to back up yet."
        );

        assert_eq!(
            list_saved(root.path()).expect("saved backups after rejected manual backup"),
            saved_before
        );
        let mut folders_after: Vec<String> = fs::read_dir(snapshots_root(root.path()))
            .expect("snapshot folder")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        folders_after.sort();
        assert_eq!(folders_after, folders_before);
        assert_eq!(
            fs::read(&existing_file).expect("existing backup data after rejection"),
            existing_bytes
        );
        assert_eq!(
            fs::read(&preserved_file).expect("preserved backup data after rejection"),
            preserved_bytes
        );
    }

    #[test]
    fn active_data_check_ignores_the_reserved_backups_directory_case_insensitively() {
        let root = tempdir().expect("tempdir");
        let source = server_data_root(root.path());
        fs::create_dir_all(source.join("BaCkUpS")).expect("backups directory");
        assert!(!has_active_entries(&source).expect("inspect backups only"));
        fs::write(source.join("config.json"), b"{}").expect("active config");
        assert!(has_active_entries(&source).expect("inspect active config"));
    }

    #[test]
    fn legacy_manual_backup_is_listed_read_only_and_restorable_without_mutation() {
        let root = tempdir().expect("tempdir");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let legacy_id = "20261221-211619-461-before-manual";
        let raw = snapshots_root(root.path()).join(legacy_id);
        fs::create_dir_all(raw.join("database")).expect("legacy db");
        fs::write(raw.join("database").join("collection.wt"), b"legacy-raw-db")
            .expect("legacy db file");
        let interrupted = serde_json::json!({
            "schemaVersion": 1,
            "id": legacy_id,
            "name": "Manual backup",
            "newestVersion": "44.1.4.1",
            "lastVersion": "44.1.4.1",
            "lastUsedAtMs": 1797887714174_u64,
            "createdAtMs": 1797887779461_u64,
            "kind": "legacy",
            "files": 1,
            "bytes": 13
        });
        fs::write(
            raw.join("backup.json"),
            serde_json::to_vec_pretty(&interrupted).expect("interrupted metadata"),
        )
        .expect("interrupted generated metadata");
        let listed = list_saved(root.path()).expect("read-only legacy list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, legacy_id);
        assert_eq!(listed[0].name, "Manual backup");
        assert_eq!(listed[0].newest_version.as_deref(), Some("44.1.4.1"));
        assert_eq!(listed[0].files, 1);
        // Listing is read-only: the legacy folder (including an interrupted
        // in-tree metadata file) stays exactly where it was.
        assert!(raw.join("backup.json").is_file());
        assert!(raw.join("database").join("collection.wt").is_file());
        assert!(
            !snapshots_root(root.path())
                .join("Manual backup - 44.1.4.1 - 1797887779461")
                .exists()
        );
        restore_snapshot(root.path(), &listed[0].id).expect("restore legacy");
        assert_eq!(
            fs::read(
                server_data_root(root.path())
                    .join("database")
                    .join("collection.wt")
            )
            .expect("restored legacy"),
            b"legacy-raw-db"
        );
        assert!(
            !server_data_root(root.path()).join("backup.json").exists(),
            "generated legacy metadata must not be copied into active server-data"
        );
        assert!(
            raw.join("backup.json").is_file(),
            "restoring must leave the legacy snapshot untouched"
        );
    }

    #[test]
    fn deleting_saved_backup_is_permanent_without_creating_trash_and_preserves_active_and_other_backups()
     {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let first = backup_snapshot(root.path(), Some("First".to_owned())).expect("first backup");
        let second =
            backup_snapshot(root.path(), Some("Second".to_owned())).expect("second backup");
        let active_before =
            fs::read(server_data_root(root.path()).join("database/collection.wt")).unwrap();

        let receipt = delete_snapshot(root.path(), &first.id).expect("permanently delete backup");
        assert_eq!(receipt.trashed.id, first.id);
        assert_eq!(
            PathBuf::from(&receipt.removed_from),
            snapshots_root(root.path()).join(&first.id)
        );
        assert!(!PathBuf::from(&receipt.removed_from).exists());
        assert!(!root.path().join("trash").exists());
        assert!(!snapshot_data_path(root.path(), &first.id).exists());
        let remaining = list_saved(root.path()).expect("remaining backups");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, second.id);
        assert_eq!(
            fs::read(server_data_root(root.path()).join("database/collection.wt")).unwrap(),
            active_before
        );
        let missing = delete_snapshot(root.path(), &first.id).expect_err("already deleted");
        assert_eq!(missing.code, "player_data_snapshot_not_found");
    }

    #[test]
    fn malformed_snapshot_folder_is_skipped_and_reported_without_hiding_valid_backups() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let valid = backup_snapshot(root.path(), Some("Good backup".to_owned())).expect("backup");
        let snapshots = snapshots_root(root.path());
        let broken = snapshots.join("broken-backup");
        fs::create_dir_all(broken.join("data")).unwrap();
        fs::write(broken.join("backup.json"), b"{not valid json").unwrap();
        let missing_data = snapshots.join("missing-data");
        fs::create_dir_all(&missing_data).unwrap();

        let status = player_data_status_for_root(root.path()).expect("status still succeeds");
        assert_eq!(status.saved.len(), 1);
        assert_eq!(status.saved[0].id, valid.id);
        assert!(
            status
                .warnings
                .iter()
                .any(|warning| warning.contains("broken-backup"))
        );
        assert!(
            status
                .warnings
                .iter()
                .any(|warning| warning.contains("missing-data"))
        );
        // The malformed folders were reported, not modified or deleted.
        assert!(broken.join("backup.json").is_file());
        assert!(missing_data.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn failed_backup_copy_discards_hidden_creating_staging_folder() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let outside = root.path().join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"external data").unwrap();
        let junction = server_data_root(root.path()).join("linked");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let failed = backup_snapshot(root.path(), Some("Will fail".to_owned()))
            .expect_err("reparse point must fail the copy");
        assert_eq!(failed.code, "player_data_backup_failed");
        let snapshots = snapshots_root(root.path());
        if snapshots.is_dir() {
            let leftovers: Vec<_> = fs::read_dir(&snapshots)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                leftovers.iter().all(|name| !name.starts_with(".creating-")),
                "partial staging leaked: {leftovers:?}"
            );
        }
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"external data"
        );
        fs::remove_dir(&junction).unwrap();
    }

    #[test]
    fn failed_restore_count_check_discards_partial_staging_folder() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let backup = backup_snapshot(root.path(), Some("Corrupt size".to_owned())).expect("backup");
        let active_file = server_data_root(root.path())
            .join("database")
            .join("collection.wt");
        let active_before = fs::read(&active_file).unwrap();
        let metadata_file = metadata_path(root.path(), &backup.id);
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(&metadata_file).unwrap()).unwrap();
        metadata["bytes"] = serde_json::json!(backup.bytes + 1);
        fs::write(
            &metadata_file,
            serde_json::to_vec_pretty(&metadata).unwrap(),
        )
        .unwrap();

        let failed =
            restore_snapshot(root.path(), &backup.id).expect_err("size mismatch must fail");
        assert_eq!(failed.code, "player_data_restore_failed");
        let leftovers: Vec<_> = fs::read_dir(LauncherLayout::new(root.path()).core_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".ServerData.restore-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "partial restore staging leaked: {leftovers:?}"
        );
        assert_eq!(fs::read(&active_file).unwrap(), active_before);
    }

    #[test]
    fn early_restore_state_error_cleans_partial_staging_folder() {
        let root = tempdir().expect("tempdir");
        seed_active(root.path(), "44.1.4.1");
        record_successful_launch(root.path(), "44.1.4.1").expect("record");
        let backup = backup_snapshot(root.path(), Some("Restore early error".to_owned())).unwrap();
        let active_file = server_data_root(root.path())
            .join("database")
            .join("collection.wt");
        let active_before = fs::read(&active_file).unwrap();
        fs::write(
            LauncherLayout::new(root.path()).player_data_usage_file(),
            b"{ definitely not valid usage json",
        )
        .unwrap();

        let failed =
            restore_snapshot(root.path(), &backup.id).expect_err("usage load fails after copy");

        assert_eq!(failed.code, "player_data_state_invalid");
        let leftovers: Vec<_> = fs::read_dir(LauncherLayout::new(root.path()).core_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".ServerData.restore-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "early ? return leaked restore staging: {leftovers:?}"
        );
        assert_eq!(fs::read(&active_file).unwrap(), active_before);
    }

    #[test]
    fn player_data_copy_preflight_includes_headroom_and_structured_shortfall() {
        let bytes = 64 * 1024 * 1024_u64;
        let required = bytes + PLAYER_DATA_COPY_HEADROOM_BYTES;
        let root = Path::new(r"C:\OpenWFTest");
        assert!(player_data_space_error(root, required, required, "back up player data").is_none());
        let error = player_data_space_error(root, required, required - 1, "restore player data")
            .expect("one byte short must fail preflight");
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        let detail = error.detail.as_deref().unwrap();
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains(r"root=C:\OpenWFTest"));
        assert!(error.message.contains("restore player data"));
        assert!(error.message.contains("Not enough free disk space"));
    }

    fn write_external_database(directory: &Path, marker_name: &str, marker: &[u8], data: &[u8]) {
        fs::create_dir_all(directory.join("nested")).unwrap();
        fs::write(directory.join(marker_name), marker).unwrap();
        fs::write(directory.join("collection.wt"), data).unwrap();
        fs::write(directory.join("nested").join("journal"), b"nested-journal").unwrap();
    }

    fn database_snapshot_tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut pending = vec![root.to_path_buf()];
        let mut snapshot = std::collections::BTreeMap::new();
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.file_type().is_dir() {
                    pending.push(path);
                } else if metadata.file_type().is_file() {
                    snapshot.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }
        snapshot
    }

    #[test]
    fn inspect_database_finds_direct_nested_and_multiple_candidates_and_skips_links() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let direct = temp.path().join("external").join("direct-db");
        write_external_database(&direct, "storage.bson", b"bson", b"direct-wt");
        let candidates = inspect_existing_database_folder_in_root(&launcher, &direct).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source_dir, direct.to_string_lossy());
        assert_eq!(candidates[0].relative_label, ".");
        assert_eq!(
            candidates[0].size_bytes,
            (b"bson".len() + b"direct-wt".len() + b"nested-journal".len()) as u64
        );
        assert!(candidates[0].modified_at_ms > 0);

        let manual = temp.path().join("external").join("manual-sns");
        write_external_database(
            &manual.join("ServerData").join("database"),
            "WiredTiger",
            b"marker",
            b"serverdata-wt",
        );
        write_external_database(&manual.join("data").join("db"), "one.wt", b"wt", b"alt-wt");
        write_external_database(
            &manual.join("node_modules").join("fake-db"),
            "storage.bson",
            b"ignored",
            b"ignored",
        );
        let outside = temp.path().join("external").join("linked-db");
        write_external_database(&outside, "storage.bson", b"linked", b"linked");
        let link = manual.join("linked");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let candidates = inspect_existing_database_folder_in_root(&launcher, &manual).unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].relative_label, r"data\db");
        assert_eq!(candidates[1].relative_label, r"ServerData\database");
        fs::remove_dir(&link).unwrap();

        let empty = temp.path().join("external").join("empty");
        fs::create_dir_all(empty.join("docs")).unwrap();
        fs::write(empty.join("docs").join("readme.txt"), b"not a db").unwrap();
        let error = inspect_existing_database_folder_in_root(&launcher, &empty)
            .expect_err("no database must fail clearly");
        assert_eq!(error.code, "player_data_database_not_found");
    }

    #[test]
    fn inspect_database_refuses_active_database_and_reparse_roots() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        seed_active(&launcher, "44.1.4.1");
        let active = active_database_path(&launcher);
        let error = inspect_existing_database_folder_in_root(&launcher, &active)
            .expect_err("active database is protected");
        assert_eq!(error.code, "player_data_import_protected");

        let real = temp.path().join("real-db");
        write_external_database(&real, "storage.bson", b"bson", b"real");
        let link = temp.path().join("linked-root");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let error = inspect_existing_database_folder_in_root(&launcher, &link)
            .expect_err("reparse root must be refused");
        assert_eq!(error.code, "player_data_import_reparse");
        fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn database_import_backs_up_active_data_first_preserves_source_and_swaps_database() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        seed_active(&launcher, "old-data");
        record_successful_launch(&launcher, "44.1.4.1").expect("record launch");
        let source = temp.path().join("external-sns").join("database");
        write_external_database(&source, "storage.bson", b"imported-bson", b"new-data");
        let source_before = database_snapshot_tree(&source);

        let status = import_player_data_database_in_root(&launcher, &source)
            .expect("database import succeeds");
        assert_eq!(
            fs::read(
                server_data_root(&launcher)
                    .join("database")
                    .join("collection.wt")
            )
            .unwrap(),
            b"new-data"
        );
        assert_eq!(
            fs::read(
                server_data_root(&launcher)
                    .join("database")
                    .join("nested")
                    .join("journal")
            )
            .unwrap(),
            b"nested-journal"
        );
        assert_eq!(
            fs::read(server_data_root(&launcher).join("config.json")).unwrap(),
            b"{\"test\":true}\n",
            "other active ServerData files stay intact"
        );
        assert_eq!(
            database_snapshot_tree(&source),
            source_before,
            "source database stays byte-for-byte untouched"
        );
        assert_eq!(status.saved.len(), 1);
        let backup = &status.saved[0];
        assert_eq!(backup.kind, "before_database_import");
        assert_eq!(backup.name, "Before database import");
        assert_eq!(
            fs::read(
                snapshot_data_path(&launcher, &backup.id)
                    .join("database")
                    .join("collection.wt")
            )
            .unwrap(),
            b"old-data",
            "automatic backup contains the previous active database"
        );
        assert!(
            snapshot_data_path(&launcher, &backup.id)
                .join("config.json")
                .is_file()
        );
        let active = status.active.expect("usage history stays recorded");
        assert_eq!(active.newest_version, "44.1.4.1");
        assert_eq!(
            get_compatibility(&launcher, "44.1.4.1")
                .expect("compatibility")
                .relation,
            VersionRelation::Same
        );
        let leftovers: Vec<String> = fs::read_dir(LauncherLayout::new(&launcher).core_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".ServerData.database-import-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leaked: {leftovers:?}");
        let rollback_leftovers: Vec<String> = fs::read_dir(server_data_root(&launcher))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".database-before-import-"))
            .collect();
        assert!(
            rollback_leftovers.is_empty(),
            "rollback copy leaked: {rollback_leftovers:?}"
        );
    }

    #[test]
    fn database_import_without_active_data_creates_only_staging_commit_and_no_backup() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let source = temp.path().join("external-sns").join("database");
        write_external_database(&source, "storage.bson", b"imported-bson", b"fresh-data");
        let before = database_snapshot_tree(&source);
        let status = import_player_data_database_in_root(&launcher, &source).expect("clean import");
        assert!(status.saved.is_empty());
        assert!(status.active.is_none());
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            b"fresh-data"
        );
        assert_eq!(database_snapshot_tree(&source), before);
    }

    #[test]
    fn database_import_refuses_reparse_points_and_launcher_active_database_source() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        seed_active(&launcher, "old-data");
        let old_bytes = fs::read(active_database_path(&launcher).join("collection.wt")).unwrap();
        let source = temp.path().join("external-db");
        write_external_database(&source, "storage.bson", b"bson", b"new-data");
        let outside = temp.path().join("outside-junction-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"external data").unwrap();
        let junction = source.join("nested").join("linked");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let error = import_player_data_database_in_root(&launcher, &source)
            .expect_err("reparse point must be refused");
        assert_eq!(error.code, "player_data_import_reparse");
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            old_bytes
        );
        assert!(list_saved(&launcher).unwrap().is_empty());
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"external data"
        );
        fs::remove_dir(&junction).unwrap();

        let active_source = active_database_path(&launcher);
        let error = import_player_data_database_in_root(&launcher, &active_source)
            .expect_err("active database is not a valid import source");
        assert_eq!(error.code, "player_data_import_protected");
        let link_root = temp.path().join("linked-db-root");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link_root)
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let error = import_player_data_database_in_root(&launcher, &link_root)
            .expect_err("reparse root must be refused");
        assert_eq!(error.code, "player_data_import_reparse");
        fs::remove_dir(&link_root).unwrap();
    }

    #[test]
    fn database_import_refuses_sources_containing_active_player_data() {
        let temp = tempdir().unwrap();
        let wrapper = temp.path().join("wrapper");
        let launcher = wrapper.join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        seed_active(&launcher, "old-data");
        for source in [
            wrapper.clone(),
            launcher.clone(),
            launcher.join("OpenWF-Core"),
            server_data_root(&launcher),
        ] {
            let direct_error = find_existing_database_candidates(&launcher, &source)
                .expect_err("direct database root scan must refuse active-data ancestors");
            assert_eq!(direct_error.code, "player_data_import_protected");
            let error = import_player_data_database_in_root(&launcher, &source)
                .expect_err("a source containing active player data must be refused");
            assert_eq!(
                error.code,
                "player_data_import_protected",
                "source {}",
                source.display()
            );
        }
        assert!(
            list_saved(&launcher).unwrap().is_empty(),
            "refused imports must not leave a Before database import backup"
        );
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            b"old-data"
        );
    }

    #[cfg(windows)]
    #[test]
    fn database_import_refuses_reparse_openwf_core_before_backup() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        let outside_core = temp.path().join("outside-core");
        let outside_data = outside_core.join("ServerData");
        write_external_database(
            &outside_data.join("database"),
            "storage.bson",
            b"outside-bson",
            b"outside-data",
        );
        fs::write(outside_data.join("config.json"), b"{\"outside\":true}\n").unwrap();
        let core = launcher.join("OpenWF-Core");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&core)
            .arg(&outside_core)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");
        let source = temp.path().join("external-db");
        write_external_database(&source, "storage.bson", b"new-bson", b"new-data");

        let error = import_player_data_database_in_root(&launcher, &source)
            .expect_err("an OpenWF-Core junction must be refused");
        assert_eq!(error.code, "player_data_import_failed");
        assert!(
            list_saved(&launcher).unwrap().is_empty(),
            "unsafe OpenWF-Core must be rejected before writing backups"
        );
        assert_eq!(
            fs::read(outside_data.join("database").join("collection.wt")).unwrap(),
            b"outside-data"
        );
        assert_eq!(
            fs::read(outside_data.join("config.json")).unwrap(),
            b"{\"outside\":true}\n"
        );
        fs::remove_dir(&core).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn database_import_staging_failure_leaves_no_backup_or_staging() {
        use std::os::windows::fs::OpenOptionsExt;

        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        seed_active(&launcher, "old-data");
        let source = temp.path().join("external-db");
        write_external_database(&source, "storage.bson", b"new-bson", b"new-data");
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(source.join("storage.bson"))
            .unwrap();

        let error = import_player_data_database_in_root(&launcher, &source)
            .expect_err("a locked source file must fail staging");
        assert_eq!(error.code, "player_data_import_failed");
        assert!(
            list_saved(&launcher).unwrap().is_empty(),
            "staging must fail before a Before database import backup is written"
        );
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            b"old-data"
        );
        let leftovers: Vec<String> = fs::read_dir(LauncherLayout::new(&launcher).core_dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".ServerData.database-import-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leaked: {leftovers:?}");
        drop(locked);
    }

    #[tokio::test]
    async fn database_import_command_guard_refuses_active_session_and_active_jobs() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        seed_active(&launcher, "old-data");
        let source = temp.path().join("external-db");
        write_external_database(&source, "storage.bson", b"bson", b"new-data");
        let paths = AppPaths::new(launcher.clone(), false);
        let jobs = JobManager::new();
        let sessions = SessionManager::new();
        sessions.mark_starting_for_test("occupied-session");
        let error = import_player_data_database_with(&paths, &jobs, &sessions, source.clone())
            .await
            .expect_err("active session must block import");
        assert_eq!(error.code, "player_data_in_use");
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            b"old-data"
        );
        assert!(list_saved(&launcher).unwrap().is_empty());

        let sessions = SessionManager::new();
        let job = jobs.create("prepare", "44.1.4.1");
        let error = import_player_data_database_with(&paths, &jobs, &sessions, source.clone())
            .await
            .expect_err("active job must block import");
        assert_eq!(error.code, "player_data_jobs_active");
        job.succeed(serde_json::json!({}), "done");
        assert_eq!(
            fs::read(active_database_path(&launcher).join("collection.wt")).unwrap(),
            b"old-data"
        );
        assert!(list_saved(&launcher).unwrap().is_empty());
    }

    #[tokio::test]
    async fn database_import_command_guard_refuses_unconfigured_launcher() {
        let temp = tempdir().unwrap();
        let paths = AppPaths::new(temp.path().to_path_buf(), true);
        let jobs = JobManager::new();
        let sessions = SessionManager::new();
        let error = import_player_data_database_with(
            &paths,
            &jobs,
            &sessions,
            temp.path().join("database"),
        )
        .await
        .expect_err("unconfigured launcher must fail before import");
        assert_eq!(error.code, "runtime_not_ready");
    }
}
