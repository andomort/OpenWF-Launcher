//! The single source of truth for the launcher's on-disk directory layout.
//!
//! A selected OpenWF root contains exactly four top-level folders:
//!
//! ```text
//! <root>\
//!   Games\                         installed game builds, named by version
//!   Mods\                          imported mod library and per-build loadouts
//!   OpenWF-Core\                   native OpenWF components
//!     SpaceNinjaServer\
//!     ServerData\
//!     Services\
//!     Bootstrapper\
//!   Launcher\                      OpenWF-Launcher internals
//!     runtime\                     Node, acquisition worker, notices, manifest.json
//!     tools\                       non-OpenWF helper tools
//!     cache\                       reusable downloads and derived caches
//!     state\                       preferences, catalog, operations, update state
//!     logs\                        launcher, runtime, service and acquisition logs
//!     work\                        temporary work (removed when empty)
//! ```
//!
//! Every backend module that needs an application-managed path asks this type
//! (or one of its file name constants) instead of spelling a root-relative
//! path itself. The only code allowed to join a top-level folder name onto the
//! selected root is here.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::catalog_identity::catalog_storage_id;

pub const GAMES_DIRECTORY: &str = "Games";
pub const MODS_DIRECTORY: &str = "Mods";
pub const CORE_DIRECTORY: &str = "OpenWF-Core";
pub const LAUNCHER_DIRECTORY: &str = "Launcher";

pub const SPACE_NINJA_SERVER_DIRECTORY: &str = "SpaceNinjaServer";
pub const SERVER_DATA_DIRECTORY: &str = "ServerData";
pub const SERVICES_DIRECTORY: &str = "Services";
pub const BOOTSTRAPPER_DIRECTORY: &str = "Bootstrapper";

pub const RUNTIME_DIRECTORY: &str = "runtime";
pub const TOOLS_DIRECTORY: &str = "tools";
pub const CACHE_DIRECTORY: &str = "cache";
pub const STATE_DIRECTORY: &str = "state";
pub const LOGS_DIRECTORY: &str = "logs";
pub const WORK_DIRECTORY: &str = "work";

/// Installed builds, mods, OpenWF-Core components and launcher internals all
/// live below one selected root. Cloning is cheap and the layout is immutable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherLayout {
    root: PathBuf,
}

impl LauncherLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // ----- Top-level folders -------------------------------------------------

    pub fn games_dir(&self) -> PathBuf {
        self.root.join(GAMES_DIRECTORY)
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.root.join(MODS_DIRECTORY)
    }

    pub fn core_dir(&self) -> PathBuf {
        self.root.join(CORE_DIRECTORY)
    }

    pub fn launcher_dir(&self) -> PathBuf {
        self.root.join(LAUNCHER_DIRECTORY)
    }

    // ----- Games -------------------------------------------------------------

    pub fn game_dir(&self, instance_id: &str) -> PathBuf {
        self.games_dir().join(instance_id)
    }

    // ----- Mods --------------------------------------------------------------

    pub fn mods_items_dir(&self) -> PathBuf {
        self.mods_dir().join("items")
    }

    pub fn mods_loadouts_dir(&self) -> PathBuf {
        self.mods_dir().join("loadouts")
    }

    pub fn mods_library_file(&self) -> PathBuf {
        self.mods_dir().join("library.json")
    }

    // ----- OpenWF-Core -------------------------------------------------------

    pub fn server_dir(&self) -> PathBuf {
        self.core_dir().join(SPACE_NINJA_SERVER_DIRECTORY)
    }

    pub fn server_data_dir(&self) -> PathBuf {
        self.core_dir().join(SERVER_DATA_DIRECTORY)
    }

    pub fn server_config_file(&self) -> PathBuf {
        self.server_data_dir().join("config.json")
    }

    pub fn server_database_dir(&self) -> PathBuf {
        self.server_data_dir().join("database")
    }

    pub fn server_backups_dir(&self) -> PathBuf {
        self.server_data_dir().join("backups")
    }

    /// Legacy database location inside the replaceable server tree, kept only
    /// as a read-once migration source.
    pub fn server_legacy_database_dir(&self) -> PathBuf {
        self.server_dir().join("database")
    }

    pub fn server_cert_dir(&self) -> PathBuf {
        self.server_dir().join("cert")
    }

    pub fn stripped_assets_dir(&self) -> PathBuf {
        self.server_dir()
            .join("static")
            .join("data")
            .join("stripped-assets")
    }

    pub fn services_dir(&self) -> PathBuf {
        self.core_dir().join(SERVICES_DIRECTORY)
    }

    pub fn service_dir(&self, name: &str) -> PathBuf {
        self.services_dir().join(name)
    }

    pub fn bootstrapper_dir(&self) -> PathBuf {
        self.core_dir().join(BOOTSTRAPPER_DIRECTORY)
    }

    pub fn bootstrapper_dll(&self) -> PathBuf {
        self.bootstrapper_dir().join("dwmapi.dll")
    }

    pub fn bootstrapper_hotfix(&self) -> PathBuf {
        self.bootstrapper_dir().join("Hotfix.owf")
    }

    // ----- Launcher\runtime --------------------------------------------------

    pub fn runtime_dir(&self) -> PathBuf {
        self.launcher_dir().join(RUNTIME_DIRECTORY)
    }

    pub fn runtime_manifest_file(&self) -> PathBuf {
        self.runtime_dir().join("manifest.json")
    }

    pub fn node_dir(&self) -> PathBuf {
        self.runtime_dir().join("node")
    }

    pub fn node_exe(&self) -> PathBuf {
        self.node_dir().join("node.exe")
    }

    pub fn npm_cli(&self) -> PathBuf {
        self.node_dir()
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js")
    }

    pub fn acquisition_dir(&self) -> PathBuf {
        self.runtime_dir().join("acquisition")
    }

    pub fn acquisition_worker_dir(&self) -> PathBuf {
        self.acquisition_dir().join("worker")
    }

    pub fn acquisition_worker_entry(&self) -> PathBuf {
        self.acquisition_worker_dir()
            .join("src")
            .join("run-mango.js")
    }

    pub fn notices_dir(&self) -> PathBuf {
        self.runtime_dir().join("notices")
    }

    pub fn notice_inventory_json(&self) -> PathBuf {
        self.notices_dir().join("notice-inventory.json")
    }

    pub fn notice_inventory_markdown(&self) -> PathBuf {
        self.notices_dir().join("NOTICE-INVENTORY.md")
    }

    pub fn notices_licenses_dir(&self) -> PathBuf {
        self.notices_dir().join("licenses")
    }

    // ----- Launcher\tools ----------------------------------------------------

    pub fn tools_dir(&self) -> PathBuf {
        self.launcher_dir().join(TOOLS_DIRECTORY)
    }

    // ----- Launcher\cache ----------------------------------------------------

    pub fn cache_dir(&self) -> PathBuf {
        self.launcher_dir().join(CACHE_DIRECTORY)
    }

    pub fn cache_subdir(&self, name: &str) -> PathBuf {
        self.cache_dir().join(name)
    }

    pub fn plans_dir(&self) -> PathBuf {
        self.cache_subdir("plans")
    }

    pub fn bases_dir(&self) -> PathBuf {
        self.cache_subdir("bases")
    }

    pub fn patches_dir(&self) -> PathBuf {
        self.cache_subdir("patches")
    }

    pub fn mango_work_dir(&self) -> PathBuf {
        self.cache_subdir("mango-work")
    }

    pub fn wim_cache_dir(&self) -> PathBuf {
        self.cache_subdir("wim-cache")
    }

    pub fn fixes_cache_dir(&self) -> PathBuf {
        self.cache_subdir("fixes")
    }

    pub fn services_cache_dir(&self) -> PathBuf {
        self.cache_subdir("services")
    }

    pub fn updates_cache_dir(&self) -> PathBuf {
        self.cache_subdir("updates")
    }

    pub fn runtime_download_cache_dir(&self) -> PathBuf {
        self.cache_subdir("runtime-download")
    }

    pub fn generic_inspect_cache_dir(&self) -> PathBuf {
        self.cache_subdir("generic-inspect")
    }

    pub fn windows_prerequisites_cache_dir(&self) -> PathBuf {
        self.cache_subdir("windows-prerequisites")
    }

    pub fn npm_cache_dir(&self) -> PathBuf {
        self.cache_subdir("npm")
    }

    /// Resolve a plan's cache-relative path (for example `bases\230411-111`).
    pub fn resolve_cache_relative(&self, relative: &str) -> Result<PathBuf, String> {
        resolve_relative_within(&self.cache_dir(), relative, "launcher cache")
    }

    /// Resolve a policy or plan path expressed relative to the selected root
    /// (for example `Launcher\tools\7z\7z.exe`).
    pub fn resolve_root_relative(&self, relative: &str) -> Result<PathBuf, String> {
        resolve_relative_within(&self.root, relative, "launcher root")
    }

    // ----- Launcher\state ----------------------------------------------------

    pub fn state_dir(&self) -> PathBuf {
        self.launcher_dir().join(STATE_DIRECTORY)
    }

    pub fn catalog_dir(&self) -> PathBuf {
        self.state_dir().join("catalog")
    }

    pub fn operations_dir(&self) -> PathBuf {
        self.state_dir().join("operations")
    }

    pub fn preferences_file(&self) -> PathBuf {
        self.state_dir().join("preferences.json")
    }

    pub fn player_data_usage_file(&self) -> PathBuf {
        self.state_dir().join("player-data-usage.json")
    }

    pub fn server_update_state_file(&self) -> PathBuf {
        self.state_dir().join("server-update.json")
    }

    pub fn bootstrapper_update_state_file(&self) -> PathBuf {
        self.state_dir().join("bootstrapper-update.json")
    }

    // ----- Launcher\logs -----------------------------------------------------

    pub fn logs_dir(&self) -> PathBuf {
        self.launcher_dir().join(LOGS_DIRECTORY)
    }

    pub fn runtime_logs_dir(&self) -> PathBuf {
        self.logs_dir().join("runtime")
    }

    pub fn launcher_log_file(&self) -> PathBuf {
        self.logs_dir().join("launcher.log")
    }

    pub fn updater_log_file(&self) -> PathBuf {
        self.runtime_logs_dir().join("updater.log")
    }

    pub fn bootstrap_log_file(&self) -> PathBuf {
        self.runtime_logs_dir().join("bootstrap.log")
    }

    pub fn rollback_notice_file(&self, file_name: &str) -> PathBuf {
        self.runtime_logs_dir().join(file_name)
    }

    pub fn services_log_dir(&self) -> PathBuf {
        self.logs_dir().join("services")
    }

    pub fn acquisition_log_dir(&self) -> PathBuf {
        self.logs_dir().join("acquisition")
    }

    // ----- Launcher\work -----------------------------------------------------

    pub fn work_dir(&self) -> PathBuf {
        self.launcher_dir().join(WORK_DIRECTORY)
    }

    pub fn work_installs_dir(&self) -> PathBuf {
        self.work_dir().join("installs")
    }

    pub fn work_install_dir(&self, operation_id: &str) -> PathBuf {
        self.work_installs_dir().join(operation_id)
    }

    pub fn work_runtime_dir(&self) -> PathBuf {
        self.work_dir().join("runtime")
    }

    pub fn work_updater_dir(&self) -> PathBuf {
        self.work_dir().join("updater")
    }

    pub fn patch_work_install_dir(&self, operation_id: &str) -> PathBuf {
        self.work_installs_dir().join(operation_id)
    }

    /// Remove empty directories below `Launcher\work` and then remove
    /// `Launcher\work` itself when nothing remains. Files, symlinks, junctions
    /// and non-empty folders are never touched or followed.
    pub fn cleanup_empty_work(&self) -> bool {
        cleanup_empty_directory_tree(&self.work_dir())
    }
}

/// Resolve a relative path beneath `base`, rejecting absolute paths, drive
/// prefixes, root-relative paths, parent traversal, colon streams and NUL.
pub fn resolve_relative_within(
    base: &Path,
    relative: &str,
    label: &str,
) -> Result<PathBuf, String> {
    if relative.is_empty() || relative.contains([':', '\0']) {
        return Err(format!("{label} path must be a non-empty relative path"));
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return Err(format!("{label} path must stay relative: {relative}"));
    }
    let mut resolved = base.to_path_buf();
    let mut normal_segments = 0_usize;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                resolved.push(part);
                normal_segments += 1;
            }
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "{label} path must not leave its folder or use a drive/root prefix: {relative}"
                ));
            }
        }
    }
    if normal_segments == 0 {
        return Err(format!("{label} path has no file or folder segment"));
    }
    Ok(resolved)
}

/// Post-order removal of empty directories. Returns true when the root itself
/// was removed. Symlinks, junctions and files count as retained content.
pub fn cleanup_empty_directory_tree(root: &Path) -> bool {
    fn retained(path: &Path, metadata: &fs::Metadata) -> bool {
        metadata.file_type().is_dir() && !crate::file_ops::is_forbidden_link_reparse(path, metadata)
    }

    fn clean(directory: &Path) -> bool {
        let Ok(metadata) = fs::symlink_metadata(directory) else {
            return false;
        };
        if !retained(directory, &metadata) {
            return false;
        }
        let mut has_content = false;
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                let child = entry.path();
                let Ok(child_metadata) = fs::symlink_metadata(&child) else {
                    has_content = true;
                    continue;
                };
                if retained(&child, &child_metadata) {
                    let child_still_exists = clean(&child);
                    if child_still_exists {
                        has_content = true;
                    }
                } else {
                    has_content = true;
                }
            }
        } else {
            return true;
        }
        if has_content {
            return true;
        }
        fs::remove_dir(directory).is_err()
    }

    let exists = fs::symlink_metadata(root).is_ok_and(|metadata| {
        metadata.file_type().is_dir()
            && !crate::file_ops::is_forbidden_link_reparse(root, &metadata)
    });
    exists && !clean(root)
}

/// Why a catalog build could not be assigned a game folder name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildFolderNameError {
    /// An installed build under `Games\` already records this exact catalog ID.
    AlreadyInstalled {
        folder: String,
    },
    InvalidCatalogId(String),
    InvalidVersion(String),
    NoAvailableFolderName(String),
}

impl std::fmt::Display for BuildFolderNameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInstalled { folder } => {
                write!(
                    formatter,
                    "this catalog build is already installed as {folder}"
                )
            }
            Self::InvalidCatalogId(message) => write!(formatter, "{message}"),
            Self::InvalidVersion(message) => write!(formatter, "{message}"),
            Self::NoAvailableFolderName(version) => {
                write!(
                    formatter,
                    "no free game folder name is available for {version}"
                )
            }
        }
    }
}

impl std::error::Error for BuildFolderNameError {}

const RESERVED_WINDOWS_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub(crate) fn is_reserved_windows_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    RESERVED_WINDOWS_DEVICE_NAMES
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
}

/// Turn a catalog display version into a plain folder segment. Returns `None`
/// when nothing safe remains or the result names a Windows device.
pub fn sanitize_build_folder_version(version: &str) -> Option<String> {
    let sanitized: String = version
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('.');
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed == "."
        || trimmed == ".."
        || trimmed.ends_with('.')
        || trimmed.starts_with('.')
        || is_reserved_windows_device_name(trimmed)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Find a direct, normal folder under `Games\` whose installed manifest records
/// exactly this catalog ID.
pub fn installed_build_folder_for_catalog(root: &Path, catalog_id: &str) -> Option<String> {
    if catalog_id.is_empty() {
        return None;
    }
    let layout = LauncherLayout::new(root);
    let games = layout.games_dir();
    let entries = fs::read_dir(&games).ok()?;
    let mut matches: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&entry.path(), &metadata)
        {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(manifest) = crate::installed_manifest::load_manifest(&entry.path()) else {
            continue;
        };
        if manifest.catalog_id == catalog_id {
            matches.push(name);
        }
    }
    matches.sort();
    matches.into_iter().next()
}

/// Choose the human-readable folder name for a catalog build under `Games\`.
///
/// The exact catalog ID is always checked first, so the same build is rejected
/// as already installed even when it lives in a suffixed collision folder.
/// Otherwise the sanitized `target_version` is used unless that name already
/// exists for another build; then that build's own source prefix (`patch`,
/// `steam`, or `user`) and finally its catalog storage ID suffix are tried.
pub fn choose_build_folder_name(
    root: &Path,
    catalog_id: &str,
    target_version: &str,
) -> Result<String, BuildFolderNameError> {
    let storage_id =
        catalog_storage_id(catalog_id).map_err(BuildFolderNameError::InvalidCatalogId)?;
    if let Some(folder) = installed_build_folder_for_catalog(root, catalog_id) {
        return Err(BuildFolderNameError::AlreadyInstalled { folder });
    }
    let base = sanitize_build_folder_version(target_version).ok_or_else(|| {
        BuildFolderNameError::InvalidVersion(format!(
            "the target version {target_version:?} is not a safe folder name"
        ))
    })?;
    let games = LauncherLayout::new(root).games_dir();
    let exists = |candidate: &str| -> bool {
        if candidate.len() > 64 || candidate.ends_with('.') || candidate.starts_with('.') {
            return true;
        }
        if candidate
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')))
        {
            return true;
        }
        if is_reserved_windows_device_name(candidate) {
            return true;
        }
        fs::symlink_metadata(games.join(candidate)).is_ok()
    };
    if !exists(&base) {
        return Ok(base);
    }
    let source_prefix = catalog_id
        .split_once(':')
        .and_then(|(source, _)| match source {
            "patch" | "steam" | "user" => Some(source),
            _ => None,
        });
    if let Some(prefix) = source_prefix {
        let candidate = format!("{base}-{prefix}");
        if !exists(&candidate) {
            return Ok(candidate);
        }
    }
    let storage_suffix = ["patch-", "steam-", "user-"]
        .iter()
        .find_map(|prefix| storage_id.strip_prefix(prefix))
        .unwrap_or(storage_id.as_str());
    let suffix: String = storage_suffix
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if !suffix.is_empty() {
        let candidate = format!("{base}-{suffix}");
        if !exists(&candidate) {
            return Ok(candidate);
        }
    }
    Err(BuildFolderNameError::NoAvailableFolderName(
        target_version.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        BOOTSTRAPPER_DIRECTORY, BuildFolderNameError, CACHE_DIRECTORY, CORE_DIRECTORY,
        GAMES_DIRECTORY, LAUNCHER_DIRECTORY, LOGS_DIRECTORY, LauncherLayout, MODS_DIRECTORY,
        RUNTIME_DIRECTORY, SERVER_DATA_DIRECTORY, SERVICES_DIRECTORY, SPACE_NINJA_SERVER_DIRECTORY,
        STATE_DIRECTORY, TOOLS_DIRECTORY, WORK_DIRECTORY, choose_build_folder_name,
        cleanup_empty_directory_tree, resolve_relative_within, sanitize_build_folder_version,
    };
    use crate::installed_manifest::write_staged_manifest_with_metadata;
    use std::fs;
    use tempfile::tempdir;

    fn relative(root: &std::path::Path, path: &std::path::Path) -> String {
        path.strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('/', "\\")
    }

    #[test]
    fn layout_places_every_managed_path_under_the_four_top_level_folders() {
        let root = std::path::Path::new(r"E:\OpenWF");
        let layout = LauncherLayout::new(root);
        let top_level = [
            layout.games_dir(),
            layout.mods_dir(),
            layout.core_dir(),
            layout.launcher_dir(),
        ];
        let names: Vec<String> = top_level.iter().map(|path| relative(root, path)).collect();
        assert_eq!(
            names,
            [
                GAMES_DIRECTORY,
                MODS_DIRECTORY,
                CORE_DIRECTORY,
                LAUNCHER_DIRECTORY
            ]
        );

        for path in [
            layout.game_dir("41.0.7"),
            layout.mods_items_dir(),
            layout.mods_loadouts_dir(),
            layout.server_dir(),
            layout.server_data_dir(),
            layout.server_cert_dir(),
            layout.stripped_assets_dir(),
            layout.services_dir(),
            layout.bootstrapper_dir(),
            layout.bootstrapper_dll(),
            layout.runtime_dir(),
            layout.runtime_manifest_file(),
            layout.node_exe(),
            layout.acquisition_worker_entry(),
            layout.notices_dir(),
            layout.notice_inventory_json(),
            layout.notices_licenses_dir(),
            layout.tools_dir(),
            layout.cache_dir(),
            layout.plans_dir(),
            layout.state_dir(),
            layout.catalog_dir(),
            layout.operations_dir(),
            layout.logs_dir(),
            layout.launcher_log_file(),
            layout.updater_log_file(),
            layout.bootstrap_log_file(),
            layout.work_dir(),
            layout.work_install_dir("install-41_0_7-1"),
            layout.work_runtime_dir(),
            layout.work_updater_dir(),
        ] {
            let relative = relative(root, &path);
            assert!(
                path.starts_with(root.join(GAMES_DIRECTORY))
                    || path.starts_with(root.join(MODS_DIRECTORY))
                    || path.starts_with(root.join(CORE_DIRECTORY))
                    || path.starts_with(root.join(LAUNCHER_DIRECTORY)),
                "{} escaped the four top-level folders",
                path.display()
            );
            assert!(!relative.contains(".."));
        }

        assert_eq!(
            relative(root, &layout.runtime_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{RUNTIME_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.server_dir()),
            format!(r"{CORE_DIRECTORY}\{SPACE_NINJA_SERVER_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.server_data_dir()),
            format!(r"{CORE_DIRECTORY}\{SERVER_DATA_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.services_dir()),
            format!(r"{CORE_DIRECTORY}\{SERVICES_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.bootstrapper_dir()),
            format!(r"{CORE_DIRECTORY}\{BOOTSTRAPPER_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.tools_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{TOOLS_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.cache_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{CACHE_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.state_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{STATE_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.logs_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{LOGS_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.work_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{WORK_DIRECTORY}")
        );
        assert_eq!(
            relative(root, &layout.notices_dir()),
            format!(r"{LAUNCHER_DIRECTORY}\{RUNTIME_DIRECTORY}\notices")
        );
    }

    #[test]
    fn relative_resolution_rejects_absolute_drive_traversal_and_empty_paths() {
        let root = std::path::Path::new(r"E:\OpenWF");
        for bad in [
            "",
            ".",
            r"..\outside",
            r"Launcher\..\Games",
            r"C:\Windows\x",
            r"C:relative",
            r"\rooted",
            "/rooted",
            r"\\server\share\x",
            r"a\b:c",
            "a\0b",
        ] {
            assert!(
                resolve_relative_within(root, bad, "test").is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert_eq!(
            resolve_relative_within(root, r"Launcher\tools\7z\7z.exe", "test").unwrap(),
            root.join("Launcher")
                .join("tools")
                .join("7z")
                .join("7z.exe")
        );
    }

    #[test]
    fn cleanup_removes_empty_work_tree_but_preserves_files_and_non_empty_dirs() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = LauncherLayout::new(root);
        let nested = layout.work_install_dir("old").join("staging").join("deep");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(layout.work_runtime_dir().join("extract")).unwrap();
        assert!(layout.cleanup_empty_work());
        assert!(!layout.work_dir().exists());

        let kept = layout.work_updater_dir().join("server-1");
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("payload.bin"), b"data").unwrap();
        assert!(!layout.cleanup_empty_work());
        assert!(!layout.work_install_dir("old").exists());
        assert!(kept.join("payload.bin").is_file());
        assert!(layout.work_dir().is_dir());
    }

    #[test]
    fn cleanup_never_follows_a_junction_inside_work() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = LauncherLayout::new(root);
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let junction = layout.work_dir().join("linked");
        fs::create_dir_all(layout.work_dir()).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        if !status.success() {
            return;
        }
        assert!(!cleanup_empty_directory_tree(&layout.work_dir()));
        assert!(junction.exists());
        assert!(outside.join("keep.txt").is_file());
        let _ = fs::remove_dir(&junction);
        assert!(cleanup_empty_directory_tree(&layout.work_dir()));
        assert!(!layout.work_dir().exists());
    }

    #[test]
    fn sanitized_versions_cover_dotted_versions_and_reject_reserved_devices() {
        assert_eq!(
            sanitize_build_folder_version("41.0.7").as_deref(),
            Some("41.0.7")
        );
        assert_eq!(
            sanitize_build_folder_version(" 44.1.4.1 ").as_deref(),
            Some("44.1.4.1")
        );
        assert_eq!(
            sanitize_build_folder_version("9.5.3-beta_1").as_deref(),
            Some("9.5.3-beta_1")
        );
        assert_eq!(
            sanitize_build_folder_version("..19.5.3..").as_deref(),
            Some("19.5.3")
        );
        assert_eq!(
            sanitize_build_folder_version("5.1.0/evil").as_deref(),
            Some("5.1.0-evil")
        );
        for bad in [
            "",
            "...",
            "CON",
            "nul",
            "Com1",
            "LPT9",
            "aux.1",
            &"1".repeat(65),
        ] {
            assert!(sanitize_build_folder_version(bad).is_none(), "{bad:?}");
        }
    }

    fn write_manifest(root: &std::path::Path, folder: &str, catalog_id: &str, version: &str) {
        let layout = LauncherLayout::new(root);
        let instance = layout.game_dir(folder);
        fs::create_dir_all(&instance).unwrap();
        fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        fs::write(instance.join("dwmapi.dll"), b"dll").unwrap();
        write_staged_manifest_with_metadata(
            &instance,
            catalog_id,
            version,
            Some("dwmapi.dll"),
            "op",
            "",
            &[],
            &crate::installed_manifest::ManifestWriteMetadata {
                executable_name: "Warframe.x64.exe",
                supported_languages: &[],
                supported_graphics_drivers: &[],
                install_kind: crate::installed_manifest::INSTALL_KIND_CATALOG,
                sideload_required: None,
            },
            None,
        )
        .unwrap();
        crate::installed_manifest::load_manifest(&instance).unwrap();
    }

    #[test]
    fn folder_name_prefers_plain_version_and_rejects_duplicate_catalog_id() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        assert_eq!(
            choose_build_folder_name(root, "patch:41.0.7", "41.0.7").unwrap(),
            "41.0.7"
        );
        write_manifest(root, "41.0.7", "patch:41.0.7", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "patch:41.0.7", "41.0.7").unwrap_err(),
            BuildFolderNameError::AlreadyInstalled {
                folder: "41.0.7".to_owned()
            }
        );
        // Even if a manual copy lives in a suffixed folder, the exact catalog
        // ID is rejected before any new folder is considered.
        write_manifest(root, "41.0.7-patch", "patch:41.0.7", "41.0.7");
        assert!(matches!(
            choose_build_folder_name(root, "patch:41.0.7", "41.0.7").unwrap_err(),
            BuildFolderNameError::AlreadyInstalled { .. }
        ));
    }

    #[test]
    fn folder_name_uses_suffix_fallbacks_only_for_a_different_catalog_id() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        write_manifest(root, "41.0.7", "steam:111", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "patch:41.0.7", "41.0.7").unwrap(),
            "41.0.7-patch"
        );
        write_manifest(root, "41.0.7-patch", "steam:222", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "steam:333", "41.0.7").unwrap(),
            "41.0.7-steam"
        );
    }

    #[test]
    fn folder_name_tries_only_the_builds_own_source_prefix_before_storage_suffix() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        write_manifest(root, "41.0.7", "user:111", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "steam:333", "41.0.7").unwrap(),
            "41.0.7-steam"
        );
        write_manifest(root, "41.0.7-steam", "user:222", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "steam:333", "41.0.7").unwrap(),
            "41.0.7-333"
        );
        write_manifest(root, "41.0.7-patch", "user:444", "41.0.7");
        assert_eq!(
            choose_build_folder_name(root, "steam:333", "41.0.7").unwrap(),
            "41.0.7-333"
        );
    }
}
