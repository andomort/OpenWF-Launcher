//! Resolve the single launcher-owned storage root.
//!
//! Priority is deliberate: isolated tests and development may override the
//! root; a portable copy keeps its data beside the executable; otherwise a
//! saved folder is used. Without either, resolution returns the suggested
//! `<SystemDrive>\Games\OpenWF` folder as an inert first-run setup state. It
//! never creates that suggestion or the per-user settings directory until the
//! user explicitly confirms a folder. Resolution is driven by an explicit
//! environment snapshot so every priority level is testable.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Environment override used by development and isolated acceptance tests.
///
/// Normal users never need to set this. It keeps test runs from touching the
/// real default catalog while still exercising the same storage code.
pub const ROOT_OVERRIDE_ENV: &str = "OPENWF_LAUNCHER_HOME";
pub const LOCATION_PREFERENCE_SCHEMA_VERSION: u32 = 1;
pub const PORTABLE_MARKERS: [&str; 2] = ["portable.txt", ".portable"];
/// Passed only to the elevated child so a failed elevation cannot loop UAC.
pub const ELEVATED_RELAUNCH_ARG: &str = "--openwf-elevated-relaunch";
const ERROR_CANCELLED: u32 = 1223;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LauncherRootSource {
    EnvironmentOverride,
    Portable,
    SavedPreference,
    /// No folder has been confirmed yet. `root` is only the suggested default.
    Unconfigured,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredLauncherLocation {
    schema_version: u32,
    root_path: String,
    /// Optional for backward compatibility with preferences written before
    /// protected folders could be saved for an elevated restart.
    #[serde(default)]
    requires_elevation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedLauncherLocation {
    pub root: PathBuf,
    pub requires_elevation: bool,
}

#[derive(Debug, Clone)]
pub struct RootEnvironment {
    pub launcher_home: Option<OsString>,
    pub local_app_data: Option<OsString>,
    pub exe_dir: Option<PathBuf>,
    pub current_dir: PathBuf,
    pub system_drive: Option<OsString>,
    /// Testable override for the suggested `<SystemDrive>\Games\OpenWF` path.
    pub default_root: Option<PathBuf>,
}

impl RootEnvironment {
    pub fn current() -> Self {
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        Self {
            launcher_home: env::var_os(ROOT_OVERRIDE_ENV),
            local_app_data: env::var_os("LOCALAPPDATA"),
            exe_dir,
            current_dir: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            system_drive: env::var_os("SystemDrive"),
            default_root: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RootResolution {
    /// The active root, or the suggested default when `needs_setup` is true.
    pub root: PathBuf,
    pub source: LauncherRootSource,
    /// True until the user explicitly confirms an initial folder and, for a
    /// protected folder, an elevated startup activates it.
    pub needs_setup: bool,
    pub preference_file: PathBuf,
    pub saved_root: Option<PathBuf>,
    pub saved_requires_elevation: bool,
    /// True when a saved root could not be created or write-probed because
    /// Windows specifically denied permission.
    pub write_access_denied: bool,
    pub configuration_error: Option<String>,
}

impl RootResolution {
    /// Whether the selected saved root needs an elevated process. A protected
    /// write failure is still reported when elevated if access remains denied.
    pub(crate) fn requires_elevation(&self, elevated: bool) -> bool {
        self.source == LauncherRootSource::SavedPreference
            && (self.write_access_denied || (self.saved_requires_elevation && !elevated))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElevationLaunchError {
    Cancelled,
    Failed,
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|item| !item.is_empty())
}

fn local_app_data_base(environment: &RootEnvironment) -> PathBuf {
    non_empty(environment.local_app_data.clone())
        .map(PathBuf::from)
        .unwrap_or_else(|| environment.current_dir.clone())
}

/// Stable per-user location of the small preference file that selects the
/// next launcher root. It intentionally does not move with the selected root.
pub fn location_preference_file(environment: &RootEnvironment) -> PathBuf {
    local_app_data_base(environment)
        .join("OpenWF-Launcher")
        .join("launcher-location.json")
}

pub(crate) fn read_saved_location(path: &Path) -> Result<Option<SavedLauncherLocation>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "The saved launcher folder could not be read from {}: {error}",
                path.display()
            ));
        }
    };
    let stored: StoredLauncherLocation = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "The saved launcher folder file {} is invalid: {error}",
            path.display()
        )
    })?;
    if stored.schema_version != LOCATION_PREFERENCE_SCHEMA_VERSION {
        return Err(format!(
            "The saved launcher folder file {} uses unsupported schema {}.",
            path.display(),
            stored.schema_version
        ));
    }
    let root = PathBuf::from(stored.root_path.trim());
    if stored.root_path.trim().is_empty() || !root.is_absolute() {
        return Err(format!(
            "The saved launcher folder in {} is not an absolute path.",
            path.display()
        ));
    }
    validate_root_path(&root).map_err(|error| {
        format!(
            "The saved launcher folder {} is not usable: {error}",
            root.display()
        )
    })?;
    Ok(Some(SavedLauncherLocation {
        root,
        requires_elevation: stored.requires_elevation,
    }))
}

fn portable_marker(exe_dir: &Path) -> Option<String> {
    for marker in PORTABLE_MARKERS {
        if exe_dir.join(marker).is_file() {
            return Some(marker.to_owned());
        }
    }
    let manifest = crate::layout::LauncherLayout::new(exe_dir).runtime_manifest_file();
    if manifest.is_file() {
        return manifest
            .strip_prefix(exe_dir)
            .ok()
            .map(|relative| relative.to_string_lossy().into_owned());
    }
    None
}

pub(crate) fn is_permission_denied(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(5)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootPathError {
    NotAbsolute,
    ParentTraversal,
    ReparsePoint(PathBuf),
    NotDirectory(PathBuf),
    Unavailable { path: PathBuf, detail: String },
}

impl std::fmt::Display for RootPathError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAbsolute => formatter.write_str("the path is not absolute"),
            Self::ParentTraversal => {
                formatter.write_str("the path contains parent-directory traversal")
            }
            Self::ReparsePoint(path) => write!(
                formatter,
                "the path contains a junction or symbolic link at {}",
                path.display()
            ),
            Self::NotDirectory(path) => {
                write!(formatter, "{} is not a folder", path.display())
            }
            Self::Unavailable { path, detail } => {
                write!(formatter, "{} is not available: {detail}", path.display())
            }
        }
    }
}

fn is_missing_path_component(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(267)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Validate a launcher root path and each existing ancestor before any probe,
/// acceptance, or elevation decision. Existing components must be regular
/// directories (storage reparse points are allowed; links/junctions are not).
pub(crate) fn validate_root_path(path: &Path) -> Result<(), RootPathError> {
    if !path.is_absolute() {
        return Err(RootPathError::NotAbsolute);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(RootPathError::ParentTraversal);
    }
    let mut candidate = path;
    let mut found_existing_ancestor = false;
    let mut last_missing = None;
    loop {
        match fs::symlink_metadata(candidate) {
            Ok(metadata) => {
                if crate::file_ops::is_forbidden_link_reparse(candidate, &metadata) {
                    return Err(RootPathError::ReparsePoint(candidate.to_path_buf()));
                }
                if !metadata.is_dir() {
                    return Err(RootPathError::NotDirectory(candidate.to_path_buf()));
                }
                found_existing_ancestor = true;
            }
            Err(error) if is_missing_path_component(&error) => {
                last_missing = Some(error.to_string());
            }
            Err(error) => {
                return Err(RootPathError::Unavailable {
                    path: candidate.to_path_buf(),
                    detail: error.to_string(),
                });
            }
        }
        let Some(parent) = candidate.parent() else {
            break;
        };
        if parent == candidate || parent.as_os_str().is_empty() {
            break;
        }
        candidate = parent;
    }
    if found_existing_ancestor {
        Ok(())
    } else {
        Err(RootPathError::Unavailable {
            path: path.to_path_buf(),
            detail: last_missing
                .unwrap_or_else(|| "no existing parent folder was found".to_owned()),
        })
    }
}

/// Create the directory when needed, then write and remove a uniquely named
/// probe file. The caller owns structural checks such as reparse rejection.
pub(crate) fn probe_directory_write(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let probe = path.join(format!(
        ".openwf-write-check-{}-{nonce}.tmp",
        std::process::id()
    ));
    let write_result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|mut file| {
            file.write_all(b"OpenWF launcher folder write check")?;
            file.sync_all()
        });
    let cleanup_result = match fs::remove_file(&probe) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    match (write_result, cleanup_result) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// `<SystemDrive>\Games\OpenWF`, defaulting to `C:\Games\OpenWF`.
pub(crate) fn default_root_for_system_drive(system_drive: Option<&OsStr>) -> PathBuf {
    let drive = system_drive
        .map(|value| {
            value
                .to_string_lossy()
                .trim()
                .trim_end_matches(['\\', '/'])
                .to_owned()
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "C:".to_owned());
    let drive = if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() {
        format!("{drive}:")
    } else {
        drive
    };
    PathBuf::from(format!("{drive}\\Games\\OpenWF"))
}

/// Resolve the storage root from an explicit environment snapshot.
///
/// `OPENWF_LAUNCHER_HOME` wins even when portable markers exist. Portable mode
/// uses the executable directory itself. A saved absolute preference is used
/// when it can be created and write-probed; a permission denial keeps that
/// saved root selected and marks it for elevation. When there is no saved
/// preference, or it cannot be used for a non-permission reason, resolution
/// returns `Unconfigured` with the suggested `<SystemDrive>\Games\OpenWF` path
/// and never probes or creates any directory.
pub fn resolve_root_with(environment: &RootEnvironment) -> RootResolution {
    resolve_root_with_probe(environment, true)
}

/// Resolve the displayed root without creating folders or probing writes.
pub(crate) fn resolve_root_read_only_with(environment: &RootEnvironment) -> RootResolution {
    resolve_root_with_probe(environment, false)
}

fn resolve_root_with_probe(environment: &RootEnvironment, probe: bool) -> RootResolution {
    let preference_file = location_preference_file(environment);
    let (saved, mut configuration_error) = match read_saved_location(&preference_file) {
        Ok(saved) => (saved, None),
        Err(error) => (None, Some(error)),
    };
    let saved_root = saved.as_ref().map(|location| location.root.clone());
    let saved_requires_elevation = saved
        .as_ref()
        .is_some_and(|location| location.requires_elevation);

    if let Some(override_path) = non_empty(environment.launcher_home.clone()) {
        return RootResolution {
            root: PathBuf::from(override_path),
            source: LauncherRootSource::EnvironmentOverride,
            needs_setup: false,
            preference_file,
            saved_root,
            saved_requires_elevation,
            write_access_denied: false,
            configuration_error,
        };
    }
    if let Some(exe_dir) = &environment.exe_dir
        && portable_marker(exe_dir).is_some()
    {
        return RootResolution {
            root: exe_dir.clone(),
            source: LauncherRootSource::Portable,
            needs_setup: false,
            preference_file,
            saved_root,
            saved_requires_elevation,
            write_access_denied: false,
            configuration_error,
        };
    }
    if let Some(saved_location) = &saved {
        let probe_result = if probe {
            probe_directory_write(&saved_location.root)
        } else {
            Ok(())
        };
        match probe_result {
            Ok(()) => {
                return RootResolution {
                    root: saved_location.root.clone(),
                    source: LauncherRootSource::SavedPreference,
                    needs_setup: false,
                    preference_file,
                    saved_root,
                    saved_requires_elevation,
                    write_access_denied: false,
                    configuration_error,
                };
            }
            Err(error) if is_permission_denied(&error) => {
                return RootResolution {
                    root: saved_location.root.clone(),
                    source: LauncherRootSource::SavedPreference,
                    needs_setup: false,
                    preference_file,
                    saved_root,
                    saved_requires_elevation,
                    write_access_denied: true,
                    configuration_error,
                };
            }
            Err(error) => {
                configuration_error = Some(format!(
                    "The saved launcher folder {} is not available: {error}",
                    saved_location.root.display()
                ));
            }
        }
    }

    let default_path = environment
        .default_root
        .clone()
        .unwrap_or_else(|| default_root_for_system_drive(environment.system_drive.as_deref()));
    RootResolution {
        root: default_path,
        source: LauncherRootSource::Unconfigured,
        needs_setup: true,
        preference_file,
        saved_root,
        saved_requires_elevation,
        write_access_denied: false,
        configuration_error,
    }
}

/// True only for the explicit argument passed to an elevated child process.
pub(crate) fn has_elevated_relaunch_arg<I, S>(arguments: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    arguments
        .into_iter()
        .any(|argument| argument.as_ref() == OsStr::new(ELEVATED_RELAUNCH_ARG))
}

pub(crate) fn classify_elevation_launch_result(
    result: isize,
    last_error: u32,
) -> Result<(), ElevationLaunchError> {
    if result == ERROR_CANCELLED as isize || last_error == ERROR_CANCELLED {
        Err(ElevationLaunchError::Cancelled)
    } else if result > 32 {
        Ok(())
    } else {
        Err(ElevationLaunchError::Failed)
    }
}

#[cfg(windows)]
fn append_quoted_windows_argument(out: &mut Vec<u16>, argument: &OsStr) {
    use std::os::windows::ffi::OsStrExt;

    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    let units: Vec<u16> = argument.encode_wide().collect();
    let needs_quotes = units.is_empty()
        || units
            .iter()
            .any(|unit| *unit == SPACE || *unit == TAB || *unit == QUOTE);
    if !needs_quotes {
        out.extend(units);
        return;
    }

    // CommandLineToArgvW-compatible quoting: escape backslashes that precede
    // a quote and double trailing backslashes before the closing quote.
    out.push(QUOTE);
    let mut backslashes = 0_usize;
    for unit in units {
        if unit == BACKSLASH {
            out.push(unit);
            backslashes += 1;
        } else if unit == QUOTE {
            out.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            out.push(QUOTE);
            backslashes = 0;
        } else {
            out.push(unit);
            backslashes = 0;
        }
    }
    out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    out.push(QUOTE);
}

#[cfg(windows)]
fn elevated_launch_parameters<I, S>(forwarded: I) -> Vec<u16>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut parameters = Vec::new();
    let mut push = |argument: &OsStr| {
        if !parameters.is_empty() {
            parameters.push(b' ' as u16);
        }
        append_quoted_windows_argument(&mut parameters, argument);
    };
    push(OsStr::new(ELEVATED_RELAUNCH_ARG));
    for argument in forwarded {
        push(argument.as_ref());
    }
    parameters.push(0);
    debug_assert!(parameters.last() == Some(&0));
    parameters
}

#[cfg(windows)]
fn launch_elevated(executable: &Path, forwarded: &[OsString]) -> Result<(), ElevationLaunchError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let verb = wide(OsStr::new("runas"));
    let file = wide(executable.as_os_str());
    let parameters = elevated_launch_parameters(forwarded.iter().map(OsString::as_os_str));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result as isize;
    let last_error = if code > 32 {
        0
    } else {
        unsafe { GetLastError() }
    };
    classify_elevation_launch_result(code, last_error)
}

/// Request Administrator permission for the current executable once. The
/// child receives `ELEVATED_RELAUNCH_ARG`; a cancelled prompt is non-fatal.
pub(crate) fn launch_elevated_current_executable() -> Result<(), ElevationLaunchError> {
    #[cfg(windows)]
    {
        let executable = env::current_exe().map_err(|_| ElevationLaunchError::Failed)?;
        let forwarded: Vec<OsString> = env::args_os().skip(1).collect();
        launch_elevated(&executable, &forwarded)
    }
    #[cfg(not(windows))]
    {
        Err(ElevationLaunchError::Failed)
    }
}

/// Whether the current process has an elevated Windows token. Non-Windows
/// builds report false; this launcher's elevation flow is Windows-only.
pub(crate) fn is_process_elevated() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token: HANDLE = std::ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0_u32;
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                std::ptr::addr_of_mut!(elevation).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        };
        unsafe {
            CloseHandle(token);
        }
        read != 0 && elevation.TokenIsElevated != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Resolve the root for `run()`. A saved protected folder requests elevation
/// once before the window exists; failures continue into the UI with the
/// administrator warning instead of crashing or looping. An unconfigured
/// launch returns immediately without probing or creating a folder.
pub fn resolve_startup_root() -> RootResolution {
    let environment = RootEnvironment::current();
    let resolution = resolve_root_with(&environment);
    let elevated = is_process_elevated();
    if should_relaunch_for_elevation(&resolution, elevated, env::args_os())
        && launch_elevated_current_executable().is_ok()
    {
        std::process::exit(0);
    }
    resolution
}

/// True only when a non-elevated launch needs elevation, was not already
/// relaunched, and is not an update health handshake. Elevation must never
/// collide with the updater's acknowledgment step.
pub(crate) fn should_relaunch_for_elevation<I, S>(
    resolution: &RootResolution,
    elevated: bool,
    arguments: I,
) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if elevated || !resolution.requires_elevation(false) {
        return false;
    }
    let arguments: Vec<OsString> = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_os_string())
        .collect();
    !has_elevated_relaunch_arg(arguments.iter())
        && !arguments
            .iter()
            .any(|argument| argument == &OsString::from(crate::app_updater::UPDATE_HANDSHAKE_ARG))
}

#[cfg(test)]
mod tests {
    use super::{
        ELEVATED_RELAUNCH_ARG, ElevationLaunchError, LOCATION_PREFERENCE_SCHEMA_VERSION,
        LauncherRootSource, RootEnvironment, RootResolution, classify_elevation_launch_result,
        default_root_for_system_drive, has_elevated_relaunch_arg, is_permission_denied,
        read_saved_location, resolve_root_read_only_with, resolve_root_with,
    };
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    fn environment(exe_dir: &Path, local_app_data: &Path, default_root: &Path) -> RootEnvironment {
        RootEnvironment {
            launcher_home: None,
            local_app_data: Some(local_app_data.as_os_str().to_owned()),
            exe_dir: Some(exe_dir.to_owned()),
            current_dir: exe_dir.to_owned(),
            system_drive: Some(OsString::from("C:")),
            default_root: Some(default_root.to_owned()),
        }
    }

    fn preference_file(local_app_data: &Path) -> PathBuf {
        local_app_data
            .join("OpenWF-Launcher")
            .join("launcher-location.json")
    }

    fn save_location(local_app_data: &Path, selected: &Path) {
        let file = preference_file(local_app_data);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let json = serde_json::json!({
            "schemaVersion": LOCATION_PREFERENCE_SCHEMA_VERSION,
            "rootPath": selected.to_string_lossy(),
        });
        fs::write(file, serde_json::to_vec(&json).unwrap()).unwrap();
    }

    fn save_location_with_elevation(local_app_data: &Path, selected: &Path, requires: bool) {
        let file = preference_file(local_app_data);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let json = serde_json::json!({
            "schemaVersion": LOCATION_PREFERENCE_SCHEMA_VERSION,
            "rootPath": selected.to_string_lossy(),
            "requiresElevation": requires,
        });
        fs::write(file, serde_json::to_vec(&json).unwrap()).unwrap();
    }

    #[test]
    fn default_root_uses_system_drive_games_openwf() {
        assert_eq!(
            default_root_for_system_drive(Some(OsStr::new("D:"))),
            PathBuf::from(r"D:\Games\OpenWF")
        );
        assert_eq!(
            default_root_for_system_drive(Some(OsStr::new(r"D:\"))),
            PathBuf::from(r"D:\Games\OpenWF")
        );
        assert_eq!(
            default_root_for_system_drive(None),
            PathBuf::from(r"C:\Games\OpenWF")
        );
        assert_eq!(
            default_root_for_system_drive(Some(OsStr::new("  "))),
            PathBuf::from(r"C:\Games\OpenWF")
        );
    }

    #[test]
    fn environment_override_has_highest_priority() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("portable");
        let local = temp.path().join("local");
        let saved = temp.path().join("saved");
        let home = temp.path().join("isolated-home");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &saved, &home] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(exe.join("portable.txt"), b"portable").unwrap();
        fs::write(exe.join("runtime-marker"), b"x").unwrap();
        fs::create_dir_all(exe.join("Launcher").join("runtime")).unwrap();
        fs::write(
            exe.join("Launcher").join("runtime").join("manifest.json"),
            b"{}",
        )
        .unwrap();
        save_location(&local, &saved);
        let mut env = environment(&exe, &local, &default);
        env.launcher_home = Some(home.as_os_str().to_owned());
        let resolved = resolve_root_with(&env);
        assert_eq!(resolved.root, home);
        assert_eq!(resolved.source, LauncherRootSource::EnvironmentOverride);
        assert!(!resolved.requires_elevation(false));
    }

    #[test]
    fn portable_marker_or_adjacent_runtime_manifest_beats_saved_location() {
        for marker in [
            "portable.txt",
            ".portable",
            r"Launcher\runtime\manifest.json",
        ] {
            let temp = tempdir().unwrap();
            let exe = temp.path().join("portable");
            let local = temp.path().join("local");
            let saved = temp.path().join("saved");
            let default = temp.path().join("default-root");
            for directory in [&exe, &local, &saved] {
                fs::create_dir_all(directory).unwrap();
            }
            let marker_path = exe.join(marker);
            fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
            fs::write(&marker_path, b"{}").unwrap();
            save_location(&local, &saved);
            let resolved = resolve_root_with(&environment(&exe, &local, &default));
            assert_eq!(resolved.root, exe, "{marker}");
            assert_eq!(resolved.source, LauncherRootSource::Portable, "{marker}");
        }
    }

    #[test]
    fn saved_absolute_location_beats_default_root() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let saved = temp.path().join("data-drive").join("OpenWF");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &saved] {
            fs::create_dir_all(directory).unwrap();
        }
        save_location(&local, &saved);
        let resolved = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.root, saved);
        assert_eq!(resolved.source, LauncherRootSource::SavedPreference);
        assert!(!resolved.needs_setup);
        assert!(resolved.configuration_error.is_none());
        assert!(
            !default.exists(),
            "default must not be touched when saved wins"
        );
    }

    #[test]
    fn saved_new_child_folder_is_created_before_use() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let parent = temp.path().join("writable-parent");
        let saved = parent.join("OpenWF");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &parent] {
            fs::create_dir_all(directory).unwrap();
        }
        save_location(&local, &saved);
        let resolved = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.root, saved);
        assert_eq!(resolved.source, LauncherRootSource::SavedPreference);
        assert!(!resolved.needs_setup);
        assert!(resolved.root.is_dir());
        assert!(resolved.configuration_error.is_none());
    }

    #[test]
    fn read_only_resolution_reports_the_saved_root_without_creating_or_probing_it() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let parent = temp.path().join("writable-parent");
        let saved = parent.join("OpenWF");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &parent] {
            fs::create_dir_all(directory).unwrap();
        }
        save_location(&local, &saved);
        assert!(!saved.exists());

        let resolved = resolve_root_read_only_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.root, saved);
        assert_eq!(resolved.source, LauncherRootSource::SavedPreference);
        assert!(!resolved.needs_setup);
        assert!(!resolved.write_access_denied);
        assert!(resolved.configuration_error.is_none());
        assert!(
            !saved.exists(),
            "read-only location status must not create or write-probe the saved folder"
        );
        assert!(!default.exists());
    }

    #[test]
    fn saved_location_still_creates_an_explicitly_flagged_missing_folder() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let parent = temp.path().join("writable-parent");
        let saved = parent.join("OpenWF");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &parent] {
            fs::create_dir_all(directory).unwrap();
        }
        save_location_with_elevation(&local, &saved, true);
        assert!(!saved.exists());

        let resolved = resolve_root_with(&environment(&exe, &local, &default));

        assert_eq!(resolved.root, saved);
        assert_eq!(resolved.source, LauncherRootSource::SavedPreference);
        assert!(!resolved.needs_setup);
        assert!(resolved.root.is_dir());
        assert!(!default.exists());
    }

    #[test]
    fn unavailable_or_relative_saved_location_is_unconfigured_without_creating_default() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let default = temp.path().join("default-root");
        fs::create_dir_all(&exe).unwrap();
        fs::create_dir_all(&local).unwrap();
        let blocker = temp.path().join("not-a-directory");
        fs::write(&blocker, b"file").unwrap();
        save_location(&local, &blocker.join("OpenWF"));
        let missing = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(missing.root, default);
        assert_eq!(missing.source, LauncherRootSource::Unconfigured);
        assert!(missing.needs_setup);
        assert!(missing.configuration_error.is_some());
        assert!(
            !default.exists(),
            "an unavailable saved folder must not probe or create the default"
        );

        let preference = preference_file(&local);
        fs::write(
            &preference,
            br#"{"schemaVersion":1,"rootPath":"relative\\folder"}"#,
        )
        .unwrap();
        let relative = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(relative.root, default);
        assert_eq!(relative.source, LauncherRootSource::Unconfigured);
        assert!(relative.needs_setup);
        assert!(relative.configuration_error.is_some());
        assert!(!default.exists());
    }

    #[cfg(windows)]
    #[test]
    fn unavailable_missing_drive_saved_location_does_not_create_default() {
        let Some(missing_drive) = (b'D'..=b'Z')
            .map(|letter| format!("{}:\\", letter as char))
            .find(|drive| !Path::new(drive).exists())
        else {
            return;
        };
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let default = temp.path().join("default-root");
        let saved = Path::new(&missing_drive).join("OpenWF");
        fs::create_dir_all(&exe).unwrap();
        fs::create_dir_all(&local).unwrap();
        save_location(&local, &saved);

        let resolved = resolve_root_with(&environment(&exe, &local, &default));

        assert_eq!(resolved.root, default);
        assert_eq!(resolved.source, LauncherRootSource::Unconfigured);
        assert!(resolved.needs_setup);
        assert!(resolved.configuration_error.is_some());
        assert!(!default.exists());
        assert!(!saved.exists());
    }

    #[test]
    fn no_override_marker_or_saved_location_is_unconfigured_and_writes_nothing() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let default = temp
            .path()
            .join("portable-system-drive")
            .join("Games")
            .join("OpenWF");
        fs::create_dir_all(&exe).unwrap();
        let mut env = environment(&exe, &local, &default);
        env.launcher_home = Some(OsString::new());
        let resolved = resolve_root_with(&env);
        assert_eq!(resolved.root, default);
        assert_eq!(resolved.source, LauncherRootSource::Unconfigured);
        assert!(resolved.needs_setup);
        assert!(!resolved.root.exists());
        assert!(
            !local.exists(),
            "the per-user settings directory is not created"
        );
        assert!(!local.join("OpenWF-Launcher").exists());
        assert!(resolved.configuration_error.is_none());
        assert_eq!(resolved.saved_root, None);
    }

    #[test]
    fn blocked_default_suggestion_is_unconfigured_and_creates_no_fallback_folder() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        fs::create_dir_all(&exe).unwrap();
        fs::create_dir_all(&local).unwrap();
        let blocker = temp.path().join("locked-system-drive");
        fs::write(&blocker, b"not a directory").unwrap();
        let default = blocker.join("Games").join("OpenWF");
        let resolved = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.root, default);
        assert_eq!(resolved.source, LauncherRootSource::Unconfigured);
        assert!(resolved.needs_setup);
        assert!(resolved.configuration_error.is_none());
        assert!(!default.exists());
        assert!(!local.join("OpenWF-Launcher").exists());
    }

    #[test]
    fn saved_location_requires_elevation_defaults_false_and_round_trips_true() {
        let temp = tempdir().unwrap();
        let local = temp.path().join("local");
        let file = preference_file(&local);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let saved = temp.path().join("OpenWF");

        let legacy = serde_json::json!({
            "schemaVersion": LOCATION_PREFERENCE_SCHEMA_VERSION,
            "rootPath": saved.to_string_lossy(),
        });
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let read = read_saved_location(&file).unwrap().unwrap();
        assert_eq!(read.root, saved);
        assert!(!read.requires_elevation);

        save_location_with_elevation(&local, &saved, true);
        let flagged = read_saved_location(&file).unwrap().unwrap();
        assert_eq!(flagged.root, saved);
        assert!(flagged.requires_elevation);
    }

    #[test]
    fn saved_requires_elevation_and_write_denial_control_the_warning() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let saved = temp.path().join("chosen");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &saved] {
            fs::create_dir_all(directory).unwrap();
        }
        save_location_with_elevation(&local, &saved, true);
        let flagged = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(flagged.source, LauncherRootSource::SavedPreference);
        assert!(!flagged.write_access_denied);
        assert!(flagged.requires_elevation(false));
        assert!(!flagged.requires_elevation(true));

        let denied = RootResolution {
            root: saved.clone(),
            source: LauncherRootSource::SavedPreference,
            needs_setup: false,
            preference_file: preference_file(&local),
            saved_root: Some(saved.clone()),
            saved_requires_elevation: false,
            write_access_denied: true,
            configuration_error: None,
        };
        assert!(denied.requires_elevation(false));
        assert!(
            denied.requires_elevation(true),
            "a real denial still warns when elevated"
        );

        let fallback = RootResolution {
            source: LauncherRootSource::Unconfigured,
            write_access_denied: false,
            ..denied
        };
        assert!(!fallback.requires_elevation(false));
    }

    #[test]
    fn elevated_relaunch_argument_is_detected_exactly() {
        assert!(has_elevated_relaunch_arg([
            "--unrelated",
            ELEVATED_RELAUNCH_ARG
        ]));
        assert!(has_elevated_relaunch_arg(vec![OsString::from(
            ELEVATED_RELAUNCH_ARG
        )]));
        assert!(!has_elevated_relaunch_arg(["OpenWF-Launcher.exe"]));
        assert!(!has_elevated_relaunch_arg([
            "--openwf-elevated-relaunch-extra"
        ]));
        assert!(!has_elevated_relaunch_arg(Vec::<&str>::new()));
    }

    #[cfg(windows)]
    #[test]
    fn elevated_relaunch_parameters_preserve_update_handshake_arguments_and_quotes() {
        let parameters = super::elevated_launch_parameters([
            "--openwf-update-handshake",
            r"C:\Launcher Folder\update token.txt",
            "--quoted=value with spaces",
            r#"--literal="quoted""#,
            r"--trailing=C:\path with spaces\",
        ]);
        let decoded = String::from_utf16_lossy(&parameters[..parameters.len() - 1]);
        assert_eq!(
            decoded,
            concat!(
                "--openwf-elevated-relaunch --openwf-update-handshake ",
                r#""C:\Launcher Folder\update token.txt" "#,
                r#""--quoted=value with spaces" "#,
                r#""--literal=\"quoted\"" "#,
                r#""--trailing=C:\path with spaces\\""#
            )
        );
        assert_eq!(parameters.last(), Some(&0));
    }

    #[test]
    fn shell_execute_result_distinguishes_success_cancellation_and_failure() {
        assert_eq!(classify_elevation_launch_result(42, 0), Ok(()));
        assert_eq!(
            classify_elevation_launch_result(1223, 0),
            Err(ElevationLaunchError::Cancelled)
        );
        assert_eq!(
            classify_elevation_launch_result(5, 1223),
            Err(ElevationLaunchError::Cancelled)
        );
        assert_eq!(
            classify_elevation_launch_result(5, 5),
            Err(ElevationLaunchError::Failed)
        );
        assert_eq!(
            classify_elevation_launch_result(0, 0),
            Err(ElevationLaunchError::Failed)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_error_five_is_classified_as_permission_denied() {
        assert!(is_permission_denied(&io::Error::from_raw_os_error(5)));
        assert!(!is_permission_denied(&io::Error::from_raw_os_error(2)));
    }

    #[test]
    fn saved_parent_traversal_is_rejected_before_probe_or_elevation() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let default = temp.path().join("default-root");
        fs::create_dir_all(&exe).unwrap();
        fs::create_dir_all(&local).unwrap();
        let parent = temp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        let saved = parent.join("child").join("..").join("OpenWF");
        save_location_with_elevation(&local, &saved, true);

        let resolved = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.source, LauncherRootSource::Unconfigured);
        assert_eq!(resolved.root, default);
        assert!(resolved.needs_setup);
        assert!(resolved.configuration_error.is_some());
        assert_eq!(resolved.saved_root, None);
        assert!(!resolved.requires_elevation(false));
        assert!(!super::should_relaunch_for_elevation(
            &resolved,
            false,
            ["OpenWF-Launcher.exe"]
        ));
        assert!(!parent.join("OpenWF").exists());
        assert!(!parent.join("child").exists());
        assert!(!default.exists());
    }

    #[cfg(windows)]
    #[test]
    fn saved_junction_root_is_rejected_before_probe_creation_or_elevation() {
        let temp = tempdir().unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let default = temp.path().join("default-root");
        let target = temp.path().join("real-target");
        fs::create_dir_all(&exe).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&target).unwrap();
        let junction = temp.path().join("linked-root");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J must create a junction");
        let saved = junction.join("OpenWF");
        save_location_with_elevation(&local, &saved, true);
        assert!(!saved.exists());

        let resolved = resolve_root_with(&environment(&exe, &local, &default));
        assert_eq!(resolved.source, LauncherRootSource::Unconfigured);
        assert_eq!(resolved.root, default);
        assert!(resolved.needs_setup);
        assert!(resolved.configuration_error.is_some());
        assert_eq!(resolved.saved_root, None);
        assert!(!resolved.requires_elevation(false));
        assert!(!super::should_relaunch_for_elevation(
            &resolved,
            false,
            ["OpenWF-Launcher.exe"]
        ));
        assert!(
            !saved.exists(),
            "a child under a junction must not be created by the write probe"
        );
        assert_eq!(
            fs::read_dir(&target).unwrap().count(),
            0,
            "no write-check probe file may be created in the junction target"
        );
        let read_only = resolve_root_read_only_with(&environment(&exe, &local, &default));
        assert_eq!(read_only.source, LauncherRootSource::Unconfigured);
        assert!(!saved.exists());
        fs::remove_dir(&junction).unwrap();
    }

    #[test]
    fn update_handshake_argument_suppresses_elevation_relaunch() {
        let temp = tempdir().unwrap();
        let resolution = RootResolution {
            root: temp.path().join("protected"),
            source: LauncherRootSource::SavedPreference,
            needs_setup: false,
            preference_file: temp.path().join("location.json"),
            saved_root: Some(temp.path().join("protected")),
            saved_requires_elevation: true,
            write_access_denied: false,
            configuration_error: None,
        };
        let normal = ["OpenWF-Launcher.exe", "--flag"];
        assert!(super::should_relaunch_for_elevation(
            &resolution,
            false,
            normal
        ));
        assert!(!super::should_relaunch_for_elevation(
            &resolution,
            false,
            [
                "OpenWF-Launcher.exe",
                crate::app_updater::UPDATE_HANDSHAKE_ARG
            ]
        ));
        assert!(!super::should_relaunch_for_elevation(
            &resolution,
            false,
            ["OpenWF-Launcher.exe", ELEVATED_RELAUNCH_ARG]
        ));
        assert!(!super::should_relaunch_for_elevation(
            &resolution,
            true,
            normal
        ));
    }
}
