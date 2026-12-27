use std::{
    net::IpAddr,
    path::{Component, Path},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// Default local SpaceNinjaServer HTTP port used by the verified runtime.
pub const DEFAULT_HTTP_PORT: u16 = 80;
/// Default local SpaceNinjaServer HTTPS port used by the verified runtime.
pub const DEFAULT_HTTPS_PORT: u16 = 443;

/// Loopback-only service endpoints written into the Bootstrapper config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEndpoints {
    pub server_host: String,
    pub http_port: u16,
    pub https_port: u16,
}

impl LocalEndpoints {
    /// Loopback host with explicit HTTP/HTTPS ports. No port forwarding is set.
    pub fn loopback(http_port: u16, https_port: u16) -> Result<Self, ClientConfigError> {
        if http_port == 0 || https_port == 0 || http_port == https_port {
            return Err(ClientConfigError::InvalidPorts);
        }
        Ok(Self {
            server_host: "127.0.0.1".to_owned(),
            http_port,
            https_port,
        })
    }
}

/// Rejected client configuration values.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ClientConfigError {
    #[error("profile directory must be an absolute path")]
    ProfileDirectoryNotAbsolute,
    #[error("HTTP and HTTPS ports must be distinct and non-zero")]
    InvalidPorts,
    #[error("Stage 1 local play requires a loopback server host")]
    HostNotLoopback,
    #[error("unsupported graphics driver; use dx9, dx10, dx11, or dx12")]
    UnsupportedGraphicsDriver,
    #[error("Client Config.json is not valid JSON: {0}")]
    InvalidJson(String),
    #[error("could not serialize Client Config.json: {0}")]
    Serialization(String),
    #[error("Client Config.json must contain a JSON object")]
    NotObject,
    #[error("invalid Bootstrapper setting: {0}")]
    InvalidSetting(String),
}

/// Result of merging only explicit Bootstrapper settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfigMerge {
    /// Serialized object when changed; otherwise the original bytes (or empty
    /// bytes when there was no file and no requested change).
    pub bytes: Vec<u8>,
    pub changed: bool,
}

/// Non-loopback server target read from a client-only Client Config.json.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalServerTarget {
    pub server_host: String,
    pub http_port: u16,
}

/// Result of reconciling only launcher-managed `auto_start_scripts` entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoStartScriptsMerge {
    /// New config bytes when changed; the original bytes (or empty bytes when
    /// there was no file) when nothing needed to change.
    pub bytes: Vec<u8>,
    pub changed: bool,
    /// Entries present in the result that the launcher inserted and therefore
    /// owns. Pre-existing manual entries are never included.
    pub managed_entries: Vec<String>,
}

/// The upstream Bootstrapper uses this relative path below `OpenWF/Scripts`
/// when `auto_start_scripts` is absent. Making additions explicit preserves
/// that implicit default instead of silently disabling it.
const DEFAULT_AUTO_START_SCRIPT: &str = "samples/Chat Commands.pluto";

/// Common official Bootstrapper settings exposed by the Config tab.
///
/// `autologin_password` is intentionally absent. The Bootstrapper's Whirlpool
/// hash is preserved as an unknown/manual key and is never read into the view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientQuickSettings {
    /// Server host passed to the Bootstrapper for external-server launches.
    /// Missing values use the documented loopback default.
    pub server_host: String,
    /// Server HTTP port for external-server launches.
    pub http_port: u16,
    /// Server HTTPS port for external-server launches.
    pub https_port: u16,
    pub fallback_language: String,
    #[serde(rename = "fallback_languageVO")]
    pub fallback_language_vo: String,
    #[serde(rename = "fallback_graphicsDriver")]
    pub fallback_graphics_driver: String,
    #[serde(rename = "fallback_windowMode")]
    pub fallback_window_mode: i32,
    pub fov_override: f64,
    pub skip_mission_start_timer: bool,
    pub pause_always_stops_time: bool,
    /// Keep the Bootstrapper debug console open while playing.
    #[serde(default)]
    pub keep_console_open: bool,
    pub autologin: bool,
    pub autologin_email: String,
    /// Used by the official NRS-enabled Bootstrapper branch. Current 0.14.2
    /// does not document or read this optional key, so it is preserved as a
    /// compatibility setting rather than required for local play.
    pub disable_nrs_connection: bool,
}

impl Default for ClientQuickSettings {
    fn default() -> Self {
        Self {
            server_host: "127.0.0.1".to_owned(),
            http_port: DEFAULT_HTTP_PORT,
            https_port: DEFAULT_HTTPS_PORT,
            fallback_language: "en".to_owned(),
            fallback_language_vo: "en".to_owned(),
            fallback_graphics_driver: "dx11".to_owned(),
            fallback_window_mode: -1,
            fov_override: 0.0,
            skip_mission_start_timer: false,
            pause_always_stops_time: false,
            keep_console_open: false,
            autologin: false,
            autologin_email: String::new(),
            disable_nrs_connection: false,
        }
    }
}

impl ClientQuickSettings {
    /// Normalize and validate values before they are written to disk.
    pub fn normalized(mut self) -> Result<Self, ClientConfigError> {
        self.server_host = normalize_quick_server_host(&self.server_host)?;
        if self.http_port == 0 || self.https_port == 0 || self.http_port == self.https_port {
            return Err(ClientConfigError::InvalidPorts);
        }
        self.fallback_language = normalize_language("fallback_language", &self.fallback_language)?;
        self.fallback_language_vo =
            normalize_language("fallback_languageVO", &self.fallback_language_vo)?;
        self.fallback_graphics_driver = self.fallback_graphics_driver.trim().to_ascii_lowercase();
        if !matches!(
            self.fallback_graphics_driver.as_str(),
            "dx9" | "dx10" | "dx11" | "dx12"
        ) {
            return Err(ClientConfigError::UnsupportedGraphicsDriver);
        }
        if !(-1..=2).contains(&self.fallback_window_mode) {
            return Err(ClientConfigError::InvalidSetting(
                "fallback_windowMode must be -1 (game default), 0 (windowed), 1 (fullscreen), or 2 (borderless, U40+)."
                    .to_owned(),
            ));
        }
        if !self.fov_override.is_finite()
            || (self.fov_override != 0.0 && !(1.0..=226.0).contains(&self.fov_override))
        {
            return Err(ClientConfigError::InvalidSetting(
                "fov_override must be 0 (off) or a number from 1 to 226.".to_owned(),
            ));
        }
        if self.fov_override == 0.0 {
            self.fov_override = 0.0;
        }
        if self.autologin_email.len() > 254 || self.autologin_email.chars().any(char::is_control) {
            return Err(ClientConfigError::InvalidSetting(
                "autologin_email must be a single-line string of at most 254 characters."
                    .to_owned(),
            ));
        }
        self.autologin_email = self.autologin_email.trim().to_ascii_lowercase();
        Ok(self)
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

/// Normalize the quick-setting server host. A pasted `http://` or `https://`
/// prefix and trailing slashes are removed, an empty value falls back to
/// loopback, and anything that is not a plain host name or IP is rejected.
fn normalize_quick_server_host(value: &str) -> Result<String, ClientConfigError> {
    let trimmed = value.trim();
    let without_scheme = strip_leading_scheme(trimmed);
    let host = without_scheme.trim_end_matches('/');
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let is_ip_address = host.parse::<IpAddr>().is_ok();
    if !host.is_ascii()
        || host.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '"' | '\'' | '/' | '\\' | '@' | '?' | '#')
                || (character == ':' && !is_ip_address)
        })
    {
        return Err(ClientConfigError::InvalidSetting(
            "server_host must be a host name or IP address without a scheme, path, port, quotes, whitespace, or control characters."
                .to_owned(),
        ));
    }
    Ok(host.to_owned())
}

fn normalize_language(key: &str, value: &str) -> Result<String, ClientConfigError> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.len() > 16
        || !normalized
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(ClientConfigError::InvalidSetting(format!(
            "{key} must be an empty or short ASCII language code such as en, zh, or ru."
        )));
    }
    Ok(normalized)
}

fn parse_client_object(existing: Option<&[u8]>) -> Result<Map<String, Value>, ClientConfigError> {
    let Some(bytes) = existing else {
        return Ok(Map::new());
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| ClientConfigError::InvalidJson(error.to_string()))?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(ClientConfigError::NotObject),
    }
}

fn serialize_client_object(object: &Map<String, Value>) -> Result<Vec<u8>, ClientConfigError> {
    let mut bytes = serde_json::to_vec_pretty(object)
        .map_err(|error| ClientConfigError::Serialization(error.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn read_optional_string(
    object: &Map<String, Value>,
    key: &str,
    default: &str,
) -> Result<String, ClientConfigError> {
    match object.get(key) {
        None => Ok(default.to_owned()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ClientConfigError::InvalidSetting(format!(
            "{key} must be a JSON string."
        ))),
    }
}

fn read_optional_bool(
    object: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, ClientConfigError> {
    match object.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ClientConfigError::InvalidSetting(format!(
            "{key} must be true or false."
        ))),
    }
}

fn read_optional_port(
    object: &Map<String, Value>,
    key: &str,
    default: u16,
) -> Result<u16, ClientConfigError> {
    match object.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                ClientConfigError::InvalidSetting(format!(
                    "{key} must be a whole number from 1 to 65535."
                ))
            }),
    }
}

/// Read the common settings without changing the source JSON. Missing fields
/// use the Bootstrapper's documented or source-confirmed defaults.
pub fn read_client_quick_settings(
    existing: Option<&[u8]>,
) -> Result<ClientQuickSettings, ClientConfigError> {
    let object = parse_client_object(existing)?;
    let fallback_window_mode = match object.get("fallback_windowMode") {
        None => -1,
        Some(value) => value
            .as_i64()
            .and_then(|mode| i32::try_from(mode).ok())
            .ok_or_else(|| {
                ClientConfigError::InvalidSetting(
                    "fallback_windowMode must be a whole number from -1 to 2.".to_owned(),
                )
            })?,
    };
    let fov_override = match object.get("fov_override") {
        None => 0.0,
        Some(value) => value.as_f64().ok_or_else(|| {
            ClientConfigError::InvalidSetting("fov_override must be a number.".to_owned())
        })?,
    };
    ClientQuickSettings {
        server_host: read_optional_string(&object, "server_host", "127.0.0.1")?,
        http_port: read_optional_port(&object, "http_port", DEFAULT_HTTP_PORT)?,
        https_port: read_optional_port(&object, "https_port", DEFAULT_HTTPS_PORT)?,
        fallback_language: read_optional_string(&object, "fallback_language", "en")?,
        fallback_language_vo: read_optional_string(&object, "fallback_languageVO", "en")?,
        fallback_graphics_driver: read_optional_string(&object, "fallback_graphicsDriver", "dx11")?,
        fallback_window_mode,
        fov_override,
        skip_mission_start_timer: read_optional_bool(&object, "skip_mission_start_timer", false)?,
        pause_always_stops_time: read_optional_bool(&object, "pause_always_stops_time", false)?,
        keep_console_open: read_optional_bool(&object, "keep_console_open", false)?,
        autologin: read_optional_bool(&object, "autologin", false)?,
        autologin_email: read_optional_string(&object, "autologin_email", "")?,
        disable_nrs_connection: read_optional_bool(&object, "disable_nrs_connection", false)?,
    }
    .normalized()
}

/// Read the external server target for legacy command-line launch arguments.
///
/// Missing fields use the Bootstrapper defaults. Non-loopback hosts are
/// allowed, but an empty host or one containing whitespace or control
/// characters is rejected before it can reach a game command line.
pub fn read_external_server_target(
    existing: Option<&[u8]>,
) -> Result<ExternalServerTarget, ClientConfigError> {
    let object = parse_client_object(existing)?;
    let server_host = read_optional_string(&object, "server_host", "127.0.0.1")?;
    if server_host.is_empty()
        || server_host
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(ClientConfigError::InvalidSetting(
            "server_host must be a non-empty host name or IP address without whitespace or control characters."
                .to_owned(),
        ));
    }
    let http_port = match object.get("http_port") {
        None => DEFAULT_HTTP_PORT,
        Some(value) => value
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                ClientConfigError::InvalidSetting(
                    "http_port must be a whole number from 1 to 65535.".to_owned(),
                )
            })?,
    };
    Ok(ExternalServerTarget {
        server_host,
        http_port,
    })
}

/// Apply only launcher-owned routing fields for a launch.
///
/// All other keys, including manual Bootstrapper preferences and any stored
/// autologin hash, are retained. An existing file is never reformatted or
/// rewritten when all four fields already match.
pub fn merge_local_client_config(
    existing: Option<&[u8]>,
    profile_directory: &Path,
    endpoints: &LocalEndpoints,
) -> Result<ClientConfigMerge, ClientConfigError> {
    if !profile_directory.is_absolute() {
        return Err(ClientConfigError::ProfileDirectoryNotAbsolute);
    }
    validate_loopback_host(&endpoints.server_host)?;
    if endpoints.http_port == 0
        || endpoints.https_port == 0
        || endpoints.http_port == endpoints.https_port
    {
        return Err(ClientConfigError::InvalidPorts);
    }
    let profile_text = profile_directory
        .to_str()
        .ok_or(ClientConfigError::ProfileDirectoryNotAbsolute)?;
    let mut object = parse_client_object(existing)?;
    let mut changed = false;
    for (key, desired) in [
        ("server_host", Value::String(endpoints.server_host.clone())),
        ("http_port", Value::from(endpoints.http_port)),
        ("https_port", Value::from(endpoints.https_port)),
        ("forced_profile_dir", Value::String(profile_text.to_owned())),
    ] {
        if object.get(key) != Some(&desired) {
            object.insert(key.to_owned(), desired);
            changed = true;
        }
    }
    if !changed {
        return Ok(ClientConfigMerge {
            bytes: existing.unwrap_or_default().to_vec(),
            changed: false,
        });
    }
    Ok(ClientConfigMerge {
        bytes: serialize_client_object(&object)?,
        changed: true,
    })
}

/// Set only the launcher-owned profile directory for a client-only launch.
///
/// Every user-configured key is retained verbatim, including `server_host`,
/// `http_port`, `https_port`, `autologin_password`, `auto_start_scripts`, and
/// any manual fields. An existing file whose routing is already unchanged is
/// returned byte-for-byte without reserialization.
pub fn merge_external_client_config(
    existing: Option<&[u8]>,
    profile_directory: &Path,
) -> Result<ClientConfigMerge, ClientConfigError> {
    if !profile_directory.is_absolute() {
        return Err(ClientConfigError::ProfileDirectoryNotAbsolute);
    }
    let profile_text = profile_directory
        .to_str()
        .ok_or(ClientConfigError::ProfileDirectoryNotAbsolute)?;
    let desired = Value::String(profile_text.to_owned());
    let mut object = parse_client_object(existing)?;
    if object.get("forced_profile_dir") == Some(&desired) {
        return Ok(ClientConfigMerge {
            bytes: existing.unwrap_or_default().to_vec(),
            changed: false,
        });
    }
    object.insert("forced_profile_dir".to_owned(), desired);
    Ok(ClientConfigMerge {
        bytes: serialize_client_object(&object)?,
        changed: true,
    })
}

/// Merge only quick settings whose effective value changed. Manual keys and
/// raw values for untouched settings remain as they were.
pub fn merge_client_quick_settings(
    existing: Option<&[u8]>,
    desired: &ClientQuickSettings,
) -> Result<ClientConfigMerge, ClientConfigError> {
    let current = read_client_quick_settings(existing)?;
    let desired = desired.clone().normalized()?;
    if desired == current {
        return Ok(ClientConfigMerge {
            bytes: existing.unwrap_or_default().to_vec(),
            changed: false,
        });
    }
    let mut object = parse_client_object(existing)?;
    let current_value = serde_json::to_value(&current)
        .map_err(|error| ClientConfigError::Serialization(error.to_string()))?;
    let desired_value = serde_json::to_value(&desired)
        .map_err(|error| ClientConfigError::Serialization(error.to_string()))?;
    let current_fields = current_value
        .as_object()
        .ok_or(ClientConfigError::NotObject)?;
    let desired_fields = desired_value
        .as_object()
        .ok_or(ClientConfigError::NotObject)?;
    let mut changed = false;
    for (key, value) in desired_fields {
        if current_fields.get(key) != Some(value) {
            object.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    if !changed {
        return Ok(ClientConfigMerge {
            bytes: existing.unwrap_or_default().to_vec(),
            changed: false,
        });
    }
    Ok(ClientConfigMerge {
        bytes: serialize_client_object(&object)?,
        changed: true,
    })
}

fn validate_auto_start_script_path(value: &str) -> Result<(), ClientConfigError> {
    let path = Path::new(value);
    let invalid_components = value
        .split(['/', '\\'])
        .any(|part| part.is_empty() || part == "." || part == "..");
    let only_normal_components = path
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    if value.is_empty()
        || value.len() > 260
        || value.trim() != value
        || value.chars().any(char::is_control)
        || value.contains(':')
        || value.starts_with(['/', '\\'])
        || value.ends_with(['/', '\\'])
        || path.is_absolute()
        || invalid_components
        || !only_normal_components
    {
        Err(ClientConfigError::InvalidSetting(
            "Launcher-managed auto_start_scripts entries must be plain relative script paths without control characters."
                .to_owned(),
        ))
    } else {
        Ok(())
    }
}

fn auto_start_script_key(value: &str) -> String {
    value.replace('\\', "/").to_ascii_lowercase()
}

fn read_auto_start_scripts_from_object(
    object: &Map<String, Value>,
) -> Result<Vec<String>, ClientConfigError> {
    let entries: Vec<String> = match object.get("auto_start_scripts") {
        None => vec![DEFAULT_AUTO_START_SCRIPT.to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    ClientConfigError::InvalidSetting(
                        "auto_start_scripts must contain only JSON strings.".to_owned(),
                    )
                })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(ClientConfigError::InvalidSetting(
                "auto_start_scripts must be a JSON array of strings.".to_owned(),
            ));
        }
    };
    for entry in &entries {
        validate_auto_start_script_path(entry)?;
    }
    Ok(entries)
}

/// Read the effective `auto_start_scripts` array without changing the config.
///
/// An absent key uses the Bootstrapper's implicit `samples/Chat Commands.pluto`
/// default. Present values must be an array of plain relative script paths;
/// malformed JSON or unsupported shapes fail closed.
pub fn read_auto_start_scripts(existing: Option<&[u8]>) -> Result<Vec<String>, ClientConfigError> {
    let object = parse_client_object(existing)?;
    read_auto_start_scripts_from_object(&object)
}

/// Turn one script path on or off in the effective `auto_start_scripts` list.
///
/// Existing paths keep their order and duplicates are not introduced. Turning
/// a path off removes every occurrence so the Bootstrapper cannot still start
/// it. Every unrelated key and entry is preserved, and no-op calls return the
/// original bytes with `changed: false`.
pub fn set_auto_start_script_entry(
    existing: Option<&[u8]>,
    script_path: &str,
    enabled: bool,
) -> Result<ClientConfigMerge, ClientConfigError> {
    validate_auto_start_script_path(script_path)?;
    let mut object = parse_client_object(existing)?;
    let original = read_auto_start_scripts_from_object(&object)?;
    let mut entries = original.clone();
    let target_key = auto_start_script_key(script_path);
    let changed = if enabled {
        if entries
            .iter()
            .any(|entry| auto_start_script_key(entry) == target_key)
        {
            false
        } else {
            entries.push(script_path.to_owned());
            true
        }
    } else {
        let before = entries.len();
        entries.retain(|entry| auto_start_script_key(entry) != target_key);
        entries.len() != before
    };
    if !changed {
        return Ok(ClientConfigMerge {
            bytes: existing.unwrap_or_default().to_vec(),
            changed: false,
        });
    }
    object.insert(
        "auto_start_scripts".to_owned(),
        Value::Array(entries.into_iter().map(Value::String).collect()),
    );
    Ok(ClientConfigMerge {
        bytes: serialize_client_object(&object)?,
        changed: true,
    })
}

/// Merge only launcher-owned entries into `auto_start_scripts`.
///
/// The Bootstrapper reads an array of script paths relative to
/// `OpenWF/Scripts` (for example `My Script.pluto` or
/// `samples/Chat Commands.pluto`) and joins each entry to that folder. This
/// function preserves every manual string entry, every other config key, and
/// the original bytes when nothing changes. It never claims a manual entry:
/// only names actually inserted by this call are returned in
/// `managed_entries`. A non-array value or a non-string array item fails
/// closed instead of overwriting a configuration shape the launcher does not
/// understand.
pub fn merge_auto_start_scripts(
    existing: Option<&[u8]>,
    previously_managed: &[String],
    desired_managed: &[String],
) -> Result<AutoStartScriptsMerge, ClientConfigError> {
    let mut previous = std::collections::HashSet::new();
    for name in previously_managed {
        validate_auto_start_script_path(name)?;
        previous.insert(auto_start_script_key(name));
    }
    let mut desired = Vec::new();
    let mut desired_seen = std::collections::HashSet::new();
    for name in desired_managed {
        validate_auto_start_script_path(name)?;
        if desired_seen.insert(auto_start_script_key(name)) {
            desired.push(name.as_str());
        }
    }
    let desired_set = desired_seen;

    let mut object = parse_client_object(existing)?;
    let original = read_auto_start_scripts_from_object(&object)?;

    // Remove one occurrence for every previously owned entry that is no
    // longer desired. A duplicate that remains after that removal belongs to
    // the user's manual list and is kept byte-for-byte as a JSON string.
    let mut removed_once = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for item in &original {
        let key = auto_start_script_key(item);
        if previous.contains(&key) && !desired_set.contains(&key) && removed_once.insert(key) {
            continue;
        }
        entries.push(item.clone());
    }

    let mut managed_entries = Vec::new();
    for name in desired {
        let key = auto_start_script_key(name);
        let present = entries
            .iter()
            .any(|item| auto_start_script_key(item) == key);
        if previous.contains(&key) {
            if !present {
                entries.push(name.to_owned());
            }
            // The previously owned occurrence remains (or was re-added after
            // a manual deletion), so it is still launcher-managed.
            managed_entries.push(name.to_owned());
        } else if !present {
            // A same-named manual entry already exists. Leave it untouched
            // and do not claim or duplicate it.
            entries.push(name.to_owned());
            managed_entries.push(name.to_owned());
        }
    }

    let changed = entries != original;
    if changed {
        object.insert(
            "auto_start_scripts".to_owned(),
            Value::Array(entries.into_iter().map(Value::String).collect()),
        );
    }
    Ok(AutoStartScriptsMerge {
        bytes: if changed {
            serialize_client_object(&object)?
        } else {
            existing.unwrap_or_default().to_vec()
        },
        changed,
        managed_entries,
    })
}

fn validate_loopback_host(host: &str) -> Result<(), ClientConfigError> {
    if host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    {
        Ok(())
    } else {
        Err(ClientConfigError::HostNotLoopback)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn external_merge_preserves_remote_server_ports_and_manual_keys() {
        use super::merge_external_client_config;
        use std::path::Path;

        for host in ["192.0.2.10", "play.example.test"] {
            let original = format!(
                r#"{{"server_host":"{host}","http_port":18080,"https_port":18443,"autologin_password":"manual-whirlpool-hash","auto_start_scripts":["Manual.lua"],"manual_note":"keep me","nested":{{"keep":[1,true]}},"forced_profile_dir":"E:\\Old\\profile"}}"#
            );
            let profile = Path::new(r"E:\OpenWF\external-profile");
            let merged = merge_external_client_config(Some(original.as_bytes()), profile).unwrap();
            assert!(merged.changed);
            let value: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
            assert_eq!(value["server_host"], host);
            assert_eq!(value["http_port"], 18080);
            assert_eq!(value["https_port"], 18443);
            assert_eq!(value["autologin_password"], "manual-whirlpool-hash");
            assert_eq!(
                value["auto_start_scripts"],
                serde_json::json!(["Manual.lua"])
            );
            assert_eq!(value["manual_note"], "keep me");
            assert_eq!(value["nested"], serde_json::json!({"keep": [1, true]}));
            assert_eq!(
                value["forced_profile_dir"],
                profile.to_string_lossy().as_ref()
            );

            let unchanged = merge_external_client_config(Some(&merged.bytes), profile).unwrap();
            assert!(!unchanged.changed);
            assert_eq!(unchanged.bytes, merged.bytes);
        }
    }

    #[test]
    fn external_merge_validates_profile_and_keeps_unchanged_bytes() {
        use super::merge_external_client_config;
        use std::path::Path;

        assert_eq!(
            merge_external_client_config(None, Path::new("relative-profile")).unwrap_err(),
            super::ClientConfigError::ProfileDirectoryNotAbsolute
        );
        let fresh = merge_external_client_config(None, Path::new(r"E:\OpenWF\profile")).unwrap();
        assert!(fresh.changed);
        let created: serde_json::Value = serde_json::from_slice(&fresh.bytes).unwrap();
        assert_eq!(created.as_object().unwrap().len(), 1);
        assert_eq!(created["forced_profile_dir"], r"E:\OpenWF\profile");

        let unchanged = br#"{ "manual" : true, "server_host" : "remote.example" }"#;
        let result =
            merge_external_client_config(Some(unchanged), Path::new(r"E:\OpenWF\profile")).unwrap();
        assert!(result.changed);
        let reparsed =
            merge_external_client_config(Some(&result.bytes), Path::new(r"E:\OpenWF\profile"))
                .unwrap();
        assert!(!reparsed.changed);
        assert_eq!(reparsed.bytes, result.bytes);
    }

    #[test]
    fn external_server_target_defaults_and_rejects_unsafe_host_and_port() {
        use super::read_external_server_target;

        let defaults = read_external_server_target(None).unwrap();
        assert_eq!(defaults.server_host, "127.0.0.1");
        assert_eq!(defaults.http_port, 80);
        let remote = read_external_server_target(Some(
            br#"{"server_host":"play.example.test","http_port":18080,"https_port":18443}"#,
        ))
        .unwrap();
        assert_eq!(remote.server_host, "play.example.test");
        assert_eq!(remote.http_port, 18080);
        for host in [
            "",
            " ",
            "bad host",
            "bad\thost",
            "bad\nhost",
            "bad\u{7f}host",
        ] {
            let json = serde_json::json!({ "server_host": host }).to_string();
            assert!(
                read_external_server_target(Some(json.as_bytes())).is_err(),
                "accepted unsafe host {host:?}"
            );
        }
        for port in [0_u64, 65536, 18080] {
            let json =
                serde_json::json!({ "server_host": "remote", "http_port": port }).to_string();
            let result = read_external_server_target(Some(json.as_bytes()));
            if port == 18080 {
                assert_eq!(result.unwrap().http_port, 18080);
            } else {
                assert!(result.is_err(), "accepted invalid port {port}");
            }
        }
    }

    #[test]
    fn launch_merge_preserves_manual_keys_and_skips_rewrite_when_routing_is_unchanged() {
        use super::merge_local_client_config;
        use crate::runtime::LocalEndpoints;
        use std::path::Path;

        let unchanged = br#"{"manual":{"keep":[1,true]},"autologin_password":"manual-hash","fallback_language":"fr","server_host":"127.0.0.1","http_port":80,"https_port":443,"forced_profile_dir":"E:\\OpenWF\\profile"}"#;
        let endpoints = LocalEndpoints::loopback(80, 443).unwrap();
        let profile = Path::new(r"E:\OpenWF\profile");
        let same = merge_local_client_config(Some(unchanged), profile, &endpoints).unwrap();
        assert!(!same.changed);
        assert_eq!(same.bytes, unchanged);

        let changed_endpoints = LocalEndpoints::loopback(18080, 18443).unwrap();
        let changed =
            merge_local_client_config(Some(unchanged), profile, &changed_endpoints).unwrap();
        assert!(changed.changed);
        let merged: serde_json::Value = serde_json::from_slice(&changed.bytes).unwrap();
        assert_eq!(merged["manual"], serde_json::json!({"keep": [1, true]}));
        assert_eq!(merged["autologin_password"], "manual-hash");
        assert_eq!(merged["fallback_language"], "fr");
        assert_eq!(merged["http_port"], 18080);
        assert_eq!(merged["https_port"], 18443);
        assert_eq!(merged["server_host"], "127.0.0.1");
        assert_eq!(merged["forced_profile_dir"], r"E:\OpenWF\profile");
        assert!(merged.get("autologin").is_none());

        let fresh = merge_local_client_config(None, profile, &endpoints).unwrap();
        assert!(fresh.changed);
        let created: serde_json::Value = serde_json::from_slice(&fresh.bytes).unwrap();
        assert_eq!(created.as_object().unwrap().len(), 4);
    }

    #[test]
    fn quick_settings_merge_updates_only_effective_changes_and_keeps_password_hash() {
        use super::{merge_client_quick_settings, read_client_quick_settings};

        let original = br#"{"fallback_language":"en","fallback_languageVO":"en","fallback_graphicsDriver":"dx11","fallback_windowMode":0,"fov_override":0,"skip_mission_start_timer":false,"pause_always_stops_time":false,"autologin":false,"autologin_email":"","manual_list":["a"],"autologin_password":"keep-this-hash"}"#;
        let current = read_client_quick_settings(Some(original)).unwrap();
        let unchanged = merge_client_quick_settings(Some(original), &current).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.bytes, original);

        let mut desired = current;
        desired.fov_override = 90.0;
        desired.autologin = true;
        desired.autologin_email = "  Pilot@Example.com ".to_owned();
        let merged = merge_client_quick_settings(Some(original), &desired).unwrap();
        assert!(merged.changed);
        let value: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
        assert_eq!(value["manual_list"], serde_json::json!(["a"]));
        assert_eq!(value["autologin_password"], "keep-this-hash");
        assert_eq!(value["fov_override"], 90.0);
        assert_eq!(value["autologin"], true);
        assert_eq!(value["autologin_email"], "pilot@example.com");
        // Missing fields equal to their effective defaults are not inserted.
        assert!(value.get("disable_nrs_connection").is_none());
        assert_eq!(value["pause_always_stops_time"], false);

        assert!(read_client_quick_settings(Some(b"[]")).is_err());
        assert!(read_client_quick_settings(Some(b"{not json")).is_err());
        desired.fov_override = 226.5;
        assert!(merge_client_quick_settings(Some(original), &desired).is_err());
    }

    #[test]
    fn quick_settings_keep_console_open_defaults_to_false_when_missing() {
        use super::{ClientQuickSettings, read_client_quick_settings};

        assert!(!ClientQuickSettings::default().keep_console_open);
        assert!(!read_client_quick_settings(None).unwrap().keep_console_open);
        let legacy = br#"{"fallback_language":"en","manual_note":"keep"}"#;
        assert!(
            !read_client_quick_settings(Some(legacy))
                .unwrap()
                .keep_console_open
        );

        let deserialized: ClientQuickSettings = serde_json::from_str(
            r#"{"server_host":"127.0.0.1","http_port":80,"https_port":443,"fallback_language":"en","fallback_languageVO":"en","fallback_graphicsDriver":"dx11","fallback_windowMode":-1,"fov_override":0,"skip_mission_start_timer":false,"pause_always_stops_time":false,"autologin":false,"autologin_email":"","disable_nrs_connection":false}"#,
        )
        .expect("older serialized settings without keep_console_open must deserialize");
        assert!(!deserialized.keep_console_open);
    }

    #[test]
    fn quick_settings_keep_console_open_reads_true_and_rejects_non_booleans() {
        use super::read_client_quick_settings;

        let enabled = read_client_quick_settings(Some(br#"{"keep_console_open":true}"#)).unwrap();
        assert!(enabled.keep_console_open);
        let disabled = read_client_quick_settings(Some(br#"{"keep_console_open":false}"#)).unwrap();
        assert!(!disabled.keep_console_open);
        assert!(
            read_client_quick_settings(Some(br#"{"keep_console_open":"yes"}"#)).is_err(),
            "keep_console_open must be a JSON boolean"
        );
    }

    #[test]
    fn quick_settings_keep_console_open_round_trips_and_preserves_unknown_keys() {
        use super::{merge_client_quick_settings, read_client_quick_settings};

        let original = br#"{"fallback_language":"en","manual_note":"keep","nested":{"keep":[1,true]},"autologin_password":"keep-this-hash"}"#;
        let mut desired = read_client_quick_settings(Some(original)).unwrap();
        assert!(!desired.keep_console_open);
        let unchanged = merge_client_quick_settings(Some(original), &desired).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.bytes, original);

        desired.keep_console_open = true;
        let merged = merge_client_quick_settings(Some(original), &desired).unwrap();
        assert!(merged.changed);
        let value: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
        assert_eq!(value["keep_console_open"], true);
        assert_eq!(value["manual_note"], "keep");
        assert_eq!(value["nested"], serde_json::json!({"keep": [1, true]}));
        assert_eq!(value["autologin_password"], "keep-this-hash");
        // Missing fields equal to their effective defaults are not inserted.
        assert!(value.get("skip_mission_start_timer").is_none());
        assert!(value.get("pause_always_stops_time").is_none());
        let read_back = read_client_quick_settings(Some(&merged.bytes)).unwrap();
        assert!(read_back.keep_console_open);
        assert_eq!(read_back, desired);

        let mut disabled = read_back;
        disabled.keep_console_open = false;
        let round_trip = merge_client_quick_settings(Some(&merged.bytes), &disabled).unwrap();
        assert!(round_trip.changed);
        let value: serde_json::Value = serde_json::from_slice(&round_trip.bytes).unwrap();
        assert_eq!(value["keep_console_open"], false);
        assert_eq!(value["manual_note"], "keep");
        assert_eq!(value["nested"], serde_json::json!({"keep": [1, true]}));
        assert_eq!(value["autologin_password"], "keep-this-hash");
        let second_unchanged =
            merge_client_quick_settings(Some(&round_trip.bytes), &disabled).unwrap();
        assert!(!second_unchanged.changed);
        assert_eq!(second_unchanged.bytes, round_trip.bytes);
    }

    #[test]
    fn quick_settings_server_host_normalizes_scheme_slashes_and_empty_default() {
        use super::ClientQuickSettings;

        let defaults = ClientQuickSettings::default();
        assert_eq!(defaults.server_host, "127.0.0.1");
        assert_eq!(defaults.http_port, 80);
        assert_eq!(defaults.https_port, 443);

        for (input, expected) in [
            ("26.1.2.3", "26.1.2.3"),
            ("  http://26.1.2.3  ", "26.1.2.3"),
            ("HTTP://26.1.2.3///", "26.1.2.3"),
            ("https://play.example.test/", "play.example.test"),
            ("HtTpS://Play.Example.Test///", "Play.Example.Test"),
            ("localhost", "localhost"),
            ("http://localhost/", "localhost"),
            ("::1", "::1"),
            ("  http://::1/  ", "::1"),
            ("2001:db8::1", "2001:db8::1"),
            ("https://::ffff:192.0.2.1///", "::ffff:192.0.2.1"),
            ("", "127.0.0.1"),
            ("   ", "127.0.0.1"),
            ("http://", "127.0.0.1"),
            ("https:///", "127.0.0.1"),
        ] {
            let settings = ClientQuickSettings {
                server_host: input.to_owned(),
                ..ClientQuickSettings::default()
            }
            .normalized()
            .unwrap_or_else(|error| panic!("rejected {input:?}: {error}"));
            assert_eq!(settings.server_host, expected, "input {input:?}");
        }
    }

    #[test]
    fn quick_settings_server_host_rejects_unsafe_or_embedded_values() {
        use super::ClientQuickSettings;

        for input in [
            "bad host",
            "bad\thost",
            "bad\nhost",
            "bad\rhost",
            "bad\u{7f}host",
            "bad\"host",
            "bad'host",
            "host/path",
            "host\\path",
            "http://host/path/",
            "host:8080",
            "https://host:8080/",
            "[::1]",
            "::1%eth0",
            "::1:garbage",
            "user@host",
            "host?query",
            "host#fragment",
            "münich.example",
        ] {
            let result = ClientQuickSettings {
                server_host: input.to_owned(),
                ..ClientQuickSettings::default()
            }
            .normalized();
            assert!(result.is_err(), "accepted unsafe server_host {input:?}");
        }
    }

    #[test]
    fn quick_settings_ports_must_be_nonzero_and_distinct_on_read_and_normalize() {
        use super::{ClientQuickSettings, read_client_quick_settings};

        for (http_port, https_port) in [(0, 443), (80, 0), (0, 0), (8080, 8080)] {
            let result = ClientQuickSettings {
                http_port,
                https_port,
                ..ClientQuickSettings::default()
            }
            .normalized();
            assert!(
                result.is_err(),
                "accepted invalid port pair {http_port}/{https_port}"
            );
        }
        let custom = ClientQuickSettings {
            http_port: 18080,
            https_port: 18443,
            ..ClientQuickSettings::default()
        }
        .normalized()
        .unwrap();
        assert_eq!((custom.http_port, custom.https_port), (18080, 18443));

        assert_eq!(
            read_client_quick_settings(None).unwrap().http_port,
            super::DEFAULT_HTTP_PORT
        );
        assert_eq!(
            read_client_quick_settings(None).unwrap().https_port,
            super::DEFAULT_HTTPS_PORT
        );
        for invalid in [
            r#"{"http_port":0}"#,
            r#"{"http_port":65536}"#,
            r#"{"http_port":"80"}"#,
            r#"{"https_port":0}"#,
            r#"{"https_port":65536}"#,
            r#"{"http_port":8080,"https_port":8080}"#,
        ] {
            assert!(
                read_client_quick_settings(Some(invalid.as_bytes())).is_err(),
                "accepted invalid config {invalid}"
            );
        }
        let read = read_client_quick_settings(Some(
            br#"{"server_host":"http://26.1.2.3/","http_port":18080,"https_port":18443}"#,
        ))
        .unwrap();
        assert_eq!(read.server_host, "26.1.2.3");
        assert_eq!(read.http_port, 18080);
        assert_eq!(read.https_port, 18443);
    }

    #[test]
    fn quick_settings_accept_bare_ipv6_host_on_read_and_save() {
        use super::{ClientQuickSettings, merge_client_quick_settings, read_client_quick_settings};

        let original = br#"{"server_host":"::1","http_port":18080,"https_port":18443}"#;
        let settings = read_client_quick_settings(Some(original)).unwrap();
        assert_eq!(settings.server_host, "::1");
        let desired = ClientQuickSettings {
            server_host: "2001:db8::10".to_owned(),
            ..ClientQuickSettings::default()
        };
        let merged = merge_client_quick_settings(Some(original), &desired).unwrap();
        assert!(merged.changed);
        let saved: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
        assert_eq!(saved["server_host"], "2001:db8::10");
        assert_eq!(
            read_client_quick_settings(Some(&merged.bytes))
                .unwrap()
                .server_host,
            "2001:db8::10"
        );
        assert!(
            read_client_quick_settings(Some(br#"{"server_host":"[::1]:8080"}"#)).is_err(),
            "IPv6-like host with an embedded port must still be rejected"
        );
    }

    #[test]
    fn quick_settings_no_op_never_writes_default_server_fields_or_rewrites_remote_config() {
        use super::{merge_client_quick_settings, read_client_quick_settings};

        let solo =
            br#"{"fallback_language":"en","manual_note":"keep","autologin_password":"keep-hash"}"#;
        let solo_settings = read_client_quick_settings(Some(solo)).unwrap();
        let unchanged = merge_client_quick_settings(Some(solo), &solo_settings).unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.bytes, solo);

        let mut edited = solo_settings;
        edited.fov_override = 90.0;
        let changed = merge_client_quick_settings(Some(solo), &edited).unwrap();
        assert!(changed.changed);
        let value: serde_json::Value = serde_json::from_slice(&changed.bytes).unwrap();
        assert_eq!(value["fov_override"], 90.0);
        assert_eq!(value["manual_note"], "keep");
        assert_eq!(value["autologin_password"], "keep-hash");
        assert!(value.get("server_host").is_none());
        assert!(value.get("http_port").is_none());
        assert!(value.get("https_port").is_none());

        let remote = br#"{"server_host":"26.1.2.3","http_port":18080,"https_port":18443,"fallback_language":"en","manual_note":"keep","autologin_password":"keep-hash","auto_start_scripts":["Manual.lua"]}"#;
        let remote_settings = read_client_quick_settings(Some(remote)).unwrap();
        assert_eq!(remote_settings.server_host, "26.1.2.3");
        assert_eq!(remote_settings.http_port, 18080);
        assert_eq!(remote_settings.https_port, 18443);
        let untouched = merge_client_quick_settings(Some(remote), &remote_settings).unwrap();
        assert!(!untouched.changed);
        assert_eq!(untouched.bytes, remote);

        let mut moved = remote_settings;
        moved.server_host = "HTTPS://26.2.2.2///".to_owned();
        moved.https_port = 18444;
        let merged = merge_client_quick_settings(Some(remote), &moved).unwrap();
        assert!(merged.changed);
        let value: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
        assert_eq!(value["server_host"], "26.2.2.2");
        assert_eq!(value["http_port"], 18080);
        assert_eq!(value["https_port"], 18444);
        assert_eq!(value["manual_note"], "keep");
        assert_eq!(value["autologin_password"], "keep-hash");
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["Manual.lua"])
        );
    }

    #[test]
    fn autostart_merge_preserves_manual_entries_all_other_keys_and_is_idempotent() {
        use super::merge_auto_start_scripts;
        let original = br#"{
          "server_host": "127.0.0.1",
          "auto_start_scripts": ["samples/Chat Commands.pluto", "My Manual.lua"],
          "autologin_password": "manual-whirlpool-hash",
          "nested": {"keep": [1, true, "text"]}
        }"#;
        let desired = vec![
            "Relic Radar.pluto".to_owned(),
            "another-script.lua".to_owned(),
        ];
        let first = merge_auto_start_scripts(Some(original), &[], &desired).unwrap();
        assert!(first.changed);
        assert_eq!(first.managed_entries, desired);
        let merged: serde_json::Value = serde_json::from_slice(&first.bytes).unwrap();
        assert_eq!(
            merged["auto_start_scripts"],
            serde_json::json!([
                "samples/Chat Commands.pluto",
                "My Manual.lua",
                "Relic Radar.pluto",
                "another-script.lua"
            ])
        );
        assert_eq!(merged["server_host"], "127.0.0.1");
        assert_eq!(merged["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(
            merged["nested"],
            serde_json::json!({"keep": [1, true, "text"]})
        );

        let second =
            merge_auto_start_scripts(Some(&first.bytes), &first.managed_entries, &desired).unwrap();
        assert!(!second.changed);
        assert_eq!(second.bytes, first.bytes);
        assert_eq!(second.managed_entries, desired);

        let removed =
            merge_auto_start_scripts(Some(&first.bytes), &first.managed_entries, &[]).unwrap();
        assert!(removed.changed);
        assert!(removed.managed_entries.is_empty());
        let cleaned: serde_json::Value = serde_json::from_slice(&removed.bytes).unwrap();
        assert_eq!(
            cleaned["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "My Manual.lua"])
        );
        assert_eq!(cleaned["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(cleaned["nested"], merged["nested"]);
    }

    #[test]
    fn autostart_merge_never_claims_manual_or_implicit_entries() {
        use super::merge_auto_start_scripts;
        let manual = br#"{"auto_start_scripts":["Same.lua","Manual.pluto"],"keep":7}"#;
        let same = vec!["Same.lua".to_owned()];
        let untouched = merge_auto_start_scripts(Some(manual), &[], &same).unwrap();
        assert!(!untouched.changed);
        assert_eq!(untouched.bytes, manual);
        assert!(untouched.managed_entries.is_empty());

        let with_implicit =
            merge_auto_start_scripts(Some(br#"{"keep":true}"#), &[], &["Owned.pluto".to_owned()])
                .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&with_implicit.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "Owned.pluto"])
        );
        assert_eq!(value["keep"], true);
        assert_eq!(with_implicit.managed_entries, vec!["Owned.pluto"]);

        let fresh = merge_auto_start_scripts(None, &[], &["Owned.pluto".to_owned()]).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fresh.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto", "Owned.pluto"])
        );
        let no_op = merge_auto_start_scripts(None, &[], &[]).unwrap();
        assert!(!no_op.changed);
        assert!(no_op.bytes.is_empty());
        assert!(no_op.managed_entries.is_empty());
    }

    #[test]
    fn autostart_cleanup_removes_only_one_owned_occurrence_and_rejects_bad_shapes() {
        use super::merge_auto_start_scripts;
        let duplicate = br#"{"auto_start_scripts":["Owned.pluto","Manual.lua","Owned.pluto"]}"#;
        let cleaned =
            merge_auto_start_scripts(Some(duplicate), &["Owned.pluto".to_owned()], &[]).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&cleaned.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["Manual.lua", "Owned.pluto"])
        );
        assert!(cleaned.managed_entries.is_empty());

        let restored =
            merge_auto_start_scripts(Some(&cleaned.bytes), &[], &["Reenabled.lua".to_owned()])
                .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&restored.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["Manual.lua", "Owned.pluto", "Reenabled.lua"])
        );

        assert!(
            merge_auto_start_scripts(
                Some(br#"{"auto_start_scripts":"not-an-array"}"#),
                &[],
                &["x.lua".to_owned()]
            )
            .is_err()
        );
        assert!(
            merge_auto_start_scripts(Some(br#"{"auto_start_scripts":["ok.lua",7]}"#), &[], &[])
                .is_err()
        );
        assert!(merge_auto_start_scripts(Some(b"[]"), &[], &[]).is_err());
        assert!(
            merge_auto_start_scripts(
                Some(br#"{"auto_start_scripts":[]}"#),
                &[],
                &["bad\nname.lua".to_owned()]
            )
            .is_err()
        );
    }

    #[test]
    fn autostart_merge_rejects_non_normal_script_paths() {
        use super::merge_auto_start_scripts;
        for bad in [
            "",
            ".",
            "..",
            "../outside.lua",
            "scripts/../outside.lua",
            "./script.lua",
            "/script.lua",
            "\\script.lua",
            "script.lua/",
            "script.lua\\",
            "scripts//double.lua",
            "scripts\\\\double.lua",
            "C:\\temp\\script.lua",
            "C:script.lua",
            "\\\\server\\share\\script.lua",
            "script.lua:stream",
            " lead.lua",
            "trail.lua ",
        ] {
            assert!(
                merge_auto_start_scripts(None, &[], &[bad.to_owned()]).is_err(),
                "accepted {bad:?}"
            );
            assert!(
                merge_auto_start_scripts(None, &[bad.to_owned()], &[]).is_err(),
                "accepted previously managed {bad:?}"
            );
        }
        assert!(
            merge_auto_start_scripts(None, &[], &["scripts/Relic Radar.pluto".to_owned()]).is_ok()
        );
        for existing in [
            r#"{"auto_start_scripts":["../escape.lua"]}"#,
            r#"{"auto_start_scripts":["/absolute.lua"]}"#,
            r#"{"auto_start_scripts":["C:\\drive.lua"]}"#,
            r#"{"auto_start_scripts":["script.lua:stream"]}"#,
        ] {
            assert!(
                merge_auto_start_scripts(Some(existing.as_bytes()), &[], &[]).is_err(),
                "accepted existing config {existing}"
            );
        }
    }

    #[test]
    fn utf8_bom_client_config_is_read_merged_and_normalizes_driver_case_and_space() {
        use super::{
            ClientQuickSettings, merge_client_quick_settings, merge_local_client_config,
            read_client_quick_settings,
        };
        use crate::runtime::LocalEndpoints;
        use std::path::Path;

        let json = br#"{"fallback_graphicsDriver":"  DX12 ","server_host":"127.0.0.1","http_port":80,"https_port":443,"forced_profile_dir":"E:\\OpenWF\\profile","manual":"keep"}"#;
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(json);
        let settings = read_client_quick_settings(Some(&with_bom))
            .expect("UTF-8 BOM must not hide a valid config");
        assert_eq!(settings.fallback_graphics_driver, "dx12");

        let endpoints = LocalEndpoints::loopback(80, 443).unwrap();
        let unchanged =
            merge_local_client_config(Some(&with_bom), Path::new(r"E:\OpenWF\profile"), &endpoints)
                .unwrap();
        assert!(!unchanged.changed);
        assert_eq!(unchanged.bytes, with_bom);

        let desired = ClientQuickSettings {
            fallback_graphics_driver: "  DX9 ".to_owned(),
            ..ClientQuickSettings::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(desired.fallback_graphics_driver, "dx9");
        let merged = merge_client_quick_settings(Some(&with_bom), &desired).unwrap();
        assert!(merged.changed);
        let value: serde_json::Value = serde_json::from_slice(&merged.bytes).unwrap();
        assert_eq!(value["fallback_graphicsDriver"], "dx9");
        assert_eq!(value["manual"], "keep");
    }

    #[test]
    fn autostart_read_uses_the_implicit_default_and_rejects_bad_shapes() {
        use super::read_auto_start_scripts;

        let default = vec!["samples/Chat Commands.pluto".to_owned()];
        assert_eq!(read_auto_start_scripts(None).unwrap(), default);
        assert_eq!(read_auto_start_scripts(Some(b"{}")).unwrap(), default);
        assert_eq!(
            read_auto_start_scripts(Some(br#"{"manual":true}"#)).unwrap(),
            default
        );
        assert_eq!(
            read_auto_start_scripts(Some(br#"{"auto_start_scripts":[]}"#)).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            read_auto_start_scripts(Some(
                br#"{"auto_start_scripts":["samples/Settings.pluto","My Manual.lua"]}"#
            ))
            .unwrap(),
            vec!["samples/Settings.pluto", "My Manual.lua"]
        );

        assert!(read_auto_start_scripts(Some(b"not json")).is_err());
        assert!(read_auto_start_scripts(Some(b"[]")).is_err());
        for malformed in [
            r#"{"auto_start_scripts":"samples/Settings.pluto"}"#,
            r#"{"auto_start_scripts":null}"#,
            r#"{"auto_start_scripts":{}}"#,
            r#"{"auto_start_scripts":["samples/Settings.pluto",7]}"#,
            r#"{"auto_start_scripts":[false]}"#,
            r#"{"auto_start_scripts":[null]}"#,
            r#"{"auto_start_scripts":["../escape.lua"]}"#,
            r#"{"auto_start_scripts":["C:\\absolute.pluto"]}"#,
        ] {
            assert!(
                read_auto_start_scripts(Some(malformed.as_bytes())).is_err(),
                "accepted {malformed}"
            );
        }
    }

    #[test]
    fn autostart_entry_toggles_the_implicit_chat_commands_default_off_and_back_on() {
        use super::set_auto_start_script_entry;

        let off = set_auto_start_script_entry(None, "samples/Chat Commands.pluto", false).unwrap();
        assert!(off.changed);
        let written: serde_json::Value = serde_json::from_slice(&off.bytes).unwrap();
        assert_eq!(written["auto_start_scripts"], serde_json::json!([]));

        let on = set_auto_start_script_entry(Some(&off.bytes), "samples/Chat Commands.pluto", true)
            .unwrap();
        assert!(on.changed);
        let restored: serde_json::Value = serde_json::from_slice(&on.bytes).unwrap();
        assert_eq!(
            restored["auto_start_scripts"],
            serde_json::json!(["samples/Chat Commands.pluto"])
        );

        let again =
            set_auto_start_script_entry(Some(&on.bytes), "samples/Chat Commands.pluto", true)
                .unwrap();
        assert!(!again.changed);
        assert_eq!(again.bytes, on.bytes);

        let omitted_key = set_auto_start_script_entry(
            Some(br#"{"manual":true}"#),
            "samples/Chat Commands.pluto",
            false,
        )
        .unwrap();
        assert!(omitted_key.changed);
        let written: serde_json::Value = serde_json::from_slice(&omitted_key.bytes).unwrap();
        assert_eq!(written["auto_start_scripts"], serde_json::json!([]));
        assert_eq!(written["manual"], true);
        let no_default = set_auto_start_script_entry(
            Some(&omitted_key.bytes),
            "samples/Chat Commands.pluto",
            false,
        )
        .unwrap();
        assert!(!no_default.changed);
        assert_eq!(no_default.bytes, omitted_key.bytes);
    }

    #[test]
    fn autostart_entry_adds_and_removes_a_stock_script_while_preserving_manual_config() {
        use super::set_auto_start_script_entry;

        let original = br#"{
          "server_host": "127.0.0.1",
          "auto_start_scripts": ["My Manual.lua", "samples/Settings.pluto"],
          "autologin_password": "manual-whirlpool-hash",
          "nested": {"keep": [1, true, "text"]}
        }"#;
        let added =
            set_auto_start_script_entry(Some(original), "samples/Detailed Enemy HP.pluto", true)
                .unwrap();
        assert!(added.changed);
        let value: serde_json::Value = serde_json::from_slice(&added.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!([
                "My Manual.lua",
                "samples/Settings.pluto",
                "samples/Detailed Enemy HP.pluto"
            ])
        );
        assert_eq!(value["server_host"], "127.0.0.1");
        assert_eq!(value["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(
            value["nested"],
            serde_json::json!({"keep": [1, true, "text"]})
        );

        let added_again = set_auto_start_script_entry(
            Some(&added.bytes),
            "samples/Detailed Enemy HP.pluto",
            true,
        )
        .unwrap();
        assert!(!added_again.changed);
        assert_eq!(added_again.bytes, added.bytes);

        let removed = set_auto_start_script_entry(
            Some(&added.bytes),
            "samples/Detailed Enemy HP.pluto",
            false,
        )
        .unwrap();
        assert!(removed.changed);
        let value: serde_json::Value = serde_json::from_slice(&removed.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["My Manual.lua", "samples/Settings.pluto"])
        );
        assert_eq!(value["server_host"], "127.0.0.1");
        assert_eq!(value["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(
            value["nested"],
            serde_json::json!({"keep": [1, true, "text"]})
        );
    }

    #[test]
    fn autostart_entry_no_ops_keep_original_bytes_and_disabling_removes_duplicates() {
        use super::set_auto_start_script_entry;

        let original = b"{\n  \"manual\" : true,\n  \"auto_start_scripts\" : [\n    \"samples/Chat Commands.pluto\",\n    \"Custom.lua\"\n  ]\n}\n";
        let already_on =
            set_auto_start_script_entry(Some(original), "samples/Chat Commands.pluto", true)
                .unwrap();
        assert!(!already_on.changed);
        assert_eq!(already_on.bytes, original);
        let already_off =
            set_auto_start_script_entry(Some(original), "samples/Detailed Enemy HP.pluto", false)
                .unwrap();
        assert!(!already_off.changed);
        assert_eq!(already_off.bytes, original);
        let no_file_noop =
            set_auto_start_script_entry(None, "samples/Chat Commands.pluto", true).unwrap();
        assert!(!no_file_noop.changed);
        assert!(no_file_noop.bytes.is_empty());

        let duplicate = br#"{"keep":7,"auto_start_scripts":["Custom.lua","samples/Settings.pluto","Custom.lua"]}"#;
        let removed = set_auto_start_script_entry(Some(duplicate), "Custom.lua", false).unwrap();
        assert!(removed.changed);
        let value: serde_json::Value = serde_json::from_slice(&removed.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["samples/Settings.pluto"])
        );
        assert_eq!(value["keep"], 7);
    }

    #[test]
    fn autostart_entry_rejects_invalid_paths_and_malformed_shapes_without_writing() {
        use super::set_auto_start_script_entry;

        for bad in [
            "",
            ".",
            "..",
            "../outside.lua",
            "samples/../outside.pluto",
            "./script.lua",
            "/script.lua",
            "\\script.lua",
            "samples//double.pluto",
            "samples\\\\double.pluto",
            "C:\\temp\\script.lua",
            "\\\\server\\share\\script.lua",
            "script.lua:stream",
            " settings.pluto",
            "settings.pluto ",
            "bad\nname.lua",
        ] {
            assert!(
                set_auto_start_script_entry(None, bad, true).is_err(),
                "enabled invalid path {bad:?}"
            );
            assert!(
                set_auto_start_script_entry(None, bad, false).is_err(),
                "disabled invalid path {bad:?}"
            );
            let existing = serde_json::json!({ "auto_start_scripts": [bad] }).to_string();
            assert!(
                set_auto_start_script_entry(Some(existing.as_bytes()), "safe.lua", true).is_err(),
                "accepted existing invalid path {bad:?}"
            );
        }
        assert!(set_auto_start_script_entry(None, "samples/Detailed Enemy HP.pluto", true).is_ok());
        for malformed in [
            "not json",
            "[]",
            r#"{"auto_start_scripts":"samples/Settings.pluto"}"#,
            r#"{"auto_start_scripts":null}"#,
            r#"{"auto_start_scripts":["samples/Settings.pluto",7]}"#,
        ] {
            let message = set_auto_start_script_entry(Some(malformed.as_bytes()), "Safe.lua", true)
                .unwrap_err()
                .to_string();
            assert!(!message.is_empty());
        }
    }

    #[test]
    fn autostart_matching_normalizes_backslashes_and_ascii_case() {
        use super::{merge_auto_start_scripts, set_auto_start_script_entry};

        let existing = br#"{"auto_start_scripts":["samples\\Chat Commands.pluto","SAMPLES\\SETTINGS.PLUTO","Manual.lua"]}"#;
        let already_on =
            set_auto_start_script_entry(Some(existing), "samples/Chat Commands.pluto", true)
                .unwrap();
        assert!(
            !already_on.changed,
            "equivalent spelling is already enabled"
        );

        let removed =
            set_auto_start_script_entry(Some(existing), "SAMPLES/settings.pluto", false).unwrap();
        assert!(removed.changed);
        let value: serde_json::Value = serde_json::from_slice(&removed.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["samples\\Chat Commands.pluto", "Manual.lua"]),
            "the equivalent uppercase/backslash entry is removed"
        );

        let cleanup =
            merge_auto_start_scripts(Some(existing), &["SAMPLES/settings.pluto".to_owned()], &[])
                .unwrap();
        assert!(cleanup.changed);
        let value: serde_json::Value = serde_json::from_slice(&cleanup.bytes).unwrap();
        assert_eq!(
            value["auto_start_scripts"],
            serde_json::json!(["samples\\Chat Commands.pluto", "Manual.lua"])
        );
    }
}
