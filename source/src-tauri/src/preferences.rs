//! Small portable launcher preferences stored beneath the launcher root.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::layout::LauncherLayout;
use crate::session_service::AppPaths;

const SCHEMA_VERSION: u32 = 1;
static PREFERENCES_LOCK: Mutex<()> = Mutex::new(());
const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SizeUnit {
    /// KB, MB and GB using powers of 1000. This is the default.
    #[default]
    Decimal,
    /// KiB, MiB and GiB using powers of 1024.
    Binary,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpeedUnit {
    /// MB/s (or MiB/s when the matching size unit is binary).
    #[default]
    #[serde(rename = "MBps")]
    MegabytePerSecond,
    /// Megabits per second using decimal bits.
    #[serde(rename = "Mbps")]
    MegabitPerSecond,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LauncherPreferences {
    pub schema_version: u32,
    /// Start the bundled local SpaceNinjaServer when launching a game. Older
    /// preference files without this field default to enabled.
    #[serde(default = "default_true")]
    pub auto_start_server: bool,
    /// When true, start SpaceNinjaServer in its own visible console instead of
    /// redirecting output to runtime log files. Applies to the next launch.
    #[serde(default)]
    pub keep_server_console_open: bool,
    /// Update SpaceNinjaServer before starting a launch. Older preference
    /// files without this field default to enabled.
    #[serde(default = "default_true")]
    pub auto_update_server: bool,
    /// Update the Bootstrapper DLL and active dynamic hotfix before treating
    /// a launch as ready. Older preference files without this field default to enabled.
    #[serde(default = "default_true")]
    pub auto_update_bootstrapper: bool,
    /// Check the signed GitHub Releases manifest in the background after the
    /// launcher UI is ready. Older preference files default to enabled.
    #[serde(default = "default_true")]
    pub check_launcher_updates_on_startup: bool,
    /// Display-only size units. Older preferences files default to decimal.
    #[serde(default)]
    pub size_unit: SizeUnit,
    /// Display-only transfer speed units. Older preferences default to MB/s.
    #[serde(default)]
    pub speed_unit: SpeedUnit,
    /// Keep verified Steam base files and patch archives after a successful
    /// install so repeat installs and patch switches can reuse them. Older
    /// preference files default to off so successful installs free disk space.
    #[serde(default)]
    pub keep_download_cache: bool,
}

impl Default for LauncherPreferences {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            auto_start_server: true,
            keep_server_console_open: false,
            auto_update_server: true,
            auto_update_bootstrapper: true,
            check_launcher_updates_on_startup: true,
            size_unit: SizeUnit::Decimal,
            speed_unit: SpeedUnit::MegabytePerSecond,
            keep_download_cache: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferencesError {
    pub code: &'static str,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

fn preferences_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).preferences_file()
}

fn lock_preferences() -> MutexGuard<'static, ()> {
    PREFERENCES_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn load_preferences_unlocked(root: &Path) -> Result<LauncherPreferences, PreferencesError> {
    let path = preferences_path(root);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LauncherPreferences::default());
        }
        Err(error) => {
            return Err(PreferencesError {
                code: "preferences_read_failed",
                message: format!("The launcher preferences could not be read: {error}"),
                detail: Some(path.display().to_string()),
                retryable: true,
            });
        }
    };
    let preferences: LauncherPreferences =
        serde_json::from_str(&text).map_err(|error| PreferencesError {
            code: "preferences_invalid",
            message: format!("The launcher preferences file is invalid: {error}"),
            detail: Some(path.display().to_string()),
            retryable: false,
        })?;
    if preferences.schema_version != SCHEMA_VERSION {
        return Err(PreferencesError {
            code: "preferences_invalid",
            message: format!(
                "Unsupported launcher preferences schema {}.",
                preferences.schema_version
            ),
            detail: Some(path.display().to_string()),
            retryable: false,
        });
    }
    Ok(preferences)
}

fn save_preferences_unlocked(
    root: &Path,
    preferences: &LauncherPreferences,
) -> Result<(), PreferencesError> {
    let path = preferences_path(root);
    let json = serde_json::to_vec_pretty(preferences).map_err(|error| PreferencesError {
        code: "preferences_write_failed",
        message: format!("Could not serialize launcher preferences: {error}"),
        detail: None,
        retryable: false,
    })?;
    crate::file_ops::atomic_write(&path, &json).map_err(|error| PreferencesError {
        code: "preferences_write_failed",
        message: format!("Could not write launcher preferences: {error}"),
        detail: Some(path.display().to_string()),
        retryable: true,
    })
}

pub fn load_preferences(root: &Path) -> Result<LauncherPreferences, PreferencesError> {
    let _guard = lock_preferences();
    load_preferences_unlocked(root)
}

#[cfg(test)]
fn save_preferences(
    root: &Path,
    preferences: &LauncherPreferences,
) -> Result<(), PreferencesError> {
    let _guard = lock_preferences();
    save_preferences_unlocked(root, preferences)
}

fn update_preferences(
    root: &Path,
    mutate: impl FnOnce(&mut LauncherPreferences),
) -> Result<LauncherPreferences, PreferencesError> {
    let _guard = lock_preferences();
    let mut preferences = load_preferences_unlocked(root)?;
    mutate(&mut preferences);
    save_preferences_unlocked(root, &preferences)?;
    Ok(preferences)
}

#[tauri::command]
pub fn get_preferences(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    load_preferences(&paths.root())
}

#[tauri::command]
pub fn set_auto_start_server(
    enabled: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    set_auto_start_server_for_paths(paths.inner().as_ref(), enabled)
}

fn set_auto_start_server_for_paths(
    paths: &AppPaths,
    enabled: bool,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.auto_start_server = enabled;
    })
}

#[tauri::command]
pub fn set_keep_server_console(
    enabled: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(&paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.keep_server_console_open = enabled;
    })
}

#[tauri::command]
pub fn set_auto_update_preferences(
    auto_update_server: bool,
    auto_update_bootstrapper: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(&paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.auto_update_server = auto_update_server;
        preferences.auto_update_bootstrapper = auto_update_bootstrapper;
    })
}

#[tauri::command]
pub fn set_launcher_update_preferences(
    check_launcher_updates_on_startup: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(&paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.check_launcher_updates_on_startup = check_launcher_updates_on_startup;
    })
}

#[tauri::command]
pub fn set_display_preferences(
    size_unit: SizeUnit,
    speed_unit: SpeedUnit,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(&paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.size_unit = size_unit;
        preferences.speed_unit = speed_unit;
    })
}

#[tauri::command]
pub fn set_cache_preferences(
    keep_download_cache: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherPreferences, PreferencesError> {
    ensure_preferences_configured(&paths)?;
    let root = paths.root();
    update_preferences(&root, |preferences| {
        preferences.keep_download_cache = keep_download_cache;
    })
}

fn ensure_preferences_configured(paths: &AppPaths) -> Result<(), PreferencesError> {
    if paths.needs_setup() {
        return Err(PreferencesError {
            code: "launcher_not_configured",
            message: "Finish setting up OpenWF before changing launcher preferences.".to_owned(),
            detail: None,
            retryable: false,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        LauncherPreferences, SizeUnit, SpeedUnit, load_preferences, save_preferences,
        set_auto_start_server_for_paths, update_preferences,
    };
    use crate::session_service::AppPaths;
    use tempfile::tempdir;

    #[test]
    fn missing_preferences_default_to_hidden_console_and_round_trip() {
        let root = tempdir().expect("tempdir");
        let defaults = load_preferences(root.path()).expect("defaults");
        assert!(!defaults.keep_server_console_open);
        let enabled = LauncherPreferences {
            keep_server_console_open: true,
            ..LauncherPreferences::default()
        };
        save_preferences(root.path(), &enabled).expect("save");
        assert!(
            load_preferences(root.path())
                .expect("load")
                .keep_server_console_open
        );
        save_preferences(root.path(), &defaults).expect("overwrite");
        assert!(
            !load_preferences(root.path())
                .expect("load")
                .keep_server_console_open
        );
    }

    #[test]
    fn unknown_preferences_are_rejected_instead_of_silently_ignored() {
        let root = tempdir().expect("tempdir");
        let directory = root.path().join("Launcher/state");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("preferences.json"),
            r#"{"schemaVersion":1,"keepServerConsoleOpen":false,"surprise":true}"#,
        )
        .unwrap();
        assert!(load_preferences(root.path()).is_err());
    }

    #[test]
    fn legacy_preferences_default_both_component_updaters_to_enabled() {
        let root = tempdir().expect("tempdir");
        let directory = root.path().join("Launcher/state");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("preferences.json"),
            r#"{"schemaVersion":1,"keepServerConsoleOpen":true}"#,
        )
        .unwrap();
        let loaded = load_preferences(root.path()).expect("legacy preferences");
        assert!(loaded.keep_server_console_open);
        assert!(loaded.auto_update_server);
        assert!(loaded.auto_update_bootstrapper);
        assert!(loaded.check_launcher_updates_on_startup);
        assert_eq!(loaded.size_unit, SizeUnit::Decimal);
        assert_eq!(loaded.speed_unit, SpeedUnit::MegabytePerSecond);
    }

    #[test]
    fn auto_start_server_defaults_true_for_new_and_older_preferences_and_round_trips_false() {
        assert!(LauncherPreferences::default().auto_start_server);

        let root = tempdir().expect("tempdir");
        let directory = root.path().join("Launcher/state");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("preferences.json"),
            r#"{"schemaVersion":1,"keepServerConsoleOpen":true,"autoUpdateServer":false}"#,
        )
        .unwrap();
        let older =
            load_preferences(root.path()).expect("older preferences without autoStartServer");
        assert!(older.auto_start_server);
        assert!(!older.auto_update_server);

        let disabled = update_preferences(root.path(), |preferences| {
            preferences.auto_start_server = false;
        })
        .expect("disable auto-start");
        assert!(!disabled.auto_start_server);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("preferences.json")).unwrap())
                .unwrap();
        assert_eq!(saved["autoStartServer"], false);
        assert!(
            !load_preferences(root.path())
                .expect("reload disabled")
                .auto_start_server
        );

        let enabled = update_preferences(root.path(), |preferences| {
            preferences.auto_start_server = true;
        })
        .expect("enable auto-start");
        assert!(enabled.auto_start_server);
    }

    #[test]
    fn set_auto_start_server_refuses_a_root_that_still_needs_setup() {
        let root = tempdir().expect("tempdir");
        let paths = AppPaths::new(root.path().to_path_buf(), true);
        let error = set_auto_start_server_for_paths(&paths, false)
            .expect_err("needs_setup must refuse preference writes");
        assert_eq!(error.code, "launcher_not_configured");
        assert!(!root.path().join("Launcher/state/preferences.json").exists());
    }

    #[test]
    fn launcher_startup_update_check_round_trips_and_defaults_on_when_absent() {
        let root = tempdir().expect("tempdir");
        let directory = root.path().join("Launcher/state");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("preferences.json"),
            r#"{"schemaVersion":1,"autoUpdateServer":false}"#,
        )
        .unwrap();
        assert!(
            load_preferences(root.path())
                .expect("legacy preferences")
                .check_launcher_updates_on_startup
        );
        let disabled = LauncherPreferences {
            check_launcher_updates_on_startup: false,
            ..LauncherPreferences::default()
        };
        save_preferences(root.path(), &disabled).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("preferences.json")).unwrap())
                .unwrap();
        assert_eq!(saved["checkLauncherUpdatesOnStartup"], false);
        assert!(
            !load_preferences(root.path())
                .expect("saved preferences")
                .check_launcher_updates_on_startup
        );
    }

    #[test]
    fn display_units_round_trip_with_stable_json_values() {
        let root = tempdir().expect("tempdir");
        let preferences = LauncherPreferences {
            size_unit: SizeUnit::Binary,
            speed_unit: SpeedUnit::MegabitPerSecond,
            ..LauncherPreferences::default()
        };
        save_preferences(root.path(), &preferences).expect("save");
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.path().join("Launcher/state").join("preferences.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["sizeUnit"], "binary");
        assert_eq!(saved["speedUnit"], "Mbps");
        let loaded = load_preferences(root.path()).expect("load");
        assert_eq!(loaded.size_unit, SizeUnit::Binary);
        assert_eq!(loaded.speed_unit, SpeedUnit::MegabitPerSecond);
        assert!(saved.get("keepServerConsoleOpen").is_some());
    }

    #[test]
    fn keep_download_cache_defaults_off_for_new_and_older_preferences() {
        assert!(!LauncherPreferences::default().keep_download_cache);

        let root = tempdir().expect("tempdir");
        let directory = root.path().join("Launcher/state");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("preferences.json"),
            r#"{"schemaVersion":1,"autoUpdateServer":false,"keepServerConsoleOpen":true}"#,
        )
        .unwrap();
        let loaded = load_preferences(root.path()).expect("older preferences without the field");
        assert!(!loaded.keep_download_cache);
        assert!(!loaded.auto_update_server);
        assert!(loaded.keep_server_console_open);
    }

    #[test]
    fn keep_download_cache_round_trips_true_and_can_be_turned_back_off() {
        let root = tempdir().expect("tempdir");
        let enabled = update_preferences(root.path(), |preferences| {
            preferences.keep_download_cache = true;
        })
        .expect("enable cache preference");
        assert!(enabled.keep_download_cache);
        assert!(
            load_preferences(root.path())
                .expect("reload enabled")
                .keep_download_cache
        );
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.path().join("Launcher/state").join("preferences.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["keepDownloadCache"], true);

        let disabled = update_preferences(root.path(), |preferences| {
            preferences.keep_download_cache = false;
        })
        .expect("disable cache preference");
        assert!(!disabled.keep_download_cache);
        assert!(
            !load_preferences(root.path())
                .expect("reload disabled")
                .keep_download_cache
        );
    }
}
