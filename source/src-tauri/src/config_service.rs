//! Tauri boundary for non-destructive Bootstrapper/server settings and
//! instance-scoped quick folders. Filesystem and bind checks stay native.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use openwf_core::runtime::{
    ClientConfigError, ClientQuickSettings, LocalEndpoints, merge_client_quick_settings,
    merge_local_client_config, read_client_quick_settings,
};
use serde::Serialize;
use tauri::State;

use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::optional_services::{ServiceId, service_is_installed};
use crate::server_data::{
    self, ServerDataError, ServerSettingsUpdate, ServerSettingsView, read_configured_ports,
};
use crate::server_ports::{LauncherOwnedPorts, ServerPortCheck, check_ports};
use crate::session_service::{
    AppPaths, SessionCommandError, SessionManager, ensure_configured, validate_instance_id,
};
use crate::update_service::MAINTENANCE_LOCK;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSettingsSave {
    pub settings: ClientQuickSettings,
    pub changed: bool,
}

fn config_error(error: ServerDataError) -> SessionCommandError {
    SessionCommandError::new("invalid_server_config", error.to_string(), false)
}

fn client_error(error: ClientConfigError) -> SessionCommandError {
    SessionCommandError::new("invalid_client_config", error.to_string(), false)
}

fn server_instance_directory(
    root: &Path,
    instance_id: &str,
) -> Result<PathBuf, SessionCommandError> {
    server_instance_directory_with_code(root, instance_id, "client_config_file_unsafe_path")
}

fn server_instance_directory_with_code(
    root: &Path,
    instance_id: &str,
    code: &str,
) -> Result<PathBuf, SessionCommandError> {
    validate_instance_id(instance_id)?;
    let games = LauncherLayout::new(root).games_dir();
    if !inspect_config_directory(&games, "Games", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    let instance = games.join(instance_id);
    if !inspect_config_directory(&instance, "installed build folder", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    Ok(instance)
}

/// Read common Bootstrapper settings. Never creates a file or returns the
/// stored autologin password hash.
#[tauri::command]
pub fn get_client_settings(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<ClientQuickSettings, SessionCommandError> {
    let instance = server_instance_directory(&paths.root(), &instance_id)?;
    let openwf = instance.join("OpenWF");
    let path = openwf.join("Client Config.json");
    let code = "client_config_file_unsafe_path";
    let existing = if inspect_config_directory(&openwf, "OpenWF folder", code)?
        && inspect_config_file(&path, "OpenWF\\Client Config.json", code)?
    {
        match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                return Err(SessionCommandError::new(
                    "invalid_client_config",
                    format!("Could not read Client Config.json for this build: {error}"),
                    true,
                ));
            }
        }
    } else {
        None
    };
    read_client_quick_settings(existing.as_deref()).map_err(client_error)
}

/// Merge changed quick settings into one installed build's Bootstrapper config.
/// Safe during a launcher session; the running Bootstrapper keeps its loaded
/// settings and picks up saved changes on a future launch.
#[tauri::command]
pub async fn save_client_settings(
    instance_id: String,
    settings: ClientQuickSettings,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
) -> Result<ClientSettingsSave, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let result: Result<ClientSettingsSave, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "saving Bootstrapper settings")?;
        if jobs.has_active() {
            return Err(SessionCommandError::new(
                "client_config_jobs_active",
                "Wait for the active job to finish before changing Bootstrapper settings.",
                true,
            ));
        }
        let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
            return Err(SessionCommandError::new(
                "client_config_busy",
                "Another update, repair, or maintenance operation is already running.",
                true,
            ));
        };
        let root = paths.root();
        tokio::task::spawn_blocking(move || {
            save_client_settings_in_root(&root, &instance_id, &settings)
        })
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "client_config_task_failed",
                format!("Saving Bootstrapper settings stopped unexpectedly: {error}"),
                true,
            )
        })?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "save_client_settings",
            error,
            &[("instance_id", log_instance_id.as_str())],
        );
    }
    result
}

fn save_client_settings_in_root(
    root: &Path,
    instance_id: &str,
    settings: &ClientQuickSettings,
) -> Result<ClientSettingsSave, SessionCommandError> {
    let instance = server_instance_directory(root, instance_id)?;
    let openwf = instance.join("OpenWF");
    let path = openwf.join("Client Config.json");
    let code = "client_config_file_unsafe_path";
    let existing = if inspect_config_directory(&openwf, "OpenWF folder", code)?
        && inspect_config_file(&path, "OpenWF\\Client Config.json", code)?
    {
        match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                return Err(SessionCommandError::new(
                    "invalid_client_config",
                    format!("Could not read Client Config.json for this build: {error}"),
                    true,
                ));
            }
        }
    } else {
        None
    };
    let merged =
        merge_client_quick_settings(existing.as_deref(), settings).map_err(client_error)?;
    if merged.changed {
        ensure_normal_config_directory(&openwf, "OpenWF folder", code)?;
        let _ = inspect_config_file(&path, "OpenWF\\Client Config.json", code)?;
        crate::file_ops::atomic_write(&path, &merged.bytes).map_err(|error| {
            SessionCommandError::new(
                "client_config_write_failed",
                format!("Could not write Client Config.json: {error}"),
                true,
            )
        })?;
    }
    let saved = if merged.changed {
        read_client_quick_settings(Some(&merged.bytes))
    } else {
        read_client_quick_settings(existing.as_deref())
    }
    .map_err(client_error)?;
    Ok(ClientSettingsSave {
        settings: saved,
        changed: merged.changed,
    })
}

#[tauri::command]
pub fn get_server_settings(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<ServerSettingsView, SessionCommandError> {
    server_data::read_server_settings(&paths.root()).map_err(config_error)
}

/// Save server preferences and optional service configuration. While a session
/// is active, the bound HTTP/HTTPS ports stay fixed and other settings are
/// saved for SpaceNinjaServer's config watcher to reload.
#[tauri::command]
pub async fn save_server_settings(
    settings: ServerSettingsUpdate,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<ServerSettingsView, SessionCommandError> {
    let result: Result<ServerSettingsView, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "saving SpaceNinjaServer settings")?;
        sessions.reap_exited_game().await;
        if jobs.has_active() {
            return Err(SessionCommandError::new(
                "server_config_jobs_active",
                "Wait for the active job to finish before changing SpaceNinjaServer settings.",
                true,
            ));
        }
        let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
            return Err(SessionCommandError::new(
                "server_config_busy",
                "Another update, repair, or maintenance operation is already running.",
                true,
            ));
        };
        let session_active = sessions.has_active_session().await;
        let root = paths.root();
        tokio::task::spawn_blocking(move || {
            save_server_settings_in_root(&root, &settings, session_active)
        })
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "server_config_task_failed",
                format!("Saving SpaceNinjaServer settings stopped unexpectedly: {error}"),
                true,
            )
        })?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure("save_server_settings", error, &[]);
    }
    result
}

fn save_server_settings_in_root(
    root: &Path,
    settings: &ServerSettingsUpdate,
    session_active: bool,
) -> Result<ServerSettingsView, SessionCommandError> {
    let current = server_data::read_server_settings(root).map_err(config_error)?;
    if session_active
        && (settings.http_port != current.http_port || settings.https_port != current.https_port)
    {
        return Err(SessionCommandError::new(
            "server_config_session_active",
            "Stop the OpenWF session before changing server ports.",
            false,
        ));
    }
    if settings.chat_enabled
        && !current.chat_enabled
        && !service_is_installed(root, ServiceId::Chat)
    {
        return Err(SessionCommandError::new(
            "optional_service_not_installed",
            "Install the verified Chat server first, then enable it.",
            false,
        ));
    }
    if settings.hub_enabled && !current.hub_enabled && !service_is_installed(root, ServiceId::Hub) {
        return Err(SessionCommandError::new(
            "optional_service_not_installed",
            "Install the verified Hub server first, then enable it.",
            false,
        ));
    }
    let (view, _) = server_data::save_server_settings(root, settings).map_err(config_error)?;
    Ok(view)
}

async fn owned_ports(sessions: &SessionManager) -> Option<LauncherOwnedPorts> {
    sessions.reap_exited_game().await;
    sessions.owned_ports().await
}

/// Inspect saved HTTP/HTTPS ports using real bind checks. Our own live
/// SpaceNinjaServer is reported separately, never as an external conflict.
#[tauri::command]
pub async fn check_server_ports(
    paths: State<'_, Arc<AppPaths>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<ServerPortCheck, SessionCommandError> {
    let owned = owned_ports(sessions.inner().as_ref()).await;
    let root = paths.root();
    tokio::task::spawn_blocking(move || {
        let (http_port, https_port) = read_configured_ports(&root).map_err(config_error)?;
        Ok(check_ports(http_port, https_port, owned))
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "server_port_check_failed",
            format!("The local port check stopped unexpectedly: {error}"),
            true,
        )
    })?
}

fn validate_port_pair(http_port: u16, https_port: u16) -> Result<(), SessionCommandError> {
    if http_port == 0 || https_port == 0 || http_port == https_port {
        return Err(SessionCommandError::new(
            "invalid_server_ports",
            "Choose distinct HTTP and HTTPS ports from 1 to 65535.",
            false,
        ));
    }
    Ok(())
}

pub(crate) fn port_conflict_error(check: ServerPortCheck) -> SessionCommandError {
    let conflicted = check.conflicted_ports();
    let ports = conflicted
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(" and ");
    let message = match check.suggested {
        Some(pair) => format!(
            "Port {ports} is already in use by another process. Verified free replacement: HTTP {}, HTTPS {}.",
            pair.http_port, pair.https_port
        ),
        None => format!(
            "Port {ports} is already in use by another process, and no free fallback pair was found."
        ),
    };
    SessionCommandError::new("server_port_in_use", message, false).with_port_conflict(check)
}

fn update_ports_in_root(
    root: &Path,
    http_port: u16,
    https_port: u16,
) -> Result<ServerPortCheck, SessionCommandError> {
    validate_port_pair(http_port, https_port)?;
    let check = check_ports(http_port, https_port, None);
    if check.has_external_conflict() {
        return Err(port_conflict_error(check));
    }
    let current = server_data::read_server_settings(root).map_err(config_error)?;
    let update = ServerSettingsUpdate {
        skip_tutorial: current.skip_tutorial,
        auto_create_account: current.auto_create_account,
        http_port,
        https_port,
        bind_address: current.bind_address.clone(),
        my_address: current.my_address.clone(),
        chat_enabled: current.chat_enabled,
        hub_enabled: current.hub_enabled,
        administrator_names: current.administrator_names.clone(),
        nrs_mode: current.nrs_mode,
    };
    server_data::save_server_settings(root, &update).map_err(config_error)?;
    Ok(check)
}

/// Re-verify both requested ports with real bind checks, then merge them into
/// OpenWF-Core\ServerData\config.json. The launch path propagates them to each game's
/// Bootstrapper config. Switching is refused while a launcher session is live.
#[tauri::command]
pub async fn switch_to_free_server_ports(
    http_port: u16,
    https_port: u16,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<ServerPortCheck, SessionCommandError> {
    ensure_configured(paths.as_ref(), "switching server ports")?;
    let root = paths.root();
    switch_to_free_server_ports_in(
        &root,
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        http_port,
        https_port,
    )
    .await
}

async fn switch_to_free_server_ports_in(
    root: &Path,
    jobs: &JobManager,
    sessions: &SessionManager,
    http_port: u16,
    https_port: u16,
) -> Result<ServerPortCheck, SessionCommandError> {
    validate_port_pair(http_port, https_port)?;
    sessions.reap_exited_game().await;
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "server_ports_session_active",
            "Stop the OpenWF session before switching server ports.",
            false,
        ));
    }
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "server_ports_jobs_active",
            "Wait for the active job to finish before switching server ports.",
            true,
        ));
    }
    let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "server_ports_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || update_ports_in_root(&root, http_port, https_port))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "server_port_switch_failed",
                format!("Switching server ports stopped unexpectedly: {error}"),
                true,
            )
        })?
}

fn unsafe_config_path(label: &str, code: &str) -> SessionCommandError {
    SessionCommandError::new(
        code,
        format!("{label} is not a normal file or folder. It was not opened."),
        false,
    )
}

/// Return whether a config directory exists, rejecting reparse points before
/// callers create or inspect anything below it.
fn inspect_config_directory(
    path: &Path,
    label: &str,
    code: &str,
) -> Result<bool, SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(unsafe_config_path(label, code)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SessionCommandError::new(
            code,
            format!("Could not inspect {label}: {error}"),
            true,
        )),
    }
}

/// Return whether one config file exists as a regular non-reparse file.
fn inspect_config_file(path: &Path, label: &str, code: &str) -> Result<bool, SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(unsafe_config_path(label, code)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SessionCommandError::new(
            code,
            format!("Could not inspect {label}: {error}"),
            true,
        )),
    }
}

fn ensure_normal_config_directory(
    path: &Path,
    label: &str,
    code: &str,
) -> Result<(), SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(())
        }
        Ok(_) => Err(unsafe_config_path(label, code)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(path)
            .map_err(|error| {
                SessionCommandError::new(code, format!("Could not create {label}: {error}"), true)
            })
            .and_then(|()| {
                if inspect_config_directory(path, label, code)? {
                    Ok(())
                } else {
                    Err(SessionCommandError::new(
                        code,
                        format!("{label} disappeared while it was being prepared."),
                        true,
                    ))
                }
            }),
        Err(error) => Err(SessionCommandError::new(
            code,
            format!("Could not inspect {label}: {error}"),
            true,
        )),
    }
}

fn config_init_error(
    code: &str,
    label: &str,
    detail: impl std::fmt::Display,
) -> SessionCommandError {
    SessionCommandError::new(
        code,
        format!("Could not initialize {label}: {detail}"),
        true,
    )
}

/// Ensure the persistent SpaceNinjaServer config exists, creating it through
/// the normal runtime template path only when a complete runtime is installed.
fn prepare_server_config_file(root: &Path) -> Result<PathBuf, SessionCommandError> {
    let code = "server_config_file_unsafe_path";
    inspect_config_directory(&LauncherLayout::new(root).core_dir(), "OpenWF-Core", code)?;
    let data_root = server_data::server_data_root(root);
    let path = data_root.join("config.json");
    if inspect_config_directory(&data_root, "OpenWF-Core\\ServerData", code)?
        && inspect_config_file(&path, "OpenWF-Core\\ServerData\\config.json", code)?
    {
        return Ok(path);
    }
    if !crate::optional_services::runtime_ready(root) {
        return Err(SessionCommandError::new(
            "server_config_file_runtime_missing",
            "Install the OpenWF runtime before opening SpaceNinjaServer config.json.",
            false,
        ));
    }
    let server_directory = LauncherLayout::new(root).server_dir();
    if !inspect_config_file(
        &server_directory.join("config.json"),
        "OpenWF-Core\\SpaceNinjaServer\\config.json",
        code,
    )? {
        crate::runtime_provision::write_local_server_config(&server_directory).map_err(|error| {
            SessionCommandError::new(
                "server_config_file_init_failed",
                format!(
                    "Could not initialize SpaceNinjaServer config.json from config-vanilla.json: {}",
                    error.message
                ),
                error.retryable,
            )
        })?;
    }
    server_data::prepare(root, &server_directory).map_err(|error| {
        config_init_error(
            "server_config_file_init_failed",
            "OpenWF-Core\\ServerData\\config.json",
            error,
        )
    })?;
    if !inspect_config_directory(&data_root, "OpenWF-Core\\ServerData", code)?
        || !inspect_config_file(&path, "OpenWF-Core\\ServerData\\config.json", code)?
    {
        return Err(SessionCommandError::new(
            code,
            "OpenWF-Core\\ServerData\\config.json was not created as a regular file.",
            true,
        ));
    }
    Ok(path)
}

/// Ensure one installed build's Bootstrapper config exists. Missing files get
/// the same loopback routing baseline used by a first launch; existing files
/// are validated but never rewritten or parsed.
fn prepare_client_config_file(
    root: &Path,
    instance_id: &str,
) -> Result<PathBuf, SessionCommandError> {
    validate_instance_id(instance_id)?;
    let code = "client_config_file_unsafe_path";
    let games = LauncherLayout::new(root).games_dir();
    if !inspect_config_directory(&games, "Games", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    let instance = games.join(instance_id);
    if !inspect_config_directory(&instance, "installed build folder", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    let openwf = instance.join("OpenWF");
    ensure_normal_config_directory(&openwf, "OpenWF folder", code)?;
    let path = openwf.join("Client Config.json");
    if inspect_config_file(&path, "OpenWF\\Client Config.json", code)? {
        return Ok(path);
    }

    let (http_port, https_port) = server_data::read_configured_ports(root).map_err(|error| {
        config_init_error(
            "client_config_file_init_failed",
            "OpenWF\\Client Config.json",
            error,
        )
    })?;
    let endpoints = LocalEndpoints::loopback(http_port, https_port)
        .map_err(client_error)
        .map_err(|error| {
            config_init_error(
                "client_config_file_init_failed",
                "OpenWF\\Client Config.json",
                error.message,
            )
        })?;
    let profile = instance.join("profile");
    let merged = merge_local_client_config(None, &profile, &endpoints)
        .map_err(client_error)
        .map_err(|error| {
            config_init_error(
                "client_config_file_init_failed",
                "OpenWF\\Client Config.json",
                error.message,
            )
        })?;
    crate::file_ops::atomic_write(&path, &merged.bytes).map_err(|error| {
        config_init_error(
            "client_config_file_init_failed",
            "OpenWF\\Client Config.json",
            error,
        )
    })?;
    if !inspect_config_file(&path, "OpenWF\\Client Config.json", code)? {
        return Err(SessionCommandError::new(
            code,
            "OpenWF\\Client Config.json was not created as a regular file.",
            true,
        ));
    }
    Ok(path)
}

fn ensure_normal_directory(path: &Path, label: &str) -> Result<(), SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(())
        }
        Ok(_) => Err(SessionCommandError::new(
            "mod_folder_unsafe",
            format!(
                "{label} exists inside the build but is not a normal folder. It was not opened."
            ),
            false,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|error| {
                SessionCommandError::new(
                    "mod_folder_create_failed",
                    format!("Could not create {label}: {error}"),
                    true,
                )
            })
        }
        Err(error) => Err(SessionCommandError::new(
            "mod_folder_create_failed",
            format!("Could not inspect {label}: {error}"),
            true,
        )),
    }
}

fn resolve_mod_folder(
    root: &Path,
    instance_id: &str,
    folder: &str,
) -> Result<PathBuf, SessionCommandError> {
    let folder_name = match folder {
        "metadataPatches" => "Metadata Patches",
        "scripts" => "Scripts",
        _ => {
            return Err(SessionCommandError::new(
                "invalid_mod_folder",
                "Only the OpenWF Metadata Patches and Scripts folders can be opened.",
                false,
            ));
        }
    };
    let instance = server_instance_directory_with_code(root, instance_id, "mod_folder_unsafe")?;
    let openwf = instance.join("OpenWF");
    ensure_normal_directory(&openwf, "OpenWF")?;
    let target = openwf.join(folder_name);
    ensure_normal_directory(&target, folder_name)?;
    Ok(target)
}

#[cfg(windows)]
pub(crate) fn open_folder_in_explorer(path: &Path) -> Result<(), SessionCommandError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }
    let verb = wide(OsStr::new("open"));
    let directory = wide(path.as_os_str());
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            directory.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        return Ok(());
    }
    let detail = unsafe {
        let last_error = GetLastError();
        std::io::Error::from_raw_os_error(last_error as i32).to_string()
    };
    Err(SessionCommandError {
        code: "folder_open_failed".to_owned(),
        message: format!("Windows couldn’t open {} in File Explorer.", path.display()),
        detail: Some(detail),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

#[cfg(not(windows))]
pub(crate) fn open_folder_in_explorer(_path: &Path) -> Result<(), SessionCommandError> {
    Err(SessionCommandError::new(
        "folder_open_failed",
        "Opening an OpenWF folder in File Explorer is supported on Windows only.",
        false,
    ))
}

#[cfg(windows)]
fn open_config_in_default_editor(path: &Path) -> Result<(), SessionCommandError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }
    let verb = wide(OsStr::new("open"));
    let file = wide(path.as_os_str());
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        return Ok(());
    }
    let detail = unsafe {
        let last_error = GetLastError();
        std::io::Error::from_raw_os_error(last_error as i32).to_string()
    };
    Err(SessionCommandError {
        code: "config_file_open_failed".to_owned(),
        message: format!(
            "Windows couldn’t open {} in its default editor.",
            path.display()
        ),
        detail: Some(detail),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

#[cfg(not(windows))]
fn open_config_in_default_editor(_path: &Path) -> Result<(), SessionCommandError> {
    Err(SessionCommandError::new(
        "config_file_open_failed",
        "Opening a config file in its default editor is supported on Windows only.",
        false,
    ))
}

fn existing_server_config_path(root: &Path) -> Result<Option<PathBuf>, SessionCommandError> {
    let code = "server_config_file_unsafe_path";
    inspect_config_directory(&LauncherLayout::new(root).core_dir(), "OpenWF-Core", code)?;
    let data_root = server_data::server_data_root(root);
    let path = data_root.join("config.json");
    if inspect_config_directory(&data_root, "OpenWF-Core\\ServerData", code)?
        && inspect_config_file(&path, "OpenWF-Core\\ServerData\\config.json", code)?
    {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn existing_client_config_path(
    root: &Path,
    instance_id: &str,
) -> Result<Option<PathBuf>, SessionCommandError> {
    validate_instance_id(instance_id)?;
    let code = "client_config_file_unsafe_path";
    let games = LauncherLayout::new(root).games_dir();
    if !inspect_config_directory(&games, "Games", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    let instance = games.join(instance_id);
    if !inspect_config_directory(&instance, "installed build folder", code)? {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That installed game build was not found in this launcher folder.",
            false,
        ));
    }
    let openwf = instance.join("OpenWF");
    if !inspect_config_directory(&openwf, "OpenWF folder", code)? {
        return Ok(None);
    }
    let path = openwf.join("Client Config.json");
    if inspect_config_file(&path, "OpenWF\\Client Config.json", code)? {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

async fn server_config_path_for_open(
    root: &Path,
    jobs: &JobManager,
) -> Result<PathBuf, SessionCommandError> {
    if let Some(path) = existing_server_config_path(root)? {
        return Ok(path);
    }
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "server_config_jobs_active",
            "Wait for the active job to finish before creating SpaceNinjaServer config.json.",
            true,
        ));
    }
    let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "server_config_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || prepare_server_config_file(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "server_config_file_task_failed",
                format!("Preparing SpaceNinjaServer config.json stopped unexpectedly: {error}"),
                true,
            )
        })?
}

async fn client_config_path_for_open(
    root: &Path,
    instance_id: &str,
    jobs: &JobManager,
) -> Result<PathBuf, SessionCommandError> {
    if let Some(path) = existing_client_config_path(root, instance_id)? {
        return Ok(path);
    }
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "client_config_jobs_active",
            "Wait for the active job to finish before creating OpenWF\\Client Config.json.",
            true,
        ));
    }
    let Ok(_maintenance) = MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "client_config_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = root.to_path_buf();
    let instance_id = instance_id.to_owned();
    tokio::task::spawn_blocking(move || prepare_client_config_file(&root, &instance_id))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "client_config_file_task_failed",
                format!("Preparing Client Config.json stopped unexpectedly: {error}"),
                true,
            )
        })?
}

/// Ensure (if needed) and open the persistent SpaceNinjaServer config in the
/// user's default editor. No caller-supplied path is accepted.
#[tauri::command]
pub async fn open_server_config_file(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
) -> Result<(), SessionCommandError> {
    ensure_configured(paths.as_ref(), "opening SpaceNinjaServer config.json")?;
    let root = paths.root();
    let target = server_config_path_for_open(&root, jobs.inner().as_ref()).await?;
    open_config_in_default_editor(&target)
}

/// Ensure (if needed) and open one selected installed build's Bootstrapper
/// config. The instance ID is validated as a direct child of Games.
#[tauri::command]
pub async fn open_client_config_file(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
) -> Result<(), SessionCommandError> {
    ensure_configured(paths.as_ref(), "opening Client Config.json")?;
    let root = paths.root();
    let target = client_config_path_for_open(&root, &instance_id, jobs.inner().as_ref()).await?;
    open_config_in_default_editor(&target)
}

/// Create (if needed) and open one official OpenWF instance folder. The only
/// path inputs are a validated direct instance ID and a closed folder enum.
#[tauri::command]
pub async fn open_instance_mod_folder(
    instance_id: String,
    folder: String,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<(), SessionCommandError> {
    ensure_configured(paths.as_ref(), "opening an instance mod folder")?;
    let root = paths.root();
    let target =
        tokio::task::spawn_blocking(move || resolve_mod_folder(&root, &instance_id, &folder))
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "mod_folder_task_failed",
                    format!("Preparing the OpenWF folder stopped unexpectedly: {error}"),
                    true,
                )
            })??;
    open_folder_in_explorer(&target)
}

#[cfg(test)]
mod tests {
    use super::{
        existing_server_config_path, prepare_client_config_file, prepare_server_config_file,
        resolve_mod_folder, save_client_settings_in_root, save_server_settings_in_root,
        update_ports_in_root,
    };
    use crate::layout::LauncherLayout;
    use crate::server_data::{
        NrsMode, ServerSettingsUpdate, ServerSettingsView, read_server_settings,
    };
    use crate::session_service::SessionManager;
    use openwf_core::runtime::ClientQuickSettings;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
    use tempfile::tempdir;

    fn configurable_root() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let server = root.join("OpenWF-Core/SpaceNinjaServer");
        std::fs::create_dir_all(&server).unwrap();
        std::fs::write(
            server.join("config.json"),
            r#"{"database":{"engine":"MongoDB 7.0","dbPath":"./database"},"logger":{"files":true},"httpPort":18080,"httpsPort":18443,"manual":"keep"}"#,
        )
        .unwrap();
        (temp, root)
    }

    fn server_update_from(view: &ServerSettingsView) -> ServerSettingsUpdate {
        ServerSettingsUpdate {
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
    fn active_session_allows_admin_and_general_server_saves_but_refuses_port_changes() {
        let (_temp, root) = configurable_root();
        let initial = read_server_settings(&root).unwrap();

        let mut admin_update = server_update_from(&initial);
        admin_update.administrator_names = vec!["LotusAdmin".to_owned()];
        let saved_admin = save_server_settings_in_root(&root, &admin_update, true)
            .expect("save WebUI administrators while a session is active");
        assert_eq!(saved_admin.administrator_names, vec!["LotusAdmin"]);

        let mut general_update = server_update_from(&saved_admin);
        general_update.skip_tutorial = true;
        general_update.auto_create_account = true;
        general_update.nrs_mode = NrsMode::ENrs;
        general_update.bind_address = "0.0.0.0".to_owned();
        general_update.my_address = "http://26.1.2.3/".to_owned();
        let saved_general = save_server_settings_in_root(&root, &general_update, true)
            .expect("save general server settings while a session is active");
        assert!(saved_general.skip_tutorial);
        assert!(saved_general.auto_create_account);
        assert_eq!(saved_general.nrs_mode, NrsMode::ENrs);
        assert_eq!(saved_general.administrator_names, vec!["LotusAdmin"]);
        assert_eq!(saved_general.bind_address, "0.0.0.0");
        assert_eq!(saved_general.my_address, "26.1.2.3");

        let config_path = root.join("OpenWF-Core/ServerData/config.json");
        let before = std::fs::read(&config_path).unwrap();
        for (http_port, https_port, label) in [
            (
                saved_general.http_port + 1,
                saved_general.https_port,
                "HTTP port",
            ),
            (
                saved_general.http_port,
                saved_general.https_port - 1,
                "HTTPS port",
            ),
        ] {
            let mut attempt = server_update_from(&saved_general);
            attempt.http_port = http_port;
            attempt.https_port = https_port;
            attempt.administrator_names = vec!["ShouldNotBeWritten".to_owned()];
            attempt.skip_tutorial = false;
            let error = save_server_settings_in_root(&root, &attempt, true)
                .expect_err("active session must refuse port changes");
            assert_eq!(error.code, "server_config_session_active", "{label}");
            assert_eq!(
                error.message, "Stop the OpenWF session before changing server ports.",
                "{label}"
            );
            assert!(!error.retryable, "{label}");
            assert_eq!(
                std::fs::read(&config_path).unwrap(),
                before,
                "{label} refusal must not write any settings"
            );
        }
    }

    #[tokio::test]
    async fn active_session_allows_client_settings_save() {
        let (_temp, root) = configurable_root();
        let instance_id = "41.0.7";
        let openwf = root.join("Games").join(instance_id).join("OpenWF");
        std::fs::create_dir_all(&openwf).unwrap();
        std::fs::write(
            openwf.join("Client Config.json"),
            br#"{"manual":"keep","autologin_password":"manual-hash-placeholder"}"#,
        )
        .unwrap();

        let sessions = SessionManager::new();
        sessions.mark_starting_for_test(instance_id);
        assert!(sessions.is_occupied().await);

        let desired = ClientQuickSettings {
            fallback_language: "fr".to_owned(),
            skip_mission_start_timer: true,
            ..ClientQuickSettings::default()
        };
        let saved = save_client_settings_in_root(&root, instance_id, &desired)
            .expect("save Bootstrapper settings while a session is active");
        assert!(saved.changed);
        assert_eq!(saved.settings.fallback_language, "fr");
        assert!(saved.settings.skip_mission_start_timer);
        assert!(sessions.is_occupied().await);

        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(openwf.join("Client Config.json")).unwrap())
                .unwrap();
        assert_eq!(written["manual"], "keep");
        assert_eq!(written["autologin_password"], "manual-hash-placeholder");
        assert_eq!(written["fallback_language"], "fr");
        assert_eq!(written["skip_mission_start_timer"], true);
        assert!(!openwf.join("Client Config.json.writing").exists());
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn port_switch_refuses_an_occupied_port_without_touching_config() {
        let (_temp, root) = configurable_root();
        let occupied = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let mut free = free_port();
        while free == occupied_port {
            free = free_port();
        }
        let before = std::fs::read(root.join("OpenWF-Core/ServerData/config.json")).ok();
        let error = update_ports_in_root(&root, occupied_port, free).expect_err("occupied port");
        assert_eq!(error.code, "server_port_in_use");
        let conflict = error.port_conflict.expect("structured conflict");
        assert_eq!(conflict.conflicted_ports(), vec![occupied_port]);
        let suggestion = conflict.suggested.expect("verified alternate");
        assert_ne!(suggestion.http_port, occupied_port);
        assert!(!root.join("OpenWF-Core/ServerData/config.json").exists());
        assert_eq!(before, None);
    }

    #[test]
    fn port_switch_merges_verified_free_pair_and_preserves_other_settings() {
        let (_temp, root) = configurable_root();
        let http = free_port();
        let mut https = free_port();
        while https == http {
            https = free_port();
        }
        let checked = update_ports_in_root(&root, http, https).expect("free pair switches");
        assert_eq!(checked.suggested, None);
        let settings = read_server_settings(&root).unwrap();
        assert_eq!((settings.http_port, settings.https_port), (http, https));
        assert_eq!(settings.nrs_mode, NrsMode::Off);
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("OpenWF-Core/ServerData/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["manual"], "keep");
        assert_eq!(saved["database"]["dbPath"], "./database");

        assert_eq!(
            update_ports_in_root(&root, http, http)
                .expect_err("duplicate ports")
                .code,
            "invalid_server_ports"
        );
        let _ = ServerSettingsUpdate {
            skip_tutorial: false,
            auto_create_account: true,
            http_port: http,
            https_port: https,
            bind_address: "127.0.0.1".to_owned(),
            my_address: "localhost".to_owned(),
            chat_enabled: false,
            hub_enabled: false,
            administrator_names: Vec::new(),
            nrs_mode: NrsMode::Off,
        };
    }

    #[test]
    fn mod_folders_are_closed_and_instance_ids_reject_traversal_or_unknown_builds() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = root.join("Games").join("44.1.4.1");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();

        for (id, folder, code) in [
            ("44.1.4.1", "../outside", "invalid_mod_folder"),
            ("../outside", "scripts", "invalid_instance_id"),
            ("not-installed", "scripts", "instance_not_found"),
            ("", "metadataPatches", "invalid_instance_id"),
        ] {
            assert_eq!(
                resolve_mod_folder(root, id, folder)
                    .expect_err("invalid path input")
                    .code,
                code
            );
        }
        let scripts = resolve_mod_folder(root, "44.1.4.1", "scripts").expect("scripts folder");
        assert_eq!(scripts, instance.join("OpenWF").join("Scripts"));
        assert!(scripts.is_dir());
        assert!(!root.join("outside").exists());
        let patches = resolve_mod_folder(root, "44.1.4.1", "metadataPatches").unwrap();
        assert_eq!(patches, instance.join("OpenWF").join("Metadata Patches"));
        assert!(patches.is_dir());
    }

    fn synthetic_runtime(root: &std::path::Path) {
        let layout = LauncherLayout::new(root);
        let server = layout.server_dir();
        std::fs::create_dir_all(server.join("src")).unwrap();
        std::fs::create_dir_all(layout.runtime_dir()).unwrap();
        std::fs::write(layout.runtime_manifest_file(), b"{}").unwrap();
        std::fs::write(server.join("src").join("index.ts"), b"// fixture").unwrap();
        std::fs::write(
            server.join("config-vanilla.json"),
            r#"{"httpPort":18080,"httpsPort":18443,"skipTutorial":false}"#,
        )
        .unwrap();
    }

    #[test]
    fn server_config_quick_open_refuses_without_runtime_then_initializes_from_vanilla() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let missing = prepare_server_config_file(&root).expect_err("runtime is not installed");
        assert_eq!(missing.code, "server_config_file_runtime_missing");
        assert!(!root.join("OpenWF-Core/ServerData").exists());

        synthetic_runtime(&root);
        let path = prepare_server_config_file(&root).expect("initialize server config");
        assert_eq!(
            path,
            root.join("OpenWF-Core/ServerData").join("config.json")
        );
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file()
        );
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(config["httpPort"], 18080);
        assert_eq!(config["httpsPort"], 18443);
        assert_eq!(config["logger"]["files"], false);
        assert_eq!(
            config["database"]["dbPath"],
            root.join("OpenWF-Core")
                .join("ServerData")
                .join("database")
                .to_string_lossy()
                .as_ref()
        );
        assert!(
            root.join("OpenWF-Core/SpaceNinjaServer/config.json")
                .is_file()
        );

        let edited = b"{\"manual\":true}";
        std::fs::write(&path, edited).unwrap();
        assert_eq!(prepare_server_config_file(&root).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), edited);
    }

    #[test]
    fn server_config_quick_open_accepts_existing_file_without_runtime_but_rejects_non_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let data = root.join("OpenWF-Core/ServerData");
        std::fs::create_dir_all(&data).unwrap();
        let config = data.join("config.json");
        std::fs::write(&config, b"{\"httpPort\":18080}").unwrap();
        assert_eq!(prepare_server_config_file(&root).unwrap(), config);

        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir(&config).unwrap();
        assert_eq!(
            prepare_server_config_file(&root)
                .expect_err("directory is not a config file")
                .code,
            "server_config_file_unsafe_path"
        );
    }

    #[test]
    fn client_config_quick_open_validates_ids_and_initializes_routing_for_selected_build() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let instance = root.join("Games").join("demo-build");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::create_dir_all(root.join("OpenWF-Core/ServerData")).unwrap();
        std::fs::write(
            root.join("OpenWF-Core/ServerData/config.json"),
            r#"{"httpPort":18111,"httpsPort":18444,"manual":"keep"}"#,
        )
        .unwrap();

        for bad in ["../outside", "", "..", "not/valid"] {
            assert_eq!(
                prepare_client_config_file(&root, bad)
                    .expect_err("invalid instance identifier")
                    .code,
                "invalid_instance_id"
            );
        }
        assert_eq!(
            prepare_client_config_file(&root, "missing-build")
                .expect_err("unknown instance")
                .code,
            "instance_not_found"
        );
        assert!(!root.join("outside").exists());

        let path =
            prepare_client_config_file(&root, "demo-build").expect("initialize client config");
        assert_eq!(path, instance.join("OpenWF").join("Client Config.json"));
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(config["server_host"], "127.0.0.1");
        assert_eq!(config["http_port"], 18111);
        assert_eq!(config["https_port"], 18444);
        assert_eq!(
            config["forced_profile_dir"],
            instance.join("profile").to_string_lossy().as_ref()
        );
        assert!(!path.with_file_name("Client Config.json.writing").exists());

        let edited = b"{\"advanced\":{\"kept\":true}}";
        std::fs::write(&path, edited).unwrap();
        assert_eq!(
            prepare_client_config_file(&root, "demo-build").unwrap(),
            path
        );
        assert_eq!(std::fs::read(&path).unwrap(), edited);
    }

    #[cfg(windows)]
    fn make_junction(link: &std::path::Path, target: &std::path::Path) {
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
    fn config_quick_open_refuses_reparse_points_without_touching_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let marker = b"outside marker";
        std::fs::write(outside.join("config.json"), marker).unwrap();
        let server_data = root.join("OpenWF-Core").join("ServerData");
        std::fs::create_dir_all(root.join("OpenWF-Core")).unwrap();
        make_junction(&server_data, &outside);
        assert_eq!(
            prepare_server_config_file(&root)
                .expect_err("server-data junction must not be opened")
                .code,
            "server_config_file_unsafe_path"
        );
        assert_eq!(std::fs::read(outside.join("config.json")).unwrap(), marker);
        std::fs::remove_dir(&server_data).unwrap();

        let instance = root.join("Games").join("demo");
        std::fs::create_dir_all(&instance).unwrap();
        let client_marker = b"{\"outside\":true}";
        std::fs::write(outside.join("Client Config.json"), client_marker).unwrap();
        let openwf = instance.join("OpenWF");
        make_junction(&openwf, &outside);
        assert_eq!(
            prepare_client_config_file(&root, "demo")
                .expect_err("OpenWF junction must not be opened")
                .code,
            "client_config_file_unsafe_path"
        );
        assert_eq!(
            std::fs::read(outside.join("Client Config.json")).unwrap(),
            client_marker
        );
        assert!(!outside.join("Client Config.json.writing").exists());
        std::fs::remove_dir(&openwf).unwrap();

        let outside_instance = temp.path().join("outside-instance");
        std::fs::create_dir_all(&outside_instance).unwrap();
        let linked_instance = root.join("Games").join("linked");
        make_junction(&linked_instance, &outside_instance);
        assert_eq!(
            prepare_client_config_file(&root, "linked")
                .expect_err("instance junction must not be opened")
                .code,
            "client_config_file_unsafe_path"
        );
        assert!(!outside_instance.join("OpenWF").exists());
        std::fs::remove_dir(&linked_instance).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn server_config_rejects_reparse_openwf_core_before_inspecting_server_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside_core = temp.path().join("outside-core");
        let outside_data = outside_core.join("ServerData");
        std::fs::create_dir_all(&outside_data).unwrap();
        let marker = b"{\"outside\":true}";
        std::fs::write(outside_data.join("config.json"), marker).unwrap();
        let core = root.join("OpenWF-Core");
        make_junction(&core, &outside_core);

        assert_eq!(
            prepare_server_config_file(&root)
                .expect_err("OpenWF-Core junction must be refused before ServerData")
                .code,
            "server_config_file_unsafe_path"
        );
        assert_eq!(
            existing_server_config_path(&root)
                .expect_err("OpenWF-Core junction must be refused before config.json")
                .code,
            "server_config_file_unsafe_path"
        );
        assert_eq!(
            std::fs::read(outside_data.join("config.json")).unwrap(),
            marker
        );
        std::fs::remove_dir(&core).unwrap();
    }

    #[test]
    fn client_config_and_mod_folder_writes_refuse_junction_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let desired = ClientQuickSettings {
            fallback_language: "fr".to_owned(),
            ..ClientQuickSettings::default()
        };
        let marker = b"{\"outside\":\"keep\"}";

        // A junction at Games must block both client settings and mod-folder creation.
        let outside_games = temp.path().join("outside-games");
        let outside_openwf = outside_games.join("demo").join("OpenWF");
        std::fs::create_dir_all(&outside_openwf).unwrap();
        std::fs::write(outside_openwf.join("Client Config.json"), marker).unwrap();
        let games = root.join("Games");
        make_junction(&games, &outside_games);
        assert_eq!(
            save_client_settings_in_root(&root, "demo", &desired)
                .expect_err("Games junction must be refused for client settings")
                .code,
            "client_config_file_unsafe_path"
        );
        assert_eq!(
            resolve_mod_folder(&root, "demo", "scripts")
                .expect_err("Games junction must be refused for mod folders")
                .code,
            "mod_folder_unsafe"
        );
        assert_eq!(
            std::fs::read(outside_openwf.join("Client Config.json")).unwrap(),
            marker
        );
        assert!(!outside_openwf.join("Scripts").exists());
        std::fs::remove_dir(&games).unwrap();

        // A junction at Games\<id> must be rejected before OpenWF is reached.
        std::fs::create_dir_all(&games).unwrap();
        let outside_instance = temp.path().join("outside-instance");
        let outside_instance_openwf = outside_instance.join("OpenWF");
        std::fs::create_dir_all(&outside_instance_openwf).unwrap();
        std::fs::write(outside_instance_openwf.join("Client Config.json"), marker).unwrap();
        let instance = games.join("demo");
        make_junction(&instance, &outside_instance);
        assert_eq!(
            save_client_settings_in_root(&root, "demo", &desired)
                .expect_err("instance junction must be refused")
                .code,
            "client_config_file_unsafe_path"
        );
        assert_eq!(
            std::fs::read(outside_instance_openwf.join("Client Config.json")).unwrap(),
            marker
        );
        std::fs::remove_dir(&instance).unwrap();

        // A junction at OpenWF must be rejected before reading or writing settings.
        std::fs::create_dir_all(&instance).unwrap();
        let linked_openwf_target = temp.path().join("outside-openwf");
        std::fs::create_dir_all(&linked_openwf_target).unwrap();
        std::fs::write(linked_openwf_target.join("Client Config.json"), marker).unwrap();
        let openwf = instance.join("OpenWF");
        make_junction(&openwf, &linked_openwf_target);
        assert_eq!(
            save_client_settings_in_root(&root, "demo", &desired)
                .expect_err("OpenWF junction must be refused")
                .code,
            "client_config_file_unsafe_path"
        );
        assert_eq!(
            std::fs::read(linked_openwf_target.join("Client Config.json")).unwrap(),
            marker
        );
        std::fs::remove_dir(&openwf).unwrap();

        // A reparse point masquerading as Client Config.json is never overwritten.
        std::fs::create_dir_all(&openwf).unwrap();
        let outside_target = temp.path().join("outside-target");
        std::fs::create_dir_all(&outside_target).unwrap();
        let target_marker = outside_target.join("keep.txt");
        std::fs::write(&target_marker, b"target stays").unwrap();
        let config_target = openwf.join("Client Config.json");
        make_junction(&config_target, &outside_target);
        assert_eq!(
            save_client_settings_in_root(&root, "demo", &desired)
                .expect_err("reparse Client Config.json must be refused")
                .code,
            "client_config_file_unsafe_path"
        );
        assert_eq!(std::fs::read(&target_marker).unwrap(), b"target stays");
        assert!(!outside_target.join("Client Config.json").exists());
        std::fs::remove_dir(&config_target).unwrap();
    }

    #[tokio::test]
    async fn server_ports_and_config_creation_require_no_active_jobs_or_sessions() {
        let (_temp, root) = configurable_root();
        let jobs = crate::jobs::JobManager::new();
        let sessions = SessionManager::new();
        let instance = root.join("Games").join("demo-build");
        std::fs::create_dir_all(&instance).unwrap();

        let active_job = jobs.create("prepare", "45.0.0");
        let missing_server = super::server_config_path_for_open(&root, &jobs)
            .await
            .expect_err("creating server config while a job is active must be refused");
        assert_eq!(missing_server.code, "server_config_jobs_active");
        assert!(!root.join("OpenWF-Core/ServerData").exists());
        let missing_client = super::client_config_path_for_open(&root, "demo-build", &jobs)
            .await
            .expect_err("creating client config while a job is active must be refused");
        assert_eq!(missing_client.code, "client_config_jobs_active");
        assert!(!instance.join("OpenWF").exists());

        let http = free_port();
        let mut https = free_port();
        while https == http {
            https = free_port();
        }
        let busy = super::switch_to_free_server_ports_in(&root, &jobs, &sessions, http, https)
            .await
            .expect_err("switching ports while a job is active must be refused");
        assert_eq!(busy.code, "server_ports_jobs_active");
        assert!(!root.join("OpenWF-Core/ServerData").exists());
        active_job.succeed(serde_json::json!({}), "done");

        sessions.mark_starting_for_test("demo-build");
        let busy = super::switch_to_free_server_ports_in(&root, &jobs, &sessions, http, https)
            .await
            .expect_err("switching ports while a session is active must be refused");
        assert_eq!(busy.code, "server_ports_session_active");
        let idle = SessionManager::new();

        // Existing files open without taking the creation gate.
        std::fs::create_dir_all(root.join("OpenWF-Core/ServerData")).unwrap();
        let server_config = root.join("OpenWF-Core/ServerData").join("config.json");
        std::fs::write(&server_config, b"{\"httpPort\":18080}").unwrap();
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        let client_config = instance.join("OpenWF").join("Client Config.json");
        std::fs::write(&client_config, b"{}").unwrap();
        let active_job = jobs.create("prepare", "45.0.0");
        assert_eq!(
            super::server_config_path_for_open(&root, &jobs)
                .await
                .unwrap(),
            server_config
        );
        assert_eq!(
            super::client_config_path_for_open(&root, "demo-build", &jobs)
                .await
                .unwrap(),
            client_config
        );
        active_job.succeed(serde_json::json!({}), "done");

        // A held maintenance lock refuses creation before any directory exists.
        let (_fresh_temp, fresh_root) = configurable_root();
        let _maintenance = crate::update_service::MAINTENANCE_LOCK
            .try_lock()
            .expect("test owns the maintenance gate");
        let locked = super::server_config_path_for_open(&fresh_root, &jobs)
            .await
            .expect_err("held maintenance lock refuses server config creation");
        assert_eq!(locked.code, "server_config_busy");
        let locked_client = super::client_config_path_for_open(&fresh_root, "demo-build", &jobs)
            .await
            .expect_err("missing instance is reported before creation gating");
        assert_eq!(locked_client.code, "instance_not_found");
        assert_eq!(
            super::switch_to_free_server_ports_in(&fresh_root, &jobs, &idle, http, https)
                .await
                .expect_err("held maintenance lock refuses port switching")
                .code,
            "server_ports_busy"
        );
    }
}
