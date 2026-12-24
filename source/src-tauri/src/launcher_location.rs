//! User-selectable launcher storage root.
//!
//! After first-run setup, the active root is fixed for the process lifetime so
//! no catalog, job, or session can silently switch folders mid-operation.
//! First-run setup is the one in-place activation: a confirmed writable folder
//! becomes active immediately. Later Settings changes only save the small
//! per-user preference for the next start. Existing files are never moved or
//! deleted. Protected folders are saved only after explicit confirmation and
//! are activated by restarting the launcher with Administrator permission.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, State};

use crate::jobs::JobManager;
use crate::paths::{
    self, ElevationLaunchError, LOCATION_PREFERENCE_SCHEMA_VERSION, LauncherRootSource,
    RootEnvironment,
};
use crate::session_service::{AppPaths, SessionCommandError, SessionManager};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherLocationView {
    /// Root used by this running process, or the suggested default while setup
    /// is still pending.
    pub current_root: String,
    pub source: LauncherRootSource,
    /// True until the user confirms the initial folder. Writable confirmation
    /// activates it immediately; a protected folder needs the elevated start.
    pub needs_setup: bool,
    pub preference_file: String,
    pub saved_root: Option<String>,
    /// Saved folder waiting for the next application start, when different.
    pub pending_root: Option<String>,
    pub restart_required: bool,
    pub can_change: bool,
    /// True when the chosen root needs Administrator permission in this
    /// process. The UI offers elevation and changing to another folder.
    pub requires_elevation: bool,
    /// Facts about the current root, not an offer to migrate or remove it.
    pub existing_files_at_current_root: bool,
    pub configuration_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValidatedRoot {
    Writable(PathBuf),
    RequiresElevation(PathBuf),
}

fn same_path(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    normalize(left) == normalize(right)
}

fn directory_has_entries(path: &Path) -> bool {
    fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// Pick a clean starting folder for the native dialog. A missing path falls
/// back to its nearest existing ancestor, and unusable input omits the start
/// directory so the dialog still opens.
fn picker_start_directory(initial_path: Option<&str>) -> Option<PathBuf> {
    let trimmed = initial_path?.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let mut candidate = Path::new(trimmed);
    loop {
        if candidate.is_dir() {
            return Some(candidate.to_path_buf());
        }
        let parent = candidate.parent()?;
        if parent == candidate || parent.as_os_str().is_empty() {
            return None;
        }
        candidate = parent;
    }
}

fn view_for(paths: &AppPaths, resolution: &paths::RootResolution) -> LauncherLocationView {
    let root = paths.root();
    let can_change = !matches!(
        resolution.source,
        LauncherRootSource::EnvironmentOverride | LauncherRootSource::Portable
    );
    let pending_root = resolution
        .saved_root
        .as_ref()
        .filter(|saved| can_change && !same_path(saved, &root))
        .map(|saved| saved.to_string_lossy().into_owned());
    LauncherLocationView {
        current_root: root.to_string_lossy().into_owned(),
        source: resolution.source,
        needs_setup: paths.needs_setup(),
        preference_file: resolution.preference_file.to_string_lossy().into_owned(),
        saved_root: resolution
            .saved_root
            .as_ref()
            .map(|saved| saved.to_string_lossy().into_owned()),
        restart_required: pending_root.is_some()
            || (paths.needs_setup() && resolution.requires_elevation(paths::is_process_elevated())),
        pending_root,
        can_change,
        requires_elevation: resolution.requires_elevation(paths::is_process_elevated()),
        existing_files_at_current_root: directory_has_entries(&root),
        configuration_error: resolution.configuration_error.clone(),
    }
}

fn invalid_root(code: &str, message: &str) -> SessionCommandError {
    SessionCommandError::new(code, message, false)
}

/// Check path syntax and find either the target or its nearest existing
/// ancestor. That ancestor must be a regular directory, not a file or reparse
/// point, so a new child folder can be created beneath it safely.
fn validate_custom_root_path(input: &str) -> Result<PathBuf, SessionCommandError> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(invalid_root(
            "launcher_location_invalid",
            "Enter an absolute folder path.",
        ));
    }
    let path = PathBuf::from(trimmed);
    match paths::validate_root_path(&path) {
        Ok(()) => Ok(path),
        Err(paths::RootPathError::NotAbsolute) => Err(invalid_root(
            "launcher_location_not_absolute",
            "Choose an absolute folder path, such as C:\\Games\\OpenWF or E:\\OpenWF-Data.",
        )),
        Err(paths::RootPathError::ParentTraversal) => Err(invalid_root(
            "launcher_location_invalid",
            "Choose an absolute folder path without parent-directory traversal.",
        )),
        Err(paths::RootPathError::ReparsePoint(_)) => Err(invalid_root(
            "launcher_location_reparse_point",
            "Choose a folder path without a junction or symbolic link.",
        )),
        Err(paths::RootPathError::NotDirectory(_)) => Err(invalid_root(
            "launcher_location_not_directory",
            "The selected path is not a folder. Choose a folder path, not a file.",
        )),
        Err(paths::RootPathError::Unavailable { detail, .. }) => Err(invalid_root(
            "launcher_location_unavailable",
            &format!("The selected folder is not available: {detail}"),
        )),
    }
}

fn finish_custom_root_validation(
    path: PathBuf,
    probe: io::Result<()>,
    elevated: bool,
    allow_elevation: bool,
) -> Result<ValidatedRoot, SessionCommandError> {
    match probe {
        Ok(()) => Ok(ValidatedRoot::Writable(path)),
        Err(error) if paths::is_permission_denied(&error) && !elevated => {
            if allow_elevation {
                Ok(ValidatedRoot::RequiresElevation(path))
            } else {
                Err(SessionCommandError::elevation_required(
                    "launcher_location_requires_elevation",
                    format!(
                        "Administrator permission is required to write to {}.",
                        path.display()
                    ),
                    false,
                ))
            }
        }
        Err(error) => Err(invalid_root(
            "launcher_location_not_writable",
            &format!("The selected folder is not writable: {error}"),
        )),
    }
}

fn validate_custom_root_for_save(
    input: &str,
    allow_elevation: bool,
) -> Result<ValidatedRoot, SessionCommandError> {
    validate_custom_root_for_save_with(input, allow_elevation, paths::is_process_elevated())
}

fn validate_custom_root_for_save_with(
    input: &str,
    allow_elevation: bool,
    elevated: bool,
) -> Result<ValidatedRoot, SessionCommandError> {
    let path = validate_custom_root_path(input)?;
    let probe = paths::probe_directory_write(&path);
    finish_custom_root_validation(path, probe, elevated, allow_elevation)
}

/// Validate and create a writable folder for callers that do not perform an
/// elevated save. Protected folders return the elevation-required error.
#[cfg(test)]
pub(crate) fn validate_custom_root(input: &str) -> Result<PathBuf, SessionCommandError> {
    match validate_custom_root_for_save(input, false)? {
        ValidatedRoot::Writable(path) | ValidatedRoot::RequiresElevation(path) => Ok(path),
    }
}

fn save_location(
    preference_file: &Path,
    root: &Path,
    requires_elevation: bool,
) -> Result<(), SessionCommandError> {
    let parent = preference_file.parent().ok_or_else(|| {
        SessionCommandError::new(
            "launcher_location_save_failed",
            "The launcher folder preference path has no parent folder.",
            false,
        )
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        SessionCommandError::new(
            "launcher_location_save_failed",
            format!("Could not create the launcher settings folder: {error}"),
            true,
        )
    })?;
    let body = serde_json::to_vec_pretty(&serde_json::json!({
        "schemaVersion": LOCATION_PREFERENCE_SCHEMA_VERSION,
        "rootPath": root.to_string_lossy(),
        "requiresElevation": requires_elevation,
    }))
    .map_err(|error| {
        SessionCommandError::new(
            "launcher_location_save_failed",
            format!("Could not serialize the launcher folder preference: {error}"),
            false,
        )
    })?;
    let mut bytes = body;
    bytes.push(b'\n');
    crate::file_ops::atomic_write(preference_file, &bytes).map_err(|error| {
        SessionCommandError::new(
            "launcher_location_save_failed",
            format!("Could not write the launcher folder preference: {error}"),
            true,
        )
    })?;
    Ok(())
}

fn initial_setup_already_completed() -> SessionCommandError {
    SessionCommandError::new(
        "launcher_location_already_configured",
        "The initial OpenWF folder is already configured. Use Settings to change it for the next restart.",
        false,
    )
}

fn active_setup_view(path: PathBuf, preference_file: &Path) -> LauncherLocationView {
    let path_text = path.to_string_lossy().into_owned();
    LauncherLocationView {
        current_root: path_text.clone(),
        source: LauncherRootSource::SavedPreference,
        needs_setup: false,
        preference_file: preference_file.to_string_lossy().into_owned(),
        saved_root: Some(path_text),
        pending_root: None,
        restart_required: false,
        can_change: true,
        requires_elevation: false,
        existing_files_at_current_root: directory_has_entries(&path),
        configuration_error: None,
    }
}

fn protected_setup_view(
    path: PathBuf,
    preference_file: &Path,
    paths: &AppPaths,
) -> LauncherLocationView {
    let current_root = paths.root();
    let path_text = path.to_string_lossy().into_owned();
    let pending_root = (!same_path(&path, &current_root)).then(|| path_text.clone());
    LauncherLocationView {
        current_root: current_root.to_string_lossy().into_owned(),
        source: LauncherRootSource::SavedPreference,
        needs_setup: true,
        preference_file: preference_file.to_string_lossy().into_owned(),
        saved_root: Some(path_text),
        pending_root,
        restart_required: true,
        can_change: true,
        requires_elevation: true,
        existing_files_at_current_root: directory_has_entries(&current_root),
        configuration_error: None,
    }
}

/// Apply an already-validated initial choice. Writable folders save their
/// preference and become active immediately; protected folders are saved for
/// the elevated restart and leave the current process unconfigured.
fn apply_initial_setup_choice(
    validated: ValidatedRoot,
    preference_file: &Path,
    paths: &AppPaths,
) -> Result<LauncherLocationView, SessionCommandError> {
    if !paths.needs_setup() {
        return Err(initial_setup_already_completed());
    }
    match validated {
        ValidatedRoot::Writable(path) => {
            save_location(preference_file, &path, false)?;
            if !paths.activate_initial_root(path.clone()) {
                return Err(initial_setup_already_completed());
            }
            Ok(active_setup_view(path, preference_file))
        }
        ValidatedRoot::RequiresElevation(path) => {
            save_location(preference_file, &path, true)?;
            Ok(protected_setup_view(path, preference_file, paths))
        }
    }
}

/// Synchronous core of first-run setup. The caller handles active job/session
/// checks on the async command boundary; the setup lock and state check make
/// the actual activation one-time and race-safe.
fn complete_initial_setup_in_place(
    input: &str,
    allow_elevation: bool,
    elevated: bool,
    preference_file: &Path,
    paths: &AppPaths,
) -> Result<LauncherLocationView, SessionCommandError> {
    let _setup_guard = paths.lock_initial_setup();
    if !paths.needs_setup() {
        return Err(initial_setup_already_completed());
    }
    let validated = validate_custom_root_for_save_with(input, allow_elevation, elevated)?;
    apply_initial_setup_choice(validated, preference_file, paths)
}

#[tauri::command]
pub async fn get_launcher_location(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<LauncherLocationView, SessionCommandError> {
    let resolution = paths::resolve_root_read_only_with(&RootEnvironment::current());
    Ok(view_for(paths.inner(), &resolution))
}

/// Confirm the folder for first-run setup. Writable folders activate in place
/// without a restart. Protected folders need explicit elevation confirmation,
/// are saved for the elevated start, and keep this process in setup.
#[tauri::command]
pub async fn complete_initial_setup(
    path: String,
    allow_elevation: bool,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<LauncherLocationView, SessionCommandError> {
    sessions.reap_exited_game().await;
    if !paths.needs_setup() {
        return Err(initial_setup_already_completed());
    }
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Wait for the active download or setup to finish before choosing the initial OpenWF folder.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "session_active",
            "Stop OpenWF before choosing the initial OpenWF folder.",
            true,
        ));
    }
    let environment = RootEnvironment::current();
    let preference_file = paths::location_preference_file(&environment);
    let result = complete_initial_setup_in_place(
        &path,
        allow_elevation,
        paths::is_process_elevated(),
        &preference_file,
        paths.inner(),
    );
    if result.is_ok() && !paths.needs_setup() {
        crate::launcher_log::record_startup(LauncherRootSource::SavedPreference);
    }
    result
}

/// Open the native folder dialog for choosing a launcher root. This only
/// returns the selection; saving stays in `set_launcher_location`, which owns
/// all validation and active job/session checks.
#[tauri::command]
pub async fn pick_launcher_folder(
    initial_path: Option<String>,
    window: tauri::Window,
) -> Result<Option<String>, SessionCommandError> {
    let start_directory = picker_start_directory(initial_path.as_deref());
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title("Choose OpenWF launcher folder")
        .set_parent(&window);
    if let Some(directory) = start_directory {
        dialog = dialog.set_directory(directory);
    }
    Ok(dialog
        .pick_folder()
        .await
        .map(|folder| folder.path().to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn set_launcher_location(
    path: String,
    allow_elevation: bool,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<LauncherLocationView, SessionCommandError> {
    sessions.reap_exited_game().await;
    if paths.needs_setup() {
        return Err(SessionCommandError::new(
            "launcher_location_setup_required",
            "Choose and confirm your OpenWF folder before changing it in Settings.",
            false,
        ));
    }
    let resolution = paths::resolve_root_with(&RootEnvironment::current());
    if matches!(
        resolution.source,
        LauncherRootSource::EnvironmentOverride | LauncherRootSource::Portable
    ) {
        return Err(SessionCommandError::new(
            "launcher_location_fixed",
            "This copy's launcher folder is set by its environment or portable marker and cannot be changed here.",
            false,
        ));
    }
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Wait for the active download or setup to finish before changing the launcher folder.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "session_active",
            "Stop OpenWF before changing the launcher folder.",
            true,
        ));
    }
    let (validated, requires_elevation) =
        match validate_custom_root_for_save(&path, allow_elevation)? {
            ValidatedRoot::Writable(path) => (path, false),
            ValidatedRoot::RequiresElevation(path) => (path, true),
        };
    save_location(&resolution.preference_file, &validated, requires_elevation)?;
    let updated = paths::resolve_root_with(&RootEnvironment::current());
    Ok(view_for(paths.inner(), &updated))
}

/// Relaunch this executable with Windows' `runas` verb. Active downloads and
/// owned game sessions must finish first. UAC cancellation is a normal result
/// that keeps this window open with a readable message.
#[tauri::command]
pub async fn restart_as_administrator(
    app: AppHandle,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<(), SessionCommandError> {
    sessions.reap_exited_game().await;
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Wait for the active download or setup to finish before restarting as administrator.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "session_active",
            "Stop OpenWF before restarting as administrator.",
            true,
        ));
    }
    match paths::launch_elevated_current_executable() {
        Ok(()) => {
            app.exit(0);
            Ok(())
        }
        Err(ElevationLaunchError::Cancelled) => Err(SessionCommandError::new(
            "administrator_permission_cancelled",
            "Administrator permission was cancelled.",
            true,
        )),
        Err(ElevationLaunchError::Failed) => Err(SessionCommandError::new(
            "administrator_restart_failed",
            "Could not restart OpenWF-Launcher as administrator. Try again or change the folder.",
            true,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ValidatedRoot, apply_initial_setup_choice, complete_initial_setup_in_place,
        finish_custom_root_validation, picker_start_directory, same_path, save_location,
        validate_custom_root,
    };
    use crate::paths::{probe_directory_write, read_saved_location};
    use crate::session_service::AppPaths;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn custom_root_rejects_relative_missing_file_and_non_directory_paths() {
        let temp = tempdir().unwrap();
        let relative = validate_custom_root(r"relative\folder").unwrap_err();
        assert_eq!(relative.code, "launcher_location_not_absolute");
        let file = temp.path().join("a-file");
        fs::write(&file, b"not a folder").unwrap();
        let not_directory = validate_custom_root(&file.to_string_lossy()).unwrap_err();
        assert_eq!(not_directory.code, "launcher_location_not_directory");
        let under_file = file.join("missing");
        let missing = validate_custom_root(&under_file.to_string_lossy()).unwrap_err();
        assert_eq!(missing.code, "launcher_location_not_directory");
        let empty = validate_custom_root("   ").unwrap_err();
        assert_eq!(empty.code, "launcher_location_invalid");
        let traversal = format!(r"{}\..\other", temp.path().display());
        let rejected = validate_custom_root(&traversal).unwrap_err();
        assert_eq!(rejected.code, "launcher_location_invalid");
    }

    #[test]
    fn custom_root_accepts_existing_writable_directory_without_leaving_probe() {
        let temp = tempdir().unwrap();
        let selected = temp.path().join("OpenWF data");
        fs::create_dir_all(&selected).unwrap();
        let validated = validate_custom_root(&selected.to_string_lossy()).unwrap();
        assert_eq!(validated, selected);
        let entries: Vec<_> = fs::read_dir(&selected).unwrap().collect();
        assert!(entries.is_empty(), "write probe must be removed");
    }

    #[test]
    fn custom_root_accepts_and_creates_a_new_child_of_an_existing_parent() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("writable-parent");
        fs::create_dir_all(&parent).unwrap();
        let selected = parent.join("OpenWF");
        let validated = validate_custom_root(&selected.to_string_lossy()).unwrap();
        assert_eq!(validated, selected);
        assert!(selected.is_dir());
        let entries: Vec<_> = fs::read_dir(&selected).unwrap().collect();
        assert!(entries.is_empty(), "write probe must be removed");
    }

    #[test]
    fn permission_denied_is_distinguished_from_other_write_failures() {
        let target = PathBuf::from(r"C:\Program Files\OpenWF");
        let denied = finish_custom_root_validation(
            target.clone(),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(denied.code, "launcher_location_requires_elevation");
        assert!(denied.requires_elevation);

        assert_eq!(
            finish_custom_root_validation(
                target.clone(),
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                false,
                true,
            )
            .unwrap(),
            ValidatedRoot::RequiresElevation(target.clone())
        );

        let denied_while_elevated = finish_custom_root_validation(
            target.clone(),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            true,
            true,
        )
        .unwrap_err();
        assert_eq!(denied_while_elevated.code, "launcher_location_not_writable");
        assert!(!denied_while_elevated.requires_elevation);

        let missing_drive = finish_custom_root_validation(
            target,
            Err(io::Error::from(io::ErrorKind::NotFound)),
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(missing_drive.code, "launcher_location_not_writable");
        assert!(!missing_drive.requires_elevation);
    }

    #[test]
    fn path_comparison_ignores_trailing_separator_and_windows_case() {
        assert!(same_path(
            std::path::Path::new(r"E:\OpenWF-Data\"),
            std::path::Path::new(r"e:\openwf-data")
        ));
        assert!(same_path(
            std::path::Path::new(r"E:\OpenWF-Data\Saved"),
            std::path::Path::new("e:/openwf-data/saved/")
        ));
    }

    #[test]
    fn folder_picker_start_uses_existing_directory_or_nearest_existing_parent() {
        let temp = tempdir().unwrap();
        let existing = temp.path().join("OpenWF data");
        fs::create_dir_all(&existing).unwrap();
        let existing_text = existing.to_string_lossy().into_owned();

        assert_eq!(
            picker_start_directory(Some(&existing_text)),
            Some(existing.clone())
        );
        assert_eq!(
            picker_start_directory(Some(&format!("  {existing_text}  "))),
            Some(existing.clone())
        );

        let missing_child = existing.join("not-created");
        let missing_child_text = missing_child.to_string_lossy().into_owned();
        assert_eq!(
            picker_start_directory(Some(&missing_child_text)),
            Some(existing.clone())
        );
        let deeper_missing = missing_child.join("also-not-created");
        assert_eq!(
            picker_start_directory(Some(&deeper_missing.to_string_lossy())),
            Some(existing.clone())
        );

        assert_eq!(picker_start_directory(None), None);
        assert_eq!(picker_start_directory(Some("")), None);
        assert_eq!(picker_start_directory(Some("   ")), None);
        assert_eq!(picker_start_directory(Some("invalid\0path")), None);
    }

    #[test]
    fn saved_location_round_trips_with_an_absolute_existing_folder() {
        let temp = tempdir().unwrap();
        let selected = temp.path().join("selected folder");
        fs::create_dir_all(&selected).unwrap();
        let preference = temp
            .path()
            .join("local")
            .join("OpenWF-Launcher")
            .join("launcher-location.json");
        save_location(&preference, &selected, false).unwrap();
        let read = read_saved_location(&preference).unwrap().unwrap();
        assert_eq!(read.root, selected);
        assert!(!read.requires_elevation);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&preference).unwrap()).unwrap();
        assert_eq!(value["schemaVersion"], 1);
        assert_eq!(value["rootPath"], selected.to_string_lossy().as_ref());
        assert_eq!(value["requiresElevation"], false);

        save_location(&preference, &selected, true).unwrap();
        assert!(
            read_saved_location(&preference)
                .unwrap()
                .unwrap()
                .requires_elevation
        );
    }

    #[test]
    fn confirmed_initial_folder_is_created_saved_and_activated_in_place() {
        let temp = tempdir().unwrap();
        let suggested = temp.path().join("suggested-default");
        let chosen = temp.path().join("chosen").join("OpenWF");
        let preference = temp
            .path()
            .join("local")
            .join("OpenWF-Launcher")
            .join("launcher-location.json");
        let paths = AppPaths::new(suggested.clone(), true);

        let invalid =
            complete_initial_setup_in_place(r"relative\folder", false, false, &preference, &paths)
                .unwrap_err();
        assert_eq!(invalid.code, "launcher_location_not_absolute");
        assert!(paths.needs_setup());
        assert!(!preference.exists());
        assert!(!suggested.exists());

        let view = complete_initial_setup_in_place(
            &chosen.to_string_lossy(),
            false,
            false,
            &preference,
            &paths,
        )
        .unwrap();

        assert!(!view.needs_setup);
        assert!(!view.requires_elevation);
        assert!(!view.restart_required);
        assert_eq!(view.current_root, chosen.to_string_lossy());
        assert_eq!(
            view.saved_root.as_deref(),
            Some(chosen.to_string_lossy().as_ref())
        );
        assert_eq!(paths.root(), chosen);
        assert!(!paths.needs_setup());
        assert!(chosen.is_dir());
        let saved = read_saved_location(&preference).unwrap().unwrap();
        assert_eq!(saved.root, chosen);
        assert!(!saved.requires_elevation);
        assert!(!suggested.exists());

        probe_directory_write(&paths.root()).expect("chosen root must allow later writes");
        fs::write(paths.root().join("later.txt"), b"confirmed").unwrap();
        assert_eq!(
            fs::read(paths.root().join("later.txt")).unwrap(),
            b"confirmed"
        );

        let repeated = complete_initial_setup_in_place(
            &chosen.to_string_lossy(),
            false,
            false,
            &preference,
            &paths,
        )
        .unwrap_err();
        assert_eq!(repeated.code, "launcher_location_already_configured");
    }

    #[test]
    fn protected_initial_folder_is_saved_but_not_activated_before_elevation() {
        let temp = tempdir().unwrap();
        let suggested = temp.path().join("suggested-default");
        let chosen = temp.path().join("protected").join("OpenWF");
        let preference = temp
            .path()
            .join("local")
            .join("OpenWF-Launcher")
            .join("launcher-location.json");
        let paths = AppPaths::new(suggested.clone(), true);

        let view = apply_initial_setup_choice(
            ValidatedRoot::RequiresElevation(chosen.clone()),
            &preference,
            &paths,
        )
        .unwrap();

        assert!(view.needs_setup);
        assert!(view.requires_elevation);
        assert!(view.restart_required);
        assert_eq!(view.current_root, suggested.to_string_lossy());
        assert_eq!(
            view.saved_root.as_deref(),
            Some(chosen.to_string_lossy().as_ref())
        );
        assert_eq!(paths.root(), suggested);
        assert!(paths.needs_setup());
        assert!(!chosen.exists());
        let saved = read_saved_location(&preference).unwrap().unwrap();
        assert_eq!(saved.root, chosen);
        assert!(saved.requires_elevation);
    }

    #[cfg(windows)]
    #[test]
    fn custom_root_rejects_a_directory_junction_as_reparse_point() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("real-folder");
        let junction = temp.path().join("junction-folder");
        fs::create_dir_all(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J must create a junction");
        let rejected = validate_custom_root(&junction.to_string_lossy()).unwrap_err();
        assert_eq!(rejected.code, "launcher_location_reparse_point");
        let child = junction.join("new-child");
        let rejected_child = validate_custom_root(&child.to_string_lossy()).unwrap_err();
        assert_eq!(rejected_child.code, "launcher_location_reparse_point");
        assert!(
            !child.exists(),
            "a child under a junction must not be created"
        );
        fs::remove_dir(&junction).unwrap();
        assert!(
            target.is_dir(),
            "removing the junction must not remove its target"
        );
    }
}
