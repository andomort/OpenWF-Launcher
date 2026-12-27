//! Persistent SpaceNinjaServer state, separated from replaceable runtime and
//! game-version directories.
//!
//! The server binary remains under `OpenWF-Core\SpaceNinjaServer`. Its mutable
//! database, generated config, and therefore player accounts/profiles live
//! under `OpenWF-Core\ServerData`. Removing a game build must never touch it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::State;
use thiserror::Error;

use crate::layout::LauncherLayout;
use crate::session_service::AppPaths;

pub const SERVER_DATA_DIRECTORY: &str = "ServerData";
pub const SERVER_CONFIG_ARGUMENT: &str = "../ServerData/config.json";
pub const DEFAULT_HTTP_PORT: u16 = 80;
pub const DEFAULT_HTTPS_PORT: u16 = 443;
const FALLBACK_STATE_FILE: &str = "openwf-fallback-build.json";
const FALLBACK_STATE_SCHEMA_VERSION: u32 = 1;
/// Serializes fallback label apply/recovery with settings saves.
static SERVER_CONFIG_LOCK: StdMutex<()> = StdMutex::new(());

fn lock_server_config() -> MutexGuard<'static, ()> {
    SERVER_CONFIG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FallbackState {
    schema_version: u32,
    applied_label: String,
    previous_present: bool,
    previous_value: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NrsMode {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "eNrs")]
    ENrs,
    #[serde(rename = "oNrs")]
    ONrs,
    #[serde(rename = "custom")]
    Custom,
}

/// Editable SpaceNinjaServer fields plus read-only NRS details for the view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettingsView {
    pub skip_tutorial: bool,
    pub auto_create_account: bool,
    pub http_port: u16,
    pub https_port: u16,
    pub bind_address: String,
    pub my_address: String,
    pub chat_enabled: bool,
    pub hub_enabled: bool,
    pub administrator_names: Vec<String>,
    pub nrs_mode: NrsMode,
    pub nrs_addresses: Vec<String>,
    pub dtls: Option<i64>,
}

/// Values submitted by the Config tab. Unchanged fields are not rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettingsUpdate {
    pub skip_tutorial: bool,
    pub auto_create_account: bool,
    pub http_port: u16,
    pub https_port: u16,
    pub bind_address: String,
    pub my_address: String,
    pub chat_enabled: bool,
    pub hub_enabled: bool,
    pub administrator_names: Vec<String>,
    pub nrs_mode: NrsMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSource {
    Saved,
    Template,
    Defaults,
}

#[derive(Debug, Error)]
pub enum ServerDataError {
    #[error("invalid launcher/server layout: {0}")]
    Layout(String),
    #[error("SpaceNinjaServer data migration failed: {0}")]
    Migration(String),
    #[error("SpaceNinjaServer generated config failed: {0}")]
    Config(String),
}

#[derive(Debug, Clone)]
pub struct PreparedServerData {
    pub data_root: PathBuf,
    pub database_directory: PathBuf,
    pub config_file: PathBuf,
    pub migrated_legacy: bool,
    /// Effective loopback HTTP port from the generated ServerData config.
    pub http_port: u16,
    /// Effective loopback HTTPS port from the generated ServerData config.
    pub https_port: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerDataStatus {
    pub data_directory: String,
    pub database_directory: String,
    pub config_file: String,
    pub data_initialized: bool,
    pub legacy_database_present: bool,
    pub message: &'static str,
}

pub fn server_data_root(launcher_root: &Path) -> PathBuf {
    LauncherLayout::new(launcher_root).server_data_dir()
}

pub fn game_instance_directory(launcher_root: &Path, id: &str) -> PathBuf {
    LauncherLayout::new(launcher_root).game_dir(id)
}

pub fn status(launcher_root: &Path) -> ServerDataStatus {
    let data_root = server_data_root(launcher_root);
    let database = data_root.join("database");
    let legacy = LauncherLayout::new(launcher_root).server_legacy_database_dir();
    ServerDataStatus {
        data_directory: data_root.to_string_lossy().into_owned(),
        database_directory: database.to_string_lossy().into_owned(),
        config_file: data_root.join("config.json").to_string_lossy().into_owned(),
        data_initialized: directory_has_entries(&database).unwrap_or(false),
        legacy_database_present: directory_has_entries(&legacy).unwrap_or(false),
        message: "Player accounts and profiles belong to SpaceNinjaServer in OpenWF-Core\\ServerData. Removing a game build only affects its Games folder.",
    }
}

#[tauri::command]
pub fn get_server_data_status(paths: State<'_, Arc<AppPaths>>) -> Result<ServerDataStatus, String> {
    Ok(status(&paths.root()))
}

fn directory_has_entries(path: &Path) -> Result<bool, std::io::Error> {
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_some()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn copy_database_tree(source: &Path, destination: &Path) -> Result<(u64, u64), ServerDataError> {
    fs::create_dir_all(destination)
        .map_err(|error| ServerDataError::Migration(format!("create migration folder: {error}")))?;
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    while let Some((from, to)) = pending.pop() {
        for entry in fs::read_dir(&from).map_err(|error| {
            ServerDataError::Migration(format!("read legacy database {}: {error}", from.display()))
        })? {
            let entry = entry.map_err(|error| {
                ServerDataError::Migration(format!("read legacy database entry: {error}"))
            })?;
            let kind = entry.file_type().map_err(|error| {
                ServerDataError::Migration(format!("inspect legacy database entry: {error}"))
            })?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
                ServerDataError::Migration(format!("inspect legacy database metadata: {error}"))
            })?;
            if crate::file_ops::is_forbidden_link_reparse(&entry.path(), &metadata) {
                return Err(ServerDataError::Migration(format!(
                    "refusing reparse point in legacy database: {}",
                    entry.path().display()
                )));
            }
            let target = to.join(entry.file_name());
            if kind.is_dir() {
                fs::create_dir_all(&target).map_err(|error| {
                    ServerDataError::Migration(format!("create migrated folder: {error}"))
                })?;
                pending.push((entry.path(), target));
            } else if kind.is_file() {
                let len = metadata.len();
                let copied = fs::copy(entry.path(), &target).map_err(|error| {
                    ServerDataError::Migration(format!(
                        "copy legacy database file {}: {error}",
                        entry.path().display()
                    ))
                })?;
                if copied != len || fs::metadata(&target).map(|m| m.len()).ok() != Some(len) {
                    return Err(ServerDataError::Migration(format!(
                        "size mismatch while copying {}",
                        entry.path().display()
                    )));
                }
                files += 1;
                bytes = bytes.saturating_add(len);
            }
        }
    }
    Ok((files, bytes))
}

fn write_config_value(path: &Path, value: &serde_json::Value) -> Result<(), ServerDataError> {
    let mut serialized = serde_json::to_vec_pretty(value)
        .map_err(|error| ServerDataError::Config(format!("serialize generated config: {error}")))?;
    serialized.push(b'\n');
    crate::file_ops::atomic_write(path, &serialized)
        .map_err(|error| ServerDataError::Config(format!("write generated config: {error}")))
}

fn fallback_state_path(launcher_root: &Path) -> PathBuf {
    server_data_root(launcher_root).join(FALLBACK_STATE_FILE)
}

fn validate_fallback_label(label: &str) -> Result<(), ServerDataError> {
    if label.is_empty()
        || label.len() > 128
        || label.chars().any(char::is_control)
        || !label.ends_with('/')
    {
        return Err(ServerDataError::Config(
            "server fallback build label is invalid".to_owned(),
        ));
    }
    Ok(())
}

fn read_fallback_state(launcher_root: &Path) -> Result<Option<FallbackState>, ServerDataError> {
    let path = fallback_state_path(launcher_root);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ServerDataError::Config(format!(
                "read {}: {error}",
                path.display()
            )));
        }
    };
    let state: FallbackState = serde_json::from_slice(&bytes).map_err(|error| {
        ServerDataError::Config(format!(
            "parse pending server fallback state {}: {error}",
            path.display()
        ))
    })?;
    if state.schema_version != FALLBACK_STATE_SCHEMA_VERSION {
        return Err(ServerDataError::Config(format!(
            "unsupported pending server fallback schema {}",
            state.schema_version
        )));
    }
    validate_fallback_label(&state.applied_label)?;
    Ok(Some(state))
}

fn write_fallback_state(
    launcher_root: &Path,
    state: &FallbackState,
) -> Result<(), ServerDataError> {
    let root = server_data_root(launcher_root);
    fs::create_dir_all(&root).map_err(|error| {
        ServerDataError::Config(format!("create OpenWF-Core\\ServerData folder: {error}"))
    })?;
    let path = fallback_state_path(launcher_root);
    let mut bytes = serde_json::to_vec_pretty(state).map_err(|error| {
        ServerDataError::Config(format!("serialize server fallback state: {error}"))
    })?;
    bytes.push(b'\n');
    crate::file_ops::atomic_write(&path, &bytes)
        .map_err(|error| ServerDataError::Config(format!("write server fallback state: {error}")))
}

fn remove_fallback_state(launcher_root: &Path) -> Result<(), ServerDataError> {
    let path = fallback_state_path(launcher_root);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ServerDataError::Config(format!(
            "remove server fallback state {}: {error}",
            path.display()
        ))),
    }
}

/// Restore a temporarily applied `fallbackBuildLabel` after a launcher crash.
/// This is also the normal restore path used by the launch guard. If the user
/// changed the value away from the launcher-applied label, their value wins;
/// only the pending bookkeeping is removed.
pub(crate) fn recover_server_fallback_label(launcher_root: &Path) -> Result<bool, ServerDataError> {
    let _guard = lock_server_config();
    recover_server_fallback_label_locked(launcher_root)
}

fn recover_server_fallback_label_locked(launcher_root: &Path) -> Result<bool, ServerDataError> {
    let Some(state) = read_fallback_state(launcher_root)? else {
        return Ok(false);
    };
    let config_file = server_data_root(launcher_root).join("config.json");
    let Some(mut object) = read_config_object(&config_file)? else {
        remove_fallback_state(launcher_root)?;
        return Ok(false);
    };
    let applied = serde_json::Value::String(state.applied_label.clone());
    let mut restored = false;
    if object.get("fallbackBuildLabel") == Some(&applied) {
        if state.previous_present {
            restored = set_if_changed(
                &mut object,
                "fallbackBuildLabel",
                state.previous_value.clone(),
            );
        } else if object.remove("fallbackBuildLabel").is_some() {
            restored = true;
        }
    }
    if restored {
        write_config_value(&config_file, &serde_json::Value::Object(object))?;
    }
    remove_fallback_state(launcher_root)?;
    Ok(restored)
}

/// Temporarily apply a historical build's SpaceNinjaServer fallback label.
/// The exact prior value (including an absent key) is persisted first so the
/// guard, explicit stop, or next-start crash recovery can restore it.
pub(crate) fn apply_server_fallback_label(
    launcher_root: &Path,
    label: &str,
) -> Result<(), ServerDataError> {
    validate_fallback_label(label)?;
    let _guard = lock_server_config();
    recover_server_fallback_label_locked(launcher_root)?;
    let config_file = server_data_root(launcher_root).join("config.json");
    let mut object = read_config_object(&config_file)?.ok_or_else(|| {
        ServerDataError::Config(
            "SpaceNinjaServer config must be prepared before applying a fallback build label."
                .to_owned(),
        )
    })?;
    let previous_present = object.contains_key("fallbackBuildLabel");
    let previous_value = object
        .get("fallbackBuildLabel")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let state = FallbackState {
        schema_version: FALLBACK_STATE_SCHEMA_VERSION,
        applied_label: label.to_owned(),
        previous_present,
        previous_value,
    };
    write_fallback_state(launcher_root, &state)?;
    let result = (|| -> Result<(), ServerDataError> {
        if set_if_changed(
            &mut object,
            "fallbackBuildLabel",
            serde_json::Value::String(label.to_owned()),
        ) {
            write_config_value(&config_file, &serde_json::Value::Object(object))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_fallback_state(launcher_root);
    }
    result
}

fn read_config_object(
    path: &Path,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, ServerDataError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ServerDataError::Config(format!(
                "read {}: {error}",
                path.display()
            )));
        }
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| ServerDataError::Config(format!("parse {}: {error}", path.display())))?;
    match value {
        serde_json::Value::Object(object) => Ok(Some(object)),
        _ => Err(ServerDataError::Config(format!(
            "{} is not a JSON object",
            path.display()
        ))),
    }
}

/// Read the saved server config, falling back to the pinned runtime template,
/// then to documented defaults. This never creates or rewrites anything.
fn read_effective_config(
    launcher_root: &Path,
) -> Result<(serde_json::Map<String, serde_json::Value>, ConfigSource), ServerDataError> {
    let generated_path = server_data_root(launcher_root).join("config.json");
    if let Some(object) = read_config_object(&generated_path)? {
        return Ok((object, ConfigSource::Saved));
    }
    let template_path = LauncherLayout::new(launcher_root)
        .server_dir()
        .join("config.json");
    if let Some(mut object) = read_config_object(&template_path)? {
        if object.get("skipTutorial") != Some(&serde_json::Value::Bool(false)) {
            object.insert("skipTutorial".to_owned(), serde_json::Value::Bool(false));
        }
        return Ok((object, ConfigSource::Template));
    }
    Ok((serde_json::Map::new(), ConfigSource::Defaults))
}

fn read_bool_setting(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: bool,
) -> Result<bool, ServerDataError> {
    match object.get(key) {
        None => Ok(default),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ServerDataError::Config(format!(
            "ServerData config {key} must be true or false"
        ))),
    }
}

fn read_string_setting(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: &str,
) -> Result<String, ServerDataError> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default.to_owned()),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ServerDataError::Config(format!(
            "ServerData config {key} must be a string"
        ))),
    }
}

fn strip_leading_scheme(value: &str) -> &str {
    for scheme in ["https://", "http://"] {
        if value
            .get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
        {
            return &value[scheme.len()..];
        }
    }
    value
}

/// Normalize the host address shared with friends. The value is a plain host
/// name or IP: pasted URL schemes and trailing slashes are removed, empty falls
/// back to `localhost`, and anything still carrying a path, port, quote,
/// whitespace character, or control character is rejected.
fn normalize_my_address(value: &str) -> Result<String, ServerDataError> {
    let trimmed = value.trim();
    let without_scheme = strip_leading_scheme(trimmed);
    let host = without_scheme.trim_end_matches('/');
    let host = if host.is_empty() { "localhost" } else { host };
    if !host.is_ascii()
        || host.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
        })
    {
        return Err(ServerDataError::Config(
            "myAddress must be a host name or IP address without a scheme, path, port, quotes, spaces, or control characters."
                .to_owned(),
        ));
    }
    Ok(host.to_owned())
}

/// Validate the bind address. Loopback, wildcard, and custom ASCII host/IP
/// values are accepted so an existing manual bind address survives saves.
fn validate_bind_address(value: &str) -> Result<(), ServerDataError> {
    if value.is_empty()
        || !value.is_ascii()
        || value.chars().any(|character| {
            character.is_whitespace()
                || character.is_ascii_control()
                || matches!(character, '"' | '\'' | '/' | '\\')
        })
    {
        return Err(ServerDataError::Config(
            "bindAddress must be a non-empty ASCII host name or IP address without spaces, quotes, slashes, or control characters."
                .to_owned(),
        ));
    }
    Ok(())
}

fn read_optional_executable(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<bool, ServerDataError> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::String(value)) => Ok(!value.trim().is_empty()),
        Some(_) => Err(ServerDataError::Config(format!(
            "ServerData config {key} must be a relative executable path or null"
        ))),
    }
}

fn read_nrs_addresses(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<String>, ServerDataError> {
    // SpaceNinjaServer still migrates the deprecated singular `nrsAddress`
    // over `nrsAddresses` when it reloads config. Honor that precedence so a
    // legacy manual value is shown and replaced intentionally, never silently
    // re-overridden by the server.
    if let Some(value) = object.get("nrsAddress") {
        match value {
            serde_json::Value::Null => {}
            serde_json::Value::String(address) if address.trim().is_empty() => {}
            serde_json::Value::String(address) => return Ok(vec![address.clone()]),
            serde_json::Value::Array(values) => {
                return values
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_owned).ok_or_else(|| {
                            ServerDataError::Config(
                                "ServerData config nrsAddress must contain only strings".to_owned(),
                            )
                        })
                    })
                    .collect();
            }
            _ => {
                return Err(ServerDataError::Config(
                    "ServerData config nrsAddress must be a string, string array, or null"
                        .to_owned(),
                ));
            }
        }
    }
    match object.get("nrsAddresses") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    ServerDataError::Config(
                        "ServerData config nrsAddresses must contain only strings".to_owned(),
                    )
                })
            })
            .collect(),
        Some(_) => Err(ServerDataError::Config(
            "ServerData config nrsAddresses must be an array of strings".to_owned(),
        )),
    }
}

fn read_dtls(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<i64>, ServerDataError> {
    match object.get("dtls") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            ServerDataError::Config(
                "ServerData config dtls must be a whole number or null".to_owned(),
            )
        }),
    }
}

fn normalize_administrator_names<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = std::collections::HashSet::new();
    let mut normalized = Vec::new();
    for name in names {
        let trimmed = name.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            normalized.push(trimmed.to_owned());
        }
    }
    normalized
}

fn read_administrator_names(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<String>, ServerDataError> {
    match object.get("administratorNames") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(values)) => {
            let names = values
                .iter()
                .map(|value| {
                    value.as_str().ok_or_else(|| {
                        ServerDataError::Config(
                            "ServerData config administratorNames must contain only strings"
                                .to_owned(),
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(normalize_administrator_names(names))
        }
        Some(_) => Err(ServerDataError::Config(
            "ServerData config administratorNames must be an array of strings".to_owned(),
        )),
    }
}

fn nrs_mode(addresses: &[String], dtls: Option<i64>) -> NrsMode {
    if addresses.is_empty() {
        NrsMode::Off
    } else if dtls == Some(99) && addresses == ["e-nrs.source.wf"] {
        NrsMode::ENrs
    } else if dtls == Some(99) && addresses == ["o-nrs.source.wf"] {
        NrsMode::ONrs
    } else {
        NrsMode::Custom
    }
}

fn parse_server_settings(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<ServerSettingsView, ServerDataError> {
    let nrs_addresses = read_nrs_addresses(object)?;
    let dtls = read_dtls(object)?;
    Ok(ServerSettingsView {
        skip_tutorial: read_bool_setting(object, "skipTutorial", false)?,
        auto_create_account: read_bool_setting(object, "autoCreateAccount", true)?,
        http_port: configured_port(object, "httpPort", DEFAULT_HTTP_PORT)?,
        https_port: configured_port(object, "httpsPort", DEFAULT_HTTPS_PORT)?,
        bind_address: read_string_setting(object, "bindAddress", "127.0.0.1")?,
        my_address: read_string_setting(object, "myAddress", "localhost")?,
        chat_enabled: read_optional_executable(object, "ircExecutable")?,
        hub_enabled: read_optional_executable(object, "hubExecutable")?,
        administrator_names: read_administrator_names(object)?,
        nrs_mode: nrs_mode(&nrs_addresses, dtls),
        nrs_addresses,
        dtls,
    })
}

fn set_if_changed(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    desired: serde_json::Value,
) -> bool {
    if object.get(key) == Some(&desired) {
        false
    } else {
        object.insert(key.to_owned(), desired);
        true
    }
}

fn validate_server_ports(http_port: u16, https_port: u16) -> Result<(), ServerDataError> {
    if http_port == 0 || https_port == 0 || http_port == https_port {
        Err(ServerDataError::Config(
            "HTTP and HTTPS ports must be distinct values from 1 to 65535".to_owned(),
        ))
    } else {
        Ok(())
    }
}

fn inspect_save_directory(path: &Path, label: &str) -> Result<bool, ServerDataError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(ServerDataError::Config(format!(
            "{label} is not a normal directory; refusing to read or write SpaceNinjaServer settings."
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ServerDataError::Config(format!(
            "inspect {label} for SpaceNinjaServer settings: {error}"
        ))),
    }
}

fn inspect_save_file(path: &Path, label: &str) -> Result<bool, ServerDataError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(ServerDataError::Config(format!(
            "{label} is not a normal file; refusing to read or write SpaceNinjaServer settings."
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ServerDataError::Config(format!(
            "inspect {label} for SpaceNinjaServer settings: {error}"
        ))),
    }
}

fn validate_server_data_save_paths(launcher_root: &Path) -> Result<(), ServerDataError> {
    let layout = LauncherLayout::new(launcher_root);
    if !inspect_save_directory(&layout.core_dir(), "OpenWF-Core")? {
        return Ok(());
    }
    let data_root = layout.server_data_dir();
    if !inspect_save_directory(&data_root, "OpenWF-Core\\ServerData")? {
        return Ok(());
    }
    let _ = inspect_save_file(
        &data_root.join("config.json"),
        "OpenWF-Core\\ServerData\\config.json",
    )?;
    Ok(())
}

/// Read editable SpaceNinjaServer settings without creating config or data.
pub fn read_server_settings(launcher_root: &Path) -> Result<ServerSettingsView, ServerDataError> {
    let (object, _) = read_effective_config(launcher_root)?;
    parse_server_settings(&object)
}

/// Merge changed SpaceNinjaServer settings into the generated config, creating
/// it from the pinned runtime template only when a real change is required.
pub fn save_server_settings(
    launcher_root: &Path,
    desired: &ServerSettingsUpdate,
) -> Result<(ServerSettingsView, bool), ServerDataError> {
    let _guard = lock_server_config();
    validate_server_ports(desired.http_port, desired.https_port)?;
    validate_bind_address(&desired.bind_address)?;
    let my_address = normalize_my_address(&desired.my_address)?;
    validate_server_data_save_paths(launcher_root)?;
    let (mut object, source) = read_effective_config(launcher_root)?;
    if source == ConfigSource::Defaults {
        return Err(ServerDataError::Config(
            "Install the OpenWF runtime before changing SpaceNinjaServer settings.".to_owned(),
        ));
    }
    let current = parse_server_settings(&object)?;
    let mut changed = false;
    if desired.skip_tutorial != current.skip_tutorial {
        object.insert(
            "skipTutorial".to_owned(),
            serde_json::Value::Bool(desired.skip_tutorial),
        );
        changed = true;
    }
    if desired.auto_create_account != current.auto_create_account {
        object.insert(
            "autoCreateAccount".to_owned(),
            serde_json::Value::Bool(desired.auto_create_account),
        );
        changed = true;
    }
    if desired.http_port != current.http_port {
        object.insert(
            "httpPort".to_owned(),
            serde_json::Value::from(desired.http_port),
        );
        changed = true;
    }
    if desired.https_port != current.https_port {
        object.insert(
            "httpsPort".to_owned(),
            serde_json::Value::from(desired.https_port),
        );
        changed = true;
    }
    if desired.bind_address != current.bind_address {
        object.insert(
            "bindAddress".to_owned(),
            serde_json::Value::String(desired.bind_address.clone()),
        );
        changed = true;
    }
    if my_address != current.my_address {
        object.insert(
            "myAddress".to_owned(),
            serde_json::Value::String(my_address),
        );
        changed = true;
    }
    if desired.chat_enabled != current.chat_enabled {
        let value = if desired.chat_enabled {
            serde_json::Value::String(crate::optional_services::CHAT_CONFIG_EXECUTABLE.to_owned())
        } else {
            serde_json::Value::Null
        };
        changed |= set_if_changed(&mut object, "ircExecutable", value);
    }
    if desired.hub_enabled != current.hub_enabled {
        let value = if desired.hub_enabled {
            serde_json::Value::String(crate::optional_services::HUB_CONFIG_EXECUTABLE.to_owned())
        } else {
            serde_json::Value::Null
        };
        changed |= set_if_changed(&mut object, "hubExecutable", value);
    }
    let administrator_names = normalize_administrator_names(&desired.administrator_names);
    if administrator_names != current.administrator_names {
        changed |= set_if_changed(
            &mut object,
            "administratorNames",
            serde_json::json!(administrator_names),
        );
    }
    if desired.nrs_mode != current.nrs_mode {
        if object.remove("nrsAddress").is_some() {
            changed = true;
        }
        match desired.nrs_mode {
            NrsMode::Custom => {
                return Err(ServerDataError::Config(
                    "Choose Off, e-nrs, or o-nrs to replace custom NRS settings.".to_owned(),
                ));
            }
            NrsMode::Off => {
                changed |= set_if_changed(&mut object, "nrsAddresses", serde_json::json!([]));
                changed |= set_if_changed(&mut object, "dtls", serde_json::Value::Null);
            }
            NrsMode::ENrs => {
                changed |= set_if_changed(
                    &mut object,
                    "nrsAddresses",
                    serde_json::json!(["e-nrs.source.wf"]),
                );
                changed |= set_if_changed(&mut object, "dtls", serde_json::Value::from(99));
            }
            NrsMode::ONrs => {
                changed |= set_if_changed(
                    &mut object,
                    "nrsAddresses",
                    serde_json::json!(["o-nrs.source.wf"]),
                );
                changed |= set_if_changed(&mut object, "dtls", serde_json::Value::from(99));
            }
        }
    }
    if changed {
        validate_server_data_save_paths(launcher_root)?;
        let config_file = LauncherLayout::new(launcher_root).server_config_file();
        fs::create_dir_all(server_data_root(launcher_root)).map_err(|error| {
            ServerDataError::Config(format!("create OpenWF-Core\\ServerData folder: {error}"))
        })?;
        validate_server_data_save_paths(launcher_root)?;
        write_config_value(&config_file, &serde_json::Value::Object(object.clone()))?;
    }
    Ok((parse_server_settings(&object)?, changed))
}

fn configured_port(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: u16,
) -> Result<u16, ServerDataError> {
    let Some(value) = object.get(key) else {
        return Ok(default);
    };
    let parsed = value
        .as_u64()
        .filter(|port| (1..=u64::from(u16::MAX)).contains(port));
    match parsed {
        Some(port) => Ok(port as u16),
        None => Err(ServerDataError::Config(format!(
            "generated config {key} must be a whole number from 1 to 65535"
        ))),
    }
}

/// Read the effective loopback HTTP port without creating or rewriting config.
/// A missing generated config uses SpaceNinjaServer's default port.
pub(crate) fn read_configured_http_port(launcher_root: &Path) -> Result<u16, ServerDataError> {
    Ok(read_configured_ports(launcher_root)?.0)
}

/// Read both effective loopback ports without creating, migrating or writing.
pub(crate) fn read_configured_ports(launcher_root: &Path) -> Result<(u16, u16), ServerDataError> {
    let (object, _) = read_effective_config(launcher_root)?;
    Ok((
        configured_port(&object, "httpPort", DEFAULT_HTTP_PORT)?,
        configured_port(&object, "httpsPort", DEFAULT_HTTPS_PORT)?,
    ))
}

/// Prepare the external data root, migrate a legacy in-runtime database once,
/// and generate the config passed to SpaceNinjaServer through `--configPath`.
pub fn prepare(
    launcher_root: &Path,
    server_directory: &Path,
) -> Result<PreparedServerData, ServerDataError> {
    if !launcher_root.is_absolute() {
        return Err(ServerDataError::Layout(
            "launcher root must be absolute".to_owned(),
        ));
    }
    let layout = LauncherLayout::new(launcher_root);
    if server_directory != layout.server_dir() {
        return Err(ServerDataError::Layout(format!(
            "server directory {} is not <launcher>\\OpenWF-Core\\SpaceNinjaServer",
            server_directory.display()
        )));
    }
    let _guard = lock_server_config();
    let data_root = server_data_root(launcher_root);
    let database = data_root.join("database");
    fs::create_dir_all(&data_root)
        .map_err(|error| ServerDataError::Migration(format!("create ServerData: {error}")))?;
    let legacy = server_directory.join("database");
    let mut migrated_legacy = false;
    if !directory_has_entries(&database).map_err(|error| {
        ServerDataError::Migration(format!("inspect ServerData database: {error}"))
    })? && directory_has_entries(&legacy)
        .map_err(|error| ServerDataError::Migration(format!("inspect legacy database: {error}")))?
    {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let staging = data_root.join(format!("database.migrating-{stamp}"));
        let (files, bytes) = copy_database_tree(&legacy, &staging)?;
        if files == 0 {
            return Err(ServerDataError::Migration(
                "legacy database contained no files; nothing was activated".to_owned(),
            ));
        }
        if database.is_dir() {
            fs::remove_dir(&database).map_err(|error| {
                ServerDataError::Migration(format!(
                    "replace empty ServerData database directory: {error}"
                ))
            })?;
        }
        fs::rename(&staging, &database).map_err(|error| {
            ServerDataError::Migration(format!("activate migrated database copy: {error}"))
        })?;
        migrated_legacy = true;
        let _ = (files, bytes);
    }
    fs::create_dir_all(&database).map_err(|error| {
        ServerDataError::Migration(format!("create ServerData database: {error}"))
    })?;

    let template_path = server_directory.join("config.json");
    let template: serde_json::Value =
        serde_json::from_slice(&fs::read(&template_path).map_err(|error| {
            ServerDataError::Config(format!("read pinned SNS config template: {error}"))
        })?)
        .map_err(|error| {
            ServerDataError::Config(format!("parse pinned SNS config template: {error}"))
        })?;
    let config_file = data_root.join("config.json");
    let (mut generated, mut changed, is_new) = match fs::read(&config_file) {
        Ok(bytes) => (
            serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|error| {
                ServerDataError::Config(format!("parse generated config: {error}"))
            })?,
            false,
            false,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (template.clone(), true, true)
        }
        Err(error) => {
            return Err(ServerDataError::Config(format!(
                "read generated config: {error}"
            )));
        }
    };
    let template_engine = template
        .get("database")
        .and_then(|database| database.get("engine"))
        .and_then(|engine| engine.as_str())
        .unwrap_or("MongoDB 7.0");
    let object = generated
        .as_object_mut()
        .ok_or_else(|| ServerDataError::Config("generated config is not an object".to_owned()))?;
    if is_new && object.get("skipTutorial") != Some(&serde_json::Value::Bool(false)) {
        object.insert("skipTutorial".to_owned(), serde_json::Value::Bool(false));
        changed = true;
    }
    let database_config = object
        .entry("database")
        .or_insert_with(|| serde_json::json!({}));
    if !database_config.is_object() {
        return Err(ServerDataError::Config(
            "portable mode requires database to be an embedded-object config".to_owned(),
        ));
    }
    let database_config = database_config.as_object_mut().expect("object checked");
    if !database_config.contains_key("engine") {
        database_config.insert(
            "engine".to_owned(),
            serde_json::Value::String(template_engine.to_owned()),
        );
        changed = true;
    }
    let database_path = serde_json::Value::String(database.to_string_lossy().into_owned());
    if database_config.get("dbPath") != Some(&database_path) {
        database_config.insert("dbPath".to_owned(), database_path);
        changed = true;
    }
    // SNS writes its file transport relative to its program directory. In
    // portable mode that would mutate `OpenWF-Core\SpaceNinjaServer\logs` while the server
    // runs. The launcher already captures the same stdout/stderr under the
    // separate `<root>\Launcher\logs\runtime` directory, so disable only the duplicate
    // SNS-owned file transport. Other logger settings and server preferences
    // in the persistent generated config remain intact.
    let logger = object
        .entry("logger")
        .or_insert_with(|| serde_json::json!({}));
    let logger = logger.as_object_mut().ok_or_else(|| {
        ServerDataError::Config("generated config logger is not an object".to_owned())
    })?;
    let logger_files = serde_json::Value::Bool(false);
    if logger.get("files") != Some(&logger_files) {
        logger.insert("files".to_owned(), logger_files);
        changed = true;
    }
    let http_port = configured_port(object, "httpPort", DEFAULT_HTTP_PORT)?;
    let https_port = configured_port(object, "httpsPort", DEFAULT_HTTPS_PORT)?;
    if changed {
        write_config_value(&config_file, &generated)?;
    }
    Ok(PreparedServerData {
        data_root,
        database_directory: database,
        config_file,
        migrated_legacy,
        http_port,
        https_port,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, SERVER_CONFIG_ARGUMENT, prepare, server_data_root,
    };
    use tempfile::tempdir;

    fn make_junction(link: &std::path::Path, target: &std::path::Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
    }

    fn layout() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("home with spaces");
        let server = root.join("OpenWF-Core/SpaceNinjaServer");
        std::fs::create_dir_all(&server).unwrap();
        std::fs::write(
            server.join("config.json"),
            r#"{"database":{"engine":"MongoDB 7.0","dbPath":"./database"},"logger":{"files":true},"httpPort":18080,"custom":"kept"}"#,
        )
        .unwrap();
        (temp, root, server)
    }

    fn update_from(view: &super::ServerSettingsView) -> super::ServerSettingsUpdate {
        super::ServerSettingsUpdate {
            skip_tutorial: view.skip_tutorial,
            auto_create_account: view.auto_create_account,
            http_port: view.http_port,
            https_port: view.https_port,
            bind_address: view.bind_address.clone(),
            my_address: view.my_address.clone(),
            chat_enabled: view.chat_enabled,
            hub_enabled: view.hub_enabled,
            administrator_names: view.administrator_names.clone(),
            nrs_mode: view.nrs_mode,
        }
    }

    #[test]
    fn legacy_profile_database_is_copied_once_and_legacy_is_left_intact() {
        let (_temp, root, server) = layout();
        let legacy = server.join("database");
        std::fs::create_dir_all(legacy.join("journal")).unwrap();
        std::fs::write(legacy.join("collection.wt"), b"profile-data").unwrap();
        std::fs::write(legacy.join("journal").join("j1"), b"journal").unwrap();
        let prepared = prepare(&root, &server).unwrap();
        assert_eq!(prepared.http_port, 18080);
        assert_eq!(prepared.https_port, DEFAULT_HTTPS_PORT);
        assert!(prepared.migrated_legacy);
        assert_eq!(
            std::fs::read(prepared.database_directory.join("collection.wt")).unwrap(),
            b"profile-data"
        );
        assert_eq!(
            std::fs::read(prepared.database_directory.join("journal").join("j1")).unwrap(),
            b"journal"
        );
        assert_eq!(
            std::fs::read(legacy.join("collection.wt")).unwrap(),
            b"profile-data"
        );
        let generated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(generated["custom"], "kept");
        assert_eq!(generated["httpPort"], 18080);
        assert_eq!(
            generated["database"]["dbPath"],
            prepared.database_directory.to_string_lossy().as_ref()
        );
        assert_eq!(generated["logger"]["files"], false);

        // Existing persisted config edits survive; external database wins.
        let mut edited = generated.clone();
        edited["motd"] = serde_json::json!("my local server");
        edited["logger"]["files"] = serde_json::json!(true);
        std::fs::write(&prepared.config_file, serde_json::to_vec(&edited).unwrap()).unwrap();
        std::fs::write(prepared.database_directory.join("new.wt"), b"newer").unwrap();
        std::fs::write(legacy.join("collection.wt"), b"stale legacy").unwrap();
        let again = prepare(&root, &server).unwrap();
        assert!(!again.migrated_legacy);
        let kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&again.config_file).unwrap()).unwrap();
        assert_eq!(kept["motd"], "my local server");
        assert_eq!(kept["logger"]["files"], false);
        assert_eq!(
            std::fs::read(again.database_directory.join("new.wt")).unwrap(),
            b"newer"
        );
        assert_eq!(
            std::fs::read(again.database_directory.join("collection.wt")).unwrap(),
            b"profile-data"
        );
    }

    #[test]
    fn server_data_is_disjoint_from_game_instances_and_runtime_and_argument_is_relative() {
        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let data = server_data_root(&root);
        assert_eq!(prepared.data_root, data);
        assert_eq!(
            data.parent(),
            Some(
                crate::layout::LauncherLayout::new(&root)
                    .core_dir()
                    .as_path()
            )
        );
        assert_ne!(data, root.join("Games").join("44.1.4.1"));
        assert!(!data.starts_with(root.join("Games")));
        assert!(!data.starts_with(root.join("Launcher/runtime")));
        assert!(!root.join("Games").join("44.1.4.1").starts_with(&data));
        let resolved = server.join(SERVER_CONFIG_ARGUMENT);
        assert_eq!(
            resolved.canonicalize().unwrap(),
            prepared.config_file.canonicalize().unwrap()
        );
    }

    #[test]
    fn generated_config_custom_http_and_https_ports_propagate() {
        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let mut edited: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        edited["httpPort"] = serde_json::json!(18443);
        edited["httpsPort"] = serde_json::json!(18444);
        std::fs::write(
            &prepared.config_file,
            serde_json::to_vec_pretty(&edited).unwrap(),
        )
        .unwrap();
        let again = prepare(&root, &server).unwrap();
        assert_eq!(again.http_port, 18443);
        assert_eq!(again.https_port, 18444);
        assert_ne!(again.http_port, DEFAULT_HTTP_PORT);

        edited["httpsPort"] = serde_json::json!(0);
        std::fs::write(&prepared.config_file, serde_json::to_vec(&edited).unwrap()).unwrap();
        let invalid = prepare(&root, &server).expect_err("port zero must fail closed");
        assert!(invalid.to_string().contains("httpsPort"));
    }

    #[test]
    fn server_settings_save_refuses_junctions_at_every_managed_component() {
        use super::{NrsMode, ServerSettingsUpdate, save_server_settings};

        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(outside.join("SpaceNinjaServer")).unwrap();
        std::fs::create_dir_all(outside.join("ServerData")).unwrap();
        std::fs::write(
            outside.join("SpaceNinjaServer/config.json"),
            r#"{"httpPort":18080,"httpsPort":443}"#,
        )
        .unwrap();
        let sentinel = br#"{"httpPort":18080,"httpsPort":443,"custom":"outside keep"}"#;
        let outside_config = outside.join("ServerData/config.json");
        std::fs::write(&outside_config, sentinel).unwrap();
        let desired = ServerSettingsUpdate {
            skip_tutorial: true,
            auto_create_account: false,
            http_port: 18081,
            https_port: 18443,
            bind_address: "0.0.0.0".to_owned(),
            my_address: "26.1.2.3".to_owned(),
            chat_enabled: false,
            hub_enabled: false,
            administrator_names: vec!["TestAdmin".to_owned()],
            nrs_mode: NrsMode::Off,
        };

        let linked_core = root.join("OpenWF-Core");
        make_junction(&linked_core, &outside);
        let error = save_server_settings(&root, &desired)
            .expect_err("OpenWF-Core junction must be refused before reading or writing");
        assert!(error.to_string().contains("OpenWF-Core"), "{error}");
        assert_eq!(std::fs::read(&outside_config).unwrap(), sentinel);
        std::fs::remove_dir(&linked_core).unwrap();

        let core = root.join("OpenWF-Core");
        std::fs::create_dir_all(core.join("SpaceNinjaServer")).unwrap();
        std::fs::write(
            core.join("SpaceNinjaServer/config.json"),
            r#"{"httpPort":18080,"httpsPort":443}"#,
        )
        .unwrap();
        let linked_data = core.join("ServerData");
        make_junction(&linked_data, &outside.join("ServerData"));
        let error = save_server_settings(&root, &desired)
            .expect_err("ServerData junction must be refused before reading or writing");
        assert!(error.to_string().contains("ServerData"), "{error}");
        assert_eq!(std::fs::read(&outside_config).unwrap(), sentinel);
        std::fs::remove_dir(&linked_data).unwrap();

        let data = core.join("ServerData");
        std::fs::create_dir_all(&data).unwrap();
        let linked_config = data.join("config.json");
        make_junction(&linked_config, &outside);
        let error = save_server_settings(&root, &desired)
            .expect_err("config.json junction must be refused before reading or writing");
        assert!(error.to_string().contains("config.json"), "{error}");
        assert_eq!(std::fs::read(&outside_config).unwrap(), sentinel);
        assert_eq!(
            std::fs::read(outside.join("SpaceNinjaServer/config.json")).unwrap(),
            br#"{"httpPort":18080,"httpsPort":443}"#
        );
        std::fs::remove_dir(&linked_config).unwrap();
    }

    #[test]
    fn prepare_does_not_rewrite_an_equivalent_generated_config() {
        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        let compact = serde_json::to_vec(&value).unwrap();
        std::fs::write(&prepared.config_file, &compact).unwrap();

        prepare(&root, &server).unwrap();
        assert_eq!(std::fs::read(&prepared.config_file).unwrap(), compact);
    }

    #[test]
    fn server_settings_merge_preserves_manual_keys_and_skips_unchanged_writes() {
        use super::{
            NrsMode, ServerSettingsUpdate, read_configured_ports, read_server_settings,
            save_server_settings,
        };

        let (_temp, root, server) = layout();
        assert_eq!(read_configured_ports(&root).unwrap(), (18080, 443));
        let template_view = read_server_settings(&root).unwrap();
        let template_update = ServerSettingsUpdate {
            skip_tutorial: template_view.skip_tutorial,
            auto_create_account: template_view.auto_create_account,
            http_port: template_view.http_port,
            https_port: template_view.https_port,
            bind_address: template_view.bind_address.clone(),
            my_address: template_view.my_address.clone(),
            chat_enabled: template_view.chat_enabled,
            hub_enabled: template_view.hub_enabled,
            administrator_names: template_view.administrator_names.clone(),
            nrs_mode: template_view.nrs_mode,
        };
        let (_, changed) = save_server_settings(&root, &template_update).unwrap();
        assert!(!changed);
        assert!(!server_data_root(&root).join("config.json").exists());

        let prepared = prepare(&root, &server).unwrap();
        let manual = serde_json::json!({
            "database": {"engine": "MongoDB 7.0", "dbPath": prepared.database_directory.to_string_lossy(), "manual": true},
            "logger": {"files": false, "fileLevel": "warn", "custom": "keep"},
            "myAddress": "localhost",
            "manual": {"nested": [1, 2, 3]},
            "httpPort": 18080,
            "httpsPort": 443
        });
        let compact = serde_json::to_vec(&manual).unwrap();
        std::fs::write(&prepared.config_file, &compact).unwrap();
        let current = read_server_settings(&root).unwrap();
        let unchanged = ServerSettingsUpdate {
            skip_tutorial: current.skip_tutorial,
            auto_create_account: current.auto_create_account,
            http_port: current.http_port,
            https_port: current.https_port,
            bind_address: current.bind_address.clone(),
            my_address: current.my_address.clone(),
            chat_enabled: current.chat_enabled,
            hub_enabled: current.hub_enabled,
            administrator_names: current.administrator_names.clone(),
            nrs_mode: current.nrs_mode,
        };
        let (_, changed) = save_server_settings(&root, &unchanged).unwrap();
        assert!(!changed);
        assert_eq!(
            std::fs::read(&prepared.config_file).unwrap(),
            compact,
            "an unchanged save must not reformat or rewrite config.json"
        );

        let desired = ServerSettingsUpdate {
            skip_tutorial: true,
            auto_create_account: false,
            http_port: 8080,
            https_port: 8443,
            bind_address: "0.0.0.0".to_owned(),
            my_address: "http://26.1.2.3///".to_owned(),
            chat_enabled: true,
            hub_enabled: true,
            administrator_names: vec!["Alice".to_owned(), "Bob".to_owned()],
            nrs_mode: NrsMode::ENrs,
        };
        let (view, changed) = save_server_settings(&root, &desired).unwrap();
        assert!(changed);
        assert!(view.skip_tutorial);
        assert!(!view.auto_create_account);
        assert!(view.chat_enabled && view.hub_enabled);
        assert_eq!(view.nrs_mode, NrsMode::ENrs);
        assert_eq!(view.nrs_addresses, ["e-nrs.source.wf"]);
        assert_eq!(view.dtls, Some(99));
        assert_eq!(view.bind_address, "0.0.0.0");
        assert_eq!(view.my_address, "26.1.2.3");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(saved["manual"], serde_json::json!({"nested": [1, 2, 3]}));
        assert_eq!(saved["database"]["manual"], true);
        assert_eq!(saved["database"]["dbPath"], manual["database"]["dbPath"]);
        assert_eq!(saved["logger"]["fileLevel"], "warn");
        assert_eq!(saved["logger"]["custom"], "keep");
        assert_eq!(saved["httpPort"], 8080);
        assert_eq!(saved["httpsPort"], 8443);
        assert_eq!(saved["bindAddress"], "0.0.0.0");
        assert_eq!(saved["myAddress"], "26.1.2.3");
        assert_eq!(
            saved["administratorNames"],
            serde_json::json!(["Alice", "Bob"])
        );
        assert_eq!(saved["dtls"], 99);
        assert_eq!(
            saved["ircExecutable"],
            crate::optional_services::CHAT_CONFIG_EXECUTABLE
        );

        let first_saved_bytes = std::fs::read(&prepared.config_file).unwrap();
        let (_, changed_again) = save_server_settings(&root, &desired).unwrap();
        assert!(!changed_again);
        assert_eq!(
            std::fs::read(&prepared.config_file).unwrap(),
            first_saved_bytes
        );

        let disabled = ServerSettingsUpdate {
            chat_enabled: false,
            hub_enabled: false,
            nrs_mode: NrsMode::Off,
            ..desired
        };
        let (off, changed_off) = save_server_settings(&root, &disabled).unwrap();
        assert!(changed_off);
        assert!(!off.chat_enabled && !off.hub_enabled);
        assert_eq!(off.nrs_mode, NrsMode::Off);
        assert!(off.nrs_addresses.is_empty());
        let off_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(off_json["ircExecutable"], serde_json::Value::Null);
        assert_eq!(off_json["hubExecutable"], serde_json::Value::Null);
        assert_eq!(off_json["nrsAddresses"], serde_json::json!([]));
        assert_eq!(off_json["dtls"], serde_json::Value::Null);
    }

    #[test]
    fn deprecated_singular_nrs_address_is_honored_and_replaced_explicitly() {
        use super::{NrsMode, ServerSettingsUpdate, read_server_settings, save_server_settings};

        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        legacy["nrsAddress"] = serde_json::json!("e-nrs.source.wf");
        legacy["nrsAddresses"] =
            serde_json::json!(["ignored-because-sns-migrates-the-singular-key"]);
        legacy["dtls"] = serde_json::json!(99);
        std::fs::write(&prepared.config_file, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let view = read_server_settings(&root).unwrap();
        assert_eq!(view.nrs_mode, NrsMode::ENrs);
        assert_eq!(view.nrs_addresses, ["e-nrs.source.wf"]);
        let update = ServerSettingsUpdate {
            skip_tutorial: view.skip_tutorial,
            auto_create_account: view.auto_create_account,
            http_port: view.http_port,
            https_port: view.https_port,
            bind_address: view.bind_address.clone(),
            my_address: view.my_address.clone(),
            chat_enabled: view.chat_enabled,
            hub_enabled: view.hub_enabled,
            administrator_names: view.administrator_names.clone(),
            nrs_mode: NrsMode::Off,
        };
        let (off, changed) = save_server_settings(&root, &update).unwrap();
        assert!(changed);
        assert_eq!(off.nrs_mode, NrsMode::Off);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert!(saved.get("nrsAddress").is_none());
        assert_eq!(saved["nrsAddresses"], serde_json::json!([]));
        assert_eq!(saved["dtls"], serde_json::Value::Null);
    }

    #[test]
    fn administrator_names_are_optional_trimmed_and_case_insensitively_deduplicated() {
        use super::{ServerSettingsUpdate, prepare, read_server_settings, save_server_settings};

        let (_temp, root, server) = layout();
        assert!(
            read_server_settings(&root)
                .unwrap()
                .administrator_names
                .is_empty()
        );
        let prepared = prepare(&root, &server).unwrap();
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        config["administratorNames"] =
            serde_json::json!([" Alice ", "alice", "Bob", "  ", "BOB", "Carol"]);
        config["unrelated"] = serde_json::json!({"keep": [1, 2, 3]});
        std::fs::write(&prepared.config_file, serde_json::to_vec(&config).unwrap()).unwrap();

        let view = read_server_settings(&root).unwrap();
        assert_eq!(view.administrator_names, ["Alice", "Bob", "Carol"]);
        let unchanged = ServerSettingsUpdate {
            skip_tutorial: view.skip_tutorial,
            auto_create_account: view.auto_create_account,
            http_port: view.http_port,
            https_port: view.https_port,
            bind_address: view.bind_address.clone(),
            my_address: view.my_address.clone(),
            chat_enabled: view.chat_enabled,
            hub_enabled: view.hub_enabled,
            administrator_names: view.administrator_names.clone(),
            nrs_mode: view.nrs_mode,
        };
        let before = std::fs::read(&prepared.config_file).unwrap();
        let (_, changed) = save_server_settings(&root, &unchanged).unwrap();
        assert!(!changed);
        assert_eq!(std::fs::read(&prepared.config_file).unwrap(), before);

        let desired = ServerSettingsUpdate {
            administrator_names: vec![
                " Alice ".to_owned(),
                "newadmin".to_owned(),
                "NEWADMIN".to_owned(),
                "Bob".to_owned(),
            ],
            ..unchanged
        };
        let (saved, changed) = save_server_settings(&root, &desired).unwrap();
        assert!(changed);
        assert_eq!(saved.administrator_names, ["Alice", "newadmin", "Bob"]);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(
            written["administratorNames"],
            serde_json::json!(["Alice", "newadmin", "Bob"])
        );
        assert_eq!(written["unrelated"], serde_json::json!({"keep": [1, 2, 3]}));
        assert_eq!(
            written["database"]["dbPath"],
            prepared.database_directory.to_string_lossy().as_ref()
        );

        config["administratorNames"] = serde_json::json!("not-an-array");
        std::fs::write(&prepared.config_file, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(read_server_settings(&root).is_err());
    }

    #[test]
    fn new_generated_config_keeps_auto_accounts_and_disables_skip_tutorial_without_overwriting_saved_values()
     {
        use super::{prepare, read_server_settings};

        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        let server = root.join("OpenWF-Core/SpaceNinjaServer");
        std::fs::create_dir_all(&server).unwrap();
        std::fs::write(
            server.join("config.json"),
            r#"{"database":{"engine":"MongoDB 7.0","dbPath":"./database"},"logger":{"files":true},"skipTutorial":true}"#,
        )
        .unwrap();

        let before_generation = read_server_settings(&root).unwrap();
        assert!(!before_generation.skip_tutorial);
        assert!(before_generation.auto_create_account);

        let prepared = prepare(&root, &server).unwrap();
        let generated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(generated["skipTutorial"], false);
        assert_ne!(generated["autoCreateAccount"], false);
        let generated_view = read_server_settings(&root).unwrap();
        assert!(!generated_view.skip_tutorial);
        assert!(generated_view.auto_create_account);

        let mut saved = generated;
        saved["skipTutorial"] = serde_json::json!(true);
        saved["autoCreateAccount"] = serde_json::json!(false);
        saved["manual"] = serde_json::json!("keep");
        std::fs::write(&prepared.config_file, serde_json::to_vec(&saved).unwrap()).unwrap();
        let before_second_prepare = std::fs::read(&prepared.config_file).unwrap();
        prepare(&root, &server).unwrap();
        assert_eq!(
            std::fs::read(&prepared.config_file).unwrap(),
            before_second_prepare,
            "an existing user's saved skipTutorial value must never be overwritten"
        );
        let preserved = read_server_settings(&root).unwrap();
        assert!(preserved.skip_tutorial);
        assert!(!preserved.auto_create_account);
    }

    #[test]
    fn fallback_label_apply_restore_and_crash_recovery_preserve_the_exact_prior_value() {
        use super::{
            apply_server_fallback_label, fallback_state_path, prepare,
            recover_server_fallback_label,
        };

        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let state_path = fallback_state_path(&root);
        let read_config = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap()
        };

        // Prior key absent: apply writes the build label and recovery removes it.
        apply_server_fallback_label(&root, "2012.12.31.16.20/").unwrap();
        assert_eq!(read_config()["fallbackBuildLabel"], "2012.12.31.16.20/");
        assert!(state_path.is_file());
        assert!(recover_server_fallback_label(&root).unwrap());
        assert!(read_config().get("fallbackBuildLabel").is_none());
        assert!(!state_path.exists());

        // Prior key present: explicit restore puts the exact old value back.
        let mut configured = read_config();
        configured["fallbackBuildLabel"] = serde_json::json!("manual-existing/");
        configured["manual"] = serde_json::json!({"keep": [1, 2, 3]});
        std::fs::write(
            &prepared.config_file,
            serde_json::to_vec_pretty(&configured).unwrap(),
        )
        .unwrap();
        apply_server_fallback_label(&root, "2013.01.04.10.41/").unwrap();
        assert_eq!(read_config()["fallbackBuildLabel"], "2013.01.04.10.41/");
        assert!(recover_server_fallback_label(&root).unwrap());
        let restored = read_config();
        assert_eq!(restored["fallbackBuildLabel"], "manual-existing/");
        assert_eq!(restored["manual"], serde_json::json!({"keep": [1, 2, 3]}));
        assert!(!state_path.exists());

        // Simulated crash: a fresh process only calls recovery (as launch does)
        // and gets the prior value back without any in-memory guard state.
        apply_server_fallback_label(&root, "2012.12.31.16.20/").unwrap();
        assert!(recover_server_fallback_label(&root).unwrap());
        assert_eq!(read_config()["fallbackBuildLabel"], "manual-existing/");
        assert!(!state_path.exists());
        assert!(!recover_server_fallback_label(&root).unwrap());

        // A manual edit away from the applied value is not clobbered.
        apply_server_fallback_label(&root, "2012.12.31.16.20/").unwrap();
        let mut manually_changed = read_config();
        manually_changed["fallbackBuildLabel"] = serde_json::json!("my-own-label/");
        std::fs::write(
            &prepared.config_file,
            serde_json::to_vec_pretty(&manually_changed).unwrap(),
        )
        .unwrap();
        assert!(!recover_server_fallback_label(&root).unwrap());
        assert_eq!(read_config()["fallbackBuildLabel"], "my-own-label/");
        assert!(!state_path.exists());
    }

    #[test]
    fn save_server_settings_serializes_with_fallback_label_recovery() {
        use super::{
            NrsMode, ServerSettingsUpdate, apply_server_fallback_label, prepare,
            read_server_settings, recover_server_fallback_label, save_server_settings,
        };
        for round in 0..12 {
            let (_temp, root, server) = layout();
            let _prepared = prepare(&root, &server).unwrap();
            apply_server_fallback_label(&root, "2012.12.31.16.20/").unwrap();
            let view = read_server_settings(&root).unwrap();
            let update = ServerSettingsUpdate {
                skip_tutorial: !view.skip_tutorial,
                auto_create_account: view.auto_create_account,
                http_port: view.http_port,
                https_port: view.https_port,
                bind_address: view.bind_address.clone(),
                my_address: view.my_address.clone(),
                chat_enabled: view.chat_enabled,
                hub_enabled: view.hub_enabled,
                administrator_names: view.administrator_names.clone(),
                nrs_mode: match view.nrs_mode {
                    NrsMode::Custom => NrsMode::Off,
                    other => other,
                },
            };
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let save_root = root.clone();
            let recover_root = root.clone();
            let save_barrier = std::sync::Arc::clone(&barrier);
            let recover_barrier = std::sync::Arc::clone(&barrier);
            let save_update = update.clone();
            let saver = std::thread::spawn(move || {
                save_barrier.wait();
                save_server_settings(&save_root, &save_update).unwrap();
            });
            let recoverer = std::thread::spawn(move || {
                recover_barrier.wait();
                recover_server_fallback_label(&recover_root).unwrap();
            });
            saver.join().unwrap();
            recoverer.join().unwrap();
            let config: serde_json::Value = serde_json::from_slice(
                &std::fs::read(server_data_root(&root).join("config.json")).unwrap(),
            )
            .unwrap();
            assert!(
                config.get("fallbackBuildLabel").is_none(),
                "round {round}: a concurrent save must not permanently bake the fallback label"
            );
            assert_eq!(config["skipTutorial"], update.skip_tutorial);
        }
    }

    #[test]
    fn server_settings_default_and_preserve_bind_and_my_address() {
        use super::{prepare, read_server_settings, save_server_settings};

        let (_temp, root, server) = layout();
        let defaults = read_server_settings(&root).unwrap();
        assert_eq!(defaults.bind_address, "127.0.0.1");
        assert_eq!(defaults.my_address, "localhost");

        let prepared = prepare(&root, &server).unwrap();
        let mut manual: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        manual["bindAddress"] = serde_json::json!("192.168.1.44");
        manual["myAddress"] = serde_json::json!("26.0.0.9");
        manual["manual"] = serde_json::json!({"keep": [1, 2, 3]});
        std::fs::write(&prepared.config_file, serde_json::to_vec(&manual).unwrap()).unwrap();
        let custom = read_server_settings(&root).unwrap();
        assert_eq!(custom.bind_address, "192.168.1.44");
        assert_eq!(custom.my_address, "26.0.0.9");

        let before = std::fs::read(&prepared.config_file).unwrap();
        let (_, changed) = save_server_settings(&root, &update_from(&custom)).unwrap();
        assert!(!changed);
        assert_eq!(std::fs::read(&prepared.config_file).unwrap(), before);

        let mut altered = update_from(&custom);
        altered.skip_tutorial = !custom.skip_tutorial;
        let (saved, changed) = save_server_settings(&root, &altered).unwrap();
        assert!(changed);
        assert_eq!(saved.bind_address, "192.168.1.44");
        assert_eq!(saved.my_address, "26.0.0.9");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        assert_eq!(written["bindAddress"], "192.168.1.44");
        assert_eq!(written["myAddress"], "26.0.0.9");
        assert_eq!(written["manual"], serde_json::json!({"keep": [1, 2, 3]}));
    }

    #[test]
    fn my_address_normalizes_scheme_and_trailing_slashes_and_defaults_empty() {
        use super::{prepare, read_server_settings, save_server_settings};

        for (input, expected) in [
            ("http://26.1.2.3", "26.1.2.3"),
            ("HTTP://26.1.2.3/", "26.1.2.3"),
            ("https://Example.COM///", "Example.COM"),
            ("  HtTpS://play.example.test/  ", "play.example.test"),
            ("localhost", "localhost"),
            ("http://", "localhost"),
            ("https:///", "localhost"),
            ("", "localhost"),
            ("   ", "localhost"),
        ] {
            let (_temp, root, server) = layout();
            let prepared = prepare(&root, &server).unwrap();
            let mut seeded: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
            seeded["myAddress"] = serde_json::json!("seed.invalid");
            std::fs::write(&prepared.config_file, serde_json::to_vec(&seeded).unwrap()).unwrap();
            let current = read_server_settings(&root).unwrap();
            let mut desired = update_from(&current);
            desired.bind_address = "0.0.0.0".to_owned();
            desired.my_address = input.to_owned();
            let (saved, _) = save_server_settings(&root, &desired)
                .unwrap_or_else(|error| panic!("rejected {input:?}: {error}"));
            assert_eq!(saved.my_address, expected, "input {input:?}");
            let written: serde_json::Value = serde_json::from_slice(
                &std::fs::read(server_data_root(&root).join("config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(written["myAddress"], expected, "input {input:?}");
            assert_eq!(written["bindAddress"], "0.0.0.0");
        }

        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
        config["myAddress"] = serde_json::json!("26.9.9.9");
        std::fs::write(&prepared.config_file, serde_json::to_vec(&config).unwrap()).unwrap();
        let current = read_server_settings(&root).unwrap();
        let mut desired = update_from(&current);
        desired.my_address = "   ".to_owned();
        let (saved, changed) = save_server_settings(&root, &desired).unwrap();
        assert!(
            changed,
            "clearing a non-default address must write localhost"
        );
        assert_eq!(saved.my_address, "localhost");
    }

    #[test]
    fn my_address_rejects_unsafe_values_without_writing() {
        use super::{prepare, read_server_settings, save_server_settings};

        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let before = std::fs::read(&prepared.config_file).unwrap();
        let current = read_server_settings(&root).unwrap();
        for bad in [
            "bad host",
            "bad\thost",
            "bad\nhost",
            "bad\rhost",
            "bad\u{7f}host",
            "bad\"host",
            "bad'host",
            "host/path",
            "host\\path",
            "host:8080",
            "https://host:8080/",
            "user@host",
            "host?query",
            "host#fragment",
            "münich",
        ] {
            let mut desired = update_from(&current);
            desired.my_address = bad.to_owned();
            let error = save_server_settings(&root, &desired)
                .expect_err("unsafe myAddress must be rejected");
            assert!(
                error.to_string().contains("myAddress"),
                "unexpected error for {bad:?}: {error}"
            );
            assert_eq!(
                std::fs::read(&prepared.config_file).unwrap(),
                before,
                "rejected myAddress {bad:?} must not rewrite config.json"
            );
        }
    }

    #[test]
    fn bind_address_accepts_loopback_wildcard_and_custom_hosts_and_rejects_unsafe_values() {
        use super::{prepare, read_server_settings, save_server_settings};

        for accepted in [
            "127.0.0.1",
            "0.0.0.0",
            "192.168.1.20",
            "my-host.local",
            "::1",
        ] {
            let (_temp, root, server) = layout();
            let prepared = prepare(&root, &server).unwrap();
            let mut seeded: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&prepared.config_file).unwrap()).unwrap();
            seeded["bindAddress"] = serde_json::json!("10.0.0.1");
            std::fs::write(&prepared.config_file, serde_json::to_vec(&seeded).unwrap()).unwrap();
            let current = read_server_settings(&root).unwrap();
            let mut desired = update_from(&current);
            desired.bind_address = accepted.to_owned();
            let (saved, _) = save_server_settings(&root, &desired)
                .unwrap_or_else(|error| panic!("rejected bindAddress {accepted:?}: {error}"));
            assert_eq!(saved.bind_address, accepted);
            let written: serde_json::Value = serde_json::from_slice(
                &std::fs::read(server_data_root(&root).join("config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(written["bindAddress"], accepted);
        }

        let (_temp, root, server) = layout();
        let prepared = prepare(&root, &server).unwrap();
        let before = std::fs::read(&prepared.config_file).unwrap();
        let current = read_server_settings(&root).unwrap();
        for bad in [
            "",
            " ",
            "bad host",
            "bad\thost",
            "bad\nhost",
            "bad\rhost",
            "bad\u{7f}host",
            "bad\"host",
            "bad'host",
            "host/path",
            "host\\path",
            "münich",
        ] {
            let mut desired = update_from(&current);
            desired.bind_address = bad.to_owned();
            let error = save_server_settings(&root, &desired)
                .expect_err("unsafe bindAddress must be rejected");
            assert!(
                error.to_string().contains("bindAddress"),
                "unexpected error for {bad:?}: {error}"
            );
            assert_eq!(
                std::fs::read(&prepared.config_file).unwrap(),
                before,
                "rejected bindAddress {bad:?} must not rewrite config.json"
            );
        }
    }
}
