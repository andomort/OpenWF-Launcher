//! Player-data version guard and restorable SNS snapshots.
//!
//! SNS owns one active database for every game version. This module records
//! the newest version that started against the active database and manages
//! independent saved copies with their own version history. Restoring a saved
//! copy creates a new active working tree; the saved copy itself is unchanged.
//! No snapshot is created automatically on an ordinary version switch.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::layout::LauncherLayout;
use crate::server_data::server_data_root;
use crate::session_service::AppPaths;

const SCHEMA_VERSION: u32 = 1;
const SNAPSHOT_SCHEMA_VERSION: u32 = 1;
pub const BACKUP_AND_CONTINUE: &str = "backupAndContinue";
pub const CONTINUE_WITHOUT_BACKUP: &str = "continueWithoutBackup";
const MAX_NAME_CHARS: usize = 96;
const PLAYER_DATA_COPY_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;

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
}
